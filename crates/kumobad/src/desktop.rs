use crate::{
    catalog::Operation,
    http::{Body, full, json_response, optional_param, query, read_json},
    model::{
        ClickRequest, DragRequest, HoverRequest, KeyRequest, ScrollDirection, ScrollRequest,
        TypeRequest,
    },
    service::{ApiError, ApiResult, Service},
};
use hyper::{Request, Response, body::Incoming};
use kumoba::Termination;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock, atomic::Ordering};
use std::time::Duration;
use tokio::time::Instant;

const HELPER: &str = crate::http::DESKTOP_HELPER;
const DISPLAY_SOCKET: &str = "/tmp/.X11-unix/X0";
const NO_HELPER: i32 = 3;
const NO_DISPLAY: i32 = 4;
const MAX_TEXT: usize = 10_000;
const MAX_KEY: usize = 64;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const SETTLE_INTERVAL: Duration = Duration::from_millis(300);
const SETTLE_LIMIT: Duration = Duration::from_secs(3);
const PAINT_INTERVAL: Duration = Duration::from_millis(250);
pub const PAINT_LIMIT: Duration = Duration::from_secs(20);
const MAX_SIDE: usize = 16_384;
const RAW_LIMIT: usize = 32 << 20;
const SCREENSHOT_LIMIT: usize = 64 << 20;
const TREE_LIMIT: usize = 8 << 20;
const NAME_LIMIT: usize = 120;
const LINE_LIMIT: usize = 300;
const OUTPUT_LIMIT_ERROR: &str = "guest exceeded output limit";
const DEFAULT_DEPTH: u32 = 30;
const MAX_DEPTH: u32 = 64;
const DEFAULT_ELEMENTS: usize = 200;
const MAX_ELEMENTS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub argv: Vec<String>,
    pub user: Option<String>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    pub limit: usize,
}

impl Invocation {
    fn new(argv: Vec<String>, user: Option<String>) -> Self {
        Self {
            argv,
            user,
            stdin: None,
            timeout: Duration::from_secs(30),
            limit: 64 * 1024,
        }
    }
}

#[derive(Debug, Default)]
pub struct Ran {
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

pub trait Guest {
    fn session(&self) -> &OnceLock<String>;
    fn run(&self, invocation: Invocation) -> impl Future<Output = ApiResult<Ran>> + Send;
}

struct Sandbox<'a> {
    session: OnceLock<String>,
    epoch: Option<u64>,
    service: &'a Arc<Service>,
    id: &'a str,
}

impl Guest for Sandbox<'_> {
    fn session(&self) -> &OnceLock<String> {
        &self.session
    }
    async fn run(&self, invocation: Invocation) -> ApiResult<Ran> {
        let (program, args) = invocation
            .argv
            .split_first()
            .expect("an invocation names a program");
        let mut command = kumoba::Command::new(program.clone())
            .args(args.iter().cloned())
            .timeout(invocation.timeout)
            .output_limit(invocation.limit);
        if let Some(user) = invocation.user {
            command = command.user(user);
        }
        if let Some(stdin) = invocation.stdin {
            command = command.stdin(stdin);
        }
        let (operation, agent, command) = self
            .service
            .running_agent(self.id, Some(command), false)
            .await?;
        if self
            .epoch
            .is_some_and(|epoch| epoch != operation.entry().desktop_epoch.load(Ordering::SeqCst))
        {
            return Err(stale());
        }
        let mut ran = Ran::default();
        let summary = match agent
            .exec_streamed(
                command.expect("prepared command"),
                &mut ran.stdout,
                &mut ran.stderr,
            )
            .await
        {
            Ok(summary) => summary,
            Err(kumoba::Error::Protocol(message)) if message == OUTPUT_LIMIT_ERROR => {
                ran.truncated = true;
                return Ok(ran);
            }
            Err(error) => return Err(error.into()),
        };
        ran.truncated = summary.truncated;
        match summary.termination {
            Termination::Exited(code) => ran.exit = Some(code),
            Termination::TimedOut => ran.timed_out = true,
            Termination::Signaled(_) => {}
        }
        Ok(ran)
    }
}

pub fn not_started(id: &str) -> ApiError {
    ApiError::Reasoned {
        status: 409,
        reason: "desktop_not_started",
        message: format!("the desktop of sandbox {id} is not running"),
    }
}

fn no_desktop(message: String) -> ApiError {
    ApiError::Reasoned {
        status: 422,
        reason: "no_desktop",
        message,
    }
}

fn detail(ran: &Ran) -> String {
    let text = if ran.stderr.iter().all(u8::is_ascii_whitespace) {
        &ran.stdout
    } else {
        &ran.stderr
    };
    let text = String::from_utf8_lossy(text);
    let mut tail: Vec<String> = text
        .trim()
        .lines()
        .rev()
        .take(5)
        .map(|line| cut(printable(line).trim(), LINE_LIMIT))
        .collect();
    tail.reverse();
    tail.join("\n")
}

fn failed(what: &str, ran: &Ran) -> ApiError {
    if ran.timed_out {
        return ApiError::Status(504, format!("desktop {what} timed out"));
    }
    let detail = detail(ran);
    match ran.exit {
        Some(code) if detail.is_empty() => {
            ApiError::Status(422, format!("desktop {what} failed with exit {code}"))
        }
        _ if detail.is_empty() => ApiError::Status(422, format!("desktop {what} was killed")),
        _ => ApiError::Status(422, format!("desktop {what} failed: {detail}")),
    }
}

fn probe_script() -> String {
    format!(
        "[ -x {HELPER} ] || exit {NO_HELPER}; stat -c '%U %i:%z' {DISPLAY_SOCKET} 2>/dev/null || exit {NO_DISPLAY}"
    )
}

async fn owner(guest: &impl Guest, id: &str) -> ApiResult<String> {
    let ran = guest
        .run(Invocation::new(
            vec!["/bin/sh".into(), "-c".into(), probe_script()],
            None,
        ))
        .await?;
    match ran.exit {
        Some(0) => {
            let output = String::from_utf8_lossy(&ran.stdout);
            let Some((owner, session)) = output.trim().split_once(' ') else {
                return Err(failed("check", &ran));
            };
            // The X socket is replaced even when a restarted desktop looks identical.
            if guest.session().get_or_init(|| session.to_owned()) != session {
                return Err(stale());
            }
            if owner.is_empty() {
                Err(failed("check", &ran))
            } else {
                Ok(owner.to_owned())
            }
        }
        Some(NO_HELPER) => Err(no_desktop(format!(
            "sandbox {id} has no desktop: its image lacks {HELPER}; use an image with a desktop, such as default"
        ))),
        Some(NO_DISPLAY) if guest.session().get().is_some() => Err(stale()),
        Some(NO_DISPLAY) => Err(not_started(id)),
        _ => Err(failed("check", &ran)),
    }
}

async fn as_user(guest: &impl Guest, id: &str, user: Option<String>) -> ApiResult<String> {
    let owner = owner(guest, id).await?;
    Ok(user.unwrap_or(owner))
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Guarded<T> {
    #[allow(clippy::doc_markdown)]
    /// Latest screenshot or ui-tree stateId. Observe again after input or a stale_state error.
    state_id: Option<String>,
    #[serde(flatten)]
    input: T,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Single {
    #[schemars(extend("type" = "object"))]
    action: Action,
}

pub type ActionRequest = Guarded<Single>;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    #[schemars(length(min = 1, max = 32))]
    actions: Vec<Action>,
}

pub type ActionsRequest = Guarded<Batch>;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ButtonRequest {
    button: crate::model::MouseButton,
    /// Press at the current pointer position when true, release when false.
    down: bool,
    user: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Action {
    Click(ClickRequest),
    Button(ButtonRequest),
    Move(HoverRequest),
    Hover(HoverRequest),
    Drag(DragRequest),
    Scroll(ScrollRequest),
    Type(TypeRequest),
    Key(KeyRequest),
}

impl Action {
    fn name(&self) -> &'static str {
        match self {
            Self::Click(_) => "click",
            Self::Button(_) => "button",
            Self::Move(_) | Self::Hover(_) => "hover",
            Self::Drag(_) => "drag",
            Self::Scroll(_) => "scroll",
            Self::Type(_) => "type",
            Self::Key(_) => "key",
        }
    }

    fn user(&self) -> Option<String> {
        match self {
            Self::Click(request) => request.user.clone(),
            Self::Button(request) => request.user.clone(),
            Self::Move(request) | Self::Hover(request) => request.user.clone(),
            Self::Drag(request) => request.user.clone(),
            Self::Scroll(request) => request.user.clone(),
            Self::Type(request) => request.user.clone(),
            Self::Key(request) => request.user.clone(),
        }
    }

    pub fn check(&self) -> ApiResult<()> {
        match self {
            Self::Scroll(request) if !(1..=50).contains(&request.amount) => Err(
                ApiError::bad_request("amount must be between 1 and 50 wheel steps"),
            ),
            Self::Type(request) if request.text.is_empty() => {
                Err(ApiError::bad_request("text must not be empty"))
            }
            Self::Type(request) if request.text.chars().count() > MAX_TEXT => Err(
                ApiError::bad_request(format!("text is over {MAX_TEXT} characters")),
            ),
            Self::Key(request)
                if request
                    .key
                    .split('+')
                    .any(|part| part.is_empty() || (part.len() > 1 && part.starts_with('-')))
                    || request.key.len() > MAX_KEY
                    || request
                        .key
                        .chars()
                        .any(|each| each.is_whitespace() || each.is_control()) =>
            {
                Err(ApiError::bad_request(
                    "key must be a key name or a combination such as ctrl+l, without spaces",
                ))
            }
            _ => Ok(()),
        }
    }

    pub fn invocation(&self, user: String) -> Invocation {
        let helper = |args: &[String]| {
            let mut argv = vec![HELPER.to_string()];
            argv.extend_from_slice(args);
            argv
        };
        let argv = match self {
            Self::Button(request) => vec![
                "/usr/bin/env".into(),
                "DISPLAY=:0".into(),
                "xdotool".into(),
                if request.down { "mousedown" } else { "mouseup" }.into(),
                match request.button {
                    crate::model::MouseButton::Left => "1",
                    crate::model::MouseButton::Middle => "2",
                    crate::model::MouseButton::Right => "3",
                }
                .into(),
            ],
            Self::Click(request) => helper(&[
                "click".into(),
                request.x.to_string(),
                request.y.to_string(),
                request.button.name().into(),
                if request.double { "1" } else { "0" }.into(),
            ]),
            Self::Move(request) | Self::Hover(request) => {
                helper(&["move".into(), request.x.to_string(), request.y.to_string()])
            }
            Self::Drag(request) => helper(&[
                "drag".into(),
                request.from_x.to_string(),
                request.from_y.to_string(),
                request.to_x.to_string(),
                request.to_y.to_string(),
                request.button.name().into(),
            ]),
            Self::Scroll(request) => helper(&[
                "scroll".into(),
                request.x.to_string(),
                request.y.to_string(),
                match request.direction {
                    ScrollDirection::Up => "up",
                    ScrollDirection::Down => "down",
                }
                .into(),
                request.amount.to_string(),
            ]),
            Self::Type(_) => helper(&["type".into()]),
            Self::Key(request) => helper(&["hotkey".into(), chord(&request.key)]),
        };
        let mut invocation = Invocation::new(argv, Some(user));
        if let Self::Type(request) = self {
            let characters = u64::try_from(request.text.chars().count()).unwrap_or(u64::MAX);
            invocation.timeout = Duration::from_millis(10_000 + 30 * characters);
            invocation.stdin = Some(request.text.clone().into_bytes());
        }
        invocation
    }

    pub fn reply(&self) -> Value {
        match self {
            Self::Button(request) => json!({"button":request.button,"down":request.down}),
            Self::Click(request) => json!({
                "x": request.x,
                "y": request.y,
                "button": request.button,
                "double": request.double,
            }),
            Self::Move(request) | Self::Hover(request) => json!({"x": request.x, "y": request.y}),
            Self::Drag(request) => json!({
                "fromX": request.from_x,
                "fromY": request.from_y,
                "toX": request.to_x,
                "toY": request.to_y,
                "button": request.button,
            }),
            Self::Scroll(request) => json!({
                "x": request.x,
                "y": request.y,
                "direction": request.direction,
                "amount": request.amount,
            }),
            Self::Type(request) => json!({"typed": request.text.chars().count()}),
            Self::Key(request) => json!({"key": request.key}),
        }
    }
}

fn modifier(lower: &str) -> Option<&'static str> {
    match lower {
        "ctrl" | "control" => Some("ctrl"),
        "alt" => Some("alt"),
        "shift" => Some("shift"),
        "super" | "cmd" | "meta" | "win" => Some("super"),
        _ => None,
    }
}

fn named(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "enter" | "return" => "Return",
        "escape" | "esc" => "Escape",
        "tab" => "Tab",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" | "prior" => "Prior",
        "pagedown" | "page_down" | "next" => "Next",
        "up" | "arrowup" => "Up",
        "down" | "arrowdown" => "Down",
        "left" | "arrowleft" => "Left",
        "right" | "arrowright" => "Right",
        _ => return None,
    })
}

fn function_key(lower: &str) -> Option<String> {
    let number: u8 = lower.strip_prefix('f')?.parse().ok()?;
    (1..=24).contains(&number).then(|| format!("F{number}"))
}

fn chord(key: &str) -> String {
    let parts: Vec<&str> = key.split('+').collect();
    let modified = parts.len() > 1
        && parts
            .iter()
            .any(|part| modifier(&part.to_ascii_lowercase()).is_some());
    parts
        .iter()
        .map(|part| {
            let lower = part.to_ascii_lowercase();
            if let Some(name) = modifier(&lower).or_else(|| named(&lower)) {
                name.to_string()
            } else if let Some(name) = function_key(&lower) {
                name
            } else if modified
                && part.len() == 1
                && part.chars().all(|each| each.is_ascii_alphabetic())
            {
                lower
            } else {
                (*part).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

pub async fn perform(guest: &impl Guest, id: &str, action: &Action) -> ApiResult<Value> {
    perform_before(guest, id, action, None).await
}

async fn perform_before(
    guest: &impl Guest,
    id: &str,
    action: &Action,
    expires: Option<Instant>,
) -> ApiResult<Value> {
    action.check()?;
    let user = as_user(guest, id, action.user()).await?;
    if expires.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(stale());
    }
    let ran = guest.run(action.invocation(user)).await?;
    if ran.exit != Some(0) {
        return Err(failed(action.name(), &ran));
    }
    Ok(action.reply())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shot {
    Png,
    Jpeg { quality: u8 },
}

impl Shot {
    pub fn from_params(params: &[(String, String)]) -> ApiResult<Self> {
        let quality = optional_param(params, "quality");
        match optional_param(params, "format").as_deref() {
            None | Some("png") if quality.is_none() => Ok(Self::Png),
            None | Some("png") => Err(ApiError::bad_request("quality applies to format=jpeg only")),
            Some("jpeg") => Ok(Self::Jpeg {
                quality: u8::try_from(bounded(params, "quality", 80, 100)?)
                    .expect("quality is at most 100"),
            }),
            Some(other) => Err(ApiError::bad_request(format!(
                "invalid format {other:?}: expected png or jpeg"
            ))),
        }
    }

    fn format(self) -> kumoba_protocol::image::ImageFormat {
        match self {
            Self::Png => kumoba_protocol::image::ImageFormat::Png,
            Self::Jpeg { .. } => kumoba_protocol::image::ImageFormat::Jpeg,
        }
    }

    fn helper_args(self) -> String {
        match self {
            Self::Png => "full png 75".into(),
            Self::Jpeg { quality } => format!("compressed jpeg {quality}"),
        }
    }
}

fn screenshot_invocation(user: String, shot: Shot) -> Invocation {
    let file = format!("$d/screen.{}", shot.format().extension());
    let args = shot.helper_args();
    let script = format!(
        "d=$(mktemp -d) && {HELPER} screenshot \"{file}\" {args} 1 0 >/dev/null && cat \"{file}\"; status=$?; rm -rf \"$d\"; exit $status"
    );
    let mut invocation = Invocation::new(vec!["/bin/sh".into(), "-c".into(), script], Some(user));
    invocation.limit = SCREENSHOT_LIMIT;
    invocation
}

async fn capture(guest: &impl Guest, user: &str) -> ApiResult<Vec<u8>> {
    capture_as(guest, user, Shot::Png).await
}

async fn capture_as(guest: &impl Guest, user: &str, shot: Shot) -> ApiResult<Vec<u8>> {
    let ran = guest
        .run(screenshot_invocation(user.to_string(), shot))
        .await?;
    if ran.truncated {
        return Err(ApiError::Status(
            502,
            format!("the screenshot is over {} MiB", SCREENSHOT_LIMIT >> 20),
        ));
    }
    if ran.exit != Some(0) {
        return Err(failed("screenshot", &ran));
    }
    if !kumoba_protocol::image::image_size(&ran.stdout)
        .is_some_and(|(format, ..)| format == shot.format())
    {
        return Err(ApiError::Status(
            502,
            format!(
                "desktop screenshot did not produce a {}",
                shot.format().name().to_uppercase()
            ),
        ));
    }
    Ok(ran.stdout)
}

pub fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || !png.starts_with(PNG_SIGNATURE) || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(png[20..24].try_into().ok()?);
    Some((width, height))
}

pub async fn screenshot(
    guest: &impl Guest,
    id: &str,
    settle: bool,
    user: Option<String>,
    shot: Shot,
) -> ApiResult<Vec<u8>> {
    let user = as_user(guest, id, user).await?;
    if !settle {
        return capture_as(guest, &user, shot).await;
    }
    let mut last = capture(guest, &user).await?;
    let deadline = Instant::now() + SETTLE_LIMIT;
    while Instant::now() + SETTLE_INTERVAL <= deadline {
        tokio::time::sleep(SETTLE_INTERVAL).await;
        let next = capture(guest, &user).await?;
        let settled = next == last && !blank_checked(&next).await;
        last = next;
        if settled {
            break;
        }
    }
    if shot == Shot::Png {
        return Ok(last);
    }
    capture_as(guest, &user, shot).await
}

pub async fn wait_painted(guest: &impl Guest, id: &str, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    let Ok(user) = as_user(guest, id, None).await else {
        return false;
    };
    loop {
        if let Ok(png) = capture(guest, &user).await
            && !blank_checked(&png).await
        {
            return true;
        }
        if Instant::now() + PAINT_INTERVAL > deadline {
            return false;
        }
        tokio::time::sleep(PAINT_INTERVAL).await;
    }
}

pub async fn painted(service: &Arc<Service>, id: &str) -> bool {
    wait_painted(
        &Sandbox {
            session: OnceLock::new(),
            service,
            id,
            epoch: None,
        },
        id,
        PAINT_LIMIT,
    )
    .await
}

fn display_size(stdout: &[u8]) -> Option<(u32, u32)> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let displays = value["displays"].as_array()?;
    let display = displays
        .iter()
        .find(|display| display["isActive"] == true)
        .or_else(|| displays.first())?;
    Some((
        u32::try_from(display["width"].as_u64()?).ok()?,
        u32::try_from(display["height"].as_u64()?).ok()?,
    ))
}

pub async fn screen_size(guest: &impl Guest, id: &str) -> Option<(u32, u32)> {
    checked_size(guest, id).await.ok()
}

async fn checked_size(guest: &impl Guest, id: &str) -> ApiResult<(u32, u32)> {
    let user = as_user(guest, id, None).await?;
    let ran = guest
        .run(Invocation::new(
            vec![HELPER.into(), "display".into()],
            Some(user),
        ))
        .await?;
    if ran.exit != Some(0) {
        return Err(failed("display", &ran));
    }
    display_size(&ran.stdout)
        .ok_or_else(|| ApiError::Status(502, "cannot check desktop bounds".into()))
}

pub async fn size(service: &Arc<Service>, id: &str) -> Option<(u32, u32)> {
    screen_size(
        &Sandbox {
            session: OnceLock::new(),
            service,
            id,
            epoch: None,
        },
        id,
    )
    .await
}

pub fn blank(png: &[u8]) -> bool {
    uniform(png, RAW_LIMIT).unwrap_or(false)
}

static BLANK_CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

async fn blank_checked(png: &[u8]) -> bool {
    let Ok(_permit) = BLANK_CHECKS.acquire().await else {
        return false;
    };
    blank(png)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (left, up, corner) = (i16::from(a), i16::from(b), i16::from(c));
    let estimate = left + up - corner;
    let (to_left, to_up, to_corner) = (
        (estimate - left).abs(),
        (estimate - up).abs(),
        (estimate - corner).abs(),
    );
    if to_left <= to_up && to_left <= to_corner {
        a
    } else if to_up <= to_corner {
        b
    } else {
        c
    }
}

struct Rows {
    channels: usize,
    line: Vec<u8>,
    filled: usize,
    previous: Vec<u8>,
    current: Vec<u8>,
    first: Option<Vec<u8>>,
    left: usize,
}

impl Rows {
    fn new(channels: usize, row: usize, height: usize) -> Self {
        Self {
            channels,
            line: vec![0; row + 1],
            filled: 0,
            previous: vec![0; row],
            current: vec![0; row],
            first: None,
            left: height,
        }
    }

    fn feed(&mut self, mut bytes: &[u8]) -> Option<bool> {
        while !bytes.is_empty() && self.left > 0 {
            let take = (self.line.len() - self.filled).min(bytes.len());
            self.line[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
            if self.filled == self.line.len() {
                self.filled = 0;
                self.left -= 1;
                if !self.unfilter()? {
                    return Some(false);
                }
            }
        }
        Some(true)
    }

    fn unfilter(&mut self) -> Option<bool> {
        let channels = self.channels;
        for index in 0..self.current.len() {
            let left = if index >= channels {
                self.current[index - channels]
            } else {
                0
            };
            let up = self.previous[index];
            let corner = if index >= channels {
                self.previous[index - channels]
            } else {
                0
            };
            let byte = self.line[index + 1];
            self.current[index] = match self.line[0] {
                0 => byte,
                1 => byte.wrapping_add(left),
                2 => byte.wrapping_add(up),
                3 => byte.wrapping_add(left.midpoint(up)),
                4 => byte.wrapping_add(paeth(left, up, corner)),
                _ => return None,
            };
        }
        let pixel = self
            .first
            .get_or_insert_with(|| self.current[..channels].to_vec());
        let same = self
            .current
            .chunks_exact(channels)
            .all(|each| each == pixel.as_slice());
        std::mem::swap(&mut self.previous, &mut self.current);
        Some(same)
    }
}

fn uniform(png: &[u8], raw_limit: usize) -> Option<bool> {
    use miniz_oxide::{
        DataFormat, MZError, MZFlush, MZStatus,
        inflate::stream::{InflateState, inflate},
    };
    let (width, height) = png_size(png)?;
    if png.len() < 29 || png[24] != 8 || png[28] != 0 {
        return None;
    }
    let channels: usize = match png[25] {
        0 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    let width = usize::try_from(width).ok()?;
    let height = usize::try_from(height).ok()?;
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return None;
    }
    let row = width * channels;
    if (row + 1).checked_mul(height)? > raw_limit {
        return None;
    }
    let mut rows = Rows::new(channels, row, height);
    let mut state = InflateState::new_boxed(DataFormat::Zlib);
    let mut output = vec![0u8; 64 * 1024];
    let mut at = PNG_SIGNATURE.len();
    while at + 12 <= png.len() {
        let length = usize::try_from(u32::from_be_bytes(png[at..at + 4].try_into().ok()?)).ok()?;
        let end = (at + 8).checked_add(length)?;
        if end + 4 > png.len() {
            return None;
        }
        match &png[at + 4..at + 8] {
            b"IDAT" => {
                let mut input = &png[at + 8..end];
                loop {
                    let result = inflate(&mut state, input, &mut output, MZFlush::None);
                    input = &input[result.bytes_consumed..];
                    if !rows.feed(&output[..result.bytes_written])? {
                        return Some(false);
                    }
                    if rows.left == 0 {
                        return Some(true);
                    }
                    match result.status {
                        Ok(MZStatus::StreamEnd) => return None,
                        Ok(_) | Err(MZError::Buf) => {}
                        Err(_) => return None,
                    }
                    if result.bytes_consumed == 0 && result.bytes_written == 0 {
                        break;
                    }
                    if input.is_empty() && result.bytes_written < output.len() {
                        break;
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        at = end + 4;
    }
    None
}

fn printable(text: &str) -> String {
    text.chars()
        .map(|each| if each.is_control() { ' ' } else { each })
        .collect()
}

fn cut(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

fn clean_name(name: &str) -> String {
    let joined = printable(name)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cut(&joined, NAME_LIMIT)
}

fn number(bounds: &Value, key: &str) -> Option<i64> {
    bounds.get(key).and_then(Value::as_i64)
}

pub fn flatten(root: &Value, limit: usize) -> (Vec<Value>, bool) {
    fn walk(node: &Value, depth: u64, limit: usize, out: &mut Vec<Value>) -> bool {
        let name = clean_name(node.get("name").and_then(Value::as_str).unwrap_or(""));
        let bounds = node.get("bounds").unwrap_or(&Value::Null);
        let area = (
            number(bounds, "x"),
            number(bounds, "y"),
            number(bounds, "width"),
            number(bounds, "height"),
        );
        let mut shown = false;
        if let (Some(x), Some(y), Some(width), Some(height)) = area
            && !name.is_empty()
            && x >= 0
            && y >= 0
            && width > 0
            && height > 0
        {
            if out.len() == limit {
                return false;
            }
            out.push(json!({
                "role": clean_name(node.get("role").and_then(Value::as_str).unwrap_or("unknown")),
                "name": name,
                "center": {"x": x + width / 2, "y": y + height / 2},
                "bounds": {"x": x, "y": y, "width": width, "height": height},
                "depth": depth,
            }));
            shown = true;
        }
        let next = depth + u64::from(shown);
        node.get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .all(|child| walk(child, next, limit, out))
    }
    let mut out = Vec::new();
    let complete = walk(root, 0, limit, &mut out);
    (out, !complete)
}

pub async fn ui_tree(
    guest: &impl Guest,
    id: &str,
    max_depth: u32,
    limit: usize,
    user: Option<String>,
) -> ApiResult<Value> {
    let user = as_user(guest, id, user).await?;
    let mut invocation = Invocation::new(
        vec![HELPER.into(), "a11y".into(), max_depth.to_string()],
        Some(user),
    );
    invocation.timeout = Duration::from_secs(60);
    invocation.limit = TREE_LIMIT;
    let ran = guest.run(invocation).await?;
    if !ran.truncated && ran.exit != Some(0) {
        return Err(failed("ui-tree", &ran));
    }
    if ran.truncated {
        return Err(ApiError::Status(
            502,
            format!(
                "the accessibility tree is over {} MiB; lower maxDepth",
                TREE_LIMIT >> 20
            ),
        ));
    }
    let text = String::from_utf8_lossy(&ran.stdout);
    let tree: Value = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str(line).ok())
        .ok_or_else(|| {
            ApiError::Status(502, "desktop ui-tree printed no accessibility tree".into())
        })?;
    let (elements, cut) = flatten(tree.get("root").unwrap_or(&Value::Null), limit);
    let deeper = tree.get("truncated").and_then(Value::as_bool) == Some(true);
    Ok(json!({"elements": elements, "truncated": cut || deeper}))
}

fn bounded(params: &[(String, String)], name: &str, default: u32, max: u32) -> ApiResult<u32> {
    let Some(value) = optional_param(params, name) else {
        return Ok(default);
    };
    value
        .parse::<u32>()
        .ok()
        .filter(|parsed| (1..=max).contains(parsed))
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "invalid {name} {value:?}: expected a whole number from 1 to {max}"
            ))
        })
}

fn flag(params: &[(String, String)], name: &str) -> ApiResult<bool> {
    match optional_param(params, name).as_deref() {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(other) => Err(ApiError::bad_request(format!(
            "invalid {name} {other:?}: expected true or false"
        ))),
    }
}

async fn linux_only(service: &Service, id: &str) -> ApiResult<()> {
    if service.live_socket(id).await?.is_some() {
        return Err(no_desktop(format!(
            "sandbox {id} runs macOS, whose desktop offers only the live view; screenshots and input need a Linux image with a desktop, such as default"
        )));
    }
    Ok(())
}

enum Source {
    Image(Shot),
    Tree(u32, usize),
}

pub struct Observation {
    session: String,
    token: String,
    epoch: u64,
    expires: Instant,
    user: Option<String>,
    source: Source,
    digest: [u8; 32],
}

fn stale() -> ApiError {
    ApiError::Coded {
        status: 409,
        code: "stale_state",
        message: "desktop state is stale; run screenshot or ui-tree again and use the new stateId"
            .into(),
    }
}

impl Observation {
    fn new(
        session: &str,
        epoch: u64,
        user: Option<String>,
        source: Source,
        bytes: &[u8],
    ) -> ApiResult<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut random = [0; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| ApiError::Status(500, "cannot generate desktop stateId".into()))?;
        Ok(Self {
            session: session.to_owned(),
            token: format!("{:032x}", u128::from_be_bytes(random)),
            epoch,
            expires: Instant::now() + Duration::from_secs(30),
            user,
            source,
            digest: Sha256::digest(bytes).into(),
        })
    }

    fn check(&self, token: &str, epoch: u64) -> ApiResult<()> {
        if self.token != token || self.epoch != epoch || Instant::now() >= self.expires {
            return Err(stale());
        }
        Ok(())
    }

    async fn validate(
        &self,
        guest: &impl Guest,
        id: &str,
        token: &str,
        epoch: u64,
    ) -> ApiResult<()> {
        self.check(token, epoch)?;
        if guest.session().get_or_init(|| self.session.clone()) != &self.session {
            return Err(stale());
        }
        let bytes = match self.source {
            Source::Image(shot) => screenshot(guest, id, false, self.user.clone(), shot).await?,
            Source::Tree(depth, limit) => ui_tree(guest, id, depth, limit, self.user.clone())
                .await?
                .to_string()
                .into_bytes(),
        };
        if self.digest != <[u8; 32]>::from(Sha256::digest(bytes)) || Instant::now() >= self.expires
        {
            return Err(stale());
        }
        Ok(())
    }
}

// Common names are translated by the desktop helper. For other names ask the
// guest's X11 library once, without sending any keys or opening the display.
async fn check_key_names(guest: &impl Guest, id: &str, actions: &[Action]) -> ApiResult<()> {
    let mut names = Vec::new();
    for action in actions {
        let Action::Key(request) = action else {
            continue;
        };
        for part in request.key.split('+') {
            let lower = part.to_ascii_lowercase();
            if (part.len() == 1
                && (part.as_bytes()[0].is_ascii_alphanumeric() || r"=-,./;'[]\`".contains(part)))
                || modifier(&lower).is_some()
                || named(&lower).is_some()
                || function_key(&lower).is_some()
                || matches!(
                    lower.as_str(),
                    "insert" | "space" | "capslock" | "printscreen" | "plus"
                )
            {
                continue;
            }
            names.push(part.to_owned());
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let user = owner(guest, id).await?;
    let mut argv = vec![
        "/usr/bin/python3".into(),
        "-I".into(),
        "-c".into(),
        "import ctypes, sys
lookup = ctypes.CDLL('libX11.so.6').XStringToKeysym
if any(not lookup(name.encode()) for name in sys.argv[1:]):
    sys.exit(3)"
            .into(),
    ];
    argv.extend(names);
    let ran = guest.run(Invocation::new(argv, Some(user))).await?;
    match ran.exit {
        Some(0) => Ok(()),
        Some(3) => Err(ApiError::bad_request(
            "unknown X11 key name in desktop actions",
        )),
        _ => Err(failed("validate keys", &ran)),
    }
}

struct Input {
    actions: Vec<Action>,
    state_id: Option<String>,
    batch: bool,
}

impl Input {
    async fn read(operation: Operation, body: Incoming) -> ApiResult<Self> {
        macro_rules! single {
            ($variant:ident) => {{
                let guarded: Guarded<_> = read_json(body).await?;
                (Action::$variant(guarded.input), guarded.state_id)
            }};
        }
        let (action, state_id) = match operation {
            Operation::Click => single!(Click),
            Operation::Hover => single!(Hover),
            Operation::Drag => single!(Drag),
            Operation::Scroll => single!(Scroll),
            Operation::Type => single!(Type),
            Operation::Key => single!(Key),
            Operation::Action => {
                let request: ActionRequest = read_json(body).await?;
                (request.input.action, request.state_id)
            }
            Operation::Actions => {
                let request: ActionsRequest = read_json(body).await?;
                return Ok(Self {
                    actions: request.input.actions,
                    state_id: request.state_id,
                    batch: true,
                });
            }
            _ => return Err(ApiError::Status(404, "route not found".into())),
        };
        Ok(Self {
            actions: vec![action],
            state_id,
            batch: false,
        })
    }

    async fn execute(
        &self,
        guest: &impl Guest,
        id: &str,
        state: &mut Option<Observation>,
        epoch: u64,
    ) -> ApiResult<Value> {
        let total = self.actions.len();
        if !(1..=32).contains(&total) {
            return Err(ApiError::bad_request("give 1 to 32 actions"));
        }
        for action in &self.actions {
            action.check()?;
        }
        if let Some(token) = &self.state_id {
            let observed = state.as_ref().ok_or_else(stale)?;
            observed.check(token, epoch)?;
            guest.session().get_or_init(|| observed.session.clone());
        }
        if self.batch {
            check_key_names(guest, id, &self.actions).await?;
        }
        if self.batch || self.state_id.is_some() {
            let mut points = self.actions.iter().flat_map(Action::points).peekable();
            if points.peek().is_some() {
                let (width, height) = checked_size(guest, id).await?;
                if points.any(|(x, y)| u32::from(x) >= width || u32::from(y) >= height) {
                    return Err(ApiError::bad_request(format!(
                        "point outside desktop {width}x{height}"
                    )));
                }
            }
        }
        if let Some(token) = &self.state_id {
            let observed = state.as_ref().ok_or_else(stale)?;
            if let Err(error) = observed.validate(guest, id, token, epoch).await {
                if observed.token == *token {
                    *state = None;
                }
                return Err(error);
            }
        }
        // A cancelled or failed helper may already have sent input.
        let expires = state
            .take()
            .filter(|_| self.state_id.is_some())
            .map(|s| s.expires);
        if !self.batch {
            let mut reply = perform_before(guest, id, &self.actions[0], expires).await?;
            if self.state_id.is_some() {
                reply["stateId"] = Value::Null;
            }
            return Ok(reply);
        }
        for (executed, action) in self.actions.iter().enumerate() {
            let result = if executed == 0 {
                perform_before(guest, id, action, expires).await
            } else {
                perform(guest, id, action).await
            };
            if let Err(error) = result {
                if executed == 0 && error.code() == "stale_state" {
                    return Err(error);
                }
                return Ok(
                    json!({"executed":executed,"total":total,"stateId":null,"error":{"index":executed,"code":error.code(),"message":error.to_string()}}),
                );
            }
        }
        Ok(json!({"executed":total,"total":total,"stateId":null}))
    }
}

impl Action {
    fn points(&self) -> Vec<(u16, u16)> {
        match self {
            Self::Click(r) => vec![(r.x, r.y)],
            Self::Move(r) | Self::Hover(r) => vec![(r.x, r.y)],
            Self::Scroll(r) => vec![(r.x, r.y)],
            Self::Drag(r) => vec![(r.from_x, r.from_y), (r.to_x, r.to_y)],
            _ => vec![],
        }
    }
}

pub async fn handle(
    service: &Arc<Service>,
    operation: Operation,
    id: &str,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    linux_only(service, id).await?;
    let params = query(&request);
    let entry = service.entry(id).await?;
    let input = match operation {
        Operation::Screenshot | Operation::UiTree => None,
        _ => Some(Input::read(operation, request.into_body()).await?),
    };
    let mut state = entry.desktop.lock().await;
    let epoch = entry.desktop_epoch.load(Ordering::SeqCst);
    let guest = Sandbox {
        session: OnceLock::new(),
        service,
        id,
        epoch: Some(epoch),
    };
    let user = optional_param(&params, "user");
    match operation {
        Operation::Screenshot => {
            let shot = Shot::from_params(&params)?;
            let png = screenshot(&guest, id, flag(&params, "settle")?, user.clone(), shot).await?;
            let observation = Observation::new(
                guest.session().get().expect("screen probed"),
                epoch,
                user,
                Source::Image(shot),
                &png,
            )?;
            let token = observation.token.clone();
            *state = Some(observation);
            Ok(Response::builder()
                .header("x-kumoba-state-id", token)
                .status(200)
                .header("content-type", shot.format().mime())
                .header("cache-control", "no-store")
                .header("content-length", png.len())
                .body(full(png))
                .expect("static response headers"))
        }
        Operation::UiTree => {
            let max_depth = bounded(&params, "maxDepth", DEFAULT_DEPTH, MAX_DEPTH)?;
            let limit = bounded(
                &params,
                "limit",
                u32::try_from(DEFAULT_ELEMENTS).unwrap_or(u32::MAX),
                u32::try_from(MAX_ELEMENTS).unwrap_or(u32::MAX),
            )?;
            let mut value = ui_tree(
                &guest,
                id,
                max_depth,
                usize::try_from(limit).unwrap_or(MAX_ELEMENTS),
                user.clone(),
            )
            .await?;
            let observation = Observation::new(
                guest.session().get().expect("screen probed"),
                epoch,
                user,
                Source::Tree(max_depth, limit as usize),
                value.to_string().as_bytes(),
            )?;
            value["stateId"] = json!(observation.token);
            *state = Some(observation);
            Ok(json_response(200, value))
        }
        _ => {
            let input = input.expect("mutation");
            let reply = input.execute(&guest, id, &mut state, epoch).await?;
            Ok(json_response(200, reply))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MouseButton;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        session: OnceLock<String>,
        calls: Mutex<Vec<Invocation>>,
        probe: Option<(i32, &'static str)>,
        fail_key: bool,
        helper_exit: i32,
        frames: Mutex<Vec<Vec<u8>>>,
        tree: &'static str,
        stderr: &'static str,
        cut_output: bool,
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0; 4]);
    }

    fn encoded(width: u32, height: u32, colour: u8, rows: &[Vec<u8>]) -> Vec<u8> {
        let mut header = width.to_be_bytes().to_vec();
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, colour, 0, 0, 0]);
        let raw: Vec<u8> = rows.concat();
        let mut out = PNG_SIGNATURE.to_vec();
        chunk(&mut out, b"IHDR", &header);
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
        let (head, tail) = compressed.split_at(compressed.len() / 2);
        chunk(&mut out, b"IDAT", head);
        chunk(&mut out, b"IDAT", tail);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn png(width: u32, height: u32, tag: u8) -> Vec<u8> {
        let row: Vec<u8> = std::iter::once(0)
            .chain((0..width).flat_map(|column| [tag, u8::try_from(column % 256).unwrap(), 0]))
            .collect();
        encoded(
            width,
            height,
            2,
            &vec![row; usize::try_from(height).unwrap()],
        )
    }

    fn solid(width: u32, height: u32) -> Vec<u8> {
        let row: Vec<u8> = std::iter::once(0)
            .chain((0..width).flat_map(|_| [7, 7, 7]))
            .collect();
        encoded(
            width,
            height,
            2,
            &vec![row; usize::try_from(height).unwrap()],
        )
    }

    impl Guest for Fake {
        fn session(&self) -> &OnceLock<String> {
            &self.session
        }
        #[allow(clippy::unused_async_trait_impl)]
        async fn run(&self, invocation: Invocation) -> ApiResult<Ran> {
            self.calls.lock().unwrap().push(invocation.clone());
            let script = invocation.argv.get(2).cloned().unwrap_or_default();
            if script.starts_with("[ -x") {
                let (exit, stdout) = self.probe.unwrap_or((0, "kumoba socket-1\n"));
                return Ok(Ran {
                    exit: Some(exit),
                    stdout: stdout.into(),
                    ..Ran::default()
                });
            }
            if invocation.argv[0] == "/usr/bin/python3" {
                return Ok(Ran {
                    exit: Some(3),
                    ..Ran::default()
                });
            }
            if invocation.argv[1] == "display" {
                return Ok(Ran {
                    exit: Some(0),
                    stdout: br#"{"displays":[{"width":1024,"height":768}]}"#.to_vec(),
                    ..Ran::default()
                });
            }
            if self.fail_key && invocation.argv[1] == "hotkey" {
                return Ok(Ran {
                    exit: Some(1),
                    ..Ran::default()
                });
            }
            if self.cut_output {
                return Ok(Ran {
                    truncated: true,
                    ..Ran::default()
                });
            }
            if script.contains("screenshot") {
                let mut frames = self.frames.lock().unwrap();
                let frame = if frames.len() > 1 {
                    frames.remove(0)
                } else {
                    frames[0].clone()
                };
                return Ok(Ran {
                    exit: Some(0),
                    stdout: frame,
                    ..Ran::default()
                });
            }
            if invocation.argv.get(1).map(String::as_str) == Some("a11y") {
                return Ok(Ran {
                    exit: Some(0),
                    stdout: format!("noise\n{}\n", self.tree).into_bytes(),
                    ..Ran::default()
                });
            }
            Ok(Ran {
                exit: Some(self.helper_exit),
                stderr: if self.helper_exit == 0 {
                    Vec::new()
                } else if self.stderr.is_empty() {
                    b"Error: Can't open display\n".to_vec()
                } else {
                    self.stderr.as_bytes().to_vec()
                },
                ..Ran::default()
            })
        }
    }

    fn key_input(token: Option<String>) -> Input {
        Input {
            state_id: token,
            batch: false,
            actions: vec![serde_json::from_value(json!({"kind":"key","key":"Return"})).unwrap()],
        }
    }

    #[tokio::test]
    async fn guarded_input_rechecks_the_frame_and_consumes_the_observation() {
        let frame = png(10, 10, 1);
        let fake = Fake {
            frames: Mutex::new(vec![frame.clone()]),
            ..Fake::default()
        };
        let make =
            || Observation::new("socket-1", 1, None, Source::Image(Shot::Png), &frame).unwrap();
        let observed = make();
        let request = key_input(Some(observed.token.clone()));
        let mut state = Some(observed);
        let wrong = key_input(Some("other".into()));
        let error = wrong.execute(&fake, "s1", &mut state, 1).await.unwrap_err();
        assert_eq!((error.status(), error.code()), (409, "stale_state"));
        assert!(fake.calls.lock().unwrap().is_empty());
        assert_eq!(
            request.execute(&fake, "s1", &mut state, 1).await.unwrap()["key"],
            "Return"
        );
        assert!(state.is_none());
        assert_eq!(
            request
                .execute(&fake, "s1", &mut state, 1)
                .await
                .unwrap_err()
                .code(),
            "stale_state"
        );
        state = Some(make());
        key_input(None)
            .execute(&fake, "s1", &mut state, 1)
            .await
            .unwrap();
        assert!(state.is_none());

        let mut observed = make();
        let token = observed.token.clone();
        assert_eq!(
            observed
                .validate(&fake, "s1", &token, 2)
                .await
                .unwrap_err()
                .code(),
            "stale_state"
        );
        observed.expires = Instant::now();
        assert_eq!(
            observed
                .validate(&fake, "s1", &token, 1)
                .await
                .unwrap_err()
                .code(),
            "stale_state"
        );
        let observed = make();
        fake.frames.lock().unwrap()[0] = png(10, 10, 2);
        assert_eq!(
            observed
                .validate(&fake, "s1", &observed.token, 1)
                .await
                .unwrap_err()
                .code(),
            "stale_state"
        );
    }

    #[tokio::test]
    async fn batches_validate_before_input_and_stop_at_the_first_failure() {
        let fake = Fake::default();
        let mut batch = Input {
            actions: vec![],
            state_id: None,
            batch: true,
        };
        for actions in [
            vec![],
            vec![click(); 33],
            vec![
                click(),
                Action::Key(KeyRequest {
                    key: "ctrl++x".into(),
                    user: None,
                }),
            ],
        ] {
            batch.actions = actions;
            assert_eq!(
                batch
                    .execute(&fake, "s", &mut None, 0)
                    .await
                    .unwrap_err()
                    .status(),
                400
            );
        }
        assert!(fake.calls.lock().unwrap().is_empty());
        let request:ActionsRequest=serde_json::from_value(json!({"actions":[{"kind":"click","x":3,"y":4},{"kind":"drag","fromX":1,"fromY":2,"toX":1024,"toY":0}]})).unwrap();
        batch.actions = request.input.actions;
        assert_eq!(
            batch
                .execute(&fake, "s", &mut None, 0)
                .await
                .unwrap_err()
                .status(),
            400
        );
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        batch.actions = vec![click(), key_input(None).actions.remove(0), click()];
        let fake = Fake {
            fail_key: true,
            ..Fake::default()
        };
        let reply = batch.execute(&fake, "s", &mut None, 0).await.unwrap();
        assert_eq!(reply["executed"], 1);
        assert_eq!(reply["error"]["index"], 1);
        assert_eq!(reply["total"], 3);
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[3].argv[1], "click");
        assert_eq!(calls[5].argv[1], "hotkey");
    }

    #[tokio::test]
    async fn a_replaced_display_or_an_unknown_later_key_prevents_input() {
        let fake = Fake {
            probe: Some((0, "kumoba socket-2")),
            ..Fake::default()
        };
        let observed =
            Observation::new("socket-1", 1, None, Source::Image(Shot::Png), b"same").unwrap();
        let input = key_input(Some(observed.token.clone()));
        let error = input
            .execute(&fake, "s", &mut Some(observed), 1)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "stale_state");
        assert_eq!(fake.calls.lock().unwrap().len(), 1);

        let fake = Fake::default();
        let input = Input {
            batch: true,
            state_id: None,
            actions: vec![
                click(),
                Action::Key(KeyRequest {
                    key: "ctrl+NoSuchKeyName".into(),
                    user: None,
                }),
            ],
        };
        assert_eq!(
            input
                .execute(&fake, "s", &mut None, 1)
                .await
                .unwrap_err()
                .status(),
            400
        );
        assert!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .all(|call| call.argv[0] != HELPER)
        );
    }

    #[test]
    fn button_actions_press_and_release_at_the_pointer() {
        for (down, command) in [(true, "mousedown"), (false, "mouseup")] {
            let request: ActionRequest = serde_json::from_value(
                json!({"action":{"kind":"button","button":"right","down":down},"stateId":"obs"}),
            )
            .unwrap();
            assert_eq!(request.state_id.as_deref(), Some("obs"));
            assert_eq!(
                request.input.action.invocation("kumoba".into()).argv,
                ["/usr/bin/env", "DISPLAY=:0", "xdotool", command, "3"]
            );
        }
    }

    fn click() -> Action {
        Action::Click(ClickRequest {
            x: 300,
            y: 200,
            button: MouseButton::Right,
            double: true,
            user: None,
        })
    }

    #[tokio::test]
    async fn an_action_runs_the_helper_as_the_desktop_owner() {
        let fake = Fake::default();
        let reply = perform(&fake, "s1", &click()).await.unwrap();
        assert_eq!(
            reply,
            json!({"x": 300, "y": 200, "button": "right", "double": true})
        );
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].user, None);
        assert_eq!(calls[1].argv, [HELPER, "click", "300", "200", "right", "1"]);
        assert_eq!(calls[1].user.as_deref(), Some("kumoba"));
    }

    #[test]
    fn a_letter_with_modifiers_is_the_same_key_in_either_case() {
        for written in ["ctrl+a", "ctrl+A", "CTRL+A", "Control+A"] {
            assert_eq!(chord(written), "ctrl+a", "{written}");
        }
        assert_eq!(chord("ctrl+shift+T"), "ctrl+shift+t");
        assert_eq!(chord("shift+A"), "shift+a");
        assert_eq!(chord("Meta+Q"), "super+q");
    }

    #[test]
    fn a_letter_on_its_own_keeps_its_case() {
        assert_eq!(chord("A"), "A");
        assert_eq!(chord("a"), "a");
        assert_eq!(chord("A+B"), "A+B");
    }

    #[test]
    fn common_key_names_are_accepted_in_any_case() {
        let names: &[(&str, &[&str])] = &[
            ("Up", &["ArrowUp", "ARROWUP", "arrowup", "Up", "UP"]),
            ("Down", &["ArrowDown", "ARROWDOWN", "down"]),
            ("Left", &["ArrowLeft", "ARROWLEFT", "LEFT"]),
            ("Right", &["ArrowRight", "arrowright", "Right"]),
            ("Return", &["Enter", "ENTER", "Return", "RETURN"]),
            ("Escape", &["Escape", "ESCAPE", "Esc"]),
            ("Tab", &["Tab", "TAB"]),
            ("BackSpace", &["Backspace", "BACKSPACE", "BackSpace"]),
            ("Delete", &["Delete", "DELETE", "Del"]),
            ("Home", &["Home", "HOME"]),
            ("End", &["End", "END"]),
            ("Prior", &["PageUp", "PAGEUP", "Page_Up", "Prior"]),
            ("Next", &["PageDown", "pagedown", "PAGE_DOWN", "Next"]),
        ];
        for (keysym, written) in names {
            for name in *written {
                assert_eq!(chord(name), *keysym, "{name}");
            }
        }
        for number in 1..=12 {
            for name in [format!("F{number}"), format!("f{number}")] {
                assert_eq!(chord(&name), format!("F{number}"), "{name}");
            }
        }
    }

    #[test]
    fn key_names_combine_with_modifiers_and_others_pass_through() {
        assert_eq!(chord("ctrl+shift+ArrowLeft"), "ctrl+shift+Left");
        assert_eq!(chord("alt+F4"), "alt+F4");
        assert_eq!(chord("SHIFT+TAB"), "shift+Tab");
        assert_eq!(chord("XF86AudioPlay"), "XF86AudioPlay");
        assert_eq!(chord("ctrl+XF86AudioPlay"), "ctrl+XF86AudioPlay");
        assert_eq!(chord("F0"), "F0");
        assert_eq!(chord("ctrl+plus"), "ctrl+plus");
    }

    #[tokio::test]
    async fn the_key_route_sends_the_normalised_chord_and_echoes_the_request() {
        let fake = Fake::default();
        let action = Action::Key(KeyRequest {
            key: "CTRL+A".into(),
            user: None,
        });
        assert_eq!(
            perform(&fake, "s1", &action).await.unwrap(),
            json!({"key": "CTRL+A"})
        );
        assert_eq!(
            fake.calls.lock().unwrap()[1].argv,
            [HELPER, "hotkey", "ctrl+a"]
        );
    }

    #[tokio::test]
    async fn a_named_user_wins_over_the_owner() {
        let fake = Fake::default();
        let action = Action::Key(KeyRequest {
            key: "ctrl+l".into(),
            user: Some("root".into()),
        });
        assert_eq!(
            perform(&fake, "s1", &action).await.unwrap(),
            json!({"key": "ctrl+l"})
        );
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls[1].argv, [HELPER, "hotkey", "ctrl+l"]);
        assert_eq!(calls[1].user.as_deref(), Some("root"));
    }

    #[tokio::test]
    async fn the_probe_tells_a_stopped_desktop_from_a_missing_one() {
        let stopped = Fake {
            probe: Some((NO_DISPLAY, "")),
            ..Fake::default()
        };
        let error = perform(&stopped, "s1", &click()).await.unwrap_err();
        assert_eq!(
            (error.status(), error.reason()),
            (409, Some("desktop_not_started"))
        );
        assert_eq!(stopped.calls.lock().unwrap().len(), 1);
        let missing = Fake {
            probe: Some((NO_HELPER, "")),
            ..Fake::default()
        };
        let error = perform(&missing, "s1", &click()).await.unwrap_err();
        assert_eq!((error.status(), error.reason()), (422, Some("no_desktop")));
        assert!(error.to_string().contains(HELPER), "{error}");
    }

    #[tokio::test]
    async fn a_failing_helper_reports_what_it_printed() {
        let fake = Fake {
            helper_exit: 1,
            ..Fake::default()
        };
        let error = perform(&fake, "s1", &click()).await.unwrap_err();
        assert_eq!(error.status(), 422);
        assert_eq!(
            error.to_string(),
            "desktop click failed: Error: Can't open display"
        );
    }

    #[tokio::test]
    async fn typing_sends_the_text_on_stdin_with_a_timeout_for_its_length() {
        let fake = Fake::default();
        let text = "héllo -x @file\nnext line";
        let action = Action::Type(TypeRequest {
            text: text.into(),
            user: None,
        });
        assert_eq!(
            perform(&fake, "s1", &action).await.unwrap(),
            json!({"typed": text.chars().count()})
        );
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls[1].argv, [HELPER, "type"]);
        assert_eq!(calls[1].stdin.as_deref(), Some(text.as_bytes()));
        assert_eq!(calls[1].timeout, Duration::from_millis(10_000 + 30 * 24));
    }

    #[test]
    fn actions_map_to_the_helper_arguments() {
        let drag = Action::Drag(DragRequest {
            from_x: 1,
            from_y: 2,
            to_x: 3,
            to_y: 4,
            button: MouseButton::Left,
            user: None,
        });
        assert_eq!(
            drag.invocation("u".into()).argv,
            [HELPER, "drag", "1", "2", "3", "4", "left"]
        );
        let scroll = Action::Scroll(ScrollRequest {
            x: 5,
            y: 6,
            direction: ScrollDirection::Up,
            amount: 3,
            user: None,
        });
        assert_eq!(
            scroll.invocation("u".into()).argv,
            [HELPER, "scroll", "5", "6", "up", "3"]
        );
        let hover = Action::Hover(HoverRequest {
            x: 7,
            y: 8,
            user: None,
        });
        assert_eq!(
            hover.invocation("u".into()).argv,
            [HELPER, "move", "7", "8"]
        );
    }

    #[test]
    fn bad_values_are_refused_before_the_guest_runs_anything() {
        let refused = [
            Action::Scroll(ScrollRequest {
                x: 0,
                y: 0,
                direction: ScrollDirection::Down,
                amount: 0,
                user: None,
            }),
            Action::Type(TypeRequest {
                text: String::new(),
                user: None,
            }),
            Action::Type(TypeRequest {
                text: "x".repeat(MAX_TEXT + 1),
                user: None,
            }),
            Action::Key(KeyRequest {
                key: "ctrl l".into(),
                user: None,
            }),
            Action::Key(KeyRequest {
                key: String::new(),
                user: None,
            }),
        ];
        for action in refused {
            assert_eq!(action.check().unwrap_err().status(), 400, "{action:?}");
        }
        assert!(
            Action::Type(TypeRequest {
                text: "é".repeat(MAX_TEXT),
                user: None
            })
            .check()
            .is_ok()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn settling_returns_the_first_frame_that_matches_the_one_before() {
        let fake = Fake {
            frames: Mutex::new(vec![png(4, 3, 1), png(4, 3, 2), png(4, 3, 2), png(4, 3, 9)]),
            ..Fake::default()
        };
        let shot = screenshot(&fake, "s1", true, None, Shot::Png)
            .await
            .unwrap();
        assert_eq!(shot, png(4, 3, 2));
        assert_eq!(fake.calls.lock().unwrap().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn settling_gives_up_after_its_limit_on_a_screen_that_keeps_changing() {
        let frames: Vec<Vec<u8>> = (0..40).map(|tag| png(4, 3, tag)).collect();
        let fake = Fake {
            frames: Mutex::new(frames),
            ..Fake::default()
        };
        let started = Instant::now();
        let shot = screenshot(&fake, "s1", true, None, Shot::Png)
            .await
            .unwrap();
        assert_eq!(shot, png(4, 3, 10));
        assert!(started.elapsed() <= SETTLE_LIMIT);
        let unsettled = Fake {
            frames: Mutex::new(vec![png(4, 3, 1), png(4, 3, 2)]),
            ..Fake::default()
        };
        assert_eq!(
            screenshot(&unsettled, "s1", false, None, Shot::Png)
                .await
                .unwrap(),
            png(4, 3, 1)
        );
        assert_eq!(unsettled.calls.lock().unwrap().len(), 2);
    }

    fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect()
    }

    fn jpeg(tag: u8) -> Vec<u8> {
        vec![
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x03, 0x00, 0x04, tag, 0, 0, 0, 0, 0, 0,
        ]
    }

    #[test]
    fn a_screenshot_is_png_unless_jpeg_is_asked_for() {
        assert_eq!(Shot::from_params(&params(&[])).unwrap(), Shot::Png);
        assert_eq!(
            Shot::from_params(&params(&[("format", "png")])).unwrap(),
            Shot::Png
        );
        assert_eq!(
            Shot::from_params(&params(&[("format", "jpeg")])).unwrap(),
            Shot::Jpeg { quality: 80 }
        );
        assert_eq!(
            Shot::from_params(&params(&[("format", "jpeg"), ("quality", "35")])).unwrap(),
            Shot::Jpeg { quality: 35 }
        );
        for refused in [
            vec![("format", "webp")],
            vec![("quality", "50")],
            vec![("format", "png"), ("quality", "50")],
            vec![("format", "jpeg"), ("quality", "0")],
            vec![("format", "jpeg"), ("quality", "101")],
        ] {
            let error = Shot::from_params(&params(&refused)).unwrap_err();
            assert_eq!(error.status(), 400, "{refused:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_jpeg_screenshot_settles_on_lossless_frames_then_captures_once_as_jpeg() {
        let fake = Fake {
            frames: Mutex::new(vec![png(4, 3, 1), png(4, 3, 1), jpeg(7)]),
            ..Fake::default()
        };
        let shot = screenshot(&fake, "s1", true, None, Shot::Jpeg { quality: 60 })
            .await
            .unwrap();
        assert_eq!(shot, jpeg(7));
        let calls = fake.calls.lock().unwrap();
        let last = calls.last().unwrap().argv[2].clone();
        assert!(
            last.contains("screen.jpg\" compressed jpeg 60 1 0"),
            "{last}"
        );
        assert!(calls[1].argv[2].contains("screen.png\" full png"));
    }

    #[tokio::test]
    async fn a_screenshot_in_the_wrong_format_is_refused() {
        let fake = Fake {
            frames: Mutex::new(vec![png(4, 3, 1)]),
            ..Fake::default()
        };
        let error = screenshot(&fake, "s1", false, None, Shot::Jpeg { quality: 80 })
            .await
            .unwrap_err();
        assert_eq!(error.status(), 502);
        let fake = Fake {
            frames: Mutex::new(vec![jpeg(1)]),
            ..Fake::default()
        };
        let error = screenshot(&fake, "s1", false, None, Shot::Png)
            .await
            .unwrap_err();
        assert_eq!(error.status(), 502);
    }

    #[tokio::test]
    async fn a_screenshot_that_is_not_a_png_is_refused() {
        let fake = Fake {
            frames: Mutex::new(vec![b"not a png".to_vec()]),
            ..Fake::default()
        };
        let error = screenshot(&fake, "s1", false, None, Shot::Png)
            .await
            .unwrap_err();
        assert_eq!(error.status(), 502);
    }

    #[test]
    fn a_frame_of_one_colour_is_blank_whatever_the_filters() {
        assert!(blank(&solid(5, 4)));
        assert!(!blank(&png(5, 4, 1)));
        let sub_up_average_paeth: Vec<Vec<u8>> = vec![
            vec![1, 9, 9, 9, 9, 0, 0, 0, 0],
            vec![2, 0, 0, 0, 0, 0, 0, 0, 0],
            vec![3, 5, 5, 5, 5, 0, 0, 0, 0],
            vec![4, 0, 0, 0, 0, 0, 0, 0, 0],
        ];
        assert!(blank(&encoded(2, 4, 6, &sub_up_average_paeth)));
        let mut changed = sub_up_average_paeth;
        changed[3][8] = 1;
        assert!(!blank(&encoded(2, 4, 6, &changed)));
        let grey: Vec<Vec<u8>> = vec![vec![0, 0, 0, 0], vec![2, 0, 0, 0]];
        assert!(blank(&encoded(3, 2, 0, &grey)));
        assert!(!blank(b"not a png"));
        let mut cut = solid(5, 4);
        cut.truncate(cut.len() - 20);
        assert!(!blank(&cut));
    }

    #[tokio::test(start_paused = true)]
    async fn settling_never_stops_on_a_blank_screen() {
        let fake = Fake {
            frames: Mutex::new(vec![solid(4, 3), solid(4, 3), png(4, 3, 5), png(4, 3, 5)]),
            ..Fake::default()
        };
        assert_eq!(
            screenshot(&fake, "s1", true, None, Shot::Png)
                .await
                .unwrap(),
            png(4, 3, 5)
        );
        let dark = Fake {
            frames: Mutex::new(vec![solid(4, 3)]),
            ..Fake::default()
        };
        let started = Instant::now();
        assert_eq!(
            screenshot(&dark, "s1", true, None, Shot::Png)
                .await
                .unwrap(),
            solid(4, 3)
        );
        assert_eq!(started.elapsed(), SETTLE_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_paint_returns_once_the_screen_has_drawn_or_at_its_limit() {
        let drawing = Fake {
            frames: Mutex::new(vec![solid(4, 3), solid(4, 3), png(4, 3, 1)]),
            ..Fake::default()
        };
        assert!(wait_painted(&drawing, "s1", PAINT_LIMIT).await);
        assert_eq!(drawing.calls.lock().unwrap().len(), 4);
        let dark = Fake {
            frames: Mutex::new(vec![solid(4, 3)]),
            ..Fake::default()
        };
        let started = Instant::now();
        assert!(!wait_painted(&dark, "s1", PAINT_LIMIT).await);
        assert!(started.elapsed() <= PAINT_LIMIT);
        let stopped = Fake {
            probe: Some((NO_DISPLAY, "")),
            ..Fake::default()
        };
        assert!(!wait_painted(&stopped, "s1", PAINT_LIMIT).await);
    }

    #[test]
    fn control_characters_from_the_guest_are_dropped_from_roles_and_names() {
        let tree = json!({
            "role": "push\u{1b}]0;owned\u{7}button\u{9b}", "name": "a\u{1b}[2Jb\u{7f}",
            "bounds": {"x": 0, "y": 0, "width": 4, "height": 4}
        });
        let (elements, _) = flatten(&tree, 10);
        assert_eq!(elements[0]["role"], "push ]0;owned button");
        assert_eq!(elements[0]["name"], "a [2Jb");
    }

    #[test]
    fn a_hostile_header_is_never_trusted_for_memory_or_time() {
        let mut huge = solid(2, 2);
        huge[16..20].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        assert!(!blank(&huge));
        let mut wide = solid(2, 2);
        wide[16..20].copy_from_slice(&u32::try_from(MAX_SIDE + 1).unwrap().to_be_bytes());
        assert!(!blank(&wide));
        let big = solid(64, 64);
        assert_eq!(uniform(&big, RAW_LIMIT), Some(true));
        assert_eq!(uniform(&big, 64 * (64 * 3 + 1) - 1), None);
        let mut short = solid(4, 4);
        short[20..24].copy_from_slice(&8u32.to_be_bytes());
        assert!(!blank(&short));
    }

    #[tokio::test]
    async fn guest_error_text_loses_control_characters_and_long_lines() {
        let fake = Fake {
            helper_exit: 1,
            stderr: "\u{1b}]52;c;ZXZpbA==\u{7}boom\u{9b}2J\nok",
            ..Fake::default()
        };
        let error = perform(&fake, "s1", &click()).await.unwrap_err();
        let message = error.to_string();
        assert!(
            !message
                .chars()
                .any(|each| each.is_control() && each != '\n'),
            "{message:?}"
        );
        assert!(message.ends_with("ok"), "{message}");
        let long = Fake {
            helper_exit: 1,
            stderr: Box::leak("x".repeat(LINE_LIMIT * 3).into_boxed_str()),
            ..Fake::default()
        };
        let message = perform(&long, "s1", &click())
            .await
            .unwrap_err()
            .to_string();
        assert!(message.len() < LINE_LIMIT + 40, "{}", message.len());
    }

    #[tokio::test]
    async fn output_over_the_limit_gets_the_friendly_message() {
        let fake = Fake {
            cut_output: true,
            ..Fake::default()
        };
        let error = ui_tree(&fake, "s1", 30, 200, None).await.unwrap_err();
        assert!(error.to_string().contains("lower maxDepth"), "{error}");
        let error = screenshot(&fake, "s1", false, None, Shot::Png)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("the screenshot is over"),
            "{error}"
        );
    }

    #[test]
    fn png_size_reads_the_header() {
        assert_eq!(png_size(&png(1024, 768, 0)), Some((1024, 768)));
        assert_eq!(png_size(b"\x89PNG"), None);
        let mut wrong = png(1, 1, 0);
        wrong[12..16].copy_from_slice(b"IDAT");
        assert_eq!(png_size(&wrong), None);
    }

    #[test]
    fn flattening_keeps_visible_named_elements_with_their_centres() {
        let tree = json!({
            "role": "desktop frame", "name": "main",
            "bounds": {"x": 0, "y": 0, "width": 1024, "height": 768},
            "children": [
                {"role": "frame", "name": "  Mail \n client ", "bounds": {"x": 10, "y": 20, "width": 100, "height": 50},
                 "children": [
                    {"role": "push button", "name": "Send", "bounds": {"x": 20, "y": 30, "width": 40, "height": 10}},
                    {"role": "panel", "name": "", "bounds": {"x": 0, "y": 0, "width": 9, "height": 9},
                     "children": [{"role": "label", "name": "Inside", "bounds": {"x": 1, "y": 1, "width": 2, "height": 2}}]},
                    {"role": "application", "name": "Offscreen", "children": [
                        {"role": "push button", "name": "Kept", "bounds": {"x": 3, "y": 3, "width": 2, "height": 2}}]},
                    {"role": "push button", "name": "Hidden", "bounds": {"x": -1, "y": 0, "width": 4, "height": 4}},
                    {"role": "push button", "name": "Empty", "bounds": {"x": 5, "y": 5, "width": 0, "height": 4}},
                    {"role": "push button", "name": "Nowhere"}
                 ]}
            ]
        });
        let (elements, truncated) = flatten(&tree, 10);
        assert!(!truncated);
        let summary: Vec<(String, String, i64, i64, u64)> = elements
            .iter()
            .map(|element| {
                (
                    element["role"].as_str().unwrap().into(),
                    element["name"].as_str().unwrap().into(),
                    element["center"]["x"].as_i64().unwrap(),
                    element["center"]["y"].as_i64().unwrap(),
                    element["depth"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("desktop frame".into(), "main".into(), 512, 384, 0),
                ("frame".into(), "Mail client".into(), 60, 45, 1),
                ("push button".into(), "Send".into(), 40, 35, 2),
                ("label".into(), "Inside".into(), 2, 2, 2),
                ("push button".into(), "Kept".into(), 4, 4, 2),
            ]
        );
        let (cut, truncated) = flatten(&tree, 2);
        assert_eq!(cut.len(), 2);
        assert!(truncated);
        let (exact, truncated) = flatten(&tree, 5);
        assert_eq!(exact.len(), 5);
        assert!(!truncated);
    }

    #[test]
    fn long_names_are_cut_on_a_character_boundary() {
        let name = "é".repeat(NAME_LIMIT + 5);
        let cleaned = clean_name(&name);
        assert_eq!(cleaned.chars().count(), NAME_LIMIT + 3);
        assert!(cleaned.ends_with("..."));
    }

    #[tokio::test]
    async fn the_ui_tree_reads_the_last_line_and_marks_a_deep_tree_truncated() {
        let fake = Fake {
            tree: r#"{"root": {"role": "push button", "name": "OK", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}}, "truncated": true}"#,
            ..Fake::default()
        };
        let value = ui_tree(&fake, "s1", 30, 200, None).await.unwrap();
        assert_eq!(value["elements"][0]["center"], json!({"x": 5, "y": 5}));
        assert_eq!(value["truncated"], true);
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls[1].argv, [HELPER, "a11y", "30"]);
        assert_eq!(calls[1].user.as_deref(), Some("kumoba"));
    }

    #[test]
    fn query_values_are_checked() {
        assert_eq!(bounded(&params(&[]), "limit", 200, 2000).unwrap(), 200);
        assert_eq!(
            bounded(&params(&[("limit", "5")]), "limit", 200, 2000).unwrap(),
            5
        );
        for bad in ["0", "2001", "-1", "x"] {
            assert!(bounded(&params(&[("limit", bad)]), "limit", 200, 2000).is_err());
        }
        assert!(flag(&params(&[("settle", "true")]), "settle").unwrap());
        assert!(!flag(&params(&[]), "settle").unwrap());
        assert!(flag(&params(&[("settle", "yes")]), "settle").is_err());
    }
    #[test]
    fn the_display_size_comes_from_the_active_display() {
        use super::display_size;
        assert_eq!(
            display_size(br#"{"displays": [{"isActive": true, "width": 1920, "height": 1080}]}"#),
            Some((1920, 1080))
        );
        assert_eq!(
            display_size(br#"{"displays": [{"isActive": false, "width": 800, "height": 600}, {"isActive": true, "width": 1024, "height": 768}]}"#),
            Some((1024, 768))
        );
        assert_eq!(display_size(br#"{"displays": []}"#), None);
        assert_eq!(display_size(b"Xvfb is not running"), None);
    }
}

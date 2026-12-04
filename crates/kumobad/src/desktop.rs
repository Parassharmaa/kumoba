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
use serde_json::{Value, json};
use std::time::Duration;

const HELPER: &str = crate::http::DESKTOP_HELPER;
const DISPLAY_SOCKET: &str = "/tmp/.X11-unix/X0";
const NO_HELPER: i32 = 3;
const NO_DISPLAY: i32 = 4;
const MAX_TEXT: usize = 10_000;
const MAX_KEY: usize = 64;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const SETTLE_INTERVAL: Duration = Duration::from_millis(300);
const SETTLE_LIMIT: Duration = Duration::from_secs(3);
const SCREENSHOT_LIMIT: usize = 32 << 20;
const TREE_LIMIT: usize = 64 << 20;
const NAME_LIMIT: usize = 120;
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
    fn run(&self, invocation: Invocation) -> impl Future<Output = ApiResult<Ran>> + Send;
}

struct Sandbox<'a> {
    service: &'a Service,
    id: &'a str,
}

impl Guest for Sandbox<'_> {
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
        let (_operation, agent, command) = self
            .service
            .running_agent(self.id, Some(command), false)
            .await?;
        let mut ran = Ran::default();
        let summary = agent
            .exec_streamed(
                command.expect("prepared command"),
                &mut ran.stdout,
                &mut ran.stderr,
            )
            .await?;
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
    let text = text.trim();
    let tail: Vec<&str> = text.lines().rev().take(5).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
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
        "[ -x {HELPER} ] || exit {NO_HELPER}; stat -c %U {DISPLAY_SOCKET} 2>/dev/null || exit {NO_DISPLAY}"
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
            let owner = String::from_utf8_lossy(&ran.stdout).trim().to_string();
            if owner.is_empty() {
                Err(failed("check", &ran))
            } else {
                Ok(owner)
            }
        }
        Some(NO_HELPER) => Err(no_desktop(format!(
            "sandbox {id} has no desktop: its image lacks {HELPER}; use an image with a desktop, such as default"
        ))),
        Some(NO_DISPLAY) => Err(not_started(id)),
        _ => Err(failed("check", &ran)),
    }
}

async fn as_user(guest: &impl Guest, id: &str, user: Option<String>) -> ApiResult<String> {
    let owner = owner(guest, id).await?;
    Ok(user.unwrap_or(owner))
}

#[derive(Debug, Clone)]
pub enum Action {
    Click(ClickRequest),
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
            Self::Hover(_) => "hover",
            Self::Drag(_) => "drag",
            Self::Scroll(_) => "scroll",
            Self::Type(_) => "type",
            Self::Key(_) => "key",
        }
    }

    fn user(&self) -> Option<String> {
        match self {
            Self::Click(request) => request.user.clone(),
            Self::Hover(request) => request.user.clone(),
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
                if request.key.is_empty()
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
            Self::Click(request) => helper(&[
                "click".into(),
                request.x.to_string(),
                request.y.to_string(),
                request.button.name().into(),
                if request.double { "1" } else { "0" }.into(),
            ]),
            Self::Hover(request) => {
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
            Self::Key(request) => helper(&["hotkey".into(), request.key.clone()]),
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
            Self::Click(request) => json!({
                "x": request.x,
                "y": request.y,
                "button": request.button,
                "double": request.double,
            }),
            Self::Hover(request) => json!({"x": request.x, "y": request.y}),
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

pub async fn perform(guest: &impl Guest, id: &str, action: &Action) -> ApiResult<Value> {
    action.check()?;
    let user = as_user(guest, id, action.user()).await?;
    let ran = guest.run(action.invocation(user)).await?;
    if ran.exit != Some(0) {
        return Err(failed(action.name(), &ran));
    }
    Ok(action.reply())
}

fn screenshot_invocation(user: String) -> Invocation {
    let script = format!(
        "d=$(mktemp -d) && {HELPER} screenshot \"$d/screen.png\" full png 75 1 0 >/dev/null && cat \"$d/screen.png\"; status=$?; rm -rf \"$d\"; exit $status"
    );
    let mut invocation = Invocation::new(vec!["/bin/sh".into(), "-c".into(), script], Some(user));
    invocation.limit = SCREENSHOT_LIMIT;
    invocation
}

async fn capture(guest: &impl Guest, user: &str) -> ApiResult<Vec<u8>> {
    let ran = guest.run(screenshot_invocation(user.to_string())).await?;
    if ran.exit != Some(0) {
        return Err(failed("screenshot", &ran));
    }
    if ran.truncated {
        return Err(ApiError::Status(
            502,
            format!("the screenshot is over {} MiB", SCREENSHOT_LIMIT >> 20),
        ));
    }
    if png_size(&ran.stdout).is_none() {
        return Err(ApiError::Status(
            502,
            "desktop screenshot did not produce a PNG".into(),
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
) -> ApiResult<Vec<u8>> {
    let user = as_user(guest, id, user).await?;
    let mut last = capture(guest, &user).await?;
    if settle {
        let deadline = tokio::time::Instant::now() + SETTLE_LIMIT;
        while tokio::time::Instant::now() + SETTLE_INTERVAL <= deadline {
            tokio::time::sleep(SETTLE_INTERVAL).await;
            let next = capture(guest, &user).await?;
            let settled = next == last;
            last = next;
            if settled {
                break;
            }
        }
    }
    Ok(last)
}

fn clean_name(name: &str) -> String {
    let joined = name.split_whitespace().collect::<Vec<_>>().join(" ");
    match joined.char_indices().nth(NAME_LIMIT) {
        Some((cut, _)) => format!("{}...", &joined[..cut]),
        None => joined,
    }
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
                "role": node.get("role").and_then(Value::as_str).unwrap_or("unknown"),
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
    if ran.exit != Some(0) {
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

pub async fn handle(
    service: &Service,
    operation: Operation,
    id: &str,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    linux_only(service, id).await?;
    let guest = Sandbox { service, id };
    let params = query(&request);
    let action = match operation {
        Operation::Screenshot => {
            let png = screenshot(
                &guest,
                id,
                flag(&params, "settle")?,
                optional_param(&params, "user"),
            )
            .await?;
            return Ok(Response::builder()
                .status(200)
                .header("content-type", "image/png")
                .header("cache-control", "no-store")
                .header("content-length", png.len())
                .body(full(png))
                .expect("static response headers"));
        }
        Operation::UiTree => {
            let max_depth = bounded(&params, "maxDepth", DEFAULT_DEPTH, MAX_DEPTH)?;
            let limit = bounded(
                &params,
                "limit",
                u32::try_from(DEFAULT_ELEMENTS).unwrap_or(u32::MAX),
                u32::try_from(MAX_ELEMENTS).unwrap_or(u32::MAX),
            )?;
            let value = ui_tree(
                &guest,
                id,
                max_depth,
                usize::try_from(limit).unwrap_or(MAX_ELEMENTS),
                optional_param(&params, "user"),
            )
            .await?;
            return Ok(json_response(200, value));
        }
        Operation::Click => Action::Click(read_json(request.into_body()).await?),
        Operation::Hover => Action::Hover(read_json(request.into_body()).await?),
        Operation::Drag => Action::Drag(read_json(request.into_body()).await?),
        Operation::Scroll => Action::Scroll(read_json(request.into_body()).await?),
        Operation::Type => Action::Type(read_json(request.into_body()).await?),
        Operation::Key => Action::Key(read_json(request.into_body()).await?),
        _ => return Err(ApiError::Status(404, "route not found".into())),
    };
    Ok(json_response(200, perform(&guest, id, &action).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MouseButton;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<Invocation>>,
        probe: Option<(i32, &'static str)>,
        helper_exit: i32,
        frames: Mutex<Vec<Vec<u8>>>,
        tree: &'static str,
    }

    fn png(width: u32, height: u32, tag: u8) -> Vec<u8> {
        let mut bytes = PNG_SIGNATURE.to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.push(tag);
        bytes
    }

    impl Guest for Fake {
        async fn run(&self, invocation: Invocation) -> ApiResult<Ran> {
            self.calls.lock().unwrap().push(invocation.clone());
            let script = invocation.argv.get(2).cloned().unwrap_or_default();
            if script.starts_with("[ -x") {
                let (exit, stdout) = self.probe.unwrap_or((0, "kumoba\n"));
                return Ok(Ran {
                    exit: Some(exit),
                    stdout: stdout.into(),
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
                } else {
                    b"Error: Can't open display\n".to_vec()
                },
                ..Ran::default()
            })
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
        let shot = screenshot(&fake, "s1", true, None).await.unwrap();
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
        let started = tokio::time::Instant::now();
        let shot = screenshot(&fake, "s1", true, None).await.unwrap();
        assert_eq!(shot, png(4, 3, 10));
        assert!(started.elapsed() <= SETTLE_LIMIT);
        let unsettled = Fake {
            frames: Mutex::new(vec![png(4, 3, 1), png(4, 3, 2)]),
            ..Fake::default()
        };
        assert_eq!(
            screenshot(&unsettled, "s1", false, None).await.unwrap(),
            png(4, 3, 1)
        );
        assert_eq!(unsettled.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_screenshot_that_is_not_a_png_is_refused() {
        let fake = Fake {
            frames: Mutex::new(vec![b"not a png".to_vec()]),
            ..Fake::default()
        };
        let error = screenshot(&fake, "s1", false, None).await.unwrap_err();
        assert_eq!(error.status(), 502);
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
        let params = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect()
        };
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
}

use base64::{Engine, engine::general_purpose::STANDARD};
use kumoba_protocol::{
    Response,
    desktop::{
        Action, CDP_PORT, DesktopRequest, MAX_SCREENSHOT, VNC_PORT, valid_action, valid_size,
    },
};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixStream},
    process::Command,
    time::{Instant, timeout},
};
use x11rb::{
    connection::Connection,
    cookie::VoidCookie,
    errors::ConnectionError,
    protocol::{xproto, xtest},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const DISPLAY: &str = ":99";
const ROOT: &str = "/run/kumoba-desktop";
fn failed(message: &str) -> io::Error {
    io::Error::other(message)
}
fn chromium() -> Option<&'static str> {
    ["/usr/bin/chromium", "/usr/bin/chromium-browser"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
}
async fn browser_ready() -> bool {
    matches!(
        timeout(Duration::from_millis(400), async {
            let mut socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, CDP_PORT)).await?;
            socket
                .write_all(
                    b"GET /json/version HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await?;
            let mut response = Vec::new();
            while response.len() < 8192 {
                let mut block = [0; 1024];
                let count = socket.read(&mut block).await?;
                if count == 0 {
                    break;
                }
                response.extend_from_slice(&block[..count]);
                if String::from_utf8_lossy(&response).contains("webSocketDebuggerUrl") {
                    return Ok::<_, io::Error>(true);
                }
            }
            Ok(false)
        })
        .await,
        Ok(Ok(true))
    )
}
pub(crate) fn available() -> bool {
    chromium().is_some()
        && (Path::new("/usr/bin/xfce4-session").is_file()
            || Path::new("/usr/bin/openbox").is_file())
        && [
            "/usr/bin/Xvfb",
            "/usr/bin/xdotool",
            "/usr/bin/scrot",
            "/usr/bin/certutil",
            "/usr/bin/x11vnc",
        ]
        .iter()
        .all(|path| Path::new(path).is_file())
}
pub(crate) fn reset() -> io::Result<()> {
    match std::fs::remove_dir_all(ROOT) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(ROOT)
}
struct Process {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    exited: tokio::sync::watch::Receiver<bool>,
}
impl Process {
    fn spawn(mut command: Command) -> io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let group = crate::agent::pid_of(&child)?;
        let (stop, receive_stop) = tokio::sync::oneshot::channel();
        let (exited, receiver) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = child.wait() => {},
                _ = receive_stop => {
                    if matches!(child.try_wait(), Ok(None)) {
                        // SAFETY: `group` is the live child's positive process group ID (spawned with
                        // `process_group(0)` and not yet reaped), so signaling `-group` targets only its group.
                        unsafe { libc::kill(-group, libc::SIGKILL); }
                    }
                    let _ = child.wait().await;
                }
            }
            let _ = exited.send(true);
        });
        Ok(Self {
            stop: Some(stop),
            exited: receiver,
        })
    }
    fn alive(&mut self) -> bool {
        !*self.exited.borrow() && self.exited.has_changed().is_ok()
    }
    async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        while !*self.exited.borrow() {
            if self.exited.changed().await.is_err() {
                break;
            }
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
/// Pointer, button, and scroll-wheel actions executed directly via X11 XTEST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerAction {
    Move {
        x: i16,
        y: i16,
    },
    Click {
        x: i16,
        y: i16,
        button: u8,
        count: u8,
    },
    Button {
        button: u8,
        down: bool,
    },
    Scroll {
        x: i16,
        y: i16,
        button: u8,
        repeats: u16,
    },
}

impl PointerAction {
    fn from_action(action: &Action) -> Option<Self> {
        match action {
            Action::Move { x, y } => Some(Self::Move {
                x: i16::try_from(*x).ok()?,
                y: i16::try_from(*y).ok()?,
            }),
            Action::Click {
                x,
                y,
                button,
                count,
            } => Some(Self::Click {
                x: i16::try_from(*x).ok()?,
                y: i16::try_from(*y).ok()?,
                button: *button,
                count: *count,
            }),
            Action::Button { button, down } => Some(Self::Button {
                button: *button,
                down: *down,
            }),
            Action::Scroll { x, y, rows } => Some(Self::Scroll {
                x: i16::try_from(*x).ok()?,
                y: i16::try_from(*y).ok()?,
                button: if *rows > 0 { 5 } else { 4 },
                repeats: rows.unsigned_abs(),
            }),
            Action::Type { .. } | Action::Key { .. } => None,
        }
    }
}

struct XTestClient {
    conn: RustConnection,
    root: xproto::Window,
}

impl XTestClient {
    fn connect(display: &str) -> io::Result<Self> {
        let (conn, screen_num) = RustConnection::connect(Some(display))
            .map_err(|error| io::Error::other(format!("X11 connect failed: {error}")))?;
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| failed("X11 screen not found"))?
            .root;
        xtest::get_version(&conn, 2, 2)
            .map_err(|error| io::Error::other(format!("XTEST unavailable: {error}")))?
            .reply()
            .map_err(|error| io::Error::other(format!("XTEST query failed: {error}")))?;
        Ok(Self { conn, root })
    }

    fn fake_motion(
        &self,
        x: i16,
        y: i16,
    ) -> Result<VoidCookie<'_, RustConnection>, ConnectionError> {
        xtest::fake_input(
            &self.conn,
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            self.root,
            x,
            y,
            0,
        )
    }

    fn fake_button(
        &self,
        button: u8,
        down: bool,
    ) -> Result<VoidCookie<'_, RustConnection>, ConnectionError> {
        let kind = if down {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        xtest::fake_input(
            &self.conn,
            kind,
            button,
            x11rb::CURRENT_TIME,
            self.root,
            0,
            0,
            0,
        )
    }

    fn drain_events(&self) -> io::Result<()> {
        while self
            .conn
            .poll_for_event()
            .map_err(io::Error::other)?
            .is_some()
        {}
        Ok(())
    }

    fn execute(&self, action: PointerAction) -> io::Result<()> {
        match action {
            PointerAction::Move { x, y } => {
                let cookie = self.fake_motion(x, y).map_err(io::Error::other)?;
                self.conn.sync().map_err(io::Error::other)?;
                cookie.check().map_err(io::Error::other)?;
            }
            PointerAction::Button { button, down } => {
                let cookie = self.fake_button(button, down).map_err(io::Error::other)?;
                self.conn.sync().map_err(io::Error::other)?;
                cookie.check().map_err(io::Error::other)?;
            }
            PointerAction::Click {
                x,
                y,
                button,
                count,
            } => {
                let mut cookies = Vec::with_capacity(1 + usize::from(count) * 2);
                cookies.push(self.fake_motion(x, y).map_err(io::Error::other)?);
                for _ in 0..count {
                    cookies.push(self.fake_button(button, true).map_err(io::Error::other)?);
                    cookies.push(self.fake_button(button, false).map_err(io::Error::other)?);
                }
                self.conn.sync().map_err(io::Error::other)?;
                for cookie in cookies {
                    cookie.check().map_err(io::Error::other)?;
                }
            }
            PointerAction::Scroll {
                x,
                y,
                button,
                repeats,
            } => {
                if repeats == 0 {
                    return Ok(());
                }
                let mut cookies = Vec::with_capacity(1 + usize::from(repeats) * 2);
                cookies.push(self.fake_motion(x, y).map_err(io::Error::other)?);
                for _ in 0..repeats {
                    cookies.push(self.fake_button(button, true).map_err(io::Error::other)?);
                    cookies.push(self.fake_button(button, false).map_err(io::Error::other)?);
                }
                self.conn.sync().map_err(io::Error::other)?;
                for cookie in cookies {
                    cookie.check().map_err(io::Error::other)?;
                }
            }
        }
        self.drain_events()
    }
}

/// Lazy-connected, auto-reconnecting persistent X11 XTEST client.
struct XTestInput {
    display: String,
    client: Option<XTestClient>,
}

impl XTestInput {
    fn new(display: impl Into<String>) -> Self {
        Self {
            display: display.into(),
            client: None,
        }
    }

    fn disconnect(&mut self) {
        self.client = None;
    }

    fn send(&mut self, action: PointerAction) -> io::Result<()> {
        if let Some(client) = &self.client {
            if client.execute(action).is_ok() {
                return Ok(());
            }
            self.client = None;
        }
        let client = XTestClient::connect(&self.display)?;
        client.execute(action)?;
        self.client = Some(client);
        Ok(())
    }
}

fn session_home(directory: &Path) -> PathBuf {
    if Path::new("/usr/bin/xfce4-session").is_file() {
        "/workspace/home".into()
    } else {
        directory.to_path_buf()
    }
}

fn build_environment(
    width: u16,
    height: u16,
    directory: &Path,
    home: &Path,
) -> BTreeMap<String, String> {
    let mut mandatory = BTreeMap::from([
        ("DISPLAY".into(), DISPLAY.into()),
        (
            "KUMOBA_BROWSER_HOME".into(),
            directory.display().to_string(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            directory.join("cache").display().to_string(),
        ),
        ("HOME".into(), home.display().to_string()),
        (
            "XDG_RUNTIME_DIR".into(),
            directory.join("runtime").display().to_string(),
        ),
        ("KUMOBA_DESKTOP_WIDTH".into(), width.to_string()),
        ("KUMOBA_DESKTOP_HEIGHT".into(), height.to_string()),
        (
            "KUMOBA_EGRESS".into(),
            std::env::var("KUMOBA_EGRESS").unwrap_or_else(|_| "0".into()),
        ),
    ]);
    if Path::new("/usr/bin/xfce4-session").is_file() {
        mandatory.extend([
            (
                "DBUS_SESSION_BUS_ADDRESS".into(),
                format!("unix:path={}/runtime/bus", directory.display()),
            ),
            ("XDG_CURRENT_DESKTOP".into(), "XFCE".into()),
            ("DESKTOP_SESSION".into(), "xfce".into()),
            ("XDG_CONFIG_DIRS".into(), "/etc/xdg".into()),
            ("XDG_DATA_DIRS".into(), "/usr/local/share:/usr/share".into()),
        ]);
    }
    let image_env = crate::image_env::load();
    crate::image_env::merge_for_desktop(&image_env, mandatory)
}

fn command_with_env(program: &str, env: &BTreeMap<String, String>) -> Command {
    let mut command = Command::new(program);
    command.env_clear().envs(env);
    command
}

async fn run_tool(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> io::Result<()> {
    let mut command = command_with_env(program, env);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = timeout(Duration::from_secs(5), command.status())
        .await
        .map_err(|_| failed("desktop tool timed out"))??;
    if !status.success() {
        return Err(failed("desktop tool failed"));
    }
    Ok(())
}

fn xdotool_args(action: &Action) -> Option<Vec<String>> {
    let args = match action {
        Action::Move { x, y } => vec!["mousemove".into(), x.to_string(), y.to_string()],
        Action::Click {
            x,
            y,
            button,
            count,
        } => vec![
            "mousemove".into(),
            x.to_string(),
            y.to_string(),
            "click".into(),
            "--repeat".into(),
            count.to_string(),
            button.to_string(),
        ],
        Action::Button { button, down } => vec![
            if *down {
                "mousedown".into()
            } else {
                "mouseup".into()
            },
            button.to_string(),
        ],
        Action::Scroll { x, y, rows } => {
            if *rows == 0 {
                return None;
            }
            vec![
                "mousemove".into(),
                x.to_string(),
                y.to_string(),
                "click".into(),
                "--repeat".into(),
                rows.unsigned_abs().to_string(),
                if *rows > 0 { "5".into() } else { "4".into() },
            ]
        }
        Action::Type { text } => vec![
            "type".into(),
            "--clearmodifiers".into(),
            "--delay".into(),
            "0".into(),
            "--".into(),
            text.clone(),
        ],
        Action::Key { chord } => vec!["key".into(), "--clearmodifiers".into(), chord.clone()],
    };
    Some(args)
}

async fn try_xtest_action(xtest: &mut Option<XTestInput>, action: PointerAction) -> bool {
    let Some(mut input) = xtest.take() else {
        return false;
    };
    let display = input.display.clone();
    let task = tokio::task::spawn_blocking(move || {
        let result = input.send(action);
        (input, result)
    });
    if let Ok(Ok((input, result))) = timeout(Duration::from_secs(5), task).await {
        *xtest = Some(input);
        result.is_ok()
    } else {
        *xtest = Some(XTestInput::new(display));
        false
    }
}

async fn dispatch_action(
    xtest: &mut Option<XTestInput>,
    env: &BTreeMap<String, String>,
    action: Action,
) -> io::Result<Response> {
    if matches!(action, Action::Scroll { rows: 0, .. }) {
        return Ok(Response::Ok);
    }
    if let Some(pointer_action) = PointerAction::from_action(&action)
        && try_xtest_action(xtest, pointer_action).await
    {
        return Ok(Response::Ok);
    }
    let Some(args) = xdotool_args(&action) else {
        return Ok(Response::Ok);
    };
    run_tool("/usr/bin/xdotool", &args, env).await?;
    Ok(Response::Ok)
}

struct Session {
    width: u16,
    height: u16,
    processes: Vec<Process>,
    browser: Option<Process>,
    directory: tempfile::TempDir,
    env: BTreeMap<String, String>,
    xtest: Option<XTestInput>,
}
impl Session {
    fn home(&self) -> PathBuf {
        session_home(self.directory.path())
    }
    fn environment(&self) -> &BTreeMap<String, String> {
        &self.env
    }
    fn command(&self, program: &str) -> Command {
        command_with_env(program, &self.env)
    }
    async fn tool(&self, program: &str, args: &[String]) -> io::Result<()> {
        run_tool(program, args, &self.env).await
    }
    fn info(&self) -> Response {
        Response::Desktop {
            width: self.width,
            height: self.height,
            cdp_port: CDP_PORT,
            vnc_port: Some(VNC_PORT),
        }
    }
    fn alive(&mut self) -> bool {
        if self
            .browser
            .as_mut()
            .is_some_and(|browser| !browser.alive())
        {
            self.browser.take();
        }
        self.processes.iter_mut().all(Process::alive)
    }
    async fn stop(&mut self) -> io::Result<()> {
        if let Some(xtest) = &mut self.xtest {
            xtest.disconnect();
        }
        if let Some(mut browser) = self.browser.take() {
            browser.stop().await;
        }
        let browser_cleanup = crate::shutdown::Scope::browser_session(self.directory.path())
            .quiesce()
            .await;
        for process in self.processes.iter_mut().rev() {
            process.stop().await;
        }
        self.processes.clear();
        for path in ["/tmp/.X99-lock", "/tmp/.X11-unix/X99"] {
            let _ = std::fs::remove_file(path);
        }
        browser_cleanup
    }
    #[allow(clippy::too_many_lines)]
    async fn start(width: u16, height: u16, startup_timeout_ms: u64) -> io::Result<Self> {
        if !kumoba_protocol::desktop::valid_startup_timeout_ms(startup_timeout_ms) {
            return Err(failed("desktop startup timeout must be 1..180 seconds"));
        }
        if !available() {
            return Err(failed("image lacks browser/desktop tools"));
        }
        if !valid_size(width, height) {
            return Err(failed("invalid desktop dimensions"));
        }
        if UnixStream::connect("/tmp/.X11-unix/X99").await.is_ok()
            || TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, CDP_PORT))
                .await
                .is_ok()
            || TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, VNC_PORT))
                .await
                .is_ok()
        {
            return Err(failed(
                "reserved desktop display or CDP port already in use",
            ));
        }
        for path in ["/tmp/.X99-lock", "/tmp/.X11-unix/X99"] {
            let _ = std::fs::remove_file(path);
        }
        let directory = tempfile::Builder::new()
            .prefix("session-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(ROOT)?;
        let home = session_home(directory.path());
        let env = build_environment(width, height, directory.path(), &home);
        let mut session = Self {
            width,
            height,
            processes: Vec::new(),
            browser: None,
            directory,
            env,
            xtest: Some(XTestInput::new(DISPLAY)),
        };
        std::fs::create_dir_all(session.home())?;
        std::fs::set_permissions(session.home(), std::fs::Permissions::from_mode(0o700))?;
        let runtime_dir = session.directory.path().join("runtime");
        std::fs::create_dir(&runtime_dir)?;
        std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700))?;
        let mut x = session.command("/usr/bin/Xvfb");
        x.args([
            DISPLAY,
            "-screen",
            "0",
            &format!("{width}x{height}x24"),
            "-nolisten",
            "tcp",
            "-ac",
        ]);
        session.processes.push(Process::spawn(x)?);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if !session.alive() {
                return Err(failed("Xvfb exited during startup"));
            }
            if UnixStream::connect("/tmp/.X11-unix/X99").await.is_ok() {
                break;
            }
            if Instant::now() > deadline {
                return Err(failed("Xvfb readiness timeout"));
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        if Path::new("/usr/bin/xfce4-session").is_file() {
            session.start_xfce().await?;
        } else {
            let wm = session.command("/usr/bin/openbox");
            session.processes.push(Process::spawn(wm)?);
        }
        let mut vnc = session.command("/usr/bin/x11vnc");
        vnc.args([
            "-display",
            DISPLAY,
            "-rfbport",
            "5900",
            "-listen",
            "127.0.0.1",
            "-noipv6",
            "-forever",
            "-shared",
            "-nopw",
            "-noclipboard",
            "-noremote",
            "-nosel",
            "-quiet",
        ]);
        session.processes.push(Process::spawn(vnc)?);
        if Path::new("/tmp/kumoba-ca.pem").is_file() {
            let nss = session.directory.path().join(".pki/nssdb");
            std::fs::create_dir_all(&nss)?;
            let db = format!("sql:{}", nss.display());
            session
                .tool(
                    "/usr/bin/certutil",
                    &[
                        "-N".into(),
                        "--empty-password".into(),
                        "-d".into(),
                        db.clone(),
                    ],
                )
                .await?;
            session
                .tool(
                    "/usr/bin/certutil",
                    &[
                        "-A".into(),
                        "-d".into(),
                        db,
                        "-n".into(),
                        "Kumoba runtime".into(),
                        "-t".into(),
                        "C,,".into(),
                        "-i".into(),
                        "/tmp/kumoba-ca.pem".into(),
                    ],
                )
                .await?;
        }
        session.start_browser(startup_timeout_ms).await?;
        if Path::new("/usr/bin/xfce4-session").is_file() {
            timeout(Duration::from_secs(20), async {
                loop {
                    if !session.alive() {
                        return Err(failed("XFCE session exited"));
                    }
                    if session
                        .tool(
                            "/usr/bin/xdotool",
                            &[
                                "search".into(),
                                "--onlyvisible".into(),
                                "--class".into(),
                                "xfce4-panel".into(),
                            ],
                        )
                        .await
                        .is_ok()
                    {
                        break Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .map_err(|_| failed("XFCE panel readiness timeout"))??;
        }
        timeout(Duration::from_secs(5), async {
            loop {
                if !session.alive() {
                    return Err(failed("desktop VNC process exited"));
                }
                if let Ok(mut stream) =
                    TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, VNC_PORT)).await
                {
                    let mut banner = [0; 12];
                    if matches!(
                        timeout(Duration::from_millis(300), stream.read_exact(&mut banner)).await,
                        Ok(Ok(_))
                    ) && banner.starts_with(b"RFB ")
                    {
                        return Ok(());
                    }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .map_err(|_| failed("VNC readiness timeout"))??;
        Ok(session)
    }
    async fn start_browser(&mut self, startup_timeout_ms: u64) -> io::Result<()> {
        if self.browser.as_mut().is_some_and(Process::alive) || browser_ready().await {
            return Ok(());
        }
        if let Some(mut browser) = self.browser.take() {
            browser.stop().await;
        }
        let mut browser = if Path::new("/usr/local/bin/kumoba-browser").is_file() {
            self.command("/usr/local/bin/kumoba-browser")
        } else {
            let profile = self.directory.path().join("chromium");
            let binary = chromium().ok_or_else(|| failed("chromium is not installed"))?;
            let mut browser = self.command(binary);
            browser
                .args([
                    "--no-sandbox",
                    "--disable-gpu",
                    "--disable-dev-shm-usage",
                    "--disable-quic",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-sync",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--password-store=basic",
                    "--ozone-platform=x11",
                    "--force-device-scale-factor=1",
                    "--start-maximized",
                    "--window-position=0,0",
                    "--disk-cache-size=16777216",
                ])
                .arg(format!("--user-data-dir={}", profile.display()))
                .arg(format!("--remote-debugging-port={CDP_PORT}"))
                .arg("--remote-debugging-address=127.0.0.1")
                .arg(format!("--window-size={},{}", self.width, self.height));
            if std::env::var("KUMOBA_EGRESS").as_deref() == Ok("1") {
                browser.arg("--proxy-server=http://127.0.0.1:3128");
            }
            browser
        };
        browser.arg("about:blank");
        self.browser = Some(Process::spawn(browser)?);
        let deadline = Instant::now() + Duration::from_millis(startup_timeout_ms);
        loop {
            if !self.alive() || !self.browser.as_mut().is_some_and(Process::alive) {
                return Err(failed("desktop process exited during startup"));
            }
            if browser_ready().await {
                break;
            }
            if Instant::now() > deadline {
                return Err(failed("Chromium readiness timeout"));
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        Ok(())
    }
    async fn start_xfce(&mut self) -> io::Result<()> {
        let config = self.home().join(".config/xfce4/xfconf/xfce-perchannel-xml");
        std::fs::create_dir_all(&config)?;
        for name in ["xfce4-panel.xml", "xfce4-session.xml"] {
            if !config.join(name).exists() {
                std::fs::copy(
                    Path::new("/usr/local/share/kumoba/xfce").join(name),
                    config.join(name),
                )?;
            }
        }
        let mut bus = self.command("/usr/bin/dbus-daemon");
        let socket = self.directory.path().join("runtime/bus");
        bus.args(["--session", "--nofork", "--nopidfile"])
            .arg(format!("--address=unix:path={}", socket.display()));
        self.processes.push(Process::spawn(bus)?);
        timeout(Duration::from_secs(5), async {
            loop {
                if !self.alive() {
                    return Err(failed("desktop D-Bus exited"));
                }
                if UnixStream::connect(&socket).await.is_ok() {
                    break Ok(());
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .map_err(|_| failed("desktop D-Bus readiness timeout"))??;
        self.processes
            .push(Process::spawn(self.command("/usr/bin/xfce4-session"))?);
        Ok(())
    }
    async fn screenshot(&self) -> io::Result<Response> {
        let path = self.directory.path().join("screen.png");
        let _ = std::fs::remove_file(&path);
        self.tool("/usr/bin/scrot", &[path.display().to_string()])
            .await?;
        let mut png = Vec::new();
        tokio::fs::File::open(path)
            .await?
            .take((MAX_SCREENSHOT + 1) as u64)
            .read_to_end(&mut png)
            .await?;
        if png.len() > MAX_SCREENSHOT {
            return Err(failed("desktop screenshot exceeds limit"));
        }
        Ok(Response::Screenshot {
            width: self.width,
            height: self.height,
            png: STANDARD.encode(png),
        })
    }
    async fn action(&mut self, action: Action) -> io::Result<Response> {
        if !valid_action(&action, self.width, self.height) {
            return Err(failed("invalid desktop action"));
        }
        dispatch_action(&mut self.xtest, &self.env, action).await
    }
}

#[derive(Default)]
pub(crate) struct Desktop {
    session: Option<Session>,
}
impl Desktop {
    pub(crate) fn inherit_environment(&mut self, env: &mut BTreeMap<String, String>) {
        if Path::new("/usr/bin/xfce4-session").is_file()
            && let Some(session) = self.session.as_mut()
            && session.alive()
        {
            for (name, value) in session.environment() {
                env.entry(name.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    pub(crate) async fn request(&mut self, request: DesktopRequest) -> io::Result<Response> {
        if self
            .session
            .as_mut()
            .is_some_and(|session| !session.alive())
            && let Some(mut session) = self.session.take()
        {
            session.stop().await?;
        }
        match request {
            DesktopRequest::Start {
                width,
                height,
                startup_timeout_ms,
            } => {
                if let Some(session) = &mut self.session {
                    if session.width != width || session.height != height {
                        return Err(failed("stop the desktop before changing dimensions"));
                    }
                    session.start_browser(startup_timeout_ms).await?;
                    return Ok(session.info());
                }
                let session = Session::start(width, height, startup_timeout_ms).await?;
                let info = session.info();
                self.session = Some(session);
                Ok(info)
            }
            DesktopRequest::Stop => {
                if let Some(mut session) = self.session.take() {
                    session.stop().await?;
                }
                Ok(Response::Ok)
            }
            DesktopRequest::Screenshot => {
                self.session
                    .as_ref()
                    .ok_or_else(|| failed("desktop is not running"))?
                    .screenshot()
                    .await
            }
            DesktopRequest::Action(action) => {
                self.session
                    .as_mut()
                    .ok_or_else(|| failed("desktop is not running"))?
                    .action(action)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering};

    static NEXT_TEST_DISPLAY: AtomicU16 = AtomicU16::new(61);

    struct TestXvfb {
        display_num: u16,
        child: std::process::Child,
    }

    impl TestXvfb {
        fn alloc_display_num() -> u16 {
            for _ in 0..35 {
                let n = NEXT_TEST_DISPLAY.fetch_add(1, Ordering::Relaxed);
                if n >= 96 {
                    continue;
                }
                let lock = format!("/tmp/.X{n}-lock");
                let sock = format!("/tmp/.X11-unix/X{n}");
                if !Path::new(&lock).exists() && !Path::new(&sock).exists() {
                    return n;
                }
            }
            panic!("could not find a free Xvfb display number");
        }

        async fn start(display_num: u16, extra_args: &[&str]) -> Self {
            let display = format!(":{display_num}");
            let sock = format!("/tmp/.X11-unix/X{display_num}");
            let mut cmd = std::process::Command::new("/usr/bin/Xvfb");
            cmd.args([
                display.as_str(),
                "-screen",
                "0",
                "1920x1080x24",
                "-nolisten",
                "tcp",
                "-ac",
                "-noreset",
            ])
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            let mut child = cmd.spawn().expect("spawn Xvfb");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = child.try_wait().expect("poll Xvfb") {
                    panic!("Xvfb exited early on {display}: {status}");
                }
                if UnixStream::connect(&sock).await.is_ok() {
                    break;
                }
                assert!(
                    Instant::now() <= deadline,
                    "timed out waiting for Xvfb on {display}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Self { display_num, child }
        }

        fn display(&self) -> String {
            format!(":{}", self.display_num)
        }

        fn stop(mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.display_num));
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.display_num));
        }
    }

    impl Drop for TestXvfb {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.display_num));
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.display_num));
        }
    }

    fn query_pointer_state(display: &str) -> (i16, i16, xproto::KeyButMask) {
        let (conn, screen_num) = RustConnection::connect(Some(display)).expect("connect observer");
        let root = conn.setup().roots[screen_num].root;
        let reply = xproto::query_pointer(&conn, root)
            .expect("query_pointer")
            .reply()
            .expect("query_pointer reply");
        (reply.root_x, reply.root_y, reply.mask)
    }

    fn test_env(display: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("DISPLAY".into(), display.into()),
            ("PATH".into(), crate::image_env::DEFAULT_PATH.into()),
            ("LANG".into(), "C.UTF-8".into()),
        ])
    }

    #[test]
    fn pointer_action_maps_mouse_and_leaves_keyboard_to_xdotool() {
        assert_eq!(
            PointerAction::from_action(&Action::Move { x: 100, y: 200 }),
            Some(PointerAction::Move { x: 100, y: 200 })
        );
        assert_eq!(
            PointerAction::from_action(&Action::Click {
                x: 50,
                y: 60,
                button: 3,
                count: 2,
            }),
            Some(PointerAction::Click {
                x: 50,
                y: 60,
                button: 3,
                count: 2,
            })
        );
        assert_eq!(
            PointerAction::from_action(&Action::Button {
                button: 1,
                down: true,
            }),
            Some(PointerAction::Button {
                button: 1,
                down: true,
            })
        );
        assert_eq!(
            PointerAction::from_action(&Action::Scroll {
                x: 10,
                y: 20,
                rows: 4,
            }),
            Some(PointerAction::Scroll {
                x: 10,
                y: 20,
                button: 5,
                repeats: 4,
            })
        );
        assert_eq!(
            PointerAction::from_action(&Action::Scroll {
                x: 10,
                y: 20,
                rows: -3,
            }),
            Some(PointerAction::Scroll {
                x: 10,
                y: 20,
                button: 4,
                repeats: 3,
            })
        );
        assert_eq!(
            PointerAction::from_action(&Action::Type {
                text: "hello".into(),
            }),
            None
        );
        assert_eq!(
            PointerAction::from_action(&Action::Key {
                chord: "ctrl+a".into(),
            }),
            None
        );
        assert!(
            xdotool_args(&Action::Scroll {
                x: 1,
                y: 2,
                rows: 0,
            })
            .is_none()
        );
    }

    #[test]
    fn build_environment_sets_mandatory_desktop_vars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let env = build_environment(1280, 720, dir.path(), &home);
        assert_eq!(env.get("DISPLAY").map(String::as_str), Some(DISPLAY));
        assert_eq!(
            env.get("KUMOBA_DESKTOP_WIDTH").map(String::as_str),
            Some("1280")
        );
        assert_eq!(
            env.get("KUMOBA_DESKTOP_HEIGHT").map(String::as_str),
            Some("720")
        );
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(home.to_string_lossy().as_ref())
        );
        assert!(env.contains_key("PATH"));
        assert!(env.contains_key("LANG"));
    }

    fn assert_pointer_pos(display: &str, expected: (i16, i16)) {
        let (x, y, _) = query_pointer_state(display);
        assert_eq!((x, y), expected);
    }

    #[tokio::test]
    async fn xtest_moves_clicks_drags_and_scrolls_on_real_xvfb() {
        if !Path::new("/usr/bin/Xvfb").is_file() {
            return;
        }
        let display_num = TestXvfb::alloc_display_num();
        let xvfb = TestXvfb::start(display_num, &[]).await;
        let display = xvfb.display();
        let env = test_env(&display);
        let mut xtest = Some(XTestInput::new(&display));

        // Move
        dispatch_action(&mut xtest, &env, Action::Move { x: 123, y: 456 })
            .await
            .expect("move");
        assert_pointer_pos(&display, (123, 456));
        assert!(xtest.as_ref().is_some_and(|input| input.client.is_some()));

        // Single and double click
        for (x, y, count) in [(500, 600, 1), (510, 620, 2)] {
            dispatch_action(
                &mut xtest,
                &env,
                Action::Click {
                    x,
                    y,
                    button: 1,
                    count,
                },
            )
            .await
            .expect("click");
            let (px, py, mask) = query_pointer_state(&display);
            assert_eq!(
                (px, py),
                (i16::try_from(x).unwrap(), i16::try_from(y).unwrap())
            );
            assert!(!mask.contains(xproto::KeyButMask::BUTTON1));
        }

        // Drag sequence: Move -> Button down -> Move -> Button up
        dispatch_action(&mut xtest, &env, Action::Move { x: 200, y: 250 })
            .await
            .expect("drag start move");
        dispatch_action(
            &mut xtest,
            &env,
            Action::Button {
                button: 1,
                down: true,
            },
        )
        .await
        .expect("drag button down");
        dispatch_action(&mut xtest, &env, Action::Move { x: 800, y: 700 })
            .await
            .expect("drag end move");
        let (x, y, mask) = query_pointer_state(&display);
        assert_eq!((x, y), (800, 700));
        assert!(
            mask.contains(xproto::KeyButMask::BUTTON1),
            "expected button 1 held during drag, got mask {mask:?}"
        );
        dispatch_action(
            &mut xtest,
            &env,
            Action::Button {
                button: 1,
                down: false,
            },
        )
        .await
        .expect("drag button up");
        let (x, y, mask) = query_pointer_state(&display);
        assert_eq!((x, y), (800, 700));
        assert!(
            !mask.contains(xproto::KeyButMask::BUTTON1),
            "expected button 1 released after drag, got mask {mask:?}"
        );

        // Scroll down, up, and zero no-op
        for (x, y, rows, expected) in [
            (900, 300, 3, (900, 300)),
            (910, 310, -2, (910, 310)),
            (10, 10, 0, (910, 310)),
        ] {
            dispatch_action(&mut xtest, &env, Action::Scroll { x, y, rows })
                .await
                .expect("scroll");
            assert_pointer_pos(&display, expected);
        }
    }

    #[tokio::test]
    async fn xtest_reconnects_after_xvfb_restart() {
        if !Path::new("/usr/bin/Xvfb").is_file() {
            return;
        }
        let display_num = TestXvfb::alloc_display_num();
        let xvfb1 = TestXvfb::start(display_num, &[]).await;
        let display = xvfb1.display();
        let env = test_env(&display);
        let mut xtest = Some(XTestInput::new(&display));

        dispatch_action(&mut xtest, &env, Action::Move { x: 111, y: 222 })
            .await
            .expect("initial move");
        assert_eq!(
            (
                query_pointer_state(&display).0,
                query_pointer_state(&display).1
            ),
            (111, 222)
        );
        assert!(xtest.as_ref().is_some_and(|input| input.client.is_some()));

        // Kill Xvfb and start a fresh instance on the same display while XTestInput holds the dead socket.
        xvfb1.stop();
        let _xvfb2 = TestXvfb::start(display_num, &[]).await;

        dispatch_action(&mut xtest, &env, Action::Move { x: 333, y: 444 })
            .await
            .expect("move after Xvfb restart should reconnect transparently");
        assert!(xtest.as_ref().is_some_and(|input| input.client.is_some()));
        assert_eq!(
            (
                query_pointer_state(&display).0,
                query_pointer_state(&display).1
            ),
            (333, 444)
        );
    }

    #[tokio::test]
    async fn falls_back_to_xdotool_when_xtest_extension_is_unavailable() {
        if !Path::new("/usr/bin/Xvfb").is_file() || !Path::new("/usr/bin/xdotool").is_file() {
            return;
        }
        let display_num = TestXvfb::alloc_display_num();
        let xvfb = TestXvfb::start(display_num, &["-extension", "XTEST"]).await;
        let display = xvfb.display();
        let env = test_env(&display);

        assert!(
            XTestClient::connect(&display).is_err(),
            "XTestClient::connect must fail when XTEST extension is disabled"
        );

        let mut xtest = Some(XTestInput::new(&display));
        dispatch_action(&mut xtest, &env, Action::Move { x: 420, y: 310 })
            .await
            .expect("fallback to xdotool should succeed");
        assert!(
            xtest.as_ref().is_some_and(|input| input.client.is_none()),
            "XTEST client should stay disconnected when extension is unavailable"
        );
        assert_eq!(
            (
                query_pointer_state(&display).0,
                query_pointer_state(&display).1
            ),
            (420, 310)
        );
    }
}

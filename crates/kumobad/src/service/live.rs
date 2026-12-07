use super::{ApiError, ApiResult, Entry, OperationGuard, Service};
use crate::events::EventKind;
use std::{path::PathBuf, time::Duration};

const LIVE_SOCKET: &str = "live.sock";
const LIVE_START: Duration = Duration::from_secs(5);

pub(super) async fn screen_answers(screen: &std::path::Path) -> Result<(), String> {
    use kumoba_protocol::screen::{HELLO, Parser, REFUSED};
    use tokio::io::AsyncReadExt;
    let silent = || "the sandbox's screen did not answer".to_string();
    let greeting = async {
        let mut stream = tokio::net::UnixStream::connect(screen).await.ok()?;
        let mut parser = Parser::default();
        let mut chunk = [0u8; 512];
        loop {
            if let Some(message) = parser.take().ok()? {
                return Some(message);
            }
            match stream.read(&mut chunk).await {
                Ok(count) if count > 0 => parser.push(&chunk[..count]),
                _ => return None,
            }
        }
    };
    match tokio::time::timeout(LIVE_START, greeting).await {
        Ok(Some((HELLO, _))) => Ok(()),
        Ok(Some((REFUSED, reason))) => Err(String::from_utf8_lossy(&reason).into_owned()),
        _ => Err(silent()),
    }
}

impl Service {
    pub async fn supports_shell(&self, entry: &Entry) -> bool {
        entry.sandbox.lock().await.supports_shell()
    }

    pub async fn live_socket(&self, id: &str) -> ApiResult<Option<PathBuf>> {
        let entry = self.entry(id).await?;
        let sandbox = entry.sandbox.lock().await;
        Ok(sandbox
            .screen_socket()
            .map(|screen| screen.with_file_name(LIVE_SOCKET)))
    }

    pub async fn live_view(&self, id: &str) -> ApiResult<Option<(OperationGuard, PathBuf)>> {
        let entry = self.entry(id).await?;
        let sandbox = entry.sandbox.lock().await;
        let Some(screen) = sandbox.screen_socket() else {
            return Ok(None);
        };
        let live = screen.with_file_name(LIVE_SOCKET);
        let unavailable = |detail: String| {
            ApiError::Status(422, format!("the live view did not start ({detail})"))
        };
        screen_answers(&screen).await.map_err(unavailable)?;
        if tokio::net::UnixStream::connect(&live).await.is_err() {
            if !self.config.view.is_file() {
                return Err(unavailable(format!(
                    "{} is missing; install it next to kumobad or set KUMOBAD_VIEW",
                    self.config.view.display()
                )));
            }
            let tokens = self.preview_key.view_tokens(id);
            let mut child = tokio::process::Command::new(&self.config.view)
                .env("KUMOBA_VIEW_TOKEN", tokens.control)
                .env("KUMOBA_VIEW_WATCH_TOKEN", tokens.watch)
                .arg("--screen")
                .arg(&screen)
                .arg("--listen")
                .arg(format!("unix:{}", live.display()))
                .arg("--owned")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(0)
                .spawn()
                .map_err(|error| unavailable(error.to_string()))?;
            let owner = child.stdin.take();
            tokio::spawn(async move {
                let _ = child.wait().await;
                drop(owner);
            });
            let deadline = tokio::time::Instant::now() + LIVE_START;
            while tokio::net::UnixStream::connect(&live).await.is_err() {
                if tokio::time::Instant::now() >= deadline {
                    return Err(unavailable("it did not start listening".into()));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let operation = entry.begin(false);
        drop(sandbox);
        Ok(Some((operation, live)))
    }

    pub async fn operation(&self, id: &str) -> ApiResult<OperationGuard> {
        Ok(self.entry(id).await?.begin(false))
    }

    pub async fn running_agent(
        &self,
        id: &str,
        command: Option<kumoba::Command>,
        preview: bool,
    ) -> ApiResult<(OperationGuard, kumoba::Agent, Option<kumoba::Command>)> {
        let entry = self.entry(id).await?;
        let mut sandbox = entry.sandbox.lock().await;
        if sandbox.is_paused() {
            sandbox.resume().await?;
            self.observe(&entry, &mut sandbox)?;
            self.record_memory(&entry, EventKind::Resumed);
        }
        entry.admit(sandbox.state()?)?;
        let prepared = command
            .map(|command| sandbox.prepare_command(command))
            .transpose()?;
        let agent = sandbox.agent()?;
        let operation = entry.begin(preview);
        drop(sandbox);
        Ok((operation, agent, prepared))
    }
}

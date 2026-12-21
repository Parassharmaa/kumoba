use super::{ApiError, ApiResult, OperationGuard, Service, log};
use crate::events::{EventKind, ResumeReason, StopReason};
use kumoba::{Network, State};
use std::{path::PathBuf, sync::atomic::Ordering, time::Duration};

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
    pub async fn live_socket(&self, id: &str) -> ApiResult<Option<PathBuf>> {
        let entry = self.entry(id).await?;
        let sandbox = entry.sandbox.lock().await;
        Ok(sandbox
            .screen_socket()
            .map(|screen| screen.with_file_name(LIVE_SOCKET)))
    }

    // Discovery must neither wake a sandbox nor reset its idle timer.
    pub(crate) async fn probe_view(
        &self,
        id: &str,
        port: u16,
    ) -> Option<(tokio::net::UnixStream, bool)> {
        if let Some(path) = self.live_socket(id).await.ok()? {
            return Some((tokio::net::UnixStream::connect(path).await.ok()?, true));
        }
        let entry = self.entry(id).await.ok()?;
        let agent = {
            let mut sandbox = entry.sandbox.lock().await;
            if sandbox.is_paused() || sandbox.state().ok()? != State::Running {
                return None;
            }
            sandbox.agent().ok()?
        };
        Some((agent.connect(port).await.ok()?, false))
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
        let entry = self.entry(id).await?;
        let _sandbox = entry.sandbox.lock().await;
        Ok(entry.begin(false))
    }

    pub async fn running_agent(
        &self,
        id: &str,
        command: Option<kumoba::Command>,
        shell: bool,
    ) -> ApiResult<(OperationGuard, kumoba::Agent, Option<kumoba::Command>)> {
        let entry = self.entry(id).await?;
        let mut sandbox = entry.sandbox.lock().await;
        if sandbox.is_hibernated() {
            // Keep the lock through admission so no stop or reaper can slip in after restore.
            self.boot_locked(id, &entry, &mut sandbox, None).await?;
        }
        if shell && !sandbox.supports_shell() {
            return Err(ApiError::Status(
                422,
                "this sandbox's image has no shell support; boot it from an image of kumoba 0.3 or later".into(),
            ));
        }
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
        let operation = entry.begin(false);
        drop(sandbox);
        Ok((operation, agent, prepared))
    }

    pub async fn preview_agent(
        &self,
        id: &str,
        timeout: Duration,
    ) -> ApiResult<(OperationGuard, kumoba::Agent)> {
        let entry = self.entry(id).await?;
        let acquired = tokio::time::timeout(timeout, async {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe(&entry, &mut sandbox)?;
            if state == State::Stopped && sandbox.is_hibernated() {
                if self.shutting_down.load(Ordering::SeqCst) {
                    return Err(ApiError::Status(
                        503,
                        "kumobad is shutting down and cannot restore the sandbox".into(),
                    ));
                }
                if self.drain().is_strict() {
                    return Err(ApiError::Status(
                        503,
                        "kumobad is draining strictly and cannot restore the sandbox".into(),
                    ));
                }
                let config = sandbox.config();
                if matches!(config.network, Network::Disabled) && !config.secrets.is_empty() {
                    return Err(ApiError::Status(
                        503,
                        "the sandbox's network is blocked and it has secrets, so it cannot restore"
                            .into(),
                    ));
                }
                let boot = self.metrics.boot();
                let booted = sandbox.start().await;
                boot.ended(&booted);
                let restore_error = sandbox.take_restore_error();
                if let Some(error) = &restore_error {
                    log(
                        "restore_failed",
                        id,
                        Some(ApiError::Status(500, error.clone())),
                    );
                }
                if let Err(error) = booted {
                    return Err(preview_resume_error(error));
                }
                if !entry.meta.lock().expect("meta lock").running() {
                    self.record_start(&entry);
                }
                entry.stopped_at_ms.store(0, Ordering::SeqCst);
                entry.touch();
                self.observe(&entry, &mut sandbox)?;
                if self.shutting_down.load(Ordering::SeqCst) {
                    let _ = self.halt(&entry, &mut sandbox, StopReason::Shutdown).await;
                    return Err(ApiError::Status(
                        503,
                        "kumobad is shutting down and cannot restore the sandbox".into(),
                    ));
                }
                if restore_error.is_none() {
                    self.record_resumed(&entry, Some(ResumeReason::Preview));
                }
            } else if sandbox.is_paused() {
                sandbox.resume().await.map_err(preview_resume_error)?;
                self.observe(&entry, &mut sandbox)?;
                self.record_resumed(&entry, Some(ResumeReason::Preview));
            }
            entry.admit(sandbox.state()?)?;
            let agent = sandbox.agent()?;
            let operation = entry.begin(true);
            drop(sandbox);
            Ok((operation, agent))
        })
        .await;
        match acquired {
            Ok(result) => result,
            Err(_) => Err(ApiError::Status(
                503,
                "timed out waiting for the sandbox to resume".into(),
            )),
        }
    }
}

fn preview_resume_error(error: kumoba::Error) -> ApiError {
    match error {
        kumoba::Error::Capacity => ApiError::Status(
            503,
            "no free sandbox slot is available to restore the sandbox; try again shortly".into(),
        ),
        other => ApiError::Status(503, format!("the sandbox could not be resumed: {other}")),
    }
}

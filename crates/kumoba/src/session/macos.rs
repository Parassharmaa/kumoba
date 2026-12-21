//! Native macOS lifecycle. A failed restore may have run guest code before
//! readiness failed. Always retry with both writable files from the same save.
use super::{CONTROL_TIMEOUT, MEMORY_DIR, Phase, Running, Sandbox, State};
use crate::{
    Error, Result,
    runtime::{MACOS_SAVED, SavedMemory, persist_manifest},
};
use kumoba_protocol::{Response, receive, send};
use std::{
    fs::{self, File},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const NEEDS_CLONES: &str = "hibernating macOS requires file cloning on the state volume (APFS)";
const SAVING: &str = ".saving-";
const RESTORING: &str = ".restoring-";
const STORAGE: [&str; 2] = ["root.raw", "aux.img"];

fn clone_storage(from: &Path, to: &Path) -> Result<()> {
    for name in STORAGE {
        let target = to.join(name);
        crate::disk_copy::copy_disk(&from.join(name), &target, &mut || {
            Err(Error::InvalidInput(NEEDS_CLONES.into()))
        })?;
        File::open(target)?.sync_all()?;
    }
    Ok(())
}

impl Running {
    async fn native(&mut self, command: &str) -> Result<()> {
        let exchange = async {
            let mut stream = UnixStream::connect(self.socket.with_file_name("machine.sock"))
                .await
                .map_err(|e| {
                    Error::Memory(format!(
                        "macOS worker control unavailable ({e}); check the worker version"
                    ))
                })?;
            // Cancellation after writing a pause leaves the VM recoverable
            // via idempotent resume, never via the kill-on-drop RPC guard.
            if command == "pause" {
                self.paused = true;
            }
            stream.write_all(format!("{command}\n").as_bytes()).await?;
            let mut reply = String::new();
            BufReader::new(stream).read_line(&mut reply).await?;
            match reply.as_str() {
                "ok\n" => Ok(()),
                _ if reply.starts_with("error ") => {
                    let detail = reply[6..].trim_end().to_string();
                    Err(if command == "check" {
                        Error::InvalidInput(detail)
                    } else {
                        Error::Memory(detail)
                    })
                }
                _ => Err(Error::OutcomeUnknown(
                    "macOS worker did not acknowledge the command".into(),
                )),
            }
        };
        tokio::time::timeout(CONTROL_TIMEOUT, exchange)
            .await
            .map_err(|_| {
                Error::OutcomeUnknown("macOS worker did not answer; retry resume".into())
            })?
    }

    pub(super) async fn pause_native(&mut self) -> Result<()> {
        let result = self.native("pause").await;
        if result.is_ok() {
            self.agent.take();
        } else if matches!(result, Err(Error::Memory(_))) {
            self.paused = false;
        }
        result
    }

    pub(super) async fn resume_native(&mut self) -> Result<()> {
        if self.paused {
            self.native("resume").await?;
            // VZ is running now, even if the clock request gets cancelled.
            self.paused = false;
            self.agent.take();
        }
        self.reconnect_native().await
    }

    pub(super) async fn reconnect_native(&mut self) -> Result<()> {
        // A stale or interrupted vsock must not terminate a resumed guest.
        // Only publish the fresh session after the clock reply and its ACK.
        let stream = tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            send(&mut stream, &super::clock_request()?).await?;
            let reply = receive::<_, Response>(&mut stream).await?;
            stream.write_u8(1).await?;
            super::clock_reply(reply)?;
            Ok::<_, Error>(stream)
        })
        .await
        .map_err(|_| {
            Error::Boot("the resumed macOS agent did not answer; retry resume".into())
        })??;
        self.agent = Some(stream);
        Ok(())
    }
}

impl Sandbox {
    pub(super) fn native_vm(&mut self) -> Result<&mut Running> {
        self.available()?;
        match &mut self.phase {
            Phase::Running(vm) if !vm.tainted => Ok(vm),
            _ => Err(Error::NotRunning),
        }
    }

    pub(super) async fn hibernate_native(&mut self) -> Result<()> {
        self.native_vm()?.native("check").await?;
        if !self.inner.clones() {
            return Err(Error::InvalidInput(NEEDS_CLONES.into()));
        }
        let memory = self.directory.join(MEMORY_DIR);
        if memory.try_exists()? {
            self.cleanup_native_saves()?;
        }
        let staging = tempfile::Builder::new()
            .prefix(SAVING)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.directory)?;
        let claim = self
            .inner
            .disk
            .claim(u64::from(self.config().memory_mib) << 20)?;
        claim.writing_into(staging.path());
        let was_paused = self.is_paused();
        if !was_paused {
            self.pause().await?;
        }
        let saved = self.save_native(staging.path(), &memory).await;
        drop(claim);
        if let Err(error) = &saved
            && self.manifest.memory.is_none()
        {
            drop(staging);
            if !was_paused && let Err(resume) = self.resume().await {
                return Err(Error::Memory(format!(
                    "{error}; resume failed too: {resume}"
                )));
            }
            return saved;
        }
        // No yield between publishing the manifest and requesting termination.
        // The paused original is expendable only after that commit.
        if let Phase::Running(vm) = &mut self.phase {
            vm.egress.hibernating();
            vm.tainted = true;
            vm.owner.take(); // EOF asks the worker to stop the paused VZ machine.
            match tokio::time::timeout(Duration::from_secs(10), vm.wait()).await {
                Ok(status) => {
                    status?;
                }
                Err(_) => {
                    vm.request_kill();
                    vm.wait().await?;
                }
            }
        }
        self.end_run();
        saved
    }

    async fn save_native(&mut self, staging: &Path, memory: &Path) -> Result<()> {
        let name = staging.file_name().unwrap().to_string_lossy();
        self.native_vm()?.native(&format!("save {name}")).await?;
        let state = File::open(staging.join("state.vzvmsave"))?;
        if state.metadata()?.len() == 0 {
            return Err(Error::Memory("empty macOS machine state".into()));
        }
        state.sync_all()?;
        clone_storage(&self.directory, staging)?;
        File::open(staging)?.sync_all()?;
        fs::rename(staging, memory)?;
        let mut next = self.manifest.clone();
        next.version = MACOS_SAVED;
        next.memory = Some(SavedMemory {
            directory: memory.to_owned(),
            fork: false,
            origin: None,
            transferred: false,
        });
        let publish = || -> Result<()> {
            File::open(&self.directory)?.sync_all()?;
            persist_manifest(&self.directory, &next)
        };
        if let Err(error) = publish() {
            let _ = fs::remove_dir_all(memory);
            return Err(error);
        }
        self.manifest = next;
        // rename is the commit point. Never roll back a published save or
        // resume the source on a post-rename directory sync failure.
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub(super) fn reset_native_storage(&self) -> Result<()> {
        let memory = self.directory.join(MEMORY_DIR);
        let staging = tempfile::Builder::new()
            .prefix(RESTORING)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.directory)?;
        clone_storage(&memory, staging.path())?;
        for name in STORAGE {
            fs::rename(staging.path().join(name), self.directory.join(name))?;
        }
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    // The caller holds disk.lock and has validated the manifest. A crash
    // before publication or after consumption can strand a whole machine.
    pub(crate) fn cleanup_native_saves(&self) -> Result<()> {
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let staged = name
                .to_str()
                .is_some_and(|name| name.starts_with(SAVING) || name.starts_with(RESTORING));
            let orphan = name == MEMORY_DIR && self.manifest.memory.is_none();
            if (orphan || staged) && entry.file_type()?.is_dir() {
                if orphan {
                    // Ensure the manifest that no longer references this save
                    // is durable before removing its last recovery files.
                    sync_directory(&self.directory)?;
                }
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    pub(super) fn consume_native(&mut self) -> Result<()> {
        self.consume_native_with(sync_directory)
    }

    fn consume_native_with(&mut self, sync: fn(&Path) -> std::io::Result<()>) -> Result<()> {
        let mut next = self.manifest.clone();
        next.memory = None;
        next.version = next.disk.manifest_version();
        next.clean = false;
        persist_manifest(&self.directory, &next)?;
        self.manifest = next;
        // The rename committed this transition. A directory sync failure
        // defers reclamation until adoption or the next save. Reporting a
        // failed restore here would leave a live VM outside daemon accounting.
        if sync(&self.directory).is_ok() {
            let _ = fs::remove_dir_all(self.directory.join(MEMORY_DIR));
        }
        Ok(())
    }

    pub(super) async fn restore_native(
        &mut self,
        reservation: Option<crate::Reservation>,
    ) -> Result<()> {
        self.restore_native_with(reservation, sync_directory).await
    }

    async fn restore_native_with(
        &mut self,
        reservation: Option<crate::Reservation>,
        sync: fn(&Path) -> std::io::Result<()>,
    ) -> Result<()> {
        self.memory_supported("restoring")?;
        self.restore_error = None;
        if self.state()? == State::Running {
            if !matches!(&self.phase, Phase::Running(vm) if vm.tainted) {
                return Err(Error::Busy);
            }
            self.force_stop().await?;
        }
        let memory = self.directory.join(MEMORY_DIR);
        if !memory.join("state.vzvmsave").is_file() || !self.directory.join("identifier").is_file()
        {
            return Err(Error::Memory(
                "missing saved macOS state or machine identifier".into(),
            ));
        }
        let result = self
            .boot_with(reservation, None, None)
            .await
            .and_then(|()| {
                if self.state()? != State::Running {
                    return Err(Error::Boot(
                        "the restored macOS worker exited during startup".into(),
                    ));
                }
                self.consume_native_with(sync)
            });
        if let Err(error) = &result {
            self.restore_error = Some(error.to_string());
            if self.manifest.memory.is_some() && self.state()? == State::Running {
                self.force_stop().await?;
            }
        }
        result
    }
}

fn sync_directory(directory: &Path) -> std::io::Result<()> {
    File::open(directory)?.sync_all()
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests;

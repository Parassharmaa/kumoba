mod macos;
use crate::{
    BootFailure, Command, Error, ExecOutput, ExecSummary, GuestPath, Network, Result, SandboxId,
    State, StopOutcome, Termination,
    runtime::{Inner, Manifest, Reservation, Snapshot, save_manifest},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use kumoba_protocol::{Request, Response, VERSION, WorkerConfig, receive, send};
use std::{
    fs::File,
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::UnixStream,
    process::{ChildStdin, ChildStdout},
    sync::{oneshot, watch},
};

const MACOS_BOOT_TIMEOUT: Duration = Duration::from_secs(300);
const OUTDATED_MACOS_AGENT: &str = "this macOS sandbox's guest agent is from another kumoba release; run `kumobad macos-image` to update the image, then create the sandbox again";
const MACOS_STOP_TIMEOUT: Duration = Duration::from_secs(90);
const VM_LIMIT_EXIT: i32 = 75;
const NO_PROXY: &str = "localhost,127.0.0.1,::1,0.0.0.0,sandbox";
const CONTROL_TIMEOUT: Duration = Duration::from_mins(15);
pub(crate) const MEMORY_DIR: &str = "memory";

pub type Tunnel = UnixStream;

pub struct Export {
    info: crate::ArchiveInfo,
    length: u64,
    receiver: tokio::sync::mpsc::Receiver<std::io::Result<bytes::Bytes>>,
}

impl Export {
    #[must_use]
    pub fn info(&self) -> &crate::ArchiveInfo {
        &self.info
    }
    #[must_use]
    pub fn len(&self) -> u64 {
        self.length
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub async fn next(&mut self) -> Option<std::io::Result<bytes::Bytes>> {
        self.receiver.recv().await
    }
}

pub struct Sandbox {
    inner: Arc<Inner>,
    directory: PathBuf,
    pub(crate) manifest: Manifest,
    committed_manifest: Arc<std::sync::Mutex<Option<Manifest>>>,
    lock: File,
    phase: Phase,
    copying: Arc<AtomicBool>,
    bindings: crate::secrets::LiveBindings,
    routes: Arc<crate::RouteTable>,
    last_exit: Option<crate::VmExit>,
    restore_error: Option<String>,
}
enum Phase {
    Stopped,
    Running(Box<Running>),
    Deleted,
}
#[allow(clippy::struct_excessive_bools)]
struct Running {
    producer: Option<crate::transfer::Producer>,
    owner: Option<ChildStdin>,
    control: Option<Lines<BufReader<ChildStdout>>>,
    paused: bool,
    socket: PathBuf,
    agent: Option<UnixStream>,
    kill: Option<oneshot::Sender<()>>,
    exit: watch::Receiver<Option<crate::VmExit>>,
    tainted: bool,
    desktop_available: bool,
    desktop_startup_timeout: bool,
    shell_available: bool,
    upload_available: bool,
    os: String,
    desktop: Option<crate::DesktopInfo>,
    egress: crate::egress::PolicySwitch,
    untrusted: Option<String>,
    slot: Arc<std::sync::Mutex<Option<crate::admission::Slot>>>,
}
impl Running {
    fn slot_need(&self) -> Option<crate::admission::Need> {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(crate::admission::Slot::need)
    }
    fn take_slot(&mut self) -> Option<crate::admission::Slot> {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
    fn request_kill(&mut self) {
        self.tainted = true;
        if let Some(kill) = self.kill.take() {
            let _ = kill.send(());
        }
    }
    async fn wait(&mut self) -> Result<ExitStatus> {
        loop {
            if let Some(exit) = self.exit.borrow().clone() {
                return exit.status.map_err(Error::OutcomeUnknown);
            }
            self.exit.changed().await.map_err(|_| {
                Error::OutcomeUnknown("worker supervisor ended without exit status".into())
            })?;
        }
    }
    async fn exec<O, E>(
        &mut self,
        request: Request,
        timeout: Duration,
        output_limit: usize,
        stdout: &mut O,
        stderr: &mut E,
        progress: &mut crate::execution::Progress,
    ) -> Result<(Termination, bool)>
    where
        O: tokio::io::AsyncWrite + Unpin + Send,
        E: tokio::io::AsyncWrite + Unpin + Send,
    {
        let mut guard = CancelGuard {
            vm: self,
            armed: true,
        };
        let mut exit = guard.vm.exit.clone();
        let stream = guard.vm.agent.as_mut().ok_or(Error::NotRunning)?;
        let result = tokio::time::timeout(timeout, async {
            tokio::select! {
                result = crate::execution::drive(stream, request, output_limit, stdout, stderr, progress) => result,
                () = async {
                    loop {
                        if exit.borrow().is_some() { break; }
                        if exit.changed().await.is_err() { break; }
                    }
                } => Err(Error::OutcomeUnknown("worker exited during execution".into())),
            }
        })
        .await;
        if matches!(result, Ok(Ok(_) | Err(Error::Guest(_)))) {
            guard.armed = false;
        }
        result.unwrap_or(Ok((Termination::TimedOut, true)))
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.owner.take();
        self.request_kill();
    }
}
struct CancelGuard<'a> {
    vm: &'a mut Running,
    armed: bool,
}
impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.vm.request_kill();
        }
    }
}
struct ReturnSlotGuard {
    dest: Arc<std::sync::Mutex<Option<crate::admission::Slot>>>,
    slot: Option<crate::admission::Slot>,
}
impl Drop for ReturnSlotGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            *self
                .dest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(slot);
        }
    }
}

pub(crate) struct CopyGuard(Arc<AtomicBool>);
impl Drop for CopyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Sandbox {
    pub(crate) fn new(
        inner: Arc<Inner>,
        directory: PathBuf,
        manifest: Manifest,
        lock: File,
    ) -> Self {
        let bindings = crate::secrets::LiveBindings::new(manifest.config.secrets.clone());
        Self {
            inner,
            directory,
            manifest,
            committed_manifest: Arc::new(std::sync::Mutex::new(None)),
            bindings,
            routes: Arc::new(crate::RouteTable::default()),
            lock,
            phase: Phase::Stopped,
            copying: Arc::new(AtomicBool::new(false)),
            last_exit: None,
            restore_error: None,
        }
    }
    #[must_use]
    pub fn egress_routes(&self) -> &crate::RouteTable {
        &self.routes
    }
    #[must_use]
    pub fn route_credentials_status(&self) -> Option<crate::RouteCredentialsStatus> {
        self.routes.credentials_status()
    }
    /// Replaces this sandbox's in-memory egress proxy route table, revoking open tunnels whose
    /// effective route changed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Deleted`] if the sandbox has been deleted or [`Error::Busy`] during a
    /// lifecycle transition.
    pub fn set_egress_routes(&mut self, routes: crate::RouteTable) -> Result<usize> {
        self.available()?;
        let live = match (self.state()?, &self.phase) {
            (State::Stopped, _) => None,
            (State::Running, Phase::Running(vm)) => Some(vm.egress.clone()),
            _ => return Err(Error::Busy),
        };
        let routes = Arc::new(routes);
        self.routes = Arc::clone(&routes);
        Ok(live.map_or(0, |live| live.set_routes(routes)))
    }
    pub(crate) fn init_egress_routes(&mut self, routes: crate::RouteTable) {
        self.routes = Arc::new(routes);
    }
    #[must_use]
    pub fn id(&self) -> SandboxId {
        self.manifest.id
    }
    #[must_use]
    pub fn config(&self) -> &crate::SandboxConfig {
        &self.manifest.config
    }
    #[must_use]
    pub fn checkpoint_id(&self) -> Option<crate::CheckpointId> {
        if let Some(manifest) = self
            .committed_manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return manifest.checkpoint_id;
        }
        self.manifest.checkpoint_id
    }

    fn sync_manifest(&mut self) {
        if let Some(manifest) = self
            .committed_manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            self.manifest = manifest;
        }
    }

    pub(crate) fn ensure_reset_settled(&mut self) -> Result<()> {
        self.sync_manifest();
        let intent_path = self.directory.join(crate::runtime::RESET_INTENT_FILE);
        if !intent_path.try_exists()? {
            return Ok(());
        }
        let intent: crate::runtime::ResetIntent =
            serde_json::from_slice(&std::fs::read(&intent_path)?)?;
        let old_ckpt_id = self.manifest.checkpoint_id;
        let new_ckpt_id = intent.next_manifest.checkpoint_id;
        if old_ckpt_id != new_ckpt_id
            && let Some(cid) = new_ckpt_id
        {
            self.inner
                .checkpoints
                .register_sandbox(cid, self.manifest.id)?;
        }
        let result = crate::runtime::recover_reset_intent(&self.directory);
        // If `save_manifest` + intent removal already committed before a late directory-sync
        // error, publish the committed manifest immediately so `self.manifest` never stays stale.
        if result.is_ok() || !intent_path.try_exists().unwrap_or(true) {
            self.manifest = intent.next_manifest;
            if old_ckpt_id != new_ckpt_id
                && let Some(old) = old_ckpt_id
            {
                self.inner
                    .checkpoints
                    .unregister_sandbox(old, self.manifest.id);
            }
        }
        result
    }
    /// Returns the current lifecycle [`State`] of the sandbox, refreshing exit status if running.
    ///
    /// # Errors
    ///
    /// This method currently never returns an error, but returns [`Result`] for forward compatibility.
    pub fn state(&mut self) -> Result<State> {
        if let Phase::Running(vm) = &self.phase
            && matches!(&*vm.exit.borrow(), Some(exit) if exit.status.is_ok())
        {
            self.end_run();
        }
        Ok(match self.phase {
            Phase::Stopped => State::Stopped,
            Phase::Running(_) => State::Running,
            Phase::Deleted => State::Deleted,
        })
    }
    fn end_run(&mut self) {
        if let Phase::Running(vm) = &self.phase
            && let Some(exit) = vm.exit.borrow().clone()
        {
            self.last_exit = Some(exit);
        }
        self.phase = Phase::Stopped;
    }
    pub fn take_exit(&mut self) -> Option<crate::VmExit> {
        self.last_exit.take()
    }
    /// Returns the allocated disk usage in bytes for this sandbox's state directory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if traversing the sandbox directory fails.
    pub fn disk_bytes(&self) -> Result<u64> {
        if matches!(self.phase, Phase::Deleted) {
            return Ok(0);
        }
        Ok(crate::disk_space::directory_bytes(&self.directory)?)
    }
    #[must_use]
    pub fn worker_log_modified(&self) -> Option<std::time::SystemTime> {
        std::fs::metadata(self.directory.join("worker.log"))
            .and_then(|metadata| metadata.modified())
            .ok()
    }
    pub(crate) fn available(&self) -> Result<()> {
        if matches!(self.phase, Phase::Deleted) {
            return Err(Error::Deleted);
        }
        if self.copying.load(Ordering::Acquire) {
            return Err(Error::Busy);
        }
        Ok(())
    }
    /// Starts (or resumes from hibernation) the sandbox VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is deleted or busy, validation or admission fails,
    /// or the worker fails to boot or reach readiness.
    pub async fn start(&mut self) -> Result<()> {
        self.boot(None, None).await
    }
    /// Starts the sandbox VM using a previously acquired [`Reservation`].
    ///
    /// # Errors
    ///
    /// Returns an error if the reservation does not match this runtime or sandbox, or if
    /// booting fails.
    pub async fn start_reserved(&mut self, reservation: Reservation) -> Result<()> {
        self.boot(Some(reservation), None).await
    }
    #[must_use]
    pub fn is_paused(&self) -> bool {
        matches!(&self.phase, Phase::Running(vm) if vm.paused && !vm.tainted)
    }
    /// A native VM can be running while its agent still needs to reconnect
    /// after a cancelled or failed clock exchange.
    #[must_use]
    pub fn needs_resume(&self) -> bool {
        self.is_paused()
            || matches!(&self.phase, Phase::Running(vm)
            if !vm.tainted && vm.os == "macos" && vm.agent.is_none())
    }
    #[must_use]
    pub fn is_hibernated(&self) -> bool {
        if !matches!(self.phase, Phase::Stopped) {
            return false;
        }
        if let Some(manifest) = self
            .committed_manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return manifest.memory.is_some();
        }
        let intent_path = self.directory.join(crate::runtime::RESET_INTENT_FILE);
        if intent_path.try_exists().unwrap_or(false) {
            return std::fs::read(&intent_path)
                .ok()
                .and_then(|bytes| {
                    serde_json::from_slice::<crate::runtime::ResetIntent>(&bytes).ok()
                })
                .is_some_and(|intent| intent.next_manifest.memory.is_some());
        }
        self.manifest.memory.is_some()
    }
    pub fn take_restore_error(&mut self) -> Option<String> {
        self.restore_error.take()
    }
    pub(crate) async fn boot(
        &mut self,
        reservation: Option<Reservation>,
        expected: Option<&crate::transfer::Producer>,
    ) -> Result<()> {
        // Check availability BEFORE settling any reset so a concurrent in-flight reset
        // (e.g. a dropped reset future still executing its blocking commit) cannot race.
        self.available()?;
        // Finish any committed-but-unsettled reset before booting so old RAM
        // can never be restored onto a replaced disk.
        self.ensure_reset_settled()?;
        // Native saves need neither libkrun nor its preparation handshake.
        if self.manifest.version == crate::runtime::MACOS_SAVED {
            return self.restore_native(reservation).await;
        }
        let Some(memory) = self.manifest.memory.clone() else {
            return self.boot_with(reservation, None, None, None).await;
        };
        self.memory_supported("restoring")?;
        self.check_checkpoint_mounts()?;
        if memory.transferred {
            let origin = memory.origin.clone().ok_or(Error::Integrity)?;
            let config = self.inner.config.clone();
            let directory = memory.directory.clone();
            let shape = self.config().clone();
            let verified = tokio::task::spawn_blocking(move || {
                let stamp = crate::transfer::Producer::stamp(&config)?;
                origin.verify(stamp.profile(&config)?, &directory, &shape)?;
                Ok::<_, Error>(stamp)
            })
            .await??;
            return self
                .restore_transferred(reservation, memory.directory, &verified, save_manifest)
                .await;
        }
        let mut local_verified: Option<crate::transfer::Producer> = None;
        if let Some(ckpt_id) = memory.checkpoint_id
            && let Some(origin) = memory.origin.clone()
        {
            let inner = self.inner.clone();
            let directory = memory.directory.clone();
            let shape = self.config().clone();
            local_verified = Some(
                tokio::task::spawn_blocking(move || {
                    if let Ok((ckpt, _guard)) = inner.checkpoints.acquire_ref(&ckpt_id.to_string())
                        && let Some(stamp) =
                            inner.checkpoints.verify_origin(&inner.config, &ckpt)?
                    {
                        return Ok::<_, Error>(stamp);
                    }
                    let stamp = crate::transfer::Producer::stamp(&inner.config)?;
                    origin.verify(stamp.profile(&inner.config)?, &directory, &shape)?;
                    Ok::<_, Error>(stamp)
                })
                .await??,
            );
        }
        let restored = self
            .boot_with(
                reservation,
                Some(memory.directory.clone()),
                memory.checkpoint_id,
                expected.or(local_verified.as_ref()),
            )
            .await;
        if self.manifest.memory.is_some() {
            return restored;
        }
        if !memory.fork && memory.directory == self.directory.join(MEMORY_DIR) {
            let _ = std::fs::remove_dir_all(&memory.directory);
        }
        if let Err(error) = restored {
            self.restore_error = Some(error.to_string());
            let _ = std::fs::copy(
                self.directory.join("worker.log"),
                self.directory.join("worker-restore.log"),
            );
            // A committed ARM VM may already have changed the disk. Replaying
            // RAM or returning a cold boot as a successful fork is unsafe.
            if cfg!(target_arch = "aarch64") {
                return Err(Error::Memory(format!(
                    "the VM failed after committing the restore. Saved memory cannot be replayed safely. Start again to boot from disk. {error}"
                )));
            }
            // A cold boot would lose the mounted guest's state and could
            // leave a fork looking successful without its copied processes.
            if memory.fork || !self.config().mounts.is_empty() {
                return Err(error);
            }
            return self.boot_with(None, None, None, None).await;
        }
        let refreshed = match self.set_guest_clock().await {
            Ok(()) if memory.fork => self.new_identity().await,
            result => result,
        };
        if let Err(error) = refreshed {
            self.force_stop().await?;
            return Err(error);
        }
        Ok(())
    }
    async fn restore_transferred(
        &mut self,
        reservation: Option<Reservation>,
        directory: PathBuf,
        verified: &crate::transfer::Producer,
        save: fn(&std::path::Path, &Manifest) -> Result<()>,
    ) -> Result<()> {
        let result = async {
            self.boot_with(reservation, Some(directory), None, Some(verified))
                .await?;
            self.set_guest_clock().await?;
            self.discard_with(save)
        }
        .await;
        if let Err(error) = result {
            self.restore_error = Some(error.to_string());
            // The pre-restore manifest remains authoritative. Don't call force_stop:
            // it persists a dirty manifest and can fail before we roll the disk back.
            if let Phase::Running(vm) = &mut self.phase {
                vm.request_kill();
                vm.wait().await?;
            }
            self.end_run();
            crate::transfer::rollback(&self.directory, self.manifest.disk)?;
            return Err(error);
        }
        Ok(())
    }

    fn discard_memory(&mut self) -> Result<()> {
        if self.manifest.version == crate::runtime::MACOS_SAVED {
            self.reset_native_storage()?;
            return self.consume_native();
        }
        self.discard_with(save_manifest)
    }

    fn discard_with(
        &mut self,
        save: impl FnOnce(&std::path::Path, &Manifest) -> Result<()>,
    ) -> Result<()> {
        let Some(memory) = &self.manifest.memory else {
            return Ok(());
        };
        let remove = !memory.fork && memory.directory == self.directory.join(MEMORY_DIR);
        let next = Manifest {
            memory: None,
            clean: self.manifest.clean && !matches!(self.phase, Phase::Running(_)),
            ..self.manifest.clone()
        };
        if memory.transferred && remove {
            // A directory sync can fail *after* the atomic manifest replacement.
            // Keep the old inode available without allocating another file on
            // the error path, even if the filesystem is completely full.
            let original = self.directory.join("manifest.json");
            let hold = tempfile::tempdir_in(&memory.directory)?;
            let previous = hold.path().join("previous");
            std::fs::hard_link(&original, &previous)?;
            if let Err(error) = save(&self.directory, &next) {
                std::fs::rename(previous, original)?;
                File::open(&self.directory)?.sync_all()?;
                return Err(error);
            }
        } else {
            save(&self.directory, &next)?;
        }
        self.manifest = next;
        if remove {
            let _ = std::fs::remove_dir_all(self.directory.join(MEMORY_DIR));
        }
        Ok(())
    }
    async fn new_identity(&mut self) -> Result<()> {
        let mut entropy = [0u8; 64];
        std::io::Read::read_exact(&mut File::open("/dev/urandom")?, &mut entropy)?;
        match self
            .rpc(
                Request::NewIdentity {
                    entropy: STANDARD.encode(entropy),
                },
                Duration::from_secs(10),
            )
            .await?
        {
            Response::Ok => Ok(()),
            Response::Error(e) => Err(Error::Boot(format!(
                "could not give the forked sandbox its own identity: {e}"
            ))),
            _ => Err(Error::Protocol("unexpected identity response".into())),
        }
    }
    /// Checks whether this sandbox can be forked on the current host.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if forking is unsupported for this sandbox or host.
    pub fn check_fork_support(&self) -> Result<()> {
        if crate::runtime::is_machine(&self.directory) {
            return Err(Error::InvalidInput("forking macOS sandboxes is unsupported: kumoba cannot safely duplicate a Mac identity".into()));
        }
        self.check_checkpoint_mounts()?;
        self.memory_supported("forking")
    }

    fn check_checkpoint_mounts(&self) -> Result<()> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && !self.config().mounts.is_empty()
        {
            return Err(Error::InvalidInput(
                "checkpointing host folders requires x86_64 Linux".into(),
            ));
        }
        Ok(())
    }

    fn memory_supported(&self, operation: &str) -> Result<()> {
        if crate::runtime::is_machine(&self.directory) {
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                return Ok(());
            }
            return Err(Error::InvalidInput(format!(
                "{operation} macOS sandboxes needs an Apple silicon Mac"
            )));
        }
        Ok(())
    }
    async fn control(&mut self, command: &str) -> Result<()> {
        self.available()?;
        self.state()?;
        let Phase::Running(vm) = &mut self.phase else {
            return Err(Error::NotRunning);
        };
        if vm.tainted {
            return Err(Error::NotRunning);
        }
        let mut guard = CancelGuard { vm, armed: true };
        let reply = tokio::time::timeout(CONTROL_TIMEOUT, async {
            let owner = guard
                .vm
                .owner
                .as_mut()
                .ok_or_else(|| std::io::Error::other("worker pipe closed"))?;
            owner.write_all(format!("{command}\n").as_bytes()).await?;
            owner.flush().await?;
            let control = guard
                .vm
                .control
                .as_mut()
                .ok_or_else(|| std::io::Error::other("worker pipe closed"))?;
            control
                .next_line()
                .await?
                .ok_or_else(|| std::io::Error::other("the worker exited"))
        })
        .await
        .map_err(|_| Error::OutcomeUnknown("the worker did not answer; VM terminated".into()))?
        .map_err(|e| Error::OutcomeUnknown(e.to_string()))?;
        guard.armed = false;
        match reply.strip_prefix("error ") {
            None if reply == "ok" => Ok(()),
            Some(message) => Err(Error::Memory(message.to_string())),
            None => Err(Error::Protocol(format!(
                "unexpected worker reply {reply:?}"
            ))),
        }
    }
    /// Pauses execution of a running sandbox VM.
    ///
    /// # Errors
    ///
    /// Returns an error if pausing is unsupported, the sandbox is not running, or the worker
    /// control command fails.
    pub async fn pause(&mut self) -> Result<()> {
        self.memory_supported("pausing")?;
        if self.state()? != State::Running {
            return Err(Error::NotRunning);
        }
        if self.is_paused() {
            return Ok(());
        }
        if crate::runtime::is_machine(&self.directory) {
            return self.native_vm()?.pause_native().await;
        }
        self.control("pause").await?;
        if let Phase::Running(vm) = &mut self.phase {
            vm.paused = true;
        }
        Ok(())
    }
    /// Resumes a paused or hibernated sandbox VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is not paused/hibernated, booting/resuming fails,
    /// or synchronizing the guest clock fails.
    pub async fn resume(&mut self) -> Result<()> {
        if self.is_hibernated() || self.manifest.version == crate::runtime::MACOS_SAVED {
            return self.boot(None, None).await;
        }
        if self.state()? != State::Running {
            return Err(Error::NotRunning);
        }
        if !self.needs_resume() {
            return Ok(());
        }
        if crate::runtime::is_machine(&self.directory) {
            return self.native_vm()?.resume_native().await;
        }
        self.control("resume").await?;
        if let Phase::Running(vm) = &mut self.phase {
            vm.paused = false;
        }
        self.set_guest_clock().await
    }
    /// Checkpoints memory to disk and stops the running sandbox VM.
    ///
    /// # Errors
    ///
    /// Returns an error if hibernation is unsupported, the sandbox is not running,
    /// checkpointing fails, or saving the manifest fails.
    pub async fn hibernate(&mut self) -> Result<()> {
        self.memory_supported("hibernating")?;
        self.check_checkpoint_mounts()?;
        if self.state()? != State::Running {
            return Err(Error::NotRunning);
        }
        if crate::runtime::is_machine(&self.directory) {
            return self.hibernate_native().await;
        }
        let directory = self.directory.join(MEMORY_DIR);
        if directory.exists() {
            std::fs::remove_dir_all(&directory)?;
        }
        let producer = self.producer().ok();
        self.checkpoint(&directory).await?;
        if let Phase::Running(vm) = &mut self.phase {
            vm.egress.hibernating();
            vm.request_kill();
            let _ = vm.wait().await;
        }
        self.end_run();
        self.manifest.clean = true;
        let config = self.inner.config.clone();
        let path = directory.clone();
        let origin = tokio::task::spawn_blocking(move || {
            crate::transfer::Origin::capture(
                producer.ok_or(Error::Integrity)?.profile(&config)?,
                &path,
            )
        })
        .await
        .ok()
        .and_then(Result::ok);
        self.manifest.memory = Some(crate::runtime::SavedMemory {
            directory,
            fork: false,
            origin,
            transferred: false,
            checkpoint_id: None,
        });
        save_manifest(&self.directory, &self.manifest)?;
        Ok(())
    }
    pub(crate) fn fork_mounts(
        &self,
        runtime: &Arc<Inner>,
    ) -> Result<Vec<kumoba_protocol::MountIdentity>> {
        if !self.config().mounts.is_empty() && !Arc::ptr_eq(&self.inner, runtime) {
            return Err(Error::InvalidInput(
                "cannot transfer host mounts to another runtime".into(),
            ));
        }
        Ok(self.manifest.mount_ids.clone())
    }

    pub(crate) async fn checkpoint(&mut self, directory: &std::path::Path) -> Result<()> {
        self.checkpoint_with_verb(directory, "snapshot").await
    }

    pub(crate) async fn checkpoint_ephemeral(&mut self, directory: &std::path::Path) -> Result<()> {
        self.checkpoint_with_verb(directory, "snapshot-nosync")
            .await
    }

    async fn checkpoint_with_verb(
        &mut self,
        directory: &std::path::Path,
        verb: &str,
    ) -> Result<()> {
        let command = directory
            .to_str()
            .filter(|path| !path.contains('\n'))
            .ok_or_else(|| Error::InvalidInput("unusable memory snapshot path".into()))?;
        // The synchronous VMM operation restores the previous run state on error.
        if let Err(error) = self.control(&format!("{verb} {command}")).await {
            let _ = std::fs::remove_dir_all(directory);
            return Err(error);
        }
        if let Phase::Running(vm) = &mut self.phase {
            vm.paused = true;
        }
        Ok(())
    }
    pub(crate) fn producer(&self) -> Result<crate::transfer::Producer> {
        let Phase::Running(vm) = &self.phase else {
            return Err(Error::NotRunning);
        };
        vm.producer
            .clone()
            .ok_or_else(|| Error::Memory("missing worker or library identity at boot".into()))
    }
    pub(crate) fn hold_disk(&self) -> Result<(CopyGuard, File)> {
        self.available()?;
        let lock = self.lock.try_clone()?;
        self.copying.store(true, Ordering::Release);
        Ok((CopyGuard(self.copying.clone()), lock))
    }
    pub(crate) fn disk_files(&self) -> (crate::runtime::Disk, PathBuf) {
        (self.manifest.disk, self.directory.clone())
    }
    fn worker_process(&self) -> Result<tokio::process::Command> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(self.directory.join("worker.log"))?;
        let mut process = tokio::process::Command::new(&self.inner.config.worker);
        process
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .process_group(0)
            .kill_on_drop(true);
        let fd = self.lock.as_raw_fd();
        #[cfg(target_os = "macos")]
        process.env(
            "DYLD_FALLBACK_LIBRARY_PATH",
            self.inner.config.firmware.parent().unwrap(),
        );
        #[cfg(target_os = "linux")]
        process.env(
            "LD_LIBRARY_PATH",
            self.inner.config.firmware.parent().unwrap(),
        );
        // SAFETY: `pre_exec` runs after `fork` before `exec` and only calls async-signal-safe `fcntl` on the inherited lock fd.
        unsafe {
            process.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(process)
    }

    // The receiver runs the real restore path on disposable disk files, up to
    // (but excluding) device resume and guest execution. Readiness alone only
    // says the worker loaded its configuration. Never send COMMIT_RESTORE here.
    pub(crate) async fn validate_move(&self, scratch: &std::path::Path) -> Result<()> {
        let sockets = tempfile::tempdir()?;
        let (disk, disk_format) = self.manifest.disk.worker(scratch);
        let worker = WorkerConfig {
            version: VERSION,
            firmware: self.inner.config.firmware.clone(),
            disk,
            socket: sockets.path().join("agent.sock"),
            egress_socket: Some(sockets.path().join("egress.sock")),
            console: "/dev/null".into(),
            vcpus: self.config().vcpus,
            memory_mib: self.config().memory_mib,
            lock_fd: self.lock.as_raw_fd(),
            mounts: Vec::new(),
            mount_ids: Vec::new(),
            machine: None,
            disk_format,
            restore: Some(self.directory.join(MEMORY_DIR)),
        };
        let mut child = self.worker_process()?.spawn()?;
        let mut owner = child.stdin.take().unwrap();
        let mut control = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut config = serde_json::to_vec(&worker)?;
        config.push(b'\n');
        let accepted = tokio::time::timeout(self.inner.config.boot_timeout, async {
            owner
                .write_all(kumoba_protocol::PREPARE_RESTORE.as_bytes())
                .await?;
            owner.write_all(&config).await?;
            owner.flush().await?;
            if control.next_line().await?.as_deref() != Some(kumoba_protocol::RESTORE_READY) {
                return Ok::<_, std::io::Error>(false);
            }
            owner
                .write_all(kumoba_protocol::CHECK_RESTORE.as_bytes())
                .await?;
            owner.flush().await?;
            Ok(
                control.next_line().await?.as_deref() == Some(kumoba_protocol::RESTORE_VALID)
                    && child.wait().await?.success(),
            )
        })
        .await;
        if !matches!(accepted, Ok(Ok(true))) {
            let _ = child.kill().await;
            return Err(Error::BootFailed(BootFailure::with_log(
                "destination VMM rejected the checkpoint",
                self.directory.join("worker.log"),
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn boot_with(
        &mut self,
        reservation: Option<Reservation>,
        restore: Option<PathBuf>,
        checkpoint_id: Option<crate::CheckpointId>,
        expected: Option<&crate::transfer::Producer>,
    ) -> Result<()> {
        self.available()?;
        self.manifest.config.validate()?;
        if self.manifest.mount_ids != crate::mounts::identities(self.config(), &self.inner.config)?
        {
            return Err(Error::InvalidInput("host folder identity changed".into()));
        }
        self.inner.validate_secrets(&self.manifest.config)?;
        if self.state()? == State::Running {
            if matches!(&self.phase,Phase::Running(vm) if !vm.tainted) {
                return Ok(());
            }
            self.force_stop().await?;
        }
        let machine = crate::runtime::is_machine(&self.directory).then(|| self.directory.clone());
        if self.manifest.version == crate::runtime::MACOS_SAVED && machine.is_none() {
            return Err(Error::Memory("missing macOS machine configuration".into()));
        }
        if machine.is_some() && !self.manifest.config.mounts.is_empty() {
            return Err(Error::InvalidInput(
                "host mounts are not supported in macOS sandboxes yet".into(),
            ));
        }
        let slot = self.inner.slot(
            crate::admission::Need {
                memory_mib: self.manifest.config.memory_mib.into(),
                macos: machine.is_some(),
            },
            reservation,
        )?;
        let mmap_guard = checkpoint_id
            .map(|cid| self.inner.checkpoints.acquire_mmap(cid))
            .transpose()?;
        self.last_exit = None;
        let machine_vm = machine.is_some();
        let boot_timeout = if machine_vm {
            self.inner.config.boot_timeout.max(MACOS_BOOT_TIMEOUT)
        } else {
            self.inner.config.boot_timeout
        };
        let socket_dir = tempfile::Builder::new()
            .prefix("ks-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let socket = socket_dir.path().join("agent.sock");
        let egress_socket = socket_dir.path().join("egress.sock");
        let inspection = match (&self.inner.authority, &self.inner.config.secret_store) {
            (Some(authority), Some(store)) => Some(crate::secret_https::Inspection::new(
                authority.clone(),
                crate::secrets::SecretSession::new(store.clone(), self.bindings.clone()),
            )),
            _ => None,
        };
        let sink = self
            .inner
            .config
            .access_sink
            .as_ref()
            .map(|sink| sink.for_sandbox(self.id()));
        let mut broker = crate::egress::Broker::bind_with_routes(
            &egress_socket,
            self.manifest.config.network.policy(),
            self.routes.clone(),
            inspection,
            sink,
            self.inner.config.egress.clone(),
        )
        .await?;
        let (disk, disk_format) = self.manifest.disk.worker(&self.directory);
        if let kumoba_protocol::DiskFormat::Qcow2 { backing } = &disk_format
            && !self.manifest.clean
        {
            let (layer, base) = (disk.clone(), backing.clone());
            tokio::task::spawn_blocking(move || crate::layer::repair(&layer, &base)).await??;
        }
        let egress = broker.policy();
        let native_restore = self.manifest.version == crate::runtime::MACOS_SAVED;
        if native_restore {
            self.reset_native_storage()?;
        }
        let worker = WorkerConfig {
            version: VERSION,
            firmware: self.inner.config.firmware.clone(),
            disk,
            socket: socket.clone(),
            egress_socket: Some(egress_socket),
            console: "/dev/null".into(),
            vcpus: self.manifest.config.vcpus,
            memory_mib: self.manifest.config.memory_mib,
            lock_fd: self.lock.as_raw_fd(),
            mounts: self.manifest.config.mounts.clone(),
            mount_ids: self.manifest.mount_ids.clone(),
            // The native source is either the machine or its saved state.
            // Older workers cannot cold-boot the latter (no machine.json).
            // Reserve WorkerConfig.restore for libkrun's prepare/commit.
            machine: if native_restore {
                Some(self.directory.join(MEMORY_DIR))
            } else {
                machine
            },
            disk_format,
            restore,
        };
        let mut encoded = serde_json::to_vec(&worker)?;
        encoded.push(b'\n');
        let mut process = self.worker_process()?;
        let producer = crate::transfer::Producer::stamp(&self.inner.config).ok();
        if expected.is_some() && expected != producer.as_ref() {
            return Err(Error::Integrity);
        }
        let mut child = process.spawn()?;
        let mut owner = child.stdin.take().unwrap();
        let mut control = BufReader::new(child.stdout.take().unwrap()).lines();
        if worker.restore.is_some() {
            // The worker must load the libraries and resolve the restore API before
            // we consume the snapshot. It cannot start vCPUs until we commit below.
            let prepared = tokio::time::timeout(boot_timeout, async {
                owner
                    .write_all(kumoba_protocol::PREPARE_RESTORE.as_bytes())
                    .await?;
                owner.write_all(&encoded).await?;
                owner.flush().await?;
                control.next_line().await
            })
            .await;
            if !matches!(prepared, Ok(Ok(Some(ref line))) if line == kumoba_protocol::RESTORE_READY)
            {
                // The worker inherited disk.lock. Reap it before allowing
                // immediate adoption of the still-retryable checkpoint.
                let _ = child.start_kill();
                child.wait().await?;
                return Err(Error::BootFailed(BootFailure::with_log(
                    "worker could not prepare restore; saved memory retained",
                    self.directory.join("worker.log"),
                )));
            }
            // A package upgrade during preparation must not let a different
            // worker consume the checkpoint or execute a remote fork.
            if let Some(verified) = expected
                && let Err(error) = verified.check(&self.inner.config)
            {
                let _ = child.start_kill();
                child.wait().await?;
                return Err(error);
            }
            encoded = kumoba_protocol::COMMIT_RESTORE.as_bytes().to_vec();
        }
        // Only restore_native consumes a native save, after agent readiness,
        // clock synchronization and trust setup have succeeded.
        if self.manifest.memory.as_ref().is_some_and(|m| m.transferred) {
            // Keep the durable memory reference intact through the worker's
            // restore and guest initialization. Only then can we consume it.
            let inner = self.inner.clone();
            let (disk, directory) = self.disk_files();
            tokio::task::spawn_blocking(move || inner.backup(&directory, disk)).await??;
        } else if !native_restore {
            let memory = self.manifest.memory.take();
            let clean = self.manifest.clean;
            self.manifest.clean = false;
            if let Err(error) = save_manifest(&self.directory, &self.manifest) {
                self.manifest.memory = memory;
                self.manifest.clean = clean;
                return Err(error);
            }
        }
        let (kill, mut kill_rx) = oneshot::channel();
        let (exit_tx, exit) = watch::channel(None);
        let slot_holder = Arc::new(std::sync::Mutex::new(Some(slot)));
        let slot_for_task = slot_holder.clone();
        let inner = self.inner.clone();
        let id = self.id();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = broker.wait() => {
                    let _ = child.start_kill();
                    child.wait().await
                },
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            let at = std::time::SystemTime::now();
            let _ = broker.shutdown().await;
            drop(mmap_guard);
            let _ = slot_for_task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(socket_dir);
            let _ = exit_tx.send(Some(crate::VmExit {
                at,
                status: status.map_err(|e| e.to_string()),
            }));
            if let Some(sink) = &inner.config.exit_sink {
                sink.notify(id);
            }
            drop(inner);
        });
        self.phase = Phase::Running(Box::new(Running {
            producer,
            owner: Some(owner),
            control: Some(control),
            paused: false,
            socket,
            agent: None,
            kill: Some(kill),
            exit,
            tainted: false,
            desktop_available: false,
            desktop_startup_timeout: false,
            shell_available: false,
            upload_available: false,
            os: "linux".into(),
            desktop: None,
            egress,
            untrusted: None,
            slot: slot_holder,
        }));
        let Phase::Running(vm) = &mut self.phase else {
            unreachable!()
        };
        let mut guard = CancelGuard { vm, armed: true };
        let owner = guard.vm.owner.as_mut().unwrap();
        let sent = match owner.write_all(&encoded).await {
            Ok(()) => owner.flush().await,
            failed => failed,
        };
        if let Err(error) = sent
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error.into());
        }
        let ready = tokio::time::timeout(boot_timeout, async {
            let mut poll_delay = Duration::from_millis(1);
            let max_poll_delay = Duration::from_millis(20);
            loop {
                if let Some(crate::VmExit { status, .. }) = guard.vm.exit.borrow().as_ref() {
                    if machine_vm
                        && matches!(status, Ok(status) if status.code() == Some(VM_LIMIT_EXIT))
                    {
                        return Err(Error::Capacity);
                    }
                    return Err(Error::BootFailed(BootFailure::worker_exited(
                        status,
                        self.directory.join("worker.log"),
                    )));
                }
                if let Ok(mut socket) = UnixStream::connect(&guard.vm.socket).await
                    && send(&mut socket, &Request::Hello).await.is_ok()
                    && let Ok(Ok(Response::Hello {
                        version,
                        desktop,
                        desktop_startup_timeout,
                        shell,
                        os,
                        clock,
                        upload,
                        ..
                    })) =
                        tokio::time::timeout(Duration::from_millis(300), receive(&mut socket)).await
                {
                    if machine_vm && (version != VERSION || !clock || os != "macos") {
                        return Err(Error::Protocol(OUTDATED_MACOS_AGENT.into()));
                    }
                    if version != VERSION {
                        return Err(Error::Protocol("guest agent version mismatch".into()));
                    }
                    socket.write_u8(1).await?;
                    guard.vm.agent = Some(socket);
                    guard.vm.desktop_available = desktop;
                    guard.vm.desktop_startup_timeout = desktop_startup_timeout;
                    guard.vm.shell_available = shell;
                    guard.vm.upload_available = upload;
                    guard.vm.os = os;
                    return Ok(());
                }
                tokio::time::sleep(poll_delay).await;
                poll_delay = (poll_delay * 2).min(max_poll_delay);
            }
        })
        .await
        .map_err(|_| {
            Error::BootFailed(BootFailure::with_log(
                "agent readiness deadline exceeded",
                self.directory.join("worker.log"),
            ))
        })?;
        ready?;
        guard.armed = false;
        drop(guard);
        if self.is_macos()
            && let Err(error) = self.set_guest_clock().await
        {
            self.force_stop().await?;
            return Err(error);
        }
        // The restored kernel already has the original mounts and open files.
        if worker.restore.is_none()
            && let Err(error) = self.mount_host_directories().await
        {
            self.force_stop().await?;
            return Err(error);
        }
        if let Some(authority) = &self.inner.authority {
            let certificate = authority.certificate_pem();
            let installed = self.install_trust(&certificate).await;
            let blocked = matches!(self.manifest.config.network, Network::Disabled);
            match (installed, &mut self.phase) {
                (Ok(()), _) => {}
                (Err(error), Phase::Running(vm)) if blocked && !vm.tainted => {
                    vm.untrusted = Some(error.to_string());
                }
                (Err(error), _) => {
                    self.force_stop().await?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Updates the host directory mounts configured for a stopped, non-hibernated sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is deleted, running, or hibernated, if mounts are
    /// invalid or unsupported, or if saving the manifest fails.
    pub fn set_mounts(&mut self, mounts: Vec<crate::HostMount>) -> Result<()> {
        self.available()?;
        self.ensure_reset_settled()?;
        if self.state()? != State::Stopped {
            return Err(Error::Busy);
        }
        if self.is_hibernated() {
            return Err(Error::InvalidInput(
                "resume or stop the sandbox before changing host mounts".into(),
            ));
        }
        if !mounts.is_empty() && crate::runtime::is_machine(&self.directory) {
            return Err(Error::InvalidInput(
                "host mounts are not supported in macOS sandboxes yet".into(),
            ));
        }
        let mut next = self.manifest.config.clone();
        next.mounts = mounts;
        next.validate()?;
        let ids = crate::mounts::identities(&next, &self.inner.config)?;
        let previous_ids = std::mem::replace(&mut self.manifest.mount_ids, ids);
        let previous = std::mem::replace(&mut self.manifest.config, next);
        if let Err(error) = save_manifest(&self.directory, &self.manifest) {
            self.manifest.config = previous;
            self.manifest.mount_ids = previous_ids;
            return Err(error);
        }
        Ok(())
    }

    /// Updates the sandbox's egress network policy, returning the number of revoked tunnels.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is unavailable, the policy conflicts with bound secrets
    /// or trust state, or persisting the manifest fails.
    pub fn set_network(&mut self, network: Network) -> Result<usize> {
        self.replace_network(network, None)
    }

    /// Atomically updates both the sandbox's egress network policy and its secret bindings.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is unavailable, validation of the network or secret
    /// bindings fails, or persisting the manifest fails.
    pub fn set_network_and_secrets(
        &mut self,
        network: Network,
        bindings: std::collections::BTreeMap<String, crate::SecretId>,
    ) -> Result<usize> {
        self.replace_network(network, Some(bindings))
    }

    pub fn network_settled(&self) -> impl Future<Output = ()> + Send + 'static {
        let settled = match &self.phase {
            Phase::Running(vm) => Some(vm.egress.settled()),
            _ => None,
        };
        async move {
            if let Some(settled) = settled {
                settled.await;
            }
        }
    }

    fn replace_network(
        &mut self,
        network: Network,
        bindings: Option<std::collections::BTreeMap<String, crate::SecretId>>,
    ) -> Result<usize> {
        self.available()?;
        self.ensure_reset_settled()?;
        let live = match (self.state()?, &self.phase) {
            (State::Stopped, _) => None,
            (State::Running, Phase::Running(vm)) => match (&vm.untrusted, &network) {
                (Some(error), Network::HttpConnect(_)) => {
                    return Err(Error::Guest(format!(
                        "the network can't be turned on: installing the proxy's CA certificate in the guest failed at start: {error}"
                    )));
                }
                _ => Some(vm.egress.clone()),
            },
            _ => return Err(Error::Busy),
        };
        let mut next = self.manifest.config.clone();
        next.network = network;
        if let Some(bindings) = &bindings {
            next.secrets = bindings.clone();
        }
        if live.is_some() && matches!(next.network, Network::Disabled) {
            let mut check = next.clone();
            check.secrets.clear();
            check.validate()?;
        } else {
            next.validate()?;
            self.inner.validate_secrets(&next)?;
        }
        let policy = next.network.policy();
        let previous = std::mem::replace(&mut self.manifest.config, next);
        if let Err(error) = save_manifest(&self.directory, &self.manifest) {
            self.manifest.config = previous;
            return Err(error);
        }
        if let Some(bindings) = bindings
            && let Err(error) = self.bindings.replace(bindings)
        {
            self.manifest.config = previous;
            if let Err(restore) = save_manifest(&self.directory, &self.manifest) {
                return Err(Error::OutcomeUnknown(format!(
                    "{error}; restoring the sandbox manifest failed too: {restore}"
                )));
            }
            return Err(error);
        }
        Ok(live.map_or(0, |live| live.set(policy)))
    }

    async fn mount_host_directories(&mut self) -> Result<()> {
        for (index, mount) in self.manifest.config.mounts.clone().iter().enumerate() {
            let mkdir = self
                .exec(Command::new("/bin/mkdir").args(["-p", &mount.target]))
                .await?;
            if !mkdir.success() {
                return Err(Error::Boot("could not create guest mount directory".into()));
            }
            let mounted = self
                .exec(Command::new("/bin/mount").args([
                    "-t",
                    "virtiofs",
                    "-o",
                    if mount.read_only {
                        "ro,nosuid,nodev"
                    } else {
                        "rw,nosuid,nodev"
                    },
                    &format!("kumoba-{index}"),
                    &mount.target,
                ]))
                .await?;
            if !mounted.success() {
                return Err(Error::Boot(format!(
                    "host directory mount failed: {}",
                    String::from_utf8_lossy(&mounted.stderr)
                )));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn screen_socket(&self) -> Option<PathBuf> {
        match &self.phase {
            Phase::Running(vm) if !vm.tainted && crate::runtime::is_machine(&self.directory) => {
                Some(vm.socket.with_file_name(kumoba_protocol::SCREEN_SOCKET))
            }
            _ => None,
        }
    }

    fn is_macos(&self) -> bool {
        matches!(&self.phase, Phase::Running(vm) if vm.os == "macos")
    }

    async fn set_guest_clock(&mut self) -> Result<()> {
        clock_reply(self.rpc(clock_request()?, Duration::from_secs(10)).await?)
    }

    async fn install_trust(&mut self, certificate: &str) -> Result<()> {
        let system_bundle = if self.is_macos() {
            "/etc/ssl/cert.pem"
        } else {
            "/etc/ssl/certs/ca-certificates.crt"
        };
        let mut bundle = self
            .read_file(
                &GuestPath::new(system_bundle)?,
                kumoba_protocol::MAX_DATA / 2,
            )
            .await?;
        bundle.extend_from_slice(b"\n");
        bundle.extend_from_slice(certificate.as_bytes());
        self.write_file(
            &GuestPath::new("/tmp/kumoba-ca.pem")?,
            certificate.as_bytes(),
        )
        .await?;
        self.write_file(&GuestPath::new("/tmp/kumoba-ca-bundle.pem")?, &bundle)
            .await
    }

    /// Replaces the sandbox's secret bindings and persists the updated manifest.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is unavailable, bindings are invalid or unreachable,
    /// persisting the manifest fails, or updating live bindings fails.
    pub async fn update_secret_bindings(
        &mut self,
        bindings: std::collections::BTreeMap<String, crate::SecretId>,
    ) -> Result<()> {
        self.available()?;
        self.ensure_reset_settled()?;
        let mut next = self.manifest.config.clone();
        next.secrets = bindings.clone();
        next.validate()?;
        self.inner.validate_secrets(&next)?;
        let previous = std::mem::replace(&mut self.manifest.config, next);
        if let Err(error) = save_manifest(&self.directory, &self.manifest) {
            self.manifest.config = previous;
            return Err(error);
        }
        if let Err(error) = self.bindings.replace(bindings) {
            self.manifest.config = previous;
            let restored = save_manifest(&self.directory, &self.manifest);
            let stopped = self.force_stop().await;
            self.bindings = crate::secrets::LiveBindings::new(self.manifest.config.secrets.clone());
            if let Err(restore) = restored {
                return Err(Error::OutcomeUnknown(format!(
                    "{error}; restoring the sandbox manifest failed too: {restore}"
                )));
            }
            stopped?;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) async fn rpc(&mut self, request: Request, timeout: Duration) -> Result<Response> {
        self.available()?;
        self.state()?;
        let Phase::Running(vm) = &mut self.phase else {
            return Err(Error::NotRunning);
        };
        if vm.tainted || vm.paused {
            return Err(Error::NotRunning);
        }
        if vm.os == "macos" && vm.agent.is_none() {
            vm.reconnect_native().await?;
        }
        let mut guard = CancelGuard { vm, armed: true };
        let response = tokio::time::timeout(timeout, async {
            let stream = guard
                .vm
                .agent
                .as_mut()
                .ok_or_else(|| std::io::Error::other("agent not connected"))?;
            send(stream, &request).await?;
            let response = receive::<_, Response>(stream).await?;
            stream.write_u8(1).await?;
            Ok::<_, std::io::Error>(response)
        })
        .await
        .map_err(|_| Error::OutcomeUnknown("response deadline exceeded; VM terminated".into()))?
        .map_err(|e| Error::OutcomeUnknown(e.to_string()))?;
        guard.armed = false;
        Ok(response)
    }

    pub(crate) fn require_desktop_capability(&mut self) -> Result<()> {
        self.available()?;
        self.state()?;
        match &self.phase {
            Phase::Running(vm) if !vm.tainted && vm.desktop_available => Ok(()),
            Phase::Running(_) => Err(Error::InvalidInput(
                "image does not provide a running desktop-capable agent".into(),
            )),
            _ => Err(Error::NotRunning),
        }
    }
    #[must_use]
    pub fn supports_shell(&self) -> bool {
        matches!(&self.phase, Phase::Running(vm) if vm.shell_available)
    }

    pub(crate) fn supports_desktop_startup_timeout(&self) -> bool {
        matches!(&self.phase, Phase::Running(vm) if vm.desktop_startup_timeout)
    }

    pub(crate) fn set_desktop_info(&mut self, info: Option<crate::DesktopInfo>) -> Result<()> {
        if let Phase::Running(vm) = &mut self.phase {
            vm.desktop = info;
            Ok(())
        } else {
            Err(Error::NotRunning)
        }
    }
    /// Returns metadata for the running desktop session inside the sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is not running, lacks desktop support, or the desktop
    /// session has not been started.
    pub fn desktop_info(&mut self) -> Result<crate::DesktopInfo> {
        self.require_desktop_capability()?;
        if let Phase::Running(vm) = &self.phase {
            vm.desktop
                .ok_or_else(|| Error::Guest("desktop is not running".into()))
        } else {
            Err(Error::NotRunning)
        }
    }

    /// Executes `command` inside the running sandbox and collects its stdout and stderr.
    ///
    /// # Errors
    ///
    /// Returns an error if the command is invalid, the sandbox is not running, or guest
    /// execution fails.
    pub async fn exec(&mut self, command: Command) -> Result<ExecOutput> {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let summary = self
            .exec_streamed(command, &mut stdout, &mut stderr)
            .await?;
        Ok(ExecOutput {
            termination: summary.termination,
            stdout,
            stderr,
            truncated: summary.truncated,
        })
    }

    /// Validates `command` and injects sandbox proxy, desktop, CA trust, and secret placeholder
    /// environment variables.
    ///
    /// # Errors
    ///
    /// Returns an error if the command is invalid, the sandbox is unavailable, or the command
    /// overrides a mounted secret variable.
    pub fn prepare_command(&mut self, mut command: Command) -> Result<Command> {
        command.validate()?;
        self.available()?;
        self.state()?;
        for name in ["HTTPS_PROXY", "https_proxy", "http_proxy"] {
            command
                .env
                .entry(name.into())
                .or_insert_with(|| "http://127.0.0.1:3128".into());
        }
        for name in ["NO_PROXY", "no_proxy"] {
            command
                .env
                .entry(name.into())
                .or_insert_with(|| NO_PROXY.into());
        }
        if matches!(&self.phase, Phase::Running(vm) if vm.desktop.is_some()) {
            command
                .env
                .entry("DISPLAY".into())
                .or_insert_with(|| ":99".into());
            command
                .env
                .entry("NODE_PATH".into())
                .or_insert_with(|| "/opt/kumoba/browser/node_modules".into());
        }
        if let Some(store) = &self.inner.config.secret_store {
            let session = crate::secrets::SecretSession::new(store.clone(), self.bindings.clone());
            for (name, placeholder) in session.environment()? {
                if command.env.contains_key(&name) {
                    return Err(Error::InvalidInput(
                        "command overrides a mounted secret variable".into(),
                    ));
                }
                command.env.insert(name, placeholder);
            }
            if matches!(&self.phase, Phase::Running(vm) if vm.untrusted.is_none()) {
                let blocked = matches!(self.manifest.config.network, Network::Disabled);
                for (name, path) in [
                    ("SSL_CERT_FILE", "/tmp/kumoba-ca-bundle.pem"),
                    ("CURL_CA_BUNDLE", "/tmp/kumoba-ca-bundle.pem"),
                    ("REQUESTS_CA_BUNDLE", "/tmp/kumoba-ca-bundle.pem"),
                    ("NODE_EXTRA_CA_CERTS", "/tmp/kumoba-ca.pem"),
                ] {
                    if blocked {
                        command
                            .env
                            .entry(name.into())
                            .or_insert_with(|| path.into());
                    } else {
                        command.env.insert(name.into(), path.into());
                    }
                }
            }
        }
        command.validate()?;
        Ok(command)
    }

    /// Returns a cloneable [`crate::Agent`] handle for direct communication with the guest agent.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Deleted`], [`Error::Busy`], or [`Error::NotRunning`] if the sandbox
    /// is not currently running and healthy.
    pub fn agent(&mut self) -> Result<crate::agent::Agent> {
        self.available()?;
        self.state()?;
        let Phase::Running(vm) = &self.phase else {
            return Err(Error::NotRunning);
        };
        if vm.tainted || vm.paused {
            return Err(Error::NotRunning);
        }
        Ok(crate::agent::Agent::new(
            vm.socket.clone(),
            vm.exit.clone(),
            vm.upload_available,
        ))
    }

    /// Executes `command` in the running sandbox, streaming stdout and stderr to the given writers.
    ///
    /// # Errors
    ///
    /// Returns an error if command preparation fails, the sandbox is not running, or the guest
    /// execution protocol fails.
    pub async fn exec_streamed<O, E>(
        &mut self,
        command: Command,
        stdout: &mut O,
        stderr: &mut E,
    ) -> Result<ExecSummary>
    where
        O: tokio::io::AsyncWrite + Unpin + Send,
        E: tokio::io::AsyncWrite + Unpin + Send,
    {
        let command = self.prepare_command(command)?;
        let timeout = command.timeout;
        let output_limit = command.output_limit;
        let request = Request::Exec(command.into_request());
        let mut progress = crate::execution::Progress::default();
        let (result, tainted) = {
            let Phase::Running(vm) = &mut self.phase else {
                return Err(Error::NotRunning);
            };
            if vm.tainted || vm.paused {
                return Err(Error::NotRunning);
            }
            if vm.os == "macos" && vm.agent.is_none() {
                vm.reconnect_native().await?;
            }
            let result = vm
                .exec(
                    request,
                    timeout,
                    output_limit,
                    stdout,
                    stderr,
                    &mut progress,
                )
                .await;
            (result, vm.tainted)
        };
        let (termination, truncated) = match result {
            Ok(result) => result,
            Err(error) => {
                if tainted {
                    self.force_stop().await?;
                }
                return Err(error);
            }
        };
        if termination == Termination::TimedOut {
            self.force_stop().await?;
        }
        Ok(ExecSummary {
            termination,
            stdout_bytes: progress.stdout,
            stderr_bytes: progress.stderr,
            truncated,
        })
    }
    /// Reads up to `max_bytes` from `path` inside the running sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if `max_bytes` exceeds 1 MiB, the sandbox is not running, or the guest
    /// RPC fails.
    pub async fn read_file(&mut self, path: &GuestPath, max_bytes: usize) -> Result<Vec<u8>> {
        if max_bytes > kumoba_protocol::MAX_DATA {
            return Err(Error::InvalidInput("maximum file transfer is 1 MiB".into()));
        }
        match self
            .rpc(
                Request::Read {
                    path: path.as_str().into(),
                    max_bytes,
                },
                Duration::from_secs(10),
            )
            .await?
        {
            Response::Data(data) => decode_bounded(data, max_bytes),
            Response::Error(error) => Err(Error::Guest(error)),
            _ => Err(Error::Protocol("unexpected file response".into())),
        }
    }
    /// Writes `data` to `path` inside the running sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if `data` exceeds 1 MiB, the sandbox is not running, or the guest RPC
    /// fails.
    pub async fn write_file(&mut self, path: &GuestPath, data: &[u8]) -> Result<()> {
        if data.len() > kumoba_protocol::MAX_DATA {
            return Err(Error::InvalidInput("maximum file transfer is 1 MiB".into()));
        }
        match self
            .rpc(
                Request::Write {
                    path: path.as_str().into(),
                    data: STANDARD.encode(data),
                },
                Duration::from_secs(10),
            )
            .await?
        {
            Response::Ok => Ok(()),
            Response::Error(e) => Err(Error::Guest(e)),
            _ => Err(Error::Protocol("unexpected file response".into())),
        }
    }
    /// Opens a tunneled [`Tunnel`] connection to `port` inside the running sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if `port` is zero, the sandbox is not running, or the guest refuses
    /// the connection.
    pub async fn connect(&mut self, port: u16) -> Result<Tunnel> {
        self.available()?;
        self.state()?;
        if port == 0 {
            return Err(Error::InvalidInput("port must be nonzero".into()));
        }
        let Phase::Running(vm) = &self.phase else {
            return Err(Error::NotRunning);
        };
        if vm.tainted || vm.paused {
            return Err(Error::NotRunning);
        }
        connect_guest(&vm.socket, port).await
    }
    /// Gracefully stops the sandbox, falling back to a forced stop if shutdown times out.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is deleted or busy, resuming a paused sandbox fails,
    /// or saving the manifest fails.
    pub async fn stop(&mut self) -> Result<StopOutcome> {
        self.available()?;
        self.ensure_reset_settled()?;
        if self.state()? == State::Stopped {
            self.discard_memory()?;
            return Ok(StopOutcome::AlreadyStopped);
        }
        let native = crate::runtime::is_machine(&self.directory);
        if self.needs_resume()
            && let Err(error) = self.resume().await
        {
            if !native {
                return Err(error);
            }
            // A failed clock exchange must not pin the native VM's slot.
            self.force_stop().await?;
            return Ok(StopOutcome::Forced);
        }
        let grace = if native {
            self.inner.config.stop_timeout.max(MACOS_STOP_TIMEOUT)
        } else {
            self.inner.config.stop_timeout
        };
        let acknowledged = matches!(self.rpc(Request::Shutdown, grace).await, Ok(Response::Ok));
        let Phase::Running(vm) = &mut self.phase else {
            return Ok(StopOutcome::AlreadyStopped);
        };
        let status = {
            let mut guard = CancelGuard { vm, armed: true };
            let status = tokio::time::timeout(grace, guard.vm.wait()).await;
            guard.armed = false;
            status
        };
        let clean = acknowledged && matches!(status, Ok(Ok(s)) if s.success());
        if !clean {
            self.force_stop().await?;
            return Ok(StopOutcome::Forced);
        }
        self.end_run();
        self.manifest.clean = true;
        save_manifest(&self.directory, &self.manifest)?;
        Ok(StopOutcome::Graceful)
    }
    /// Immediately terminates the sandbox worker process and marks the disk unclean.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is deleted or busy, waiting for the worker fails, or
    /// saving the manifest fails.
    pub async fn force_stop(&mut self) -> Result<()> {
        self.available()?;
        self.ensure_reset_settled()?;
        if let Phase::Running(vm) = &mut self.phase {
            vm.request_kill();
            vm.wait().await?;
        }
        self.end_run();
        if self.manifest.version == crate::runtime::MACOS_SAVED {
            return Ok(());
        }
        self.manifest.clean = false;
        save_manifest(&self.directory, &self.manifest)?;
        Ok(())
    }
    /// Creates a point-in-time [`Snapshot`] from a cleanly stopped sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is unavailable, macOS, not cleanly stopped, hibernated,
    /// or copying the disk fails.
    pub async fn snapshot(&mut self) -> Result<Snapshot> {
        self.available()?;
        self.ensure_reset_settled()?;
        if crate::runtime::is_machine(&self.directory) {
            return Err(Error::InvalidInput(
                "snapshots of macOS sandboxes are not supported yet".into(),
            ));
        }
        if self.state()? != State::Stopped || !self.manifest.clean {
            return Err(Error::NotClean);
        }
        if self.manifest.memory.is_some() {
            return Err(Error::InvalidInput(
                "the sandbox is hibernated; resume or stop it first".into(),
            ));
        }
        self.copying.store(true, Ordering::Release);
        let guard = CopyGuard(self.copying.clone());
        let lock = self.lock.try_clone()?;
        let inner = self.inner.clone();
        let directory = self.directory.clone();
        let disk = self.manifest.disk;
        let config = self.manifest.config.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _lock = lock;
            crate::runtime::snapshot(&inner, &directory, disk, config)
        })
        .await?
    }
    /// Streams a stopped, non-hibernated sandbox's disk as an archive [`Export`].
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is unavailable, macOS, running, or hibernated, or if
    /// preparing the archive stream fails.
    pub async fn export(
        &mut self,
        host: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Export> {
        self.available()?;
        self.ensure_reset_settled()?;
        if crate::runtime::is_machine(&self.directory) {
            return Err(Error::InvalidInput(
                "exports of macOS sandboxes are not supported yet".into(),
            ));
        }
        if self.state()? != State::Stopped {
            return Err(Error::InvalidInput(
                "stop the sandbox before exporting it".into(),
            ));
        }
        if self.manifest.memory.is_some() {
            return Err(Error::InvalidInput(
                "the sandbox is hibernated; resume or stop it before exporting it".into(),
            ));
        }
        self.copying.store(true, Ordering::Release);
        let guard = CopyGuard(self.copying.clone());
        let lock = self.lock.try_clone()?;
        let directory = self.directory.clone();
        let disk = self.manifest.disk;
        let clean = self.manifest.clean;
        let config = self.manifest.config.clone();
        let (ready, prepared) = oneshot::channel();
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let plan = crate::archive::plan(&directory, disk, clean, &config, host);
            let (info, extents, files) = match plan {
                Ok(plan) => plan,
                Err(error) => {
                    drop(guard);
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let length = crate::archive::length(&info, &extents);
            if ready.send(Ok((info.clone(), length))).is_err() {
                return;
            }
            let result = crate::archive::write(&info, &extents, &files, |bytes| {
                sender
                    .blocking_send(Ok(bytes))
                    .map_err(|_| std::io::Error::other("the export reader went away"))
            });
            drop(guard);
            if let Err(error) = result {
                let _ = sender.blocking_send(Err(std::io::Error::other(error.to_string())));
            }
        });
        let (info, length) = prepared
            .await
            .map_err(|_| Error::InvalidInput("the export stopped unexpectedly".into()))??;
        Ok(Export {
            info,
            length,
            receiver,
        })
    }
    /// Resets this sandbox in place to a clean state from `checkpoint` (or its current
    /// checkpoint / base image if omitted), preserving its ID, network policy, egress routes,
    /// secrets, and running-slot reservation while rotating `VMGenID`, guest RNG, and guest clock.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is deleted or busy, is macOS, the target checkpoint is
    /// missing or incompatible in shape, capacity is unavailable for a stopped sandbox, or
    /// re-initializing disk / booting fails.
    #[allow(clippy::too_many_lines)]
    pub async fn reset(
        &mut self,
        checkpoint: Option<&str>,
        reservation: Option<Reservation>,
    ) -> Result<()> {
        self.available()?;
        self.ensure_reset_settled()?;
        if crate::runtime::is_machine(&self.directory) {
            return Err(Error::InvalidInput(
                "resetting macOS sandboxes is not supported".into(),
            ));
        }
        self.manifest.config.validate()?;
        self.inner.validate_secrets(&self.manifest.config)?;

        let target_ckpt = match checkpoint {
            Some(id_or_name) => {
                let (manifest, guard) = self.inner.checkpoints.acquire_ref(id_or_name)?;
                manifest.validate_compatible()?;
                if manifest.vcpus != self.manifest.config.vcpus
                    || manifest.memory_mib != self.manifest.config.memory_mib
                {
                    return Err(Error::InvalidInput(format!(
                        "checkpoint shape ({} vCPU, {} MiB) does not match sandbox ({} vCPU, {} MiB)",
                        manifest.vcpus,
                        manifest.memory_mib,
                        self.manifest.config.vcpus,
                        self.manifest.config.memory_mib,
                    )));
                }
                if !self.manifest.config.mounts.is_empty() {
                    return Err(Error::InvalidInput(
                        "resetting to a checkpoint is not supported for sandboxes with host mounts"
                            .into(),
                    ));
                }
                self.memory_supported("restoring")?;
                let inner = self.inner.clone();
                let manifest_for_verify = manifest.clone();
                tokio::task::spawn_blocking(move || {
                    inner
                        .checkpoints
                        .verify_origin(&inner.config, &manifest_for_verify)
                })
                .await??;
                Some((manifest, guard))
            }
            None => match self.manifest.checkpoint_id {
                Some(cid) => {
                    if !self.manifest.config.mounts.is_empty() {
                        return Err(Error::InvalidInput(
                            "resetting to a checkpoint is not supported for sandboxes with host mounts"
                                .into(),
                        ));
                    }
                    self.memory_supported("restoring")?;
                    let (manifest, guard) = self.inner.checkpoints.acquire_ref(&cid.to_string())?;
                    manifest.validate_compatible()?;
                    let inner = self.inner.clone();
                    let manifest_for_verify = manifest.clone();
                    tokio::task::spawn_blocking(move || {
                        inner
                            .checkpoints
                            .verify_origin(&inner.config, &manifest_for_verify)
                    })
                    .await??;
                    Some((manifest, guard))
                }
                None => None,
            },
        };

        // Validate base-image reset source BEFORE touching the running VM, slot, or saved memory.
        let base_source = if target_ckpt.is_none() {
            let image_path = self.manifest.config.image.clone();
            let imported_placeholder = self
                .inner
                .config
                .state_dir
                .parent()
                .map(|parent| parent.join("imported"));
            if imported_placeholder.as_deref() == Some(image_path.as_path())
                || image_path == self.inner.config.state_dir.join("imported")
            {
                return Err(Error::InvalidInput(
                    "sandbox has no reset source image; specify a checkpoint".into(),
                ));
            }
            let canonical = std::fs::canonicalize(&image_path).map_err(|_| {
                Error::InvalidInput(
                    "sandbox has no reset source image; specify a checkpoint".into(),
                )
            })?;
            if !std::fs::metadata(&canonical).is_ok_and(|meta| meta.is_file()) {
                return Err(Error::InvalidInput(
                    "sandbox reset source image is not a regular disk file".into(),
                ));
            }
            Some(canonical)
        } else {
            None
        };

        let need = crate::admission::Need {
            memory_mib: self.manifest.config.memory_mib.into(),
            macos: false,
        };
        let was_running = self.state()? == State::Running;
        if was_running
            && let Phase::Running(vm) = &self.phase
            && let Some(held_need) = vm.slot_need()
            && !crate::checkpoint::state::slot_covers_reset(held_need, need)
        {
            return Err(Error::InvalidInput(
                "the held slot does not cover this reset target".into(),
            ));
        }

        // Acquire the disk copy guard and stage+fsync the replacement disk BEFORE killing the VM
        // or deleting any hibernated memory, so any failure (disk full, ENOENT, integrity) leaves
        // the running VM or hibernated state completely intact.
        let hold_disk = self.hold_disk()?;
        let old_ckpt_id = self.manifest.checkpoint_id;
        let sandbox_id = self.id();
        let disk = self.manifest.disk;
        let directory = self.directory.clone();
        let inner = self.inner.clone();

        let (staging, has_base, next_manifest) = if let Some((ckpt, _)) = &target_ckpt {
            let ckpt_id = ckpt.id;
            let ckpt_disk = self.inner.checkpoints.disk_path(ckpt_id);
            let ckpt_mem = self.inner.checkpoints.memory_dir(ckpt_id);
            let ckpt_sha256 = ckpt.disk_sha256.clone();
            let ckpt_disk_bytes = ckpt.disk_bytes;
            let need_relink = old_ckpt_id != Some(ckpt_id);
            let ckpt_disk_for_io = ckpt_disk.clone();
            let dir_for_io = directory.clone();
            let inner_for_io = inner.clone();
            let (staging, has_base) = tokio::task::spawn_blocking(move || {
                let staging = tempfile::Builder::new()
                    .prefix(".reset-stage-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(&dir_for_io)?;
                let mut has_base = false;
                match disk {
                    crate::runtime::Disk::Layer => {
                        let base = dir_for_io.join(crate::layer::BASE_FILE);
                        if need_relink || !base.exists() {
                            inner_for_io.verify_pinned(&ckpt_disk_for_io, &ckpt_sha256)?;
                            let next_base = staging.path().join(crate::layer::BASE_FILE);
                            inner_for_io.link_or_copy(
                                |from, to| std::fs::hard_link(from, to),
                                &ckpt_disk_for_io,
                                &next_base,
                            )?;
                            File::open(&next_base)?.sync_all()?;
                            has_base = true;
                        }
                        let next_layer = staging.path().join(crate::layer::LAYER_FILE);
                        crate::layer::create(&next_layer, ckpt_disk_bytes)?;
                        std::fs::set_permissions(
                            &next_layer,
                            std::fs::Permissions::from_mode(0o600),
                        )?;
                        File::open(&next_layer)?.sync_all()?;
                    }
                    crate::runtime::Disk::Raw => {
                        inner_for_io.verify_pinned(&ckpt_disk_for_io, &ckpt_sha256)?;
                        let next_raw = staging.path().join("root.raw");
                        inner_for_io.copy_claimed(
                            crate::disk_copy::copy_disk,
                            &ckpt_disk_for_io,
                            &next_raw,
                            0,
                        )?;
                        std::fs::set_permissions(
                            &next_raw,
                            std::fs::Permissions::from_mode(0o600),
                        )?;
                        File::open(&next_raw)?.sync_all()?;
                    }
                }
                File::open(staging.path())?.sync_all()?;
                Ok::<_, Error>((staging, has_base))
            })
            .await??;

            let mut next = self.manifest.clone();
            if old_ckpt_id.is_some() {
                next.config.image = ckpt_disk;
            }
            next.clean = true;
            next.checkpoint_id = Some(ckpt_id);
            next.memory = Some(crate::runtime::SavedMemory {
                directory: ckpt_mem,
                fork: true,
                origin: ckpt.origin.clone(),
                transferred: false,
                checkpoint_id: Some(ckpt_id),
            });
            (staging, has_base, next)
        } else {
            let Some(source) = base_source else {
                return Err(Error::InvalidInput(
                    "sandbox has no reset source image; specify a checkpoint".into(),
                ));
            };
            let had_ckpt = old_ckpt_id.is_some();
            let dir_for_io = directory.clone();
            let inner_for_io = inner.clone();
            let (staging, has_base) = tokio::task::spawn_blocking(move || {
                let staging = tempfile::Builder::new()
                    .prefix(".reset-stage-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(&dir_for_io)?;
                let mut has_base = false;
                match disk {
                    crate::runtime::Disk::Layer => {
                        let base = dir_for_io.join(crate::layer::BASE_FILE);
                        let base_len = if had_ckpt || !base.exists() {
                            let next_base = staging.path().join(crate::layer::BASE_FILE);
                            let mut build = |from: &std::path::Path, to: &std::path::Path| {
                                inner_for_io.copy_claimed(crate::disk_copy::copy_disk, from, to, 0)
                            };
                            if inner_for_io.pinned(&source) {
                                inner_for_io.link_or_copy(
                                    |from, to| std::fs::hard_link(from, to),
                                    &source,
                                    &next_base,
                                )?;
                            } else {
                                inner_for_io
                                    .bases
                                    .with_base(&source, &mut build, |cached| {
                                        inner_for_io.link_or_copy(
                                            |from, to| std::fs::hard_link(from, to),
                                            cached,
                                            &next_base,
                                        )
                                    })?;
                            }
                            File::open(&next_base)?.sync_all()?;
                            has_base = true;
                            std::fs::metadata(&next_base)?.len()
                        } else {
                            std::fs::metadata(&base)?.len()
                        };
                        let next_layer = staging.path().join(crate::layer::LAYER_FILE);
                        crate::layer::create(&next_layer, base_len)?;
                        std::fs::set_permissions(
                            &next_layer,
                            std::fs::Permissions::from_mode(0o600),
                        )?;
                        File::open(&next_layer)?.sync_all()?;
                    }
                    crate::runtime::Disk::Raw => {
                        let next_raw = staging.path().join("root.raw");
                        inner_for_io.copy_claimed(
                            crate::disk_copy::copy_disk,
                            &source,
                            &next_raw,
                            0,
                        )?;
                        std::fs::set_permissions(
                            &next_raw,
                            std::fs::Permissions::from_mode(0o600),
                        )?;
                        File::open(&next_raw)?.sync_all()?;
                    }
                }
                File::open(staging.path())?.sync_all()?;
                Ok::<_, Error>((staging, has_base))
            })
            .await??;

            let mut next = self.manifest.clone();
            next.clean = true;
            next.checkpoint_id = None;
            next.memory = None;
            (staging, has_base, next)
        };

        // Hold or acquire the running slot before killing the VM so reset never loses its slot
        // under contention. Keep the slot guarded across `vm.wait()` so dropping the future
        // mid-wait returns the slot to the supervisor until the worker exits.
        let reservation = if was_running {
            let held_slot = if let Phase::Running(vm) = &mut self.phase {
                let slot = vm.take_slot();
                let mut guard = ReturnSlotGuard {
                    dest: vm.slot.clone(),
                    slot,
                };
                vm.request_kill();
                let _ = vm.wait().await;
                guard.slot.take()
            } else {
                None
            };
            self.end_run();
            match (held_slot, reservation) {
                (Some(slot), _) => {
                    if !crate::checkpoint::state::slot_covers_reset(slot.need(), need) {
                        return Err(Error::InvalidInput(
                            "the held slot does not cover this reset target".into(),
                        ));
                    }
                    Reservation::from_slot(slot)
                }
                (None, Some(res)) => res,
                (None, None) => Reservation::from_slot(self.inner.slot(need, None)?),
            }
        } else {
            Reservation::from_slot(self.inner.slot(need, reservation)?)
        };

        let new_ckpt_id = next_manifest.checkpoint_id;
        let ref_guard = target_ckpt.map(|(_, guard)| guard);
        let committed_slot = self.committed_manifest.clone();
        let (committed_manifest, reservation) = tokio::task::spawn_blocking(move || {
            let _hold_disk = hold_disk;
            let _ref_guard = ref_guard;
            // Register new checkpoint reference BEFORE committing intent/manifest so the target
            // checkpoint cannot be deleted while this sandbox transitions to it.
            let registered_new = if new_ckpt_id == old_ckpt_id {
                None
            } else if let Some(cid) = new_ckpt_id {
                inner.checkpoints.register_sandbox(cid, sandbox_id)?;
                Some(cid)
            } else {
                None
            };

            let staging_name = staging
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::InvalidInput("invalid reset staging directory".into()))?
                .to_string();
            let intent = crate::runtime::ResetIntent {
                staging_dir: staging_name,
                disk,
                has_base,
                next_manifest: next_manifest.clone(),
            };
            // Keep the staging directory before persisting the intent so a directory-fsync
            // failure after `persist` never deletes staging while leaving `reset-intent.json`
            // behind. Only clean up staging and roll back the ref if `reset-intent.json` was
            // not written.
            let staging_path = staging.keep();
            if let Err(error) = crate::runtime::save_reset_intent(&directory, &intent) {
                if !directory
                    .join(crate::runtime::RESET_INTENT_FILE)
                    .try_exists()
                    .unwrap_or(true)
                {
                    let _ = std::fs::remove_dir_all(&staging_path);
                    if let Some(cid) = registered_new {
                        inner.checkpoints.unregister_sandbox(cid, sandbox_id);
                    }
                }
                return Err(error);
            }
            let recover_result = crate::runtime::recover_reset_intent(&directory);
            let intent_cleared = !directory
                .join(crate::runtime::RESET_INTENT_FILE)
                .try_exists()
                .unwrap_or(true);
            // Publish the committed manifest as soon as the manifest save + intent removal
            // succeeded (even if the trailing directory fsync failed) so dropping the reset
            // future or retrying never leaves `self.manifest` pointing at the old checkpoint.
            if recover_result.is_ok() || intent_cleared {
                *committed_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(next_manifest.clone());
                // Only release the old checkpoint reference AFTER the new manifest is durable.
                if old_ckpt_id != new_ckpt_id
                    && let Some(old) = old_ckpt_id
                {
                    inner.checkpoints.unregister_sandbox(old, sandbox_id);
                }
            }
            recover_result?;
            Ok::<_, Error>((next_manifest, reservation))
        })
        .await??;

        self.manifest = committed_manifest;
        *self
            .committed_manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.boot(Some(reservation), None).await
    }

    /// Stops (if running) and permanently deletes this sandbox and its disk state.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is busy, stopping fails, or moving/removing the sandbox
    /// directory fails.
    pub async fn delete(&mut self) -> Result<()> {
        let trash_dir = self.inner.config.state_dir.join("trash");
        let trash = trash_dir.join(self.id().to_string());
        if !matches!(self.phase, Phase::Deleted) {
            self.available()?;
            self.sync_manifest();
            let pending_ckpt =
                std::fs::read(self.directory.join(crate::runtime::RESET_INTENT_FILE))
                    .ok()
                    .and_then(|bytes| {
                        serde_json::from_slice::<crate::runtime::ResetIntent>(&bytes).ok()
                    })
                    .and_then(|intent| intent.next_manifest.checkpoint_id);
            // Deleting a stopped save needs neither a working disk nor space
            // to recreate it. Move the complete directory to trash atomically.
            if self.state()? == State::Running {
                self.stop().await?;
            }
            std::fs::rename(&self.directory, &trash)?;
            self.phase = Phase::Deleted;
            if let Some(cid) = self.manifest.checkpoint_id {
                self.inner.checkpoints.unregister_sandbox(cid, self.id());
            }
            if let Some(cid) = pending_ckpt
                && Some(cid) != self.manifest.checkpoint_id
            {
                self.inner.checkpoints.unregister_sandbox(cid, self.id());
            }
            if let Some(parent) = self.directory.parent() {
                File::open(parent)?.sync_all()?;
            }
            File::open(&trash_dir)?.sync_all()?;
        }
        crate::runtime::remove_trash(&trash)
    }
}

fn clock_request() -> Result<Request> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| Error::Boot(e.to_string()))?;
    let unix_micros = u64::try_from(now.as_micros()).map_err(|e| Error::Boot(e.to_string()))?;
    Ok(Request::SetClock { unix_micros })
}

fn clock_reply(reply: Response) -> Result<()> {
    match reply {
        Response::Ok => Ok(()),
        Response::Error(e) => Err(Error::Boot(format!("could not set the guest clock: {e}"))),
        _ => Err(Error::Protocol("unexpected clock response".into())),
    }
}

fn decode_bounded(data: String, limit: usize) -> Result<Vec<u8>> {
    if data.len() > limit.div_ceil(3) * 4 {
        return Err(Error::Protocol("response exceeds data limit".into()));
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|e| Error::Protocol(e.to_string()))?;
    if bytes.len() > limit {
        return Err(Error::Protocol("response exceeds data limit".into()));
    }
    Ok(bytes)
}

pub(crate) async fn connect_guest(socket: &std::path::Path, port: u16) -> Result<Tunnel> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = UnixStream::connect(socket).await?;
        send(&mut stream, &Request::Connect { port }).await?;
        match receive(&mut stream).await? {
            Response::Connected => {
                stream.write_u8(1).await?;
                Ok(stream)
            }
            Response::Error(e) => {
                stream.write_u8(1).await?;
                Err(Error::Guest(e))
            }
            _ => Err(Error::Protocol("unexpected tunnel response".into())),
        }
    })
    .await
    .map_err(|_| Error::Guest("guest port connection timed out".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpConnectPolicy;
    use kumoba_protocol::ExecEvent;
    use tokio::io::AsyncReadExt;

    struct Fake {
        vm: Running,
        killed: oneshot::Receiver<()>,
        exit: watch::Sender<Option<crate::VmExit>>,
    }

    fn running(agent: UnixStream) -> Fake {
        let (kill, killed) = oneshot::channel();
        let (exit_tx, exit) = watch::channel(None);
        Fake {
            vm: Running {
                producer: None,
                control: None,
                paused: false,
                owner: None,
                socket: PathBuf::new(),
                agent: Some(agent),
                kill: Some(kill),
                exit,
                tainted: false,
                desktop_available: false,
                desktop_startup_timeout: false,
                shell_available: false,
                upload_available: false,
                os: "linux".into(),
                desktop: None,
                egress: crate::egress::PolicySwitch::detached(),
                untrusted: None,
                slot: Arc::new(std::sync::Mutex::new(None)),
            },
            killed,
            exit: exit_tx,
        }
    }

    async fn connect_status(path: &std::path::Path, target: &str) -> String {
        let mut client = UnixStream::connect(path).await.unwrap();
        client
            .write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut status = [0u8; 12];
        client.read_exact(&mut status).await.unwrap();
        String::from_utf8(status.to_vec()).unwrap()
    }

    fn saved_network(sandbox: &Sandbox) -> Network {
        let manifest: Manifest =
            serde_json::from_reader(File::open(sandbox.directory.join("manifest.json")).unwrap())
                .unwrap();
        manifest.config.network
    }

    async fn reopen_checkpoint(runtime: &crate::Runtime, id: SandboxId) -> Sandbox {
        // Parallel worker tests can briefly inherit an open lock until exec.
        // Only retry contention after the original sandbox has been dropped.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match runtime.get(id).await {
                    Err(Error::InUse) => tokio::time::sleep(Duration::from_millis(10)).await,
                    result => return result.unwrap(),
                }
            }
        })
        .await
        .expect("checkpoint stayed locked after dropping its owner")
    }

    #[cfg(any(target_os = "macos", all(target_os = "linux", target_arch = "x86_64")))]
    #[tokio::test]
    async fn unavailable_share_keeps_manifest_and_memory_until_explicit_stop() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let image = root.join("base.raw");
        let worker = std::env::current_exe().unwrap();
        std::fs::write(&image, b"disk").unwrap();
        let mut config = crate::RuntimeConfig::new(&worker, &worker, root.join("state"));
        config.disk_mode = Some(crate::DiskMode::Copy);
        let runtime = crate::Runtime::open(config).await.unwrap();
        let mut sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        let share = root.join("share");
        std::fs::create_dir(&share).unwrap();
        let mount = crate::HostMount {
            source: share.clone(),
            target: "/workspace/share".into(),
            read_only: true,
        };
        if cfg!(target_os = "linux") {
            for source in [root.clone(), root.join("state"), sandbox.directory.clone()] {
                assert!(
                    sandbox
                        .set_mounts(vec![crate::HostMount {
                            source,
                            ..mount.clone()
                        }])
                        .is_err()
                );
            }
        }
        sandbox.set_mounts(vec![mount]).unwrap();
        #[cfg(target_os = "macos")]
        {
            assert!(matches!(
                sandbox.check_checkpoint_mounts(),
                Err(Error::InvalidInput(_))
            ));
            assert!(matches!(
                sandbox.check_fork_support(),
                Err(Error::InvalidInput(_))
            ));
        }
        let directory = sandbox.directory.join(MEMORY_DIR);
        std::fs::create_dir(&directory).unwrap();
        let ram = directory.join("memory.img");
        std::fs::write(&ram, b"saved guest").unwrap();
        sandbox.manifest.memory = Some(crate::runtime::SavedMemory {
            directory,
            fork: false,
            origin: None,
            transferred: false,
            checkpoint_id: None,
        });
        save_manifest(&sandbox.directory, &sandbox.manifest).unwrap();
        let manifest = sandbox.directory.join("manifest.json");
        let before = std::fs::read(&manifest).unwrap();
        for fork in [false, true] {
            let result = runtime
                .send_memory(&mut sandbox, fork, None, serde_json::Value::Null)
                .await;
            assert!(
                matches!(result, Err(Error::InvalidInput(reason)) if reason.contains("cannot transfer host mounts"))
            );
        }
        let id = sandbox.id();
        drop(sandbox);
        std::fs::remove_dir(&share).unwrap();
        let mut sandbox = reopen_checkpoint(&runtime, id).await;
        assert!(sandbox.is_hibernated());
        assert!(sandbox.set_mounts(Vec::new()).is_err());
        assert!(sandbox.start().await.is_err());
        assert_eq!(std::fs::read(manifest).unwrap(), before);
        assert_eq!(std::fs::read(&ram).unwrap(), b"saved guest");
        sandbox.stop().await.unwrap();
        assert!(!ram.exists());
        sandbox.set_mounts(Vec::new()).unwrap();
        assert_eq!(sandbox.config().mounts, Vec::new());
    }

    #[tokio::test]
    async fn worker_refusal_before_restore_ready_leaves_hibernation_retryable() {
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"disk").unwrap();
        let worker = state.path().join("worker");
        std::fs::write(
            &worker,
            "#!/bin/sh\nread -r config\necho 'cannot load kernel' >&2\nexit 125\n",
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = crate::RuntimeConfig::new(&worker, &worker, state.path().join("state"));
        config.disk_mode = Some(crate::DiskMode::Copy);
        let runtime = crate::Runtime::open(config).await.unwrap();
        let mut sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        let directory = sandbox.directory.join(MEMORY_DIR);
        std::fs::create_dir(&directory).unwrap();
        let ram = directory.join("memory.img");
        std::fs::write(&ram, b"saved guest").unwrap();
        sandbox.manifest.memory = Some(crate::runtime::SavedMemory {
            directory,
            fork: false,
            origin: None,
            transferred: false,
            checkpoint_id: None,
        });
        sandbox.manifest.clean = true;
        save_manifest(&sandbox.directory, &sandbox.manifest).unwrap();
        let manifest = sandbox.directory.join("manifest.json");
        let before = std::fs::read(&manifest).unwrap();

        // Only worker readiness permits consumption of saved memory.
        let error = sandbox.resume().await.unwrap_err();
        assert!(error.to_string().contains("cannot load kernel"), "{error}");
        assert!(sandbox.take_restore_error().is_none());
        assert!(!sandbox.directory.join("worker-restore.log").exists());
        assert_eq!(std::fs::read(&manifest).unwrap(), before);
        assert_eq!(std::fs::read(&ram).unwrap(), b"saved guest");
        let id = sandbox.id();
        drop(sandbox);
        assert!(reopen_checkpoint(&runtime, id).await.is_hibernated());
    }

    #[tokio::test]
    async fn checking_a_move_requires_vmm_acceptance_and_never_commits_a_boot() {
        let state = tempfile::tempdir().unwrap();
        let worker = state.path().join("worker");
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"original").unwrap();
        std::fs::write(
            &worker,
            r#"#!/bin/sh
IFS= read -r config
echo restore-ready
IFS= read -r command
printf '%s' "$command" > "$0.command"
if [ -f "$0.accept" ]; then echo restore-valid; fi
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = crate::RuntimeConfig::new(&worker, &worker, state.path().join("runtime"));
        config.disk_mode = Some(crate::DiskMode::Copy);
        let runtime = crate::Runtime::open(config).await.unwrap();
        let sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        assert!(sandbox.validate_move(state.path()).await.is_err());
        assert_eq!(
            std::fs::read(worker.with_extension("command")).unwrap(),
            b"check-restore"
        );
        std::fs::write(worker.with_extension("accept"), b"").unwrap();
        sandbox.validate_move(state.path()).await.unwrap();
        assert_eq!(
            std::fs::read(worker.with_extension("command")).unwrap(),
            b"check-restore"
        );
    }

    #[tokio::test]
    async fn a_worker_replacement_during_preparation_cannot_commit_a_restore() {
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        let worker = state.path().join("worker");
        let firmware = state.path().join("firmware");
        std::fs::write(&image, b"disk").unwrap();
        std::fs::write(&firmware, b"original").unwrap();
        std::fs::write(
            &worker,
            format!(
                r#"#!/bin/sh
IFS= read -r config
printf replaced > "$0.replacement"
/bin/mv "$0.replacement" "{}"
echo restore-ready
IFS= read -r command || exit 1
echo "$command" > "$0.committed"
exit 125
"#,
                firmware.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config =
            crate::RuntimeConfig::new(&worker, &firmware, state.path().join("runtime"));
        config.disk_mode = Some(crate::DiskMode::Copy);
        let runtime = crate::Runtime::open(config).await.unwrap();
        let mut sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        let directory = sandbox.directory.join(MEMORY_DIR);
        std::fs::create_dir(&directory).unwrap();
        sandbox.manifest.memory = Some(crate::runtime::SavedMemory {
            directory: directory.clone(),
            fork: false,
            transferred: true,
            origin: None,
            checkpoint_id: None,
        });
        save_manifest(&sandbox.directory, &sandbox.manifest).unwrap();
        let stamp = crate::transfer::Producer::stamp(&sandbox.inner.config).unwrap();
        let error = sandbox
            .restore_transferred(None, directory, &stamp, save_manifest)
            .await
            .unwrap_err();
        assert_eq!(std::fs::read(firmware).unwrap(), b"replaced");
        assert!(!worker.with_extension("committed").exists(), "{error}");
        assert!(sandbox.is_hibernated());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn moved_restore_rolls_back_after_worker_commit_and_keeps_memory_on_enospc() {
        let state = tempfile::tempdir().unwrap();
        let worker = state.path().join("worker");
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"original").unwrap();
        std::fs::write(
            &worker,
            r#"#!/bin/sh
IFS= read -r config
echo restore-ready
IFS= read -r command
[ "$command" = restore ] || exit 1
disk=${config#*\"disk\":\"}
disk=${disk%%\"*}
printf modified > "$disk"
echo committed >&2
if [ -f "$0.ready" ]; then
    printf '%s' "${config#prepare-restore }" > "$0.config"
    IFS= read -r wait_for_host
fi
exit 125
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = crate::RuntimeConfig::new(&worker, &worker, state.path().join("runtime"));
        config.disk_mode = Some(crate::DiskMode::Copy);
        let runtime = crate::Runtime::open(config).await.unwrap();
        let mut sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        let directory = sandbox.directory.join(MEMORY_DIR);
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("memory.img"), b"RAM").unwrap();
        sandbox.manifest.memory = Some(crate::runtime::SavedMemory {
            directory: directory.clone(),
            fork: false,
            transferred: true,
            origin: None,
            checkpoint_id: None,
        });
        save_manifest(&sandbox.directory, &sandbox.manifest).unwrap();
        let before = std::fs::read(sandbox.directory.join("manifest.json")).unwrap();
        let stamp = crate::transfer::Producer::stamp(&sandbox.inner.config).unwrap();
        let error = sandbox
            .restore_transferred(None, directory.clone(), &stamp, save_manifest)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("committed"), "{error}");
        assert_eq!(
            std::fs::read(sandbox.directory.join("root.raw")).unwrap(),
            b"original"
        );
        // Now let the worker reach Hello and SetClock and inject ENOSPC at
        // the final directory sync, after replacing the manifest.
        std::fs::write(worker.with_extension("ready"), b"").unwrap();
        let peer = tokio::spawn(async move {
            let path = worker.with_extension("config");
            let config: WorkerConfig = loop {
                if let Ok(bytes) = std::fs::read(&path)
                    && let Ok(config) = serde_json::from_slice(&bytes)
                {
                    break config;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            let listener = tokio::net::UnixListener::bind(config.socket).unwrap();
            let (mut agent, _) = listener.accept().await.unwrap();
            assert!(matches!(
                receive::<_, Request>(&mut agent).await.unwrap(),
                Request::Hello
            ));
            send(
                &mut agent,
                &Response::Hello {
                    version: VERSION,
                    arch: "x86_64".into(),
                    desktop: false,
                    desktop_startup_timeout: false,
                    shell: false,
                    os: "linux".into(),
                    clock: true,
                    upload: false,
                },
            )
            .await
            .unwrap();
            agent.read_u8().await.unwrap();
            assert!(matches!(
                receive::<_, Request>(&mut agent).await.unwrap(),
                Request::SetClock { .. }
            ));
            send(&mut agent, &Response::Ok).await.unwrap();
            agent.read_u8().await.unwrap();
        });
        let error = sandbox
            .restore_transferred(None, directory.clone(), &stamp, |dir, next| {
                assert!(next.memory.is_none());
                assert_eq!(std::fs::read(dir.join("root.raw")).unwrap(), b"modified");
                save_manifest(dir, next)?;
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error,Error::Io(ref io) if io.raw_os_error()==Some(libc::ENOSPC)),
            "{error}"
        );
        peer.await.unwrap();
        assert_eq!(
            std::fs::read(sandbox.directory.join("root.raw")).unwrap(),
            b"original"
        );
        assert!(sandbox.is_hibernated());
        assert_eq!(
            std::fs::read(sandbox.directory.join("manifest.json")).unwrap(),
            before
        );
        assert_eq!(std::fs::read(directory.join("memory.img")).unwrap(), b"RAM");
        let id = sandbox.id();
        drop(sandbox);
        assert!(reopen_checkpoint(&runtime, id).await.is_hibernated());
    }

    #[tokio::test]
    async fn committed_restore_failure_preserves_disk_and_reports_failure() {
        let state = tempfile::tempdir().unwrap();
        let worker = state.path().join("worker");
        // Record both attempts in the worker logs and refuse to boot.
        std::fs::write(
            &worker,
            r#"#!/bin/sh
IFS= read -r config
case "$config" in
    "prepare-restore "*)
        config=${config#prepare-restore }
        echo restore-ready
        IFS= read -r command
        [ "$command" = restore ] || exit 1
        ;;
esac
printf '%s' "$config" >&2
exit 125
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"original").unwrap();
        let mut config = crate::RuntimeConfig::new(&worker, &worker, state.path().join("state"));
        config.disk_mode = Some(crate::DiskMode::Copy);
        let runtime = crate::Runtime::open(config).await.unwrap();
        let mut sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        let disk = sandbox.directory.join("root.raw");
        std::fs::write(&disk, b"retained").unwrap();
        // A bad memory path must never cause cleanup to remove the sandbox itself.
        sandbox.manifest.memory = Some(crate::runtime::SavedMemory {
            directory: sandbox.directory.clone(),
            fork: false,
            origin: None,
            transferred: false,
            checkpoint_id: None,
        });
        assert!(sandbox.start().await.is_err());
        assert!(sandbox.take_restore_error().is_some());
        let attempt = |name: &str| -> WorkerConfig {
            serde_json::from_reader(File::open(sandbox.directory.join(name)).unwrap()).unwrap()
        };
        let restore = attempt("worker-restore.log");
        let cold = attempt("worker.log");
        assert_eq!(restore.restore.as_ref(), Some(&sandbox.directory));
        if cfg!(target_arch = "aarch64") {
            assert_eq!(cold.restore, restore.restore, "unexpected cold boot");
        } else {
            assert_eq!(cold.restore, None);
        }
        assert_eq!(restore.disk, disk);
        assert_eq!(cold.disk, disk);
        assert_eq!(std::fs::read(disk).unwrap(), b"retained");
    }

    #[tokio::test]
    async fn a_started_sandbox_takes_a_new_network_policy_in_place() {
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"image").unwrap();
        let exe = std::env::current_exe().unwrap();
        let runtime = crate::Runtime::open(crate::RuntimeConfig::new(
            &exe,
            &exe,
            state.path().join("state"),
        ))
        .await
        .unwrap();
        let first =
            HttpConnectPolicy::new([crate::EgressEndpoint::new("first.example", 443).unwrap()])
                .unwrap();
        let second = HttpConnectPolicy::allowlist(["second.example"]).unwrap();
        let mut config = crate::SandboxConfig::new(&image);
        config.network = Network::HttpConnect(first.clone());
        let mut sandbox = runtime.create(config).await.unwrap();

        let sockets = tempfile::tempdir().unwrap();
        let path = sockets.path().join("egress.sock");
        let mut broker = crate::egress::Broker::bind(&path, first, None, None, Arc::default())
            .await
            .unwrap();
        let (host, _guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        fake.vm.egress = broker.policy();
        sandbox.phase = Phase::Running(Box::new(fake.vm));
        assert_eq!(
            connect_status(&path, "second.example:443").await,
            "HTTP/1.1 403"
        );

        sandbox
            .set_network(Network::HttpConnect(second.clone()))
            .unwrap();
        assert_eq!(sandbox.state().unwrap(), State::Running);
        assert_eq!(
            saved_network(&sandbox),
            Network::HttpConnect(second.clone())
        );
        assert_eq!(
            connect_status(&path, "first.example:443").await,
            "HTTP/1.1 403"
        );
        assert_ne!(
            connect_status(&path, "second.example:443").await,
            "HTTP/1.1 403"
        );

        sandbox.set_network(Network::Disabled).unwrap();
        assert_eq!(saved_network(&sandbox), Network::Disabled);
        assert_eq!(
            connect_status(&path, "second.example:443").await,
            "HTTP/1.1 403"
        );

        sandbox
            .set_network(Network::HttpConnect(second.clone()))
            .unwrap();
        assert_ne!(
            connect_status(&path, "second.example:443").await,
            "HTTP/1.1 403"
        );

        sandbox.set_network(Network::Disabled).unwrap();
        let (host, _guest) = UnixStream::pair().unwrap();
        let mut untrusted = running(host);
        untrusted.vm.egress = broker.policy();
        untrusted.vm.untrusted = Some("no CA bundle".into());
        sandbox.phase = Phase::Running(Box::new(untrusted.vm));
        let Err(Error::Guest(message)) = sandbox.set_network(Network::HttpConnect(second.clone()))
        else {
            panic!("a guest without the proxy's CA must keep its network off");
        };
        assert!(message.contains("no CA bundle"), "{message}");
        assert_eq!(saved_network(&sandbox), Network::Disabled);
        assert_eq!(
            connect_status(&path, "second.example:443").await,
            "HTTP/1.1 403"
        );
        sandbox.set_network(Network::Disabled).unwrap();
        assert_eq!(saved_network(&sandbox), Network::Disabled);
        sandbox.phase = Phase::Stopped;
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_binding_swap_that_fails_leaves_the_saved_secrets_as_they_were() {
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"image").unwrap();
        let exe = std::env::current_exe().unwrap();
        let policy = HttpConnectPolicy::allowlist(["api.example.com"]).unwrap();
        let store = crate::SecretStore::new();
        let scope = |name: &str| {
            store
                .create(
                    name,
                    crate::SecretValue::new(format!("{name}-value-1234")).unwrap(),
                    policy.clone(),
                )
                .unwrap()
                .id
        };
        let (first, second) = (scope("first"), scope("second"));
        let mut runtime_config = crate::RuntimeConfig::new(&exe, &exe, state.path().join("state"));
        runtime_config.secret_store = Some(store.clone());
        let runtime = crate::Runtime::open(runtime_config).await.unwrap();
        let mut config = crate::SandboxConfig::new(&image);
        config.network = Network::HttpConnect(policy.clone());
        config.secrets = [("TOKEN".to_string(), first)].into();
        let mut sandbox = runtime.create(config).await.unwrap();
        sandbox.bindings.poison();
        assert!(
            sandbox
                .update_secret_bindings([("TOKEN".to_string(), second)].into())
                .await
                .is_err()
        );
        let manifest: Manifest =
            serde_json::from_reader(File::open(sandbox.directory.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest.config.secrets,
            [("TOKEN".to_string(), first)].into()
        );
        assert_eq!(
            sandbox.config().secrets,
            [("TOKEN".to_string(), first)].into()
        );
        let session = crate::secrets::SecretSession::new(store.clone(), sandbox.bindings.clone());
        assert_eq!(
            session
                .environment()
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["TOKEN"]
        );
        sandbox
            .update_secret_bindings([("TOKEN".to_string(), second)].into())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn blocking_a_started_sandbox_works_with_secrets_and_explains_itself_at_start() {
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"image").unwrap();
        let exe = std::env::current_exe().unwrap();
        let first =
            HttpConnectPolicy::new([crate::EgressEndpoint::new("first.example", 443).unwrap()])
                .unwrap();
        let store = crate::SecretStore::new();
        let secret = store
            .create(
                "token",
                crate::SecretValue::new("token-value-123").unwrap(),
                first.clone(),
            )
            .unwrap();
        let mut runtime_config = crate::RuntimeConfig::new(&exe, &exe, state.path().join("state"));
        runtime_config.secret_store = Some(store);
        let runtime = crate::Runtime::open(runtime_config).await.unwrap();
        let mut config = crate::SandboxConfig::new(&image);
        config.network = Network::HttpConnect(first.clone());
        config.secrets = [("TOKEN".to_string(), secret.id)].into();
        let mut sandbox = runtime.create(config).await.unwrap();

        assert!(matches!(
            sandbox.set_network(Network::Disabled),
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(saved_network(&sandbox), Network::HttpConnect(first.clone()));

        let sockets = tempfile::tempdir().unwrap();
        let path = sockets.path().join("egress.sock");
        let mut broker =
            crate::egress::Broker::bind(&path, first.clone(), None, None, Arc::default())
                .await
                .unwrap();
        let (host, _guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        fake.vm.egress = broker.policy();
        sandbox.phase = Phase::Running(Box::new(fake.vm));

        let elsewhere = HttpConnectPolicy::allowlist(["second.example"]).unwrap();
        assert!(matches!(
            sandbox.set_network(Network::HttpConnect(elsewhere)),
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(saved_network(&sandbox), Network::HttpConnect(first.clone()));

        sandbox.set_network(Network::Disabled).unwrap();
        assert_eq!(saved_network(&sandbox), Network::Disabled);
        assert_eq!(
            connect_status(&path, "first.example:443").await,
            "HTTP/1.1 403"
        );

        sandbox.phase = Phase::Stopped;
        let Err(Error::InvalidInput(message)) = sandbox.start().await else {
            panic!("a blocked sandbox with secrets must not start");
        };
        assert!(message.contains("remove its secrets"), "{message}");
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn narrowing_drops_unreachable_secrets_before_any_request_can_carry_them() {
        narrow_with_a_request_in_flight(false).await;
    }

    #[tokio::test]
    async fn widening_again_at_once_does_not_revive_a_request_holding_a_dropped_secret() {
        narrow_with_a_request_in_flight(true).await;
    }

    #[allow(clippy::too_many_lines)]
    async fn narrow_with_a_request_in_flight(widen_again: bool) {
        use crate::secret_https::{Authority, Inspection};
        const VALUE: &str = "DroppedSecretValue1234";
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"image").unwrap();
        let exe = std::env::current_exe().unwrap();
        let api = crate::EgressEndpoint::new("api.example.com", 443).unwrap();
        let wide = HttpConnectPolicy::allowlist(["api.example.com", "other.example"]).unwrap();
        let narrow = HttpConnectPolicy::allowlist(["other.example"]).unwrap();
        let store = crate::SecretStore::new();
        let api_secret = store
            .create(
                "api",
                crate::SecretValue::new(VALUE).unwrap(),
                HttpConnectPolicy::new([api.clone()]).unwrap(),
            )
            .unwrap();
        let other_secret = store
            .create(
                "other",
                crate::SecretValue::new("OtherSecretValue5678").unwrap(),
                HttpConnectPolicy::allowlist(["other.example"]).unwrap(),
            )
            .unwrap();
        assert_eq!(
            store
                .unreachable(
                    [api_secret.id, other_secret.id],
                    &Network::HttpConnect(narrow.clone())
                )
                .unwrap(),
            [api_secret.id].into()
        );
        let mut runtime_config = crate::RuntimeConfig::new(&exe, &exe, state.path().join("state"));
        runtime_config.secret_store = Some(store.clone());
        let runtime = crate::Runtime::open(runtime_config).await.unwrap();
        let mut config = crate::SandboxConfig::new(&image);
        config.network = Network::HttpConnect(wide.clone());
        config.secrets = [
            ("API_TOKEN".to_string(), api_secret.id),
            ("OTHER_TOKEN".to_string(), other_secret.id),
        ]
        .into();
        let mut sandbox = runtime.create(config).await.unwrap();

        let upstream_authority = Authority::new().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let upstream_config = upstream_authority.test_server_config("api.example.com");
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (ended, mut upstream_ended) = watch::channel(false);
        let upstream = {
            let received = received.clone();
            tokio::spawn(async move {
                let (remote, _) = listener.accept().await.unwrap();
                if let Ok(mut remote) = tokio_rustls::TlsAcceptor::from(upstream_config)
                    .accept(remote)
                    .await
                {
                    let mut block = [0u8; 1024];
                    while let Ok(count) = remote.read(&mut block).await {
                        if count == 0 {
                            break;
                        }
                        received.lock().unwrap().extend_from_slice(&block[..count]);
                    }
                }
                ended.send_replace(true);
            })
        };
        let mut authority = Authority::new().unwrap();
        authority.trust_test_authority(&upstream_authority);
        authority.route_test_endpoint(api.clone(), address);
        let authority = Arc::new(authority);
        let sockets = tempfile::tempdir().unwrap();
        let path = sockets.path().join("egress.sock");
        let inspected = crate::secrets::SecretSession::new(store.clone(), sandbox.bindings.clone());
        let mut broker = crate::egress::Broker::bind(
            &path,
            wide.clone(),
            Some(Inspection::new(authority.clone(), inspected.clone())),
            None,
            Arc::default(),
        )
        .await
        .unwrap();
        let (host, _guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        fake.vm.egress = broker.policy();
        sandbox.phase = Phase::Running(Box::new(fake.vm));

        let mut client = UnixStream::connect(&path).await.unwrap();
        client
            .write_all(b"CONNECT api.example.com:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut established = [0u8; 39];
        client.read_exact(&mut established).await.unwrap();
        assert!(established.starts_with(b"HTTP/1.1 200"));
        let mut client = tokio_rustls::TlsConnector::from(authority.test_client_config())
            .connect(
                rustls::pki_types::ServerName::try_from("api.example.com").unwrap(),
                client,
            )
            .await
            .unwrap();
        let placeholder = store.get(api_secret.id).unwrap().unwrap().placeholder;
        client
            .write_all(
                format!(
                    "POST / HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer {placeholder}\r\nContent-Length: 4\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while inspected.requests() < 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();

        assert!(matches!(
            sandbox.set_network_and_secrets(
                Network::HttpConnect(narrow.clone()),
                [("API_TOKEN".to_string(), api_secret.id)].into(),
            ),
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(saved_network(&sandbox), Network::HttpConnect(wide.clone()));
        let session = crate::secrets::SecretSession::new(store.clone(), sandbox.bindings.clone());
        assert_eq!(session.environment().unwrap().len(), 2);

        sandbox
            .set_network_and_secrets(
                Network::HttpConnect(narrow.clone()),
                [("OTHER_TOKEN".to_string(), other_secret.id)].into(),
            )
            .unwrap();
        if widen_again {
            sandbox
                .set_network(Network::HttpConnect(wide.clone()))
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), sandbox.network_settled())
            .await
            .unwrap();
        let _ = client.write_all(b"body").await;
        let _ = client.flush().await;
        tokio::time::timeout(
            Duration::from_secs(5),
            upstream_ended.wait_for(|ended| *ended),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            !String::from_utf8_lossy(&received.lock().unwrap()).contains(VALUE),
            "the dropped secret reached its host after the update"
        );
        let current = if widen_again { wide } else { narrow };
        assert_eq!(saved_network(&sandbox), Network::HttpConnect(current));
        let manifest: Manifest =
            serde_json::from_reader(File::open(sandbox.directory.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest.config.secrets,
            [("OTHER_TOKEN".to_string(), other_secret.id)].into()
        );
        assert_eq!(
            session
                .environment()
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["OTHER_TOKEN"]
        );
        assert_eq!(
            connect_status(&path, "api.example.com:443").await == "HTTP/1.1 403",
            !widen_again
        );

        sandbox.phase = Phase::Stopped;
        broker.shutdown().await.unwrap();
        upstream.abort();
    }

    #[tokio::test]
    async fn commands_reach_the_proxy_in_every_mode_and_trust_its_ca_only_once_installed() {
        let state = tempfile::tempdir().unwrap();
        let image = state.path().join("base.raw");
        std::fs::write(&image, b"image").unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut runtime_config = crate::RuntimeConfig::new(&exe, &exe, state.path().join("state"));
        runtime_config.secret_store = Some(crate::SecretStore::new());
        let runtime = crate::Runtime::open(runtime_config).await.unwrap();
        let mut sandbox = runtime
            .create(crate::SandboxConfig::new(&image))
            .await
            .unwrap();
        for untrusted in [None, Some("no CA bundle".to_string())] {
            let (host, _guest) = UnixStream::pair().unwrap();
            let mut fake = running(host);
            fake.vm.untrusted = untrusted.clone();
            sandbox.phase = Phase::Running(Box::new(fake.vm));
            let command = sandbox.prepare_command(Command::new("/bin/true")).unwrap();
            assert_eq!(saved_network(&sandbox), Network::Disabled);
            for name in ["HTTPS_PROXY", "https_proxy", "http_proxy"] {
                assert_eq!(command.env[name], "http://127.0.0.1:3128");
            }
            for name in ["NO_PROXY", "no_proxy"] {
                let bypassed: Vec<&str> = command.env[name].split(',').collect();
                for local in ["localhost", "127.0.0.1", "::1", "0.0.0.0", "sandbox"] {
                    assert!(bypassed.contains(&local), "{name} misses {local}");
                }
            }
            assert_eq!(
                command.env.get("SSL_CERT_FILE").map(String::as_str),
                untrusted.is_none().then_some("/tmp/kumoba-ca-bundle.pem"),
            );
        }
        let (host, _guest) = UnixStream::pair().unwrap();
        sandbox.phase = Phase::Running(Box::new(running(host).vm));
        let own = Command::new("/bin/true")
            .env("SSL_CERT_FILE", "/srv/own.pem")
            .env("NODE_EXTRA_CA_CERTS", "/srv/own.pem")
            .env("NO_PROXY", "intranet.local");
        let blocked = sandbox.prepare_command(own.clone()).unwrap();
        assert_eq!(blocked.env["SSL_CERT_FILE"], "/srv/own.pem");
        assert_eq!(blocked.env["NODE_EXTRA_CA_CERTS"], "/srv/own.pem");
        assert_eq!(blocked.env["CURL_CA_BUNDLE"], "/tmp/kumoba-ca-bundle.pem");
        assert_eq!(blocked.env["NO_PROXY"], "intranet.local");
        sandbox
            .set_network(Network::HttpConnect(HttpConnectPolicy::public_web()))
            .unwrap();
        let networked = sandbox.prepare_command(own).unwrap();
        assert_eq!(networked.env["SSL_CERT_FILE"], "/tmp/kumoba-ca-bundle.pem");
        assert_eq!(networked.env["NODE_EXTRA_CA_CERTS"], "/tmp/kumoba-ca.pem");
        sandbox.phase = Phase::Stopped;
    }

    async fn answer(guest: &mut UnixStream, event: ExecEvent) {
        let _: Request = receive(guest).await.unwrap();
        send(guest, &event).await.unwrap();
        assert_eq!(guest.read_u8().await.unwrap(), 1);
    }

    async fn exec(vm: &mut Running) -> Result<(Termination, bool)> {
        exec_within(vm, Duration::from_secs(5)).await
    }

    async fn exec_within(vm: &mut Running, timeout: Duration) -> Result<(Termination, bool)> {
        vm.exec(
            Request::Hello,
            timeout,
            1024,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut crate::execution::Progress::default(),
        )
        .await
    }

    #[tokio::test]
    async fn a_command_that_fails_to_start_keeps_the_agent_connection() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        let peer = tokio::spawn(async move {
            answer(
                &mut guest,
                ExecEvent::Failed {
                    message: "No such file or directory".into(),
                },
            )
            .await;
            answer(
                &mut guest,
                ExecEvent::Finished {
                    code: Some(0),
                    signal: None,
                    timed_out: false,
                    truncated: false,
                },
            )
            .await;
        });
        assert!(matches!(exec(&mut fake.vm).await, Err(Error::Guest(_))));
        assert!(!fake.vm.tainted);
        assert!(fake.killed.try_recv().is_err());
        assert_eq!(
            exec(&mut fake.vm).await.unwrap(),
            (Termination::Exited(0), false)
        );
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn a_broken_exec_stream_still_stops_the_vm() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        let peer = tokio::spawn(async move {
            let _: Request = receive(&mut guest).await.unwrap();
            send(
                &mut guest,
                &ExecEvent::Finished {
                    code: Some(0),
                    signal: Some(9),
                    timed_out: false,
                    truncated: false,
                },
            )
            .await
            .unwrap();
        });
        assert!(matches!(exec(&mut fake.vm).await, Err(Error::Protocol(_))));
        assert!(fake.vm.tainted);
        assert!(fake.killed.try_recv().is_ok());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn a_command_past_its_timeout_still_stops_the_vm() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        let peer = tokio::spawn(async move {
            let _: Request = receive(&mut guest).await.unwrap();
            guest
        });
        assert_eq!(
            exec_within(&mut fake.vm, Duration::from_millis(50))
                .await
                .unwrap(),
            (Termination::TimedOut, true)
        );
        assert!(fake.vm.tainted);
        assert!(fake.killed.try_recv().is_ok());
        drop(peer.await.unwrap());
    }

    #[tokio::test]
    async fn a_worker_exit_during_exec_still_stops_the_vm() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut fake = running(host);
        let exit = fake.exit.clone();
        let peer = tokio::spawn(async move {
            let _: Request = receive(&mut guest).await.unwrap();
            exit.send(Some(crate::VmExit {
                at: std::time::SystemTime::now(),
                status: Err("worker crashed".into()),
            }))
            .unwrap();
            guest
        });
        assert!(matches!(
            exec(&mut fake.vm).await,
            Err(Error::OutcomeUnknown(_))
        ));
        assert!(fake.vm.tainted);
        assert!(fake.killed.try_recv().is_ok());
        drop(peer.await.unwrap());
    }
}

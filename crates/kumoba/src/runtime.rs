pub mod transfer;
use crate::admission::{Admission, Need, Slot};
use crate::{DiskMode, Error, Result, RuntimeConfig, Sandbox, SandboxConfig, SandboxId};
use fs2::FileExt;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const DIGEST_CACHE_CAPACITY: usize = 4096;
const HASH_BUFFER_BYTES: usize = 256 * 1024;
const ARCHIVE_READ_BUFFER_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mode: u32,
    mtime: (i64, i64),
}

impl FileStamp {
    pub(crate) fn of(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;

        let meta = std::fs::metadata(path)?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mode: meta.mode(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        })
    }

    fn is_readonly(self) -> bool {
        self.mode & 0o222 == 0
    }
}

#[derive(Default)]
pub(crate) struct DigestCache {
    entries: HashMap<FileStamp, String>,
    order: VecDeque<FileStamp>,
}

impl DigestCache {
    fn get(&self, stamp: &FileStamp) -> Option<&str> {
        self.entries.get(stamp).map(String::as_str)
    }

    fn insert(&mut self, stamp: FileStamp, digest: String) {
        if !stamp.is_readonly() || self.entries.contains_key(&stamp) {
            return;
        }
        while self.entries.len() >= DIGEST_CACHE_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(stamp, digest);
        self.order.push_back(stamp);
    }
}

pub(crate) struct Inner {
    pub config: RuntimeConfig,
    pub admission: Arc<Admission>,
    pub disk: Arc<crate::disk_space::DiskGuard>,
    pub clones: std::sync::Mutex<Option<bool>>,
    pub _lock: File,
    pub authority: Option<Arc<crate::secret_https::Authority>>,
    pub disk_mode: DiskMode,
    pub bases: crate::bases::Bases,
    pub digests: std::sync::Mutex<DigestCache>,
    pub checkpoints: Arc<crate::checkpoint::CheckpointStore>,
}
impl Inner {
    fn uses_bases(&self) -> bool {
        matches!(self.disk_mode, DiskMode::Reflink | DiskMode::Layer)
    }

    pub(crate) fn pinned(&self, source: &Path) -> bool {
        source.starts_with(self.config.state_dir.join("snapshots"))
            || source.starts_with(
                self.config
                    .state_dir
                    .join(crate::checkpoint::CHECKPOINT_DIR),
            )
    }

    pub(crate) fn record_digest(&self, path: &Path, digest: &str) {
        let Ok(stamp) = FileStamp::of(path) else {
            return;
        };
        if !stamp.is_readonly() {
            return;
        }
        let mut cache = self
            .digests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(stamp, digest.to_owned());
    }

    pub(crate) fn hash_file_cached(&self, path: &Path) -> Result<String> {
        let before = FileStamp::of(path)?;
        if before.is_readonly() {
            let cache = self
                .digests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(digest) = cache.get(&before) {
                return Ok(digest.to_owned());
            }
        }
        let digest = hash_file(path)?;
        if before.is_readonly() && FileStamp::of(path).is_ok_and(|after| after == before) {
            let mut cache = self
                .digests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.insert(before, digest.clone());
        }
        Ok(digest)
    }

    pub(crate) fn verify_pinned(&self, path: &Path, expected: &str) -> Result<()> {
        if self.hash_file_cached(path)? != expected {
            return Err(Error::Integrity);
        }
        Ok(())
    }

    pub(crate) fn copy_claimed(
        &self,
        copy: crate::disk_copy::CopyHook,
        source: &Path,
        target: &Path,
        spare: u64,
    ) -> Result<u64> {
        let directory = target.parent().unwrap_or_else(|| Path::new("/"));
        let clones = self.clones();
        let claim = self.disk.claim_leaving(
            crate::disk_copy::bytes_needed(&[source.to_path_buf()], directory, clones)?,
            spare,
        )?;
        claim.writing_into(directory);
        Self::copy_into(&claim, copy, source, target, clones)
    }

    fn copy_disk_files(&self, disk: Disk, from: &Path, to: &Path) -> Result<()> {
        match disk {
            Disk::Raw => {
                self.copy_claimed(
                    crate::disk_copy::copy_disk,
                    &from.join("root.raw"),
                    &to.join("root.raw"),
                    0,
                )?;
            }
            Disk::Layer => {
                self.link_or_copy(
                    |from, to| std::fs::hard_link(from, to),
                    &from.join(crate::layer::BASE_FILE),
                    &to.join(crate::layer::BASE_FILE),
                )?;
                self.copy_claimed(
                    crate::disk_copy::copy_disk,
                    &from.join(crate::layer::LAYER_FILE),
                    &to.join(crate::layer::LAYER_FILE),
                    0,
                )?;
            }
        }
        Ok(())
    }

    fn create_fork(
        self: Arc<Self>,
        config: SandboxConfig,
        disk: Disk,
        source: &Path,
        memory: PathBuf,
        mount_ids: Vec<kumoba_protocol::MountIdentity>,
        checkpoint_id: Option<crate::CheckpointId>,
    ) -> Result<Sandbox> {
        self.admission.check(config.memory_mib.into())?;
        let _ckpt_guard = match checkpoint_id {
            Some(cid) => Some(self.checkpoints.acquire_ref(&cid.to_string())?),
            None => None,
        };
        let id = SandboxId(uuid::Uuid::new_v4());
        let parent = self.config.state_dir.join("sandboxes");
        let staging = tempfile::Builder::new()
            .prefix(".creating-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&parent)?;
        self.copy_disk_files(disk, source, staging.path())?;
        let (written, _) = disk.worker(staging.path());
        std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o600))?;
        File::open(&written)?.sync_all()?;
        let manifest = Manifest {
            version: disk.manifest_version(),
            id,
            config,
            clean: true,
            disk,
            mount_ids,
            memory: Some(SavedMemory {
                directory: memory,
                fork: true,
                origin: None,
                transferred: false,
                checkpoint_id: None,
            }),
            checkpoint_id,
        };
        save_manifest(staging.path(), &manifest)?;
        let directory = parent.join(id.to_string());
        let lock = locked(&staging.path().join("disk.lock"))?;
        let parent_dir = File::open(&parent)?;
        std::fs::rename(staging.path(), &directory)?;
        let _ = staging.keep();
        if let Err(error) = parent_dir.sync_all() {
            let _ = std::fs::remove_dir_all(&directory);
            return Err(error.into());
        }
        if let Some(cid) = checkpoint_id
            && let Err(error) = self.checkpoints.register_sandbox(cid, id)
        {
            let _ = std::fs::remove_dir_all(&directory);
            return Err(error);
        }
        Ok(Sandbox::new(self, directory, manifest, lock))
    }

    pub(crate) fn link_or_copy(
        &self,
        link: impl Fn(&Path, &Path) -> std::io::Result<()>,
        base: &Path,
        target: &Path,
    ) -> Result<()> {
        match link(base, target) {
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                self.copy_claimed(crate::disk_copy::copy_disk, base, target, 0)?;
                std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o400))?;
                File::open(target)?.sync_all()?;
                Ok(())
            }
            result => Ok(result?),
        }
    }

    pub(crate) fn place_disk(
        &self,
        source: &Path,
        directory: &Path,
        digest: Option<&str>,
        copy: crate::disk_copy::CopyHook,
    ) -> Result<Disk> {
        let raw = directory.join("root.raw");
        let verify = |path: &Path| match digest {
            Some(digest) if hash_file(path)? != digest => Err(Error::Integrity),
            _ => Ok(()),
        };
        let mut build = |from: &Path, to: &Path| self.copy_claimed(copy, from, to, 0);
        match self.disk_mode {
            DiskMode::Layer => {
                let place = |base: &Path| -> Result<Disk> {
                    let _claim = self.disk.claim(0)?;
                    let linked = directory.join(crate::layer::BASE_FILE);
                    self.link_or_copy(|from, to| std::fs::hard_link(from, to), base, &linked)?;
                    crate::layer::create(
                        &directory.join(crate::layer::LAYER_FILE),
                        std::fs::metadata(&linked)?.len(),
                    )?;
                    Ok(Disk::Layer)
                };
                if self.pinned(source) {
                    if let Some(digest) = digest {
                        self.verify_pinned(source, digest)?;
                    }
                    return place(source);
                }
                self.bases.with_base(source, &mut build, |base| {
                    if let Some(digest) = digest {
                        self.bases.verify(base, digest)?;
                        self.record_digest(base, digest);
                    }
                    place(base)
                })
            }
            DiskMode::Reflink if !self.pinned(source) => {
                self.bases.with_base(source, &mut build, |base| {
                    if let Some(digest) = digest {
                        self.bases.verify(base, digest)?;
                        self.record_digest(base, digest);
                    }
                    self.copy_claimed(crate::disk_copy::copy_disk, base, &raw, 0)?;
                    Ok(Disk::Raw)
                })
            }
            _ if self.pinned(source) => {
                if let Some(digest) = digest {
                    let before = FileStamp::of(source)?;
                    self.verify_pinned(source, digest)?;
                    self.copy_claimed(copy, source, &raw, 0)?;
                    let unchanged = FileStamp::of(source).is_ok_and(|after| after == before)
                        && std::fs::metadata(&raw).is_ok_and(|meta| meta.len() == before.len);
                    if !unchanged && hash_file(&raw)? != digest {
                        return Err(Error::Integrity);
                    }
                } else {
                    self.copy_claimed(copy, source, &raw, 0)?;
                }
                Ok(Disk::Raw)
            }
            _ => {
                self.copy_claimed(copy, source, &raw, 0)?;
                verify(&raw)?;
                Ok(Disk::Raw)
            }
        }
    }

    pub(crate) fn validate_secrets(&self, config: &SandboxConfig) -> Result<()> {
        if config.secrets.is_empty() {
            return Ok(());
        }
        let store = self
            .config
            .secret_store
            .as_ref()
            .ok_or_else(|| Error::InvalidInput("runtime has no host secret store".into()))?;
        let crate::Network::HttpConnect(policy) = &config.network else {
            return Err(Error::InvalidInput(
                "a sandbox with secrets needs an open or allowlist network; remove its secrets or change its network".into(),
            ));
        };
        store.validate_bindings(&config.secrets, policy)
    }

    pub(crate) fn clones(&self) -> bool {
        let mut known = self
            .clones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if known.is_none() {
            *known = crate::disk_copy::clones_in(&self.config.state_dir.join("sandboxes"));
        }
        known.unwrap_or(false)
    }

    pub(crate) fn copy_into(
        claim: &crate::DiskClaim,
        copy: crate::disk_copy::CopyHook,
        source: &Path,
        target: &Path,
        clones: bool,
    ) -> Result<u64> {
        let directory = target.parent().unwrap_or_else(|| Path::new("/"));
        let estimated = crate::disk_copy::bytes_needed(&[source.to_path_buf()], directory, clones)?;
        let full = crate::disk_copy::bytes_needed(&[source.to_path_buf()], directory, false)?;
        copy(source, target, &mut || {
            claim.grow(full.saturating_sub(estimated))
        })
    }

    pub(crate) fn slot(&self, need: Need, reservation: Option<Reservation>) -> Result<Slot> {
        let Some(Reservation { slot }) = reservation else {
            return self.admission.try_admit(need);
        };
        if !slot.belongs_to(&self.admission) {
            return Err(Error::InvalidInput(
                "the reservation belongs to another runtime".into(),
            ));
        }
        let held = slot.need();
        if held.macos != need.macos || held.memory_mib < need.memory_mib {
            return Err(Error::InvalidInput(
                "the reservation does not cover this sandbox's kind and memory".into(),
            ));
        }
        Ok(slot)
    }
}

#[must_use = "a reservation holds a running slot until it is dropped or a start takes it"]
pub struct Reservation {
    slot: Slot,
}

impl Reservation {
    pub(crate) fn from_slot(slot: Slot) -> Self {
        Self { slot }
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let need = self.slot.need();
        f.debug_struct("Reservation")
            .field("macos", &need.macos)
            .field("memory_mib", &need.memory_mib)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Capacity {
    pub running: usize,
    pub max_running: usize,
    pub macos_running: usize,
    pub macos_max_running: usize,
    pub memory_mib_in_use: u64,
    pub memory_mib_budget: Option<u64>,
}

#[derive(Clone)]
pub struct Runtime {
    pub(crate) inner: Arc<Inner>,
}

pub struct Importing<R> {
    inner: Arc<Inner>,
    reading: crate::archive::Reading<tokio::io::BufReader<R>>,
}

impl<R: tokio::io::AsyncRead + Unpin> Importing<R> {
    pub fn info(&self) -> &crate::ArchiveInfo {
        &self.reading.info
    }

    /// Completes importing the archive into a new [`Sandbox`] configured with `config`.
    ///
    /// # Errors
    ///
    /// Returns an error if validation fails, disk space or admission checks fail, reading the
    /// archive stream fails, or persisting the sandbox fails.
    pub async fn finish(self, mut config: SandboxConfig) -> Result<Sandbox> {
        let Self { inner, reading } = self;
        config.vcpus = reading.info.vcpus;
        config.memory_mib = reading.info.memory_mib;
        config.mounts.clear();
        config.validate()?;
        inner.validate_secrets(&config)?;
        inner.admission.check(config.memory_mib.into())?;
        let data_bytes = reading.info.data_bytes;
        let prepared = inner.clone();
        let (claim, staging, id, directory) = tokio::task::spawn_blocking(move || -> Result<_> {
            let claim = prepared.disk.claim(data_bytes)?;
            let id = SandboxId(uuid::Uuid::new_v4());
            let parent = prepared.config.state_dir.join("sandboxes");
            let staging = tempfile::Builder::new()
                .prefix(".creating-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in(&parent)?;
            claim.writing_into(staging.path());
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(staging.path().join("root.raw"))?;
            Ok((claim, staging, id, parent.join(id.to_string())))
        })
        .await??;
        config.image = directory.join("root.raw");
        reading.copy_into(&staging.path().join("root.raw")).await?;
        tokio::task::spawn_blocking(move || -> Result<Sandbox> {
            let manifest = Manifest {
                version: Disk::Raw.manifest_version(),
                id,
                config,
                clean: true,
                disk: Disk::Raw,
                mount_ids: Vec::new(),
                memory: None,
                checkpoint_id: None,
            };
            save_manifest(staging.path(), &manifest)?;
            std::fs::rename(staging.path(), &directory)?;
            let _ = staging.keep();
            drop(claim);
            File::open(directory.parent().unwrap_or_else(|| Path::new("/")))?.sync_all()?;
            let lock = locked(&directory.join("disk.lock"))?;
            Ok(Sandbox::new(inner, directory, manifest, lock))
        })
        .await?
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub(crate) directory: PathBuf,
}
impl Snapshot {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.directory
    }
}

pub const MAX_RUNNING_LIMIT: usize = 1024;
pub(crate) const MACOS_VM_LIMIT: usize = 2;
pub const MACHINE_FILES: [&str; 3] = ["root.raw", "aux.img", "machine.json"];

#[derive(Deserialize)]
struct MachineShape {
    cpus: u8,
    memory_mib: u32,
}

pub(crate) fn is_machine(directory: &Path) -> bool {
    directory.join("machine.json").is_file()
}

fn machine_shape(directory: &Path) -> Result<MachineShape> {
    Ok(serde_json::from_slice(&std::fs::read(
        directory.join("machine.json"),
    )?)?)
}

// Older runtimes clear saved memory before boot and fall back to a cold
// boot. They must reject a native save instead of consuming it as libkrun.
pub(crate) const MACOS_SAVED: u32 = 4;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub version: u32,
    pub id: SandboxId,
    pub config: SandboxConfig,
    pub clean: bool,
    #[serde(default)]
    pub disk: Disk,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<SavedMemory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mount_ids: Vec<kumoba_protocol::MountIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<crate::CheckpointId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SavedMemory {
    pub directory: PathBuf,
    #[serde(default)]
    pub fork: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<transfer::Origin>,
    #[serde(default)]
    pub transferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<crate::CheckpointId>,
}

pub const MAX_FORKS: usize = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Disk {
    #[default]
    Raw,
    Layer,
}

impl Disk {
    pub(crate) fn manifest_version(self) -> u32 {
        match self {
            Self::Raw => 2,
            Self::Layer => 3,
        }
    }

    pub(crate) fn worker(self, directory: &Path) -> (PathBuf, kumoba_protocol::DiskFormat) {
        match self {
            Self::Raw => (directory.join("root.raw"), kumoba_protocol::DiskFormat::Raw),
            Self::Layer => (
                directory.join(crate::layer::LAYER_FILE),
                kumoba_protocol::DiskFormat::Qcow2 {
                    backing: directory.join(crate::layer::BASE_FILE),
                },
            ),
        }
    }
}

fn disk_mode(requested: Option<DiskMode>, bases: &Path) -> Result<DiskMode> {
    if requested == Some(DiskMode::Copy) {
        return Ok(DiskMode::Copy);
    }
    let reflinks = crate::disk_copy::clones_in(bases).unwrap_or(false);
    match requested {
        Some(DiskMode::Reflink) if !reflinks => Err(Error::InvalidInput(
            "the state directory's filesystem cannot clone files".into(),
        )),
        Some(mode) => Ok(mode),
        None if cfg!(target_os = "macos") => Ok(DiskMode::Layer),
        None if reflinks => Ok(DiskMode::Reflink),
        None if cfg!(target_os = "linux") => Ok(DiskMode::Layer),
        None => Ok(DiskMode::Copy),
    }
}
#[derive(Serialize, Deserialize)]
pub(crate) struct SnapshotManifest {
    pub version: u32,
    pub config: SandboxConfig,
    pub sha256: String,
    #[serde(default)]
    pub architecture: Option<String>,
}

impl Runtime {
    /// Opens or initializes a [`Runtime`] backed by `config.state_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid, required paths cannot be canonicalized,
    /// the state directory lock is held by another process, or filesystem setup fails.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn open(mut config: RuntimeConfig) -> Result<Self> {
        if !(1..=MAX_RUNNING_LIMIT).contains(&config.max_running)
            || config.boot_timeout.is_zero()
            || config.stop_timeout.is_zero()
        {
            return Err(Error::InvalidInput(
                "capacity and timeouts must be positive".into(),
            ));
        }
        if let Some(budget) = config.memory_budget_mib
            && budget < u64::from(*crate::SANDBOX_MEMORY_MIB.start())
        {
            return Err(Error::InvalidInput(format!(
                "a memory budget of {budget} MiB holds no sandbox; the smallest takes {} MiB",
                crate::SANDBOX_MEMORY_MIB.start()
            )));
        }
        config.worker = std::fs::canonicalize(&config.worker)?;
        config.firmware = std::fs::canonicalize(&config.firmware)?;
        private_dir(&config.state_dir)?;
        config.state_dir = std::fs::canonicalize(&config.state_dir)?;
        let lock = locked(&config.state_dir.join("owner.lock"))?;
        private_dir(&config.state_dir.join("sandboxes"))?;
        private_dir(&config.state_dir.join("snapshots"))?;
        for kind in ["sandboxes", "snapshots"] {
            sweep_staging(&config.state_dir.join(kind));
        }
        let checkpoints = crate::checkpoint::CheckpointStore::open(&config.state_dir)?;
        let clones = std::sync::Mutex::new(crate::disk_copy::clones_in(
            &config.state_dir.join("sandboxes"),
        ));
        let disk = crate::disk_space::DiskGuard::measured_by(
            config.state_dir.clone(),
            config.min_free_disk_bytes,
            config.disk_probe.clone(),
        );
        let bases = config.state_dir.join("bases");
        if let Err(Error::InvalidInput(message)) = private_dir(&bases) {
            return Err(Error::InvalidInput(message));
        }
        let disk_mode = disk_mode(config.disk_mode, &bases)?;
        let bases = crate::bases::Bases::new(bases);
        let _ = bases.collect();
        let trash = config.state_dir.join("trash");
        private_dir(&trash)?;
        for entry in std::fs::read_dir(&trash)? {
            let entry = entry?;
            let is_trash_entry = entry.file_type()?.is_dir()
                && entry.file_name().to_str().is_some_and(|s| {
                    let raw = s.strip_prefix("ckpt-").unwrap_or(s);
                    uuid::Uuid::parse_str(raw).is_ok()
                });
            if is_trash_entry {
                remove_trash(&entry.path())?;
            }
        }
        let admission =
            Admission::new(config.max_running, MACOS_VM_LIMIT, config.memory_budget_mib);
        let authority = config
            .secret_store
            .as_ref()
            .map(|_| crate::secret_https::Authority::new())
            .transpose()?
            .map(Arc::new);
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                admission,
                disk,
                clones,
                _lock: lock,
                authority,
                disk_mode,
                bases,
                digests: std::sync::Mutex::new(DigestCache::default()),
                checkpoints,
            }),
        })
    }

    /// Creates a new stopped [`Sandbox`] from `config`.
    ///
    /// # Errors
    ///
    /// Returns an error if validation fails, disk space is insufficient, or copying/preparing
    /// the sandbox disk fails.
    pub async fn create(&self, config: SandboxConfig) -> Result<Sandbox> {
        self.create_verified(config, None).await
    }

    /// Reserves a running slot for a sandbox with `config`, waiting up to `wait`.
    ///
    /// # Errors
    ///
    /// Returns an error if `config` is invalid or capacity does not become available before `wait`
    /// elapses.
    pub async fn reserve(&self, config: &SandboxConfig, wait: Duration) -> Result<Reservation> {
        config.validate()?;
        self.inner.validate_secrets(config)?;
        let deadline = tokio::time::Instant::now() + wait;
        let need = if is_machine(&config.image) {
            Need {
                memory_mib: machine_shape(&config.image)?.memory_mib.into(),
                macos: true,
            }
        } else {
            Need {
                memory_mib: config.memory_mib.into(),
                macos: false,
            }
        };
        let slot = self.inner.admission.admit(need, deadline).await?;
        Ok(Reservation { slot })
    }

    /// Measures available and total disk space for this runtime's state directory.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the configured disk probe fails.
    pub fn disk_space(&self) -> std::io::Result<crate::DiskSpace> {
        self.inner.disk.space()
    }

    #[must_use]
    pub fn min_free_disk_bytes(&self) -> u64 {
        self.inner.disk.min_free_bytes()
    }

    /// Reserves `bytes` against this runtime's disk-space guard.
    ///
    /// # Errors
    ///
    /// Returns [`Error::DiskFull`] if the claim would breach the free-space floor, or
    /// [`Error::Io`] if querying disk space fails.
    pub fn claim_disk(&self, bytes: u64) -> Result<crate::DiskClaim> {
        self.inner.disk.claim(bytes)
    }

    #[must_use]
    pub fn disk_mode(&self) -> DiskMode {
        self.inner.disk_mode
    }

    /// Begins reading a sandbox disk archive from `reader`.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive header is invalid or reading from `reader` fails.
    pub async fn read_archive<R: tokio::io::AsyncRead + Unpin>(
        &self,
        reader: R,
    ) -> Result<Importing<R>> {
        let reader = tokio::io::BufReader::with_capacity(ARCHIVE_READ_BUFFER_BYTES, reader);
        Ok(Importing {
            inner: self.inner.clone(),
            reading: crate::archive::Reading::start(reader).await?,
        })
    }

    /// Removes stale cached base images from this runtime's base store.
    ///
    /// # Errors
    ///
    /// Returns an error if scanning or removing files in the base directory fails.
    pub fn collect_bases(&self) -> Result<()> {
        self.inner.bases.collect()
    }

    #[must_use]
    pub fn base_ready(&self, image: &Path) -> Option<bool> {
        let source = std::fs::canonicalize(image).ok()?;
        (self.inner.uses_bases() && !is_machine(&source) && source.is_file())
            .then(|| self.inner.pinned(&source) || self.inner.bases.ready(&source))
    }

    /// Pre-warms the shared base image cache for `image`, keeping `spare_bytes` free on disk.
    ///
    /// # Errors
    ///
    /// Returns an error if `image` cannot be canonicalized, disk space is insufficient, or
    /// copying into the base store fails.
    pub async fn prepare_base(&self, image: &Path, spare_bytes: u64) -> Result<()> {
        let inner = self.inner.clone();
        let image = image.to_path_buf();
        let (done, result) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("kumoba-base".into())
            .spawn(move || {
                let prepared =
                    std::fs::canonicalize(&image)
                        .map_err(Error::from)
                        .and_then(|source| {
                            if !inner.uses_bases() || is_machine(&source) || inner.pinned(&source) {
                                return Ok(());
                            }
                            inner.bases.with_base(
                                &source,
                                &mut |from, to| {
                                    inner.copy_claimed(
                                        crate::disk_copy::copy_disk,
                                        from,
                                        to,
                                        spare_bytes,
                                    )
                                },
                                |_| Ok(()),
                            )
                        });
                let _ = done.send(prepared);
            })?;
        result.await.map_err(|_| {
            Error::Io(std::io::Error::other(
                "preparing the shared disk stopped unexpectedly",
            ))
        })?
    }

    #[must_use]
    pub fn capacity(&self) -> Capacity {
        let usage = self.inner.admission.usage();
        Capacity {
            running: usage.running,
            max_running: self.inner.config.max_running,
            macos_running: usage.macos,
            macos_max_running: MACOS_VM_LIMIT,
            memory_mib_in_use: usage.memory_mib,
            memory_mib_budget: self.inner.admission.budget_mib(),
        }
    }

    pub(crate) async fn create_verified(
        &self,
        config: SandboxConfig,
        digest: Option<String>,
    ) -> Result<Sandbox> {
        self.create_verified_with_copy(config, digest, crate::disk_copy::copy_disk)
            .await
    }

    pub(crate) async fn create_verified_with_copy(
        &self,
        mut config: SandboxConfig,
        digest: Option<String>,
        copy: crate::disk_copy::CopyHook,
    ) -> Result<Sandbox> {
        config.validate()?;
        self.inner.validate_secrets(&config)?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mount_ids = crate::mounts::identities(&config, &inner.config)?;
            let source = std::fs::canonicalize(&config.image)?;
            let machine = is_machine(&source);
            if !machine && !std::fs::metadata(&source)?.is_file() {
                return Err(Error::InvalidInput(
                    "image must be a regular raw disk file or a macOS image directory".into(),
                ));
            }
            if machine {
                if !config.mounts.is_empty() {
                    return Err(Error::InvalidInput(
                        "host mounts are not supported in macOS sandboxes yet".into(),
                    ));
                }
                let shape = machine_shape(&source)?;
                config.vcpus = shape.cpus;
                config.memory_mib = shape.memory_mib;
                config.validate()?;
            }
            inner.admission.check(config.memory_mib.into())?;
            let id = SandboxId(uuid::Uuid::new_v4());
            let parent = inner.config.state_dir.join("sandboxes");
            let staging = tempfile::Builder::new()
                .prefix(".creating-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in(&parent)?;
            let disk = if machine {
                let sources: Vec<PathBuf> =
                    MACHINE_FILES.iter().map(|name| source.join(name)).collect();
                let clones = inner.clones();
                let claim = inner
                    .disk
                    .claim(crate::disk_copy::bytes_needed(&sources, &parent, clones)?)?;
                claim.writing_into(staging.path());
                for name in MACHINE_FILES {
                    Inner::copy_into(
                        &claim,
                        copy,
                        &source.join(name),
                        &staging.path().join(name),
                        clones,
                    )?;
                }
                Disk::Raw
            } else {
                inner.place_disk(&source, staging.path(), digest.as_deref(), copy)?
            };
            let (written, _) = disk.worker(staging.path());
            if machine
                && let Some(digest) = digest
                && hash_file(&written)? != digest
            {
                return Err(Error::Integrity);
            }
            std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o600))?;
            File::open(&written)?.sync_all()?;
            let manifest = Manifest {
                version: disk.manifest_version(),
                id,
                config,
                clean: true,
                disk,
                mount_ids,
                memory: None,
                checkpoint_id: None,
            };
            save_manifest(staging.path(), &manifest)?;
            let directory = parent.join(id.to_string());
            std::fs::rename(staging.path(), &directory)?;
            File::open(&parent)?.sync_all()?;
            let lock = locked(&directory.join("disk.lock"))?;
            Ok(Sandbox::new(inner, directory, manifest, lock))
        })
        .await?
    }

    /// Opens an existing [`Sandbox`] by [`SandboxId`].
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox does not exist, its lock is held, its manifest is
    /// incompatible or invalid, or recovery fails.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn get(&self, id: SandboxId) -> Result<Sandbox> {
        let directory = self
            .inner
            .config
            .state_dir
            .join("sandboxes")
            .join(id.to_string());
        let lock = locked(&directory.join("disk.lock"))?;
        recover_reset_intent(&directory)?;
        sweep_reset_staging(&directory);
        let manifest: Manifest =
            serde_json::from_slice(&std::fs::read(directory.join("manifest.json"))?)?;
        if manifest.id != id || !matches!(manifest.version, 2 | 3 | MACOS_SAVED) {
            return Err(Error::InvalidInput(
                "incompatible sandbox manifest; protocol v2 requires a rebuilt image".into(),
            ));
        }
        if manifest.version == MACOS_SAVED {
            if manifest.disk != Disk::Raw
                || !is_machine(&directory)
                || !matches!(&manifest.memory, Some(memory) if !memory.fork && !memory.transferred && memory.origin.is_none() && memory.directory == directory.join(crate::session::MEMORY_DIR))
            {
                return Err(Error::InvalidInput("incompatible macOS saved state".into()));
            }
        } else if manifest.version != manifest.disk.manifest_version()
            || (manifest.memory.is_some() && is_machine(&directory))
        {
            return Err(Error::InvalidInput(
                "the sandbox manifest does not match its disk".into(),
            ));
        }
        // A missing share must not prevent opening the sandbox to inspect,
        // stop or delete it. Boot checks all paths before consuming memory.
        manifest.config.validate_settings()?;
        if manifest
            .memory
            .as_ref()
            .is_some_and(|memory| memory.transferred)
        {
            transfer::rollback(&directory, manifest.disk)?;
        }
        let native = is_machine(&directory);
        let sandbox = Sandbox::new(self.inner.clone(), directory, manifest, lock);
        if native {
            sandbox.cleanup_native_saves()?;
        }
        Ok(sandbox)
    }

    /// Lists all [`SandboxId`]s currently stored in this runtime's state directory.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the sandboxes directory fails.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn list(&self) -> Result<Vec<SandboxId>> {
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(self.inner.config.state_dir.join("sandboxes"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Some(name) = entry.file_name().to_str()
                && let Ok(id) = name.parse()
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Creates a new [`Sandbox`] restored from a local [`Snapshot`].
    ///
    /// # Errors
    ///
    /// Returns an error if reading or verifying the snapshot manifest fails, the architecture
    /// mismatches, or creating the sandbox fails.
    pub async fn restore(&self, snapshot: &Snapshot) -> Result<Sandbox> {
        let directory = snapshot.directory.clone();
        let (config, digest) = tokio::task::spawn_blocking(move || {
            let manifest: SnapshotManifest =
                serde_json::from_slice(&std::fs::read(directory.join("snapshot.json"))?)?;
            if manifest.version != 2 {
                return Err(Error::Integrity);
            }
            if manifest
                .architecture
                .as_deref()
                .is_some_and(|arch| arch != std::env::consts::ARCH)
            {
                return Err(Error::InvalidInput(
                    "snapshot architecture does not match this host".into(),
                ));
            }
            let mut config = manifest.config;
            config.image = directory.join("root.raw");
            config.secrets.clear();
            config.mounts.clear();
            Ok((config, manifest.sha256))
        })
        .await??;
        self.create_verified(config, Some(digest)).await
    }

    /// Forks a running `parent` sandbox into `count` running child sandboxes.
    ///
    /// # Errors
    ///
    /// Returns an error if `count` is out of range, the parent is not running or unsupported,
    /// checkpointing fails, or booting any child fails.
    pub async fn fork(&self, parent: &mut Sandbox, count: usize) -> Result<Vec<Sandbox>> {
        if count == 0 || count > MAX_FORKS {
            return Err(Error::InvalidInput(format!(
                "a fork makes 1 to {MAX_FORKS} sandboxes"
            )));
        }
        let mount_ids = parent.fork_mounts(&self.inner)?;
        let parent_checkpoint_id = parent.checkpoint_id();
        let checkpoint = self.fork_checkpoint(parent).await?;
        let (disk, _) = parent.disk_files();
        let mut config = parent.config().clone();
        config.secrets.clear();
        let routes = parent.egress_routes().without_secrets();
        // Local forks keep the parent's access modes, checkpoint lineage and pinned root
        // identities, and inherit route structure without in-memory proxy credentials.
        self.restore_forks_with_routes(
            checkpoint.path(),
            disk,
            config,
            (0..count).map(|_| None).collect(),
            None,
            mount_ids,
            routes,
            parent_checkpoint_id,
        )
        .await
    }

    async fn restore_forks(
        &self,
        source: &Path,
        disk: Disk,
        config: SandboxConfig,
        slots: Vec<Option<Reservation>>,
        expected: Option<&transfer::Producer>,
        mount_ids: Vec<kumoba_protocol::MountIdentity>,
    ) -> Result<Vec<Sandbox>> {
        self.restore_forks_with_routes(
            source,
            disk,
            config,
            slots,
            expected,
            mount_ids,
            crate::RouteTable::default(),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn restore_forks_with_routes(
        &self,
        source: &Path,
        disk: Disk,
        config: SandboxConfig,
        slots: Vec<Option<Reservation>>,
        expected: Option<&transfer::Producer>,
        mount_ids: Vec<kumoba_protocol::MountIdentity>,
        routes: crate::RouteTable,
        checkpoint_id: Option<crate::CheckpointId>,
    ) -> Result<Vec<Sandbox>> {
        let count = slots.len();
        let mut created = Vec::with_capacity(count);
        for _ in 0..count {
            let inner = self.inner.clone();
            let shape = config.clone();
            let mount_ids = mount_ids.clone();
            let source = source.to_owned();
            let child = tokio::task::spawn_blocking(move || {
                inner.create_fork(
                    shape,
                    disk,
                    &source,
                    source.join(crate::session::MEMORY_DIR),
                    mount_ids,
                    checkpoint_id,
                )
            })
            .await
            .map_err(|e| Error::Memory(e.to_string()))
            .and_then(|res| res);
            match child {
                Ok(mut child) => {
                    if !routes.is_empty() {
                        child.init_egress_routes(routes.clone());
                    }
                    created.push(child);
                }
                Err(error) => {
                    for mut prior in created {
                        let _ = prior.delete().await;
                    }
                    return Err(error);
                }
            }
        }

        let expected = expected.cloned();
        let mut boot_set = tokio::task::JoinSet::new();
        for (mut child, slot) in created.into_iter().zip(slots) {
            let expected = expected.clone();
            boot_set.spawn(async move {
                let outcome = child.boot(slot, expected.as_ref()).await;
                (child, outcome)
            });
        }
        let mut children = Vec::with_capacity(count);
        let mut boot_error: Option<Error> = None;
        while let Some(joined) = boot_set.join_next().await {
            match joined {
                Ok((child, Ok(()))) => children.push(child),
                Ok((child, Err(error))) => {
                    children.push(child);
                    if boot_error.is_none() {
                        boot_error = Some(error);
                    }
                }
                Err(error) if boot_error.is_none() => {
                    boot_error = Some(Error::Memory(error.to_string()));
                }
                _ => {}
            }
        }
        if let Some(error) = boot_error {
            for mut child in children {
                let _ = child.delete().await;
            }
            return Err(error);
        }
        Ok(children)
    }

    async fn fork_checkpoint(&self, parent: &mut Sandbox) -> Result<tempfile::TempDir> {
        parent.check_fork_support()?;
        if parent.state()? != crate::State::Running {
            return Err(Error::NotRunning);
        }
        let checkpoints = self.inner.config.state_dir.join("checkpoints");
        std::fs::create_dir_all(&checkpoints)?;
        let checkpoint = tempfile::Builder::new()
            .prefix("fork-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&checkpoints)?;
        let memory = checkpoint.path().join(crate::session::MEMORY_DIR);
        let was_paused = parent.is_paused();
        parent.checkpoint_ephemeral(&memory).await?;
        let (disk, directory) = parent.disk_files();
        let inner = self.inner.clone();
        let target = checkpoint.path().to_path_buf();
        let copied =
            tokio::task::spawn_blocking(move || inner.copy_disk_files(disk, &directory, &target))
                .await
                .map_err(|e| Error::Memory(e.to_string()))
                .and_then(|result| result);
        let mut resumed = parent.resume().await;
        if was_paused && resumed.is_ok() {
            resumed = parent.pause().await;
        }
        copied?;
        resumed?;
        Ok(checkpoint)
    }

    /// Opens an existing [`Snapshot`] located within this runtime's snapshots directory.
    ///
    /// # Errors
    ///
    /// Returns an error if `path` cannot be canonicalized or does not belong to this runtime's
    /// snapshot store.
    pub fn open_snapshot(&self, path: impl AsRef<Path>) -> Result<Snapshot> {
        let directory = std::fs::canonicalize(path)?;
        if directory.parent() != Some(self.inner.config.state_dir.join("snapshots").as_path())
            || directory
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .is_none()
        {
            return Err(Error::InvalidInput(
                "snapshot must belong to this runtime store".into(),
            ));
        }
        Ok(Snapshot { directory })
    }

    /// Deletes a [`Snapshot`] belonging to this runtime store.
    ///
    /// # Errors
    ///
    /// Returns an error if the snapshot path is outside this runtime store or removing it fails.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn delete_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        let name = snapshot
            .directory
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
            .ok_or_else(|| Error::InvalidInput("invalid snapshot path".into()))?;
        let snapshots_dir = self.inner.config.state_dir.join("snapshots");
        if snapshot.directory.parent() != Some(snapshots_dir.as_path()) {
            return Err(Error::InvalidInput(
                "snapshot must belong to this runtime store".into(),
            ));
        }
        let trash_dir = self.inner.config.state_dir.join("trash");
        let trash = trash_dir.join(name);
        match self.open_snapshot(&snapshot.directory) {
            Ok(snapshot) => {
                std::fs::rename(&snapshot.directory, &trash)?;
                File::open(&snapshots_dir)?.sync_all()?;
                File::open(&trash_dir)?.sync_all()?;
                remove_trash(&trash)
            }
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => remove_trash(&trash),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn snapshot(
    inner: &Inner,
    directory: &Path,
    disk: Disk,
    config: SandboxConfig,
) -> Result<Snapshot> {
    let parent = inner.config.state_dir.join("snapshots");
    let temp = tempfile::Builder::new()
        .prefix(".creating-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&parent)?;
    let target = temp.path().join("root.raw");
    match disk {
        Disk::Raw => {
            inner.copy_claimed(
                crate::disk_copy::copy_disk,
                &directory.join("root.raw"),
                &target,
                0,
            )?;
        }
        Disk::Layer => {
            let layer = directory.join(crate::layer::LAYER_FILE);
            let base = directory.join(crate::layer::BASE_FILE);
            let clones = inner.clones();
            let layer_bytes = std::os::unix::fs::MetadataExt::blocks(&std::fs::metadata(&layer)?)
                .saturating_mul(512);
            let claim = inner.disk.claim(
                crate::disk_copy::bytes_needed(std::slice::from_ref(&base), &parent, clones)?
                    .saturating_add(layer_bytes),
            )?;
            claim.writing_into(temp.path());
            crate::layer::flatten(&layer, &base, &target, |from, to| {
                Inner::copy_into(&claim, crate::disk_copy::copy_disk, from, to, clones)
            })?;
        }
    }
    let manifest = SnapshotManifest {
        version: 2,
        config,
        sha256: hash_file(&target)?,
        architecture: Some(std::env::consts::ARCH.into()),
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp.path().join("snapshot.json"))?;
    file.write_all(&serde_json::to_vec(&manifest)?)?;
    file.sync_all()?;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o400))?;
    let directory = parent.join(uuid::Uuid::new_v4().to_string());
    File::open(&target)?.sync_all()?;
    File::open(temp.path())?.sync_all()?;
    std::fs::rename(temp.path(), &directory)?;
    File::open(parent)?.sync_all()?;
    inner.record_digest(&directory.join("root.raw"), &manifest.sha256);
    Ok(Snapshot { directory })
}

pub(crate) const RESET_INTENT_FILE: &str = "reset-intent.json";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ResetIntent {
    pub staging_dir: String,
    pub disk: Disk,
    pub has_base: bool,
    pub next_manifest: Manifest,
}

pub(crate) fn save_reset_intent(directory: &Path, intent: &ResetIntent) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(&serde_json::to_vec(intent)?)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(directory.join(RESET_INTENT_FILE))
        .map_err(|e| e.error)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(crate) fn recover_reset_intent(directory: &Path) -> Result<()> {
    let intent_path = directory.join(RESET_INTENT_FILE);
    if !intent_path.try_exists()? {
        return Ok(());
    }
    let intent: ResetIntent = serde_json::from_slice(&std::fs::read(&intent_path)?)?;
    if intent.staging_dir.is_empty()
        || intent.staging_dir.contains('/')
        || intent.staging_dir.contains('\\')
        || intent.staging_dir == "."
        || intent.staging_dir == ".."
    {
        return Err(Error::InvalidInput(
            "invalid reset intent staging directory".into(),
        ));
    }
    let staging = directory.join(&intent.staging_dir);
    match intent.disk {
        Disk::Layer => {
            if intent.has_base {
                let staged_base = staging.join(crate::layer::BASE_FILE);
                if staged_base.try_exists()? {
                    std::fs::rename(&staged_base, directory.join(crate::layer::BASE_FILE))?;
                }
            }
            let staged_layer = staging.join(crate::layer::LAYER_FILE);
            if staged_layer.try_exists()? {
                std::fs::rename(&staged_layer, directory.join(crate::layer::LAYER_FILE))?;
            }
        }
        Disk::Raw => {
            let staged_raw = staging.join("root.raw");
            if staged_raw.try_exists()? {
                std::fs::rename(&staged_raw, directory.join("root.raw"))?;
            }
        }
    }
    File::open(directory)?.sync_all()?;
    save_manifest(directory, &intent.next_manifest)?;
    match std::fs::remove_file(&intent_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let _ = std::fs::remove_dir_all(&staging);
    let local_mem = directory.join(crate::session::MEMORY_DIR);
    if local_mem.try_exists().unwrap_or(false) {
        let _ = std::fs::remove_dir_all(&local_mem);
    }
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(crate) fn sweep_reset_staging(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(".reset-stage-")
            || name.starts_with(".reset-base-")
            || name.starts_with(".reset-layer-")
            || name.starts_with(".reset-raw-"))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub(crate) fn save_manifest(directory: &Path, manifest: &Manifest) -> Result<()> {
    persist_manifest(directory, manifest)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(crate) fn persist_manifest(directory: &Path, manifest: &Manifest) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(&serde_json::to_vec(manifest)?)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(directory.join("manifest.json"))
        .map_err(|e| e.error)?;
    Ok(())
}
pub(crate) fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    if std::fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
        return Err(Error::InvalidInput(
            "state directories must be private to their owner (mode 0700)".into(),
        ));
    }
    Ok(())
}
pub(crate) fn sweep_staging(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".creating-")
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub(crate) fn locked(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.try_lock_exclusive().map_err(|_| Error::InUse)?;
    Ok(file)
}

pub(crate) fn format_digest(digest: &ring::digest::Digest) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn try_hash_sparse(source: &File, size: u64) -> std::io::Result<Option<ring::digest::Digest>> {
    use std::os::{fd::AsRawFd, unix::fs::FileExt as _};

    static ZEROES: [u8; HASH_BUFFER_BYTES] = [0u8; HASH_BUFFER_BYTES];

    let seek = |offset: u64, whence: libc::c_int| -> std::io::Result<Option<u64>> {
        let at = libc::off_t::try_from(offset).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "offset exceeds off_t")
        })?;
        // SAFETY: `source` is a valid open file descriptor and `at`/`whence` are valid `lseek` arguments.
        let position = unsafe { libc::lseek(source.as_raw_fd(), at, whence) };
        if let Ok(position) = u64::try_from(position) {
            return Ok(Some(position));
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENXIO) {
            return Ok(None);
        }
        Err(error)
    };

    let update_zeroes = |hash: &mut Context, mut remaining: u64| {
        while remaining > 0 {
            let step =
                usize::try_from(remaining.min(HASH_BUFFER_BYTES as u64)).expect("chunk fits");
            hash.update(&ZEROES[..step]);
            remaining -= step as u64;
        }
    };

    let mut hash = Context::new(&SHA256);
    let mut buf = vec![0u8; HASH_BUFFER_BYTES];
    let mut offset = 0u64;
    while offset < size {
        let data_start = match seek(offset, libc::SEEK_DATA) {
            Ok(Some(pos)) => pos.min(size),
            Ok(None) => {
                update_zeroes(&mut hash, size - offset);
                break;
            }
            Err(error)
                if offset == 0
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ESPIPE)
                    ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if data_start > offset {
            update_zeroes(&mut hash, data_start - offset);
        }
        if data_start >= size {
            break;
        }
        let data_end = seek(data_start, libc::SEEK_HOLE)?.unwrap_or(size).min(size);
        let mut cursor = data_start;
        while cursor < data_end {
            let want = usize::try_from((data_end - cursor).min(HASH_BUFFER_BYTES as u64))
                .expect("chunk fits");
            let read = source.read_at(&mut buf[..want], cursor)?;
            if read == 0 {
                return Ok(None);
            }
            hash.update(&buf[..read]);
            cursor += read as u64;
        }
        offset = data_end;
    }
    if source.metadata()?.len() != size {
        return Ok(None);
    }
    Ok(Some(hash.finish()))
}

pub(crate) fn hash_file(path: &Path) -> Result<String> {
    let mut source = File::open(path)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::io::Seek as _;

        let meta = source.metadata()?;
        if meta.is_file() && meta.len() >= HASH_BUFFER_BYTES as u64 {
            if let Some(digest) = try_hash_sparse(&source, meta.len())? {
                return Ok(format_digest(&digest));
            }
            source.seek(std::io::SeekFrom::Start(0))?;
        }
    }
    let mut hash = Context::new(&SHA256);
    let mut buf = vec![0u8; HASH_BUFFER_BYTES];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format_digest(&hash.finish()))
}

pub(crate) fn remove_trash(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => File::open(path.parent().unwrap())?.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn a_failed_second_fork_copy_removes_the_first_child() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join("state");
        let sandboxes = state.join("sandboxes");
        let mut host = RuntimeConfig::new("/usr/bin/false", "/usr/bin/false", state);
        host.disk_mode = Some(DiskMode::Copy);
        host.min_free_disk_bytes = 1;
        host.disk_probe = crate::DiskProbe::new(move |_| {
            let published = sandboxes.is_dir()
                && std::fs::read_dir(&sandboxes)?
                    .any(|entry| entry.is_ok_and(|e| e.path().join("manifest.json").is_file()));
            Ok(crate::DiskSpace {
                free_bytes: if published { 0 } else { 1 << 30 },
                total_bytes: 1 << 30,
            })
        });
        let runtime = Runtime::open(host).await.unwrap();
        let disk = root.join("root.raw");
        std::fs::write(&disk, b"original").unwrap();
        let mut config = SandboxConfig::new(&disk);
        let share = root.join("share");
        std::fs::create_dir(&share).unwrap();
        config.mounts.push(crate::HostMount {
            source: share,
            target: "/workspace/shared".into(),
            read_only: true,
        });
        let result = runtime
            .restore_forks(&root, Disk::Raw, config, vec![None, None], None, Vec::new())
            .await;
        assert!(matches!(result, Err(Error::DiskFull { .. })));
        assert_eq!(runtime.list().await.unwrap(), Vec::new());
        assert_eq!(std::fs::read(&disk).unwrap(), b"original");
    }

    #[test]
    fn auto_gives_macos_layers_and_linux_clones_where_it_can() {
        let root = tempfile::tempdir().unwrap();
        let reflinks = crate::disk_copy::clones_in(root.path()) == Some(true);
        let picked = disk_mode(None, root.path()).unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(picked, DiskMode::Layer);
        } else if reflinks {
            assert_eq!(picked, DiskMode::Reflink);
        } else {
            assert_eq!(picked, DiskMode::Layer);
        }
        assert_eq!(
            disk_mode(Some(DiskMode::Copy), root.path()).unwrap(),
            DiskMode::Copy
        );
        assert_eq!(
            disk_mode(Some(DiskMode::Reflink), root.path()).is_ok(),
            reflinks
        );
    }

    #[tokio::test]
    async fn a_base_on_another_filesystem_is_copied_instead_of_linked() {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let mut config = RuntimeConfig::new(
            "/usr/bin/false",
            "/usr/bin/false",
            root.path().join("state"),
        );
        config.disk_mode = Some(DiskMode::Layer);
        let runtime = Runtime::open(config).await.unwrap();
        let base = root.path().join("base.raw");
        std::fs::write(&base, b"shared disk").unwrap();
        let target = root.path().join("linked.raw");
        let cross_device = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(libc::EXDEV));
        runtime
            .inner
            .link_or_copy(cross_device, &base, &target)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"shared disk");
        let copied = std::fs::metadata(&target).unwrap();
        assert_ne!(copied.ino(), std::fs::metadata(&base).unwrap().ino());
        assert_eq!(copied.permissions().mode() & 0o777, 0o400);
        let denied = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(
            runtime
                .inner
                .link_or_copy(denied, &base, &root.path().join("other.raw"))
                .is_err()
        );
    }

    #[test]
    fn sparse_hash_file_matches_sequential_sha256() {
        use std::os::unix::fs::FileExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.raw");
        let file = File::create(&path).unwrap();
        let total = 4 * 1024 * 1024 + 137;
        file.set_len(total).unwrap();
        file.write_all_at(b"head-bytes", 0).unwrap();
        file.write_all_at(&vec![0x3cu8; 8192], 1024 * 1024 + 4096)
            .unwrap();
        file.write_all_at(b"tail", total - 4).unwrap();
        drop(file);

        let full = std::fs::read(&path).unwrap();
        let expected = format_digest(&ring::digest::digest(&SHA256, &full));
        assert_eq!(hash_file(&path).unwrap(), expected);
    }

    #[tokio::test]
    async fn snapshot_digest_cache_speeds_up_restore_and_still_detects_tampering() {
        use std::os::unix::fs::FileExt as _;

        for mode in [DiskMode::Layer, DiskMode::Copy] {
            let root = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let mut config = RuntimeConfig::new(
                "/usr/bin/false",
                "/usr/bin/false",
                root.path().join("state"),
            );
            config.disk_mode = Some(mode);
            let runtime = Runtime::open(config).await.unwrap();
            let image = root.path().join("base.raw");
            std::fs::write(&image, vec![0x42u8; 4096]).unwrap();

            let mut sb = runtime.create(SandboxConfig::new(&image)).await.unwrap();
            let snapshot = sb.snapshot().await.unwrap();
            let snap_raw = snapshot.path().join("root.raw");
            let stamp = FileStamp::of(&snap_raw).unwrap();
            assert!(
                runtime.inner.digests.lock().unwrap().get(&stamp).is_some(),
                "snapshot publish should seed digest cache"
            );

            // First and second restores both succeed and retain the cached stamp.
            let mut r1 = runtime.restore(&snapshot).await.unwrap();
            let mut r2 = runtime.restore(&snapshot).await.unwrap();
            r1.delete().await.unwrap();
            r2.delete().await.unwrap();

            // Tampering and restoring mode back to 0400 must still fail closed.
            std::fs::set_permissions(&snap_raw, std::fs::Permissions::from_mode(0o600)).unwrap();
            File::options()
                .write(true)
                .open(&snap_raw)
                .unwrap()
                .write_all_at(b"EVIL", 0)
                .unwrap();
            std::fs::set_permissions(&snap_raw, std::fs::Permissions::from_mode(0o400)).unwrap();
            assert!(matches!(
                runtime.restore(&snapshot).await,
                Err(Error::Integrity)
            ));
            sb.delete().await.unwrap();
        }
    }
}

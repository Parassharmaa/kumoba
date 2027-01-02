//! Persistent reusable VM checkpoints (immutable memory + `CoW` disk).

pub(crate) mod state;

use crate::{
    Error, Result, Sandbox, SandboxConfig, SandboxId, State, archive, layer,
    runtime::{
        Disk, Inner, Manifest, Reservation, Runtime, SavedMemory, hash_file, locked, private_dir,
        remove_trash, save_manifest, sweep_staging, transfer,
    },
    session::MEMORY_DIR,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use state::CheckpointState;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::mpsc,
};

pub(crate) const CHECKPOINT_DIR: &str = "checkpoints";
const CHECKPOINT_MANIFEST: &str = "checkpoint.json";
const CHECKPOINT_FORMAT_VERSION: u32 = 1;
const ARCHIVE_MAGIC: &[u8; 16] = b"kumoba-ckpt\0\x01\0\0\0";
const MAX_ARCHIVE_HEADER: usize = 256 * 1024;
const MAX_VMM_MANIFEST: u64 = 64 * 1024;
const MAX_VMSTATE: u64 = 64 << 20;
const MEMORY_FILES: [&str; 3] = ["manifest.json", "vmstate.json", "memory.img"];

/// Unique identifier for a persistent reusable checkpoint.
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheckpointId(pub(crate) uuid::Uuid);

impl std::fmt::Display for CheckpointId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for CheckpointId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        uuid::Uuid::parse_str(s)
            .map(Self)
            .map_err(|e| Error::InvalidInput(e.to_string()))
    }
}

/// Validates an optional human-readable checkpoint name.
///
/// # Errors
///
/// Returns [`Error::InvalidInput`] if `name` is empty, longer than 63 bytes, starts with a
/// non-alphanumeric character, contains characters outside ASCII letters, digits, `-`, and `_`,
/// or parses as a UUID.
pub fn validate_checkpoint_name(name: &str) -> Result<()> {
    let valid = (1..=63).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(Error::InvalidInput(format!(
            "invalid checkpoint name {name:?}: use 1 to 63 ASCII letters, digits, `-` or `_`, starting with a letter or digit"
        )));
    }
    if uuid::Uuid::parse_str(name).is_ok() {
        return Err(Error::InvalidInput(
            "checkpoint name cannot be a UUID".into(),
        ));
    }
    Ok(())
}

/// Public summary of a persistent reusable checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointInfo {
    pub id: CheckpointId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sandbox_id: Option<SandboxId>,
    pub vcpus: u8,
    pub memory_mib: u32,
    pub disk_bytes: u64,
    pub memory_bytes: u64,
    pub disk_sha256: String,
    pub memory_sha256: String,
    pub has_memory: bool,
    pub architecture: String,
    pub guest_protocol: u32,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub host: serde_json::Map<String, serde_json::Value>,
    pub active_refs: usize,
    pub active_mmaps: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckpointManifest {
    pub version: u32,
    pub id: CheckpointId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sandbox_id: Option<SandboxId>,
    pub vcpus: u8,
    pub memory_mib: u32,
    pub disk_bytes: u64,
    pub memory_bytes: u64,
    pub disk_sha256: String,
    pub memory_sha256: String,
    pub has_memory: bool,
    pub architecture: String,
    pub guest_protocol: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<transfer::Origin>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub host: serde_json::Map<String, serde_json::Value>,
}

impl CheckpointManifest {
    fn info(&self, state: CheckpointState) -> CheckpointInfo {
        CheckpointInfo {
            id: self.id,
            name: self.name.clone(),
            source_sandbox_id: self.source_sandbox_id,
            vcpus: self.vcpus,
            memory_mib: self.memory_mib,
            disk_bytes: self.disk_bytes,
            memory_bytes: self.memory_bytes,
            disk_sha256: self.disk_sha256.clone(),
            memory_sha256: self.memory_sha256.clone(),
            has_memory: self.has_memory,
            architecture: self.architecture.clone(),
            guest_protocol: self.guest_protocol,
            created_at_ms: self.created_at_ms,
            labels: self.labels.clone(),
            host: self.host.clone(),
            active_refs: state.active_refs,
            active_mmaps: state.active_mmaps,
        }
    }

    pub(crate) fn validate_structure(&self) -> Result<()> {
        if self.version != CHECKPOINT_FORMAT_VERSION {
            return Err(Error::InvalidInput(format!(
                "unsupported checkpoint format version {}",
                self.version
            )));
        }
        if !matches!(self.architecture.as_str(), "aarch64" | "x86_64") {
            return Err(Error::InvalidInput(
                "checkpoint architecture is unsupported".into(),
            ));
        }
        if !crate::SANDBOX_VCPUS.contains(&self.vcpus)
            || !crate::SANDBOX_MEMORY_MIB.contains(&self.memory_mib)
        {
            return Err(Error::InvalidInput(
                "checkpoint vcpus or memory_mib out of range".into(),
            ));
        }
        let expected_ram = u64::from(self.memory_mib) << 20;
        if self.disk_bytes == 0 || !self.has_memory || self.memory_bytes != expected_ram {
            return Err(Error::InvalidInput(
                "checkpoint disk must be positive and memory size must match memory_mib".into(),
            ));
        }
        if let Some(name) = &self.name {
            validate_checkpoint_name(name)?;
        }
        for digest in [&self.disk_sha256, &self.memory_sha256] {
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(Error::InvalidInput("invalid checkpoint digest".into()));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_compatible(&self) -> Result<()> {
        self.validate_structure()?;
        if self.architecture != std::env::consts::ARCH {
            return Err(Error::InvalidInput(
                "checkpoint architecture does not match this host".into(),
            ));
        }
        if self.guest_protocol != kumoba_protocol::VERSION {
            return Err(Error::InvalidInput(
                "checkpoint guest protocol does not match this host".into(),
            ));
        }
        Ok(())
    }
}

/// Streaming archive of a persistent checkpoint for export/replication.
pub struct CheckpointExport {
    info: CheckpointInfo,
    length: u64,
    receiver: mpsc::Receiver<io::Result<Bytes>>,
}

impl CheckpointExport {
    #[must_use]
    pub fn info(&self) -> &CheckpointInfo {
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

    pub async fn next(&mut self) -> Option<io::Result<Bytes>> {
        self.receiver.recv().await
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveHeader {
    manifest: CheckpointManifest,
}

struct CheckpointEntry {
    manifest: CheckpointManifest,
    state: CheckpointState,
    sandboxes: HashSet<SandboxId>,
}

#[derive(Default)]
struct StoreInner {
    entries: HashMap<CheckpointId, CheckpointEntry>,
    by_name: HashMap<String, CheckpointId>,
}

impl StoreInner {
    fn resolve(&self, id_or_name: &str) -> Option<CheckpointId> {
        if let Ok(id) = id_or_name.parse::<CheckpointId>()
            && self.entries.contains_key(&id)
        {
            return Some(id);
        }
        self.by_name.get(id_or_name).copied()
    }
}

pub(crate) struct CheckpointStore {
    root: PathBuf,
    inner: Mutex<StoreInner>,
    verified_origins: Mutex<HashSet<(CheckpointId, transfer::Producer)>>,
}

pub(crate) struct CheckpointRefGuard {
    store: Arc<CheckpointStore>,
    id: CheckpointId,
}

impl Drop for CheckpointRefGuard {
    fn drop(&mut self) {
        self.store.release_ref(self.id);
    }
}

pub(crate) struct CheckpointMmapGuard {
    store: Arc<CheckpointStore>,
    id: CheckpointId,
}

impl Drop for CheckpointMmapGuard {
    fn drop(&mut self) {
        self.store.release_mmap(self.id);
    }
}

impl CheckpointStore {
    pub(crate) fn open(state_dir: &Path) -> Result<Arc<Self>> {
        let root = state_dir.join(CHECKPOINT_DIR);
        private_dir(&root)?;
        sweep_staging(&root);
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("fork-") {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        let mut store = StoreInner::default();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(id) = name.parse::<CheckpointId>() else {
                continue;
            };
            let manifest_path = entry.path().join(CHECKPOINT_MANIFEST);
            let Ok(bytes) = fs::read(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_slice::<CheckpointManifest>(&bytes) else {
                continue;
            };
            if manifest.id != id || manifest.validate_structure().is_err() {
                continue;
            }
            if let Some(label_name) = &manifest.name {
                store.by_name.insert(label_name.clone(), id);
            }
            store.entries.insert(
                id,
                CheckpointEntry {
                    manifest,
                    state: CheckpointState::published(),
                    sandboxes: HashSet::new(),
                },
            );
        }
        // Recover any interrupted in-place resets before scanning persistent sandbox references.
        let sandboxes_dir = state_dir.join("sandboxes");
        if let Ok(entries) = fs::read_dir(&sandboxes_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let recovered = crate::runtime::recover_reset_intent(&entry.path());
                if let Ok(bytes) = fs::read(entry.path().join("manifest.json"))
                    && let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes)
                    && let Some(cid) = manifest.checkpoint_id
                    && let Some(ckpt) = store.entries.get_mut(&cid)
                    && ckpt.sandboxes.insert(manifest.id)
                {
                    let _ = ckpt.state.acquire_ref();
                }
                // If recovery failed (e.g. transient ENOSPC), also pin the pending intent's
                // target checkpoint so it cannot be deleted before recovery succeeds later.
                if recovered.is_err()
                    && let Ok(bytes) =
                        fs::read(entry.path().join(crate::runtime::RESET_INTENT_FILE))
                    && let Ok(intent) =
                        serde_json::from_slice::<crate::runtime::ResetIntent>(&bytes)
                    && let Some(cid) = intent.next_manifest.checkpoint_id
                    && let Some(ckpt) = store.entries.get_mut(&cid)
                    && ckpt.sandboxes.insert(intent.next_manifest.id)
                {
                    let _ = ckpt.state.acquire_ref();
                }
            }
        }
        Ok(Arc::new(Self {
            root,
            inner: Mutex::new(store),
            verified_origins: Mutex::new(HashSet::new()),
        }))
    }

    pub(crate) fn verify_origin(
        &self,
        config: &crate::RuntimeConfig,
        ckpt: &CheckpointManifest,
    ) -> Result<Option<transfer::Producer>> {
        let Some(origin) = &ckpt.origin else {
            return Ok(None);
        };
        let stamp = transfer::Producer::stamp(config)?;
        {
            let verified = self
                .verified_origins
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if verified.contains(&(ckpt.id, stamp.clone())) {
                return Ok(Some(stamp));
            }
        }
        let profile = stamp.profile(config)?;
        let mut shape = SandboxConfig::new(self.disk_path(ckpt.id));
        shape.vcpus = ckpt.vcpus;
        shape.memory_mib = ckpt.memory_mib;
        origin.verify(profile, &self.memory_dir(ckpt.id), &shape)?;
        let mut verified = self
            .verified_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        verified.insert((ckpt.id, stamp.clone()));
        Ok(Some(stamp))
    }

    pub(crate) fn directory(&self, id: CheckpointId) -> PathBuf {
        self.root.join(id.to_string())
    }

    pub(crate) fn disk_path(&self, id: CheckpointId) -> PathBuf {
        self.directory(id).join("root.raw")
    }

    pub(crate) fn memory_dir(&self, id: CheckpointId) -> PathBuf {
        self.directory(id).join(MEMORY_DIR)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StoreInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn name_available(&self, name: &str) -> bool {
        let store = self.lock();
        !store.by_name.contains_key(name)
    }

    pub(crate) fn id_available(&self, id: CheckpointId) -> bool {
        let store = self.lock();
        !store.entries.contains_key(&id)
    }

    pub(crate) fn insert_published(&self, manifest: CheckpointManifest) -> Result<CheckpointInfo> {
        let mut store = self.lock();
        if store.entries.contains_key(&manifest.id) {
            return Err(Error::InvalidInput(format!(
                "checkpoint {} already exists",
                manifest.id
            )));
        }
        if let Some(name) = &manifest.name
            && store.by_name.contains_key(name)
        {
            return Err(Error::InvalidInput(format!(
                "checkpoint name {name:?} is already in use"
            )));
        }
        if let Some(name) = &manifest.name {
            store.by_name.insert(name.clone(), manifest.id);
        }
        let state = CheckpointState::published();
        let info = manifest.info(state);
        store.entries.insert(
            manifest.id,
            CheckpointEntry {
                manifest,
                state,
                sandboxes: HashSet::new(),
            },
        );
        Ok(info)
    }

    pub(crate) fn list(&self) -> Vec<CheckpointInfo> {
        let store = self.lock();
        let mut items: Vec<CheckpointInfo> = store
            .entries
            .values()
            .filter(|entry| !entry.state.deleted)
            .map(|entry| entry.manifest.info(entry.state))
            .collect();
        items.sort_by(|left, right| {
            right
                .created_at_ms
                .cmp(&left.created_at_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        items
    }

    pub(crate) fn get(&self, id_or_name: &str) -> Result<CheckpointInfo> {
        let store = self.lock();
        let id = store
            .resolve(id_or_name)
            .ok_or_else(|| Error::CheckpointNotFound(id_or_name.to_string()))?;
        let entry = store
            .entries
            .get(&id)
            .filter(|entry| !entry.state.deleted)
            .ok_or_else(|| Error::CheckpointNotFound(id_or_name.to_string()))?;
        Ok(entry.manifest.info(entry.state))
    }

    pub(crate) fn acquire_ref(
        self: &Arc<Self>,
        id_or_name: &str,
    ) -> Result<(CheckpointManifest, CheckpointRefGuard)> {
        let mut store = self.lock();
        let id = store
            .resolve(id_or_name)
            .ok_or_else(|| Error::CheckpointNotFound(id_or_name.to_string()))?;
        let entry = store
            .entries
            .get_mut(&id)
            .ok_or_else(|| Error::CheckpointNotFound(id_or_name.to_string()))?;
        if !entry.state.acquire_ref() {
            return Err(Error::CheckpointNotFound(id_or_name.to_string()));
        }
        let manifest = entry.manifest.clone();
        drop(store);
        Ok((
            manifest,
            CheckpointRefGuard {
                store: self.clone(),
                id,
            },
        ))
    }

    fn release_ref(&self, id: CheckpointId) {
        let mut store = self.lock();
        if let Some(entry) = store.entries.get_mut(&id) {
            let _ = entry.state.release_ref();
        }
    }

    pub(crate) fn acquire_mmap(self: &Arc<Self>, id: CheckpointId) -> Result<CheckpointMmapGuard> {
        let mut store = self.lock();
        let entry = store
            .entries
            .get_mut(&id)
            .ok_or_else(|| Error::CheckpointNotFound(id.to_string()))?;
        if !entry.state.acquire_mmap() {
            return Err(Error::CheckpointNotFound(id.to_string()));
        }
        drop(store);
        Ok(CheckpointMmapGuard {
            store: self.clone(),
            id,
        })
    }

    fn release_mmap(&self, id: CheckpointId) {
        let mut store = self.lock();
        if let Some(entry) = store.entries.get_mut(&id) {
            let _ = entry.state.release_mmap();
        }
    }

    pub(crate) fn register_sandbox(&self, id: CheckpointId, sandbox_id: SandboxId) -> Result<()> {
        let mut store = self.lock();
        let entry = store
            .entries
            .get_mut(&id)
            .ok_or_else(|| Error::CheckpointNotFound(id.to_string()))?;
        if entry.state.deleted {
            return Err(Error::CheckpointNotFound(id.to_string()));
        }
        if entry.sandboxes.insert(sandbox_id) && !entry.state.acquire_ref() {
            entry.sandboxes.remove(&sandbox_id);
            return Err(Error::CheckpointNotFound(id.to_string()));
        }
        Ok(())
    }

    pub(crate) fn unregister_sandbox(&self, id: CheckpointId, sandbox_id: SandboxId) {
        let mut store = self.lock();
        if let Some(entry) = store.entries.get_mut(&id)
            && entry.sandboxes.remove(&sandbox_id)
        {
            let _ = entry.state.release_ref();
        }
    }

    pub(crate) fn try_delete(&self, id_or_name: &str) -> Result<CheckpointManifest> {
        let mut store = self.lock();
        let id = store
            .resolve(id_or_name)
            .ok_or_else(|| Error::CheckpointNotFound(id_or_name.to_string()))?;
        let entry = store
            .entries
            .get_mut(&id)
            .ok_or_else(|| Error::CheckpointNotFound(id_or_name.to_string()))?;
        if entry.state.deleted {
            return Err(Error::CheckpointNotFound(id_or_name.to_string()));
        }
        if !entry.state.try_delete() {
            return Err(Error::CheckpointInUse {
                active_mmaps: entry.state.active_mmaps,
                active_refs: entry.state.active_refs,
            });
        }
        let manifest = entry.manifest.clone();
        if let Some(name) = &manifest.name {
            store.by_name.remove(name);
        }
        store.entries.remove(&id);
        drop(store);
        let mut verified = self
            .verified_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        verified.retain(|(cid, _)| *cid != id);
        Ok(manifest)
    }

    pub(crate) fn restore_deleted(&self, manifest: CheckpointManifest) {
        let mut store = self.lock();
        if store.entries.contains_key(&manifest.id) {
            return;
        }
        if let Some(name) = &manifest.name {
            store.by_name.entry(name.clone()).or_insert(manifest.id);
        }
        store.entries.insert(
            manifest.id,
            CheckpointEntry {
                manifest,
                state: CheckpointState::published(),
                sandboxes: HashSet::new(),
            },
        );
    }
}

fn now_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn flatten_or_copy_disk(inner: &Inner, disk: Disk, source: &Path, target: &Path) -> Result<()> {
    match disk {
        Disk::Raw => {
            inner.copy_claimed(
                crate::disk_copy::copy_disk,
                &source.join("root.raw"),
                target,
                0,
            )?;
        }
        Disk::Layer => {
            let layer_path = source.join(layer::LAYER_FILE);
            let base_path = source.join(layer::BASE_FILE);
            let clones = inner.clones();
            let parent = target.parent().unwrap_or_else(|| Path::new("/"));
            let layer_bytes = std::os::unix::fs::MetadataExt::blocks(&fs::metadata(&layer_path)?)
                .saturating_mul(512);
            let claim = inner.disk.claim(
                crate::disk_copy::bytes_needed(std::slice::from_ref(&base_path), parent, clones)?
                    .saturating_add(layer_bytes),
            )?;
            claim.writing_into(parent);
            layer::flatten(&layer_path, &base_path, target, |from, to| {
                Inner::copy_into(&claim, crate::disk_copy::copy_disk, from, to, clones)
            })?;
        }
    }
    Ok(())
}

fn set_readonly_and_sync(path: &Path) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o400))?;
    File::open(path)?.sync_all()?;
    Ok(())
}

fn write_manifest_readonly(dir: &Path, manifest: &CheckpointManifest) -> Result<()> {
    let path = dir.join(CHECKPOINT_MANIFEST);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path)?;
    let mut bytes = serde_json::to_vec_pretty(manifest)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

impl Runtime {
    /// Captures a persistent, immutable checkpoint (memory + `CoW` disk) from a running or
    /// hibernated [`Sandbox`].
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox is not running or hibernated, uses host mounts or macOS
    /// native virtualization, `name` is invalid or already taken, disk space is insufficient, or
    /// capturing memory/disk fails.
    #[allow(clippy::too_many_lines)]
    pub async fn create_checkpoint(
        &self,
        sandbox: &mut Sandbox,
        name: Option<String>,
        labels: BTreeMap<String, String>,
        host: serde_json::Map<String, serde_json::Value>,
    ) -> Result<CheckpointInfo> {
        if let Some(name) = &name {
            validate_checkpoint_name(name)?;
            if !self.inner.checkpoints.name_available(name) {
                return Err(Error::InvalidInput(format!(
                    "checkpoint name {name:?} is already in use"
                )));
            }
        }
        sandbox.available()?;
        sandbox.ensure_reset_settled()?;
        sandbox.check_fork_support()?;
        if !sandbox.config().mounts.is_empty() {
            return Err(Error::InvalidInput(
                "checkpoints of sandboxes with host mounts are not supported".into(),
            ));
        }
        let state = sandbox.state()?;
        let hibernated = sandbox.is_hibernated();
        if state != State::Running && !hibernated {
            return Err(Error::InvalidInput(
                "checkpoint requires a running or hibernated sandbox".into(),
            ));
        }
        let id = CheckpointId(uuid::Uuid::new_v4());
        let checkpoints_root = self.inner.config.state_dir.join(CHECKPOINT_DIR);
        let staging = tempfile::Builder::new()
            .prefix(".creating-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&checkpoints_root)?;
        let staging_memory = staging.path().join(MEMORY_DIR);
        let (disk, source_dir) = sandbox.disk_files();
        let source_sandbox_id = sandbox.id();
        let shape = sandbox.config().clone();
        let (producer, existing_origin) = if state == State::Running {
            let was_paused = sandbox.is_paused();
            let producer = sandbox.producer().ok();
            sandbox.checkpoint(&staging_memory).await?;
            let inner = self.inner.clone();
            let target_disk = staging.path().join("root.raw");
            let copied = tokio::task::spawn_blocking(move || {
                flatten_or_copy_disk(&inner, disk, &source_dir, &target_disk)
            })
            .await
            .map_err(|e| Error::Memory(e.to_string()))
            .and_then(|res| res);
            let mut resumed = sandbox.resume().await;
            if was_paused && resumed.is_ok() {
                resumed = sandbox.pause().await;
            }
            copied?;
            resumed?;
            (producer, None)
        } else {
            let hold = sandbox.hold_disk()?;
            let inner = self.inner.clone();
            let src_memory = sandbox
                .manifest
                .memory
                .as_ref()
                .map(|m| m.directory.clone())
                .ok_or_else(|| Error::InvalidInput("sandbox is no longer hibernated".into()))?;
            let origin = sandbox
                .manifest
                .memory
                .as_ref()
                .and_then(|m| m.origin.clone());
            let target_dir = staging.path().to_path_buf();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let _hold = hold;
                fs::create_dir_all(target_dir.join(MEMORY_DIR))?;
                for file in MEMORY_FILES {
                    inner.copy_claimed(
                        crate::disk_copy::copy_disk,
                        &src_memory.join(file),
                        &target_dir.join(MEMORY_DIR).join(file),
                        0,
                    )?;
                }
                flatten_or_copy_disk(&inner, disk, &source_dir, &target_dir.join("root.raw"))
            })
            .await??;
            (None, origin)
        };

        let inner = self.inner.clone();
        let info = tokio::task::spawn_blocking(move || -> Result<CheckpointInfo> {
            let disk_path = staging.path().join("root.raw");
            let memory_dir = staging.path().join(MEMORY_DIR);
            for file in MEMORY_FILES {
                set_readonly_and_sync(&memory_dir.join(file))?;
            }
            set_readonly_and_sync(&disk_path)?;
            File::open(&memory_dir)?.sync_all()?;
            let disk_bytes = fs::metadata(&disk_path)?.len();
            let memory_bytes = fs::metadata(memory_dir.join("memory.img"))?.len();
            let disk_sha256 = hash_file(&disk_path)?;
            let memory_sha256 = hash_file(&memory_dir.join("memory.img"))?;
            let origin = if let Some(origin) = existing_origin {
                Some(origin)
            } else {
                let profile = match producer {
                    Some(producer) => producer.profile(&inner.config).ok(),
                    None => transfer::Profile::read(&inner.config).ok(),
                };
                profile.and_then(|p| transfer::Origin::capture(p, &memory_dir).ok())
            };
            let manifest = CheckpointManifest {
                version: CHECKPOINT_FORMAT_VERSION,
                id,
                name,
                source_sandbox_id: Some(source_sandbox_id),
                vcpus: shape.vcpus,
                memory_mib: shape.memory_mib,
                disk_bytes,
                memory_bytes,
                disk_sha256,
                memory_sha256,
                has_memory: true,
                architecture: std::env::consts::ARCH.into(),
                guest_protocol: kumoba_protocol::VERSION,
                origin,
                created_at_ms: now_ms(),
                labels,
                host,
            };
            manifest.validate_compatible()?;
            write_manifest_readonly(staging.path(), &manifest)?;
            File::open(staging.path())?.sync_all()?;
            let final_dir = inner.checkpoints.directory(id);
            fs::rename(staging.path(), &final_dir)?;
            let _ = staging.keep();
            File::open(inner.config.state_dir.join(CHECKPOINT_DIR))?.sync_all()?;
            inner.record_digest(&final_dir.join("root.raw"), &manifest.disk_sha256);
            match inner.checkpoints.insert_published(manifest) {
                Ok(info) => Ok(info),
                Err(error) => {
                    let _ = fs::remove_dir_all(&final_dir);
                    Err(error)
                }
            }
        })
        .await??;
        Ok(info)
    }

    /// Lists all persistent checkpoints stored on this runtime, newest first.
    #[must_use]
    pub fn list_checkpoints(&self) -> Vec<CheckpointInfo> {
        self.inner.checkpoints.list()
    }

    /// Returns metadata for a single checkpoint by ID or name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CheckpointNotFound`] if no matching checkpoint exists.
    pub fn get_checkpoint(&self, id_or_name: &str) -> Result<CheckpointInfo> {
        self.inner.checkpoints.get(id_or_name)
    }

    /// Deletes a persistent checkpoint by ID or name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CheckpointNotFound`] if no matching checkpoint exists, or
    /// [`Error::CheckpointInUse`] if live VMs currently `mmap` its memory image or sandboxes
    /// still link its base disk.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn delete_checkpoint(&self, id_or_name: &str) -> Result<()> {
        let manifest = self.inner.checkpoints.try_delete(id_or_name)?;
        let id = manifest.id;
        let dir = self.inner.checkpoints.directory(id);
        let trash_dir = self.inner.config.state_dir.join("trash");
        let trash = trash_dir.join(format!("ckpt-{id}"));
        match fs::rename(&dir, &trash) {
            Ok(()) => {
                File::open(self.inner.config.state_dir.join(CHECKPOINT_DIR))?.sync_all()?;
                File::open(&trash_dir)?.sync_all()?;
                remove_trash(&trash)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => remove_trash(&trash),
            Err(error) => {
                self.inner.checkpoints.restore_deleted(manifest);
                Err(error.into())
            }
        }
    }

    /// Reserves a running slot sized for a checkpoint, waiting up to `wait`.
    ///
    /// # Errors
    ///
    /// Returns an error if the checkpoint is missing, `config` is invalid, or capacity does not
    /// become available before `wait`.
    pub async fn reserve_for_checkpoint(
        &self,
        id_or_name: &str,
        config: &SandboxConfig,
        wait: Duration,
    ) -> Result<Reservation> {
        let info = self.get_checkpoint(id_or_name)?;
        let mut sized = config.clone();
        sized.vcpus = info.vcpus;
        sized.memory_mib = info.memory_mib;
        sized.image = self.inner.checkpoints.disk_path(info.id);
        self.reserve(&sized, wait).await
    }

    /// Creates a new stopped [`Sandbox`] backed by a persistent checkpoint's `CoW` disk and shared
    /// memory image.
    ///
    /// # Errors
    ///
    /// Returns an error if the checkpoint does not exist, architecture or protocol mismatches,
    /// configuration validation fails, disk space is insufficient, or preparing the disk fails.
    pub async fn create_from_checkpoint(
        &self,
        id_or_name: &str,
        mut config: SandboxConfig,
    ) -> Result<Sandbox> {
        let (ckpt, _ref_guard) = self.inner.checkpoints.acquire_ref(id_or_name)?;
        ckpt.validate_compatible()?;
        if !config.mounts.is_empty() {
            return Err(Error::InvalidInput(
                "host mounts are not supported when booting from a checkpoint".into(),
            ));
        }
        config.vcpus = ckpt.vcpus;
        config.memory_mib = ckpt.memory_mib;
        config.image = self.inner.checkpoints.disk_path(ckpt.id);
        config.validate()?;
        self.inner.validate_secrets(&config)?;
        self.inner.admission.check(config.memory_mib.into())?;

        let inner = self.inner.clone();
        let ckpt_id = ckpt.id;
        let disk_digest = ckpt.disk_sha256.clone();
        let memory_dir = inner.checkpoints.memory_dir(ckpt_id);
        let origin = ckpt.origin.clone();
        let sandbox = tokio::task::spawn_blocking(move || -> Result<Sandbox> {
            inner.checkpoints.verify_origin(&inner.config, &ckpt)?;
            let source = inner.checkpoints.disk_path(ckpt_id);
            let id = SandboxId(uuid::Uuid::new_v4());
            let parent = inner.config.state_dir.join("sandboxes");
            let staging = tempfile::Builder::new()
                .prefix(".creating-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(&parent)?;
            let disk = inner.place_disk(
                &source,
                staging.path(),
                Some(&disk_digest),
                crate::disk_copy::copy_disk,
            )?;
            let (written, _) = disk.worker(staging.path());
            fs::set_permissions(&written, fs::Permissions::from_mode(0o600))?;
            File::open(&written)?.sync_all()?;
            let manifest = Manifest {
                version: disk.manifest_version(),
                id,
                config,
                clean: true,
                disk,
                mount_ids: Vec::new(),
                memory: Some(SavedMemory {
                    directory: memory_dir,
                    fork: true,
                    origin,
                    transferred: false,
                    checkpoint_id: Some(ckpt_id),
                }),
                checkpoint_id: Some(ckpt_id),
            };
            save_manifest(staging.path(), &manifest)?;
            let directory = parent.join(id.to_string());
            let lock = locked(&staging.path().join("disk.lock"))?;
            fs::rename(staging.path(), &directory)?;
            let _ = staging.keep();
            if let Err(error) = File::open(&parent)?.sync_all() {
                let _ = fs::remove_dir_all(&directory);
                return Err(error.into());
            }
            inner.checkpoints.register_sandbox(ckpt_id, id)?;
            Ok(Sandbox::new(inner, directory, manifest, lock))
        })
        .await??;
        Ok(sandbox)
    }

    /// Exports a persistent checkpoint as a streaming sparse archive suitable for cross-host
    /// replication.
    ///
    /// # Errors
    ///
    /// Returns an error if the checkpoint does not exist or reading its files fails.
    pub async fn export_checkpoint(&self, id_or_name: &str) -> Result<CheckpointExport> {
        let (manifest, guard) = self.inner.checkpoints.acquire_ref(id_or_name)?;
        let info = self.get_checkpoint(&manifest.id.to_string())?;
        let dir = self.inner.checkpoints.directory(manifest.id);
        let header = ArchiveHeader {
            manifest: manifest.clone(),
        };
        let encoded = tokio::task::spawn_blocking(move || -> Result<CheckpointExport> {
            let header_bytes = serde_json::to_vec(&header)?;
            if header_bytes.len() > MAX_ARCHIVE_HEADER {
                return Err(Error::InvalidInput("checkpoint metadata too large".into()));
            }
            let header_len = u32::try_from(header_bytes.len())
                .map_err(|_| Error::InvalidInput("checkpoint metadata too large".into()))?;
            let mut prefix = ARCHIVE_MAGIC.to_vec();
            prefix.extend_from_slice(&header_len.to_be_bytes());
            prefix.extend_from_slice(&header_bytes);
            let mut length = prefix.len() as u64;
            let mut plan = Vec::with_capacity(4);
            let files = [
                "memory/manifest.json",
                "memory/vmstate.json",
                "memory/memory.img",
                "root.raw",
            ];
            for relative in files {
                let path = dir.join(relative);
                let (size, extents) = archive::raw_extents(&path)?;
                let part_info = crate::ArchiveInfo {
                    guest_protocol: manifest.guest_protocol,
                    architecture: manifest.architecture.clone(),
                    disk_bytes: size,
                    data_bytes: extents.iter().map(|e| e.length).sum(),
                    vcpus: manifest.vcpus,
                    memory_mib: manifest.memory_mib,
                    host: serde_json::Map::default(),
                };
                length += archive::length(&part_info, &extents);
                plan.push((
                    part_info,
                    extents,
                    archive::Files {
                        raw: Some(File::open(path)?),
                        base: None,
                        layer: None,
                    },
                ));
            }
            let (tx, receiver) = mpsc::channel(4);
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                let send = |chunk| {
                    tx.blocking_send(Ok(chunk))
                        .map_err(|_| io::Error::other("checkpoint export reader closed"))
                };
                if send(Bytes::from(prefix)).is_err() {
                    return;
                }
                for (part_info, extents, files) in plan {
                    if let Err(error) = archive::write(&part_info, &extents, &files, send) {
                        let _ = tx.blocking_send(Err(io::Error::other(error.to_string())));
                        return;
                    }
                }
            });
            Ok(CheckpointExport {
                info,
                length,
                receiver,
            })
        })
        .await??;
        Ok(encoded)
    }

    /// Imports a checkpoint archive produced by [`Runtime::export_checkpoint`].
    ///
    /// # Errors
    ///
    /// Returns an error if the archive header or format is invalid, architecture or host profile
    /// is incompatible, the checkpoint ID or name already exists, disk space is insufficient, or
    /// integrity checks fail.
    pub async fn import_checkpoint<R: AsyncRead + Unpin>(
        &self,
        reader: R,
        disk_limit: u64,
    ) -> Result<CheckpointInfo> {
        let profile = self.transfer_profile().await?;
        self.import_checkpoint_with_profile(reader, disk_limit, profile)
            .await
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) async fn import_checkpoint_with_profile<R: AsyncRead + Unpin>(
        &self,
        reader: R,
        disk_limit: u64,
        profile: transfer::Profile,
    ) -> Result<CheckpointInfo> {
        let mut reader = tokio::io::BufReader::with_capacity(256 * 1024, reader);
        let mut magic = [0u8; ARCHIVE_MAGIC.len()];
        reader.read_exact(&mut magic).await?;
        if &magic != ARCHIVE_MAGIC {
            return Err(Error::InvalidInput(
                "invalid checkpoint archive header".into(),
            ));
        }
        let header_len = reader.read_u32().await? as usize;
        if header_len > MAX_ARCHIVE_HEADER {
            return Err(Error::InvalidInput("checkpoint header too large".into()));
        }
        let mut header_bytes = vec![0u8; header_len];
        reader.read_exact(&mut header_bytes).await?;
        let header: ArchiveHeader = serde_json::from_slice(&header_bytes)?;
        let manifest = header.manifest;
        manifest.validate_compatible()?;
        if !self.inner.checkpoints.id_available(manifest.id) {
            return Err(Error::InvalidInput(format!(
                "checkpoint {} already exists on this host",
                manifest.id
            )));
        }
        if let Some(name) = &manifest.name
            && !self.inner.checkpoints.name_available(name)
        {
            return Err(Error::InvalidInput(format!(
                "checkpoint name {name:?} is already in use on this host"
            )));
        }
        self.inner.admission.check(manifest.memory_mib.into())?;
        if manifest.disk_bytes > disk_limit.min(archive::MAX_DISK_BYTES) {
            return Err(Error::InvalidInput(format!(
                "checkpoint disk ({} bytes) exceeds this host's limit ({disk_limit} bytes)",
                manifest.disk_bytes
            )));
        }
        let origin = manifest.origin.as_ref().ok_or_else(|| {
            Error::InvalidInput("checkpoint archive is missing host origin metadata".into())
        })?;
        origin.check_profile(&profile)?;

        let checkpoints_root = self.inner.config.state_dir.join(CHECKPOINT_DIR);
        let staging = tempfile::Builder::new()
            .prefix(".creating-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&checkpoints_root)?;
        fs::create_dir(staging.path().join(MEMORY_DIR))?;
        let claim = self.claim_disk(0)?;
        claim.writing_into(staging.path());

        let ram = u64::from(manifest.memory_mib) << 20;
        let parts: [(&str, u64); 4] = [
            ("memory/manifest.json", MAX_VMM_MANIFEST),
            ("memory/vmstate.json", MAX_VMSTATE),
            ("memory/memory.img", ram),
            ("root.raw", disk_limit.min(archive::MAX_DISK_BYTES)),
        ];
        for (name, max) in parts {
            let part = archive::Reading::part(&mut reader).await?;
            let info = &part.info;
            if info.disk_bytes == 0
                || info.disk_bytes > max
                || info.data_bytes > info.disk_bytes
                || info.vcpus != manifest.vcpus
                || info.memory_mib != manifest.memory_mib
                || info.guest_protocol != kumoba_protocol::VERSION
                || info.architecture != std::env::consts::ARCH
            {
                return Err(Error::InvalidInput(
                    "checkpoint archive part does not match header".into(),
                ));
            }
            claim.grow(info.data_bytes)?;
            let path = staging.path().join(name);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            part.copy_part(&path).await?;
        }
        if reader.read(&mut [0u8; 1]).await? != 0 {
            return Err(Error::InvalidInput(
                "checkpoint archive has trailing bytes".into(),
            ));
        }

        let inner = self.inner.clone();
        let info = tokio::task::spawn_blocking(move || -> Result<CheckpointInfo> {
            let disk_path = staging.path().join("root.raw");
            let memory_dir = staging.path().join(MEMORY_DIR);
            if fs::metadata(&disk_path)?.len() != manifest.disk_bytes
                || fs::metadata(memory_dir.join("memory.img"))?.len() != manifest.memory_bytes
            {
                return Err(Error::Integrity);
            }
            if hash_file(&disk_path)? != manifest.disk_sha256
                || hash_file(&memory_dir.join("memory.img"))? != manifest.memory_sha256
            {
                return Err(Error::Integrity);
            }
            let origin = manifest.origin.as_ref().ok_or_else(|| {
                Error::InvalidInput("checkpoint archive is missing host origin metadata".into())
            })?;
            let mut shape = SandboxConfig::new(&disk_path);
            shape.vcpus = manifest.vcpus;
            shape.memory_mib = manifest.memory_mib;
            origin.verify(profile, &memory_dir, &shape)?;
            for file in MEMORY_FILES {
                set_readonly_and_sync(&memory_dir.join(file))?;
            }
            set_readonly_and_sync(&disk_path)?;
            File::open(&memory_dir)?.sync_all()?;
            write_manifest_readonly(staging.path(), &manifest)?;
            File::open(staging.path())?.sync_all()?;
            let final_dir = inner.checkpoints.directory(manifest.id);
            fs::rename(staging.path(), &final_dir)?;
            let _ = staging.keep();
            File::open(inner.config.state_dir.join(CHECKPOINT_DIR))?.sync_all()?;
            inner.record_digest(&final_dir.join("root.raw"), &manifest.disk_sha256);
            drop(claim);
            match inner.checkpoints.insert_published(manifest) {
                Ok(info) => Ok(info),
                Err(error) => {
                    let _ = fs::remove_dir_all(&final_dir);
                    Err(error)
                }
            }
        })
        .await??;
        Ok(info)
    }
}

#[cfg(test)]
mod tests;

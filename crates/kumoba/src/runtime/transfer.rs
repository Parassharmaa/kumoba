//! Private, trusted runtime-to-runtime checkpoint transport. The public disk
//! importer never interprets these bytes. Only accept authenticated peers:
//! checksums detect corruption, they do not make arbitrary VMM state safe.
use super::{Disk, Manifest, Runtime, SavedMemory, hash_file, locked, save_manifest};
use crate::{
    Error, Result, RuntimeConfig, Sandbox, SandboxConfig, archive, layer, session::MEMORY_DIR,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::mpsc,
};

const MAGIC: &[u8] = b"kumoba-memory\0\x03";
const MAX_HEADER: usize = 256 * 1024;
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_STATE: u64 = 64 << 20;

// Record the files before starting a worker. Hash them lazily on transfer
// only if they still identify the same build. This avoids adding a full
// firmware read on every ordinary boot and refuses a live package upgrade.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Producer([(u64, u64, i64, i64); 2]);

impl Producer {
    pub(crate) fn stamp(config: &RuntimeConfig) -> Result<Self> {
        let identity = |path: &Path| -> io::Result<_> {
            let file = fs::metadata(path)?;
            Ok((file.dev(), file.ino(), file.ctime(), file.ctime_nsec()))
        };
        Ok(Self([
            identity(&config.worker)?,
            identity(&config.firmware)?,
        ]))
    }
    pub(crate) fn check(&self, config: &RuntimeConfig) -> Result<()> {
        if self != &Self::stamp(config)? {
            return Err(invalid("the worker or kernel payload changed since boot"));
        }
        Ok(())
    }
    pub(crate) fn profile(&self, config: &RuntimeConfig) -> Result<Profile> {
        self.check(config)?;
        let profile = Profile::read(config)?;
        self.check(config)?;
        Ok(profile)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    arch: String,
    cpu: String,
    protocol: u32,
    worker: String,
    firmware: String,
}

fn invalid(why: &str) -> Error {
    Error::InvalidInput(format!("incompatible memory checkpoint: {why}"))
}

impl Profile {
    pub(crate) fn read(config: &RuntimeConfig) -> Result<Self> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(invalid("requires x86_64 Linux"));
        }
        let info = fs::read_to_string("/proc/cpuinfo")?;
        let cpu = ["vendor_id", "cpu family", "model", "model name"]
            .map(|key| {
                info.lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        (name.trim() == key).then(|| format!("{key}={}", value.trim()))
                    })
                    .ok_or_else(|| invalid("missing host CPU information"))
            })
            .into_iter()
            .collect::<Result<Vec<_>>>()?
            .join(";");
        Ok(Self {
            arch: std::env::consts::ARCH.into(),
            cpu,
            protocol: kumoba_protocol::VERSION,
            worker: hash_file(&config.worker)?,
            firmware: hash_file(&config.firmware)?,
        })
    }

    /// Verifies that `other` matches this host transfer profile.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if architecture, CPU, firmware, protocol, or worker digest
    /// differs.
    pub fn check(&self, other: &Self) -> Result<()> {
        for (ok, field) in [
            (self.arch == other.arch, "architecture"),
            (self.cpu == other.cpu, "host CPU"),
            (self.firmware == other.firmware, "firmware or kernel layout"),
            (self.protocol == other.protocol, "guest protocol"),
            (
                self.worker == other.worker,
                "worker build or device configuration",
            ),
        ] {
            if !ok {
                return Err(invalid(field));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Origin {
    profile: Profile,
    manifest: String,
    state: String,
}

impl Origin {
    pub(crate) fn check_profile(&self, profile: &Profile) -> Result<()> {
        self.profile.check(profile)
    }

    pub(crate) fn capture(profile: Profile, memory: &Path) -> Result<Self> {
        Ok(Self {
            profile,
            manifest: hash_file(&memory.join("manifest.json"))?,
            state: hash_file(&memory.join("vmstate.json"))?,
        })
    }

    pub(crate) fn verify(
        &self,
        profile: Profile,
        memory: &Path,
        shape: &SandboxConfig,
    ) -> Result<()> {
        if fs::metadata(memory.join("manifest.json"))?.len() > MAX_MANIFEST
            || fs::metadata(memory.join("vmstate.json"))?.len() > MAX_STATE
        {
            return Err(invalid("snapshot metadata is too large"));
        }
        let current = Self::capture(profile, memory)?;
        self.profile.check(&current.profile)?;
        if self != &current {
            return Err(Error::Integrity);
        }
        let manifest: VmmManifest =
            serde_json::from_slice(&fs::read(memory.join("manifest.json"))?)?;
        manifest.check(
            &self.profile,
            shape,
            fs::metadata(memory.join("memory.img"))?.len(),
        )?;
        let state: VmState =
            serde_json::from_reader(io::BufReader::new(File::open(memory.join("vmstate.json"))?))?;
        if state.vcpus.len() != usize::from(shape.vcpus)
            || !state
                .devices
                .iter()
                .map(|device| device.device_id)
                .eq(manifest.device_ids.iter().copied())
        {
            return Err(invalid("VM state does not match the manifest"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct VmState {
    vcpus: Vec<serde_json::Value>,
    devices: Vec<Device>,
}

#[derive(Deserialize)]
struct Device {
    device_id: u32,
}

#[derive(Deserialize)]
struct VmmManifest {
    manifest_version: u32,
    vmm: String,
    arch_id: u32,
    vcpus: u8,
    memory_mib: u32,
    device_ids: Vec<u32>,
    has_vmgenid: bool,
    memory_bytes: u64,
}

impl VmmManifest {
    fn check(&self, profile: &Profile, shape: &SandboxConfig, length: u64) -> Result<()> {
        // The exact format, device list and layout are bound to the original
        // manifest digest and producer binary. kumoba-vmm checks them again
        // against the actual VM behind the restore barrier before mapping memory.
        if self.manifest_version != 4 || self.vmm != "kumoba-vmm" {
            return Err(invalid("expected kumoba-vmm snapshot format 4"));
        }
        let expected_arch_id = match profile.arch.as_str() {
            "x86_64" => 1,
            "aarch64" => 2,
            _ => return Err(invalid("architecture or host CPU")),
        };
        if self.arch_id != expected_arch_id {
            return Err(invalid("architecture or host CPU"));
        }
        if self.vcpus != shape.vcpus {
            return Err(invalid("vCPU count"));
        }
        if self.memory_mib != shape.memory_mib || !self.has_vmgenid {
            return Err(invalid("memory layout"));
        }
        if self.device_ids.is_empty() {
            return Err(invalid("devices"));
        }
        let ram = u64::from(shape.memory_mib) << 20;
        if self.memory_bytes != ram || length != ram {
            return Err(invalid("memory image size"));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    origin: Origin,
    disk: Disk,
    local_base: Option<String>,
    fork: bool,
    host: serde_json::Value,
}

pub struct Outgoing {
    pub length: u64,
    pub chunks: mpsc::Receiver<io::Result<Bytes>>,
}

fn parts(header: &Header, disk_limit: u64, ram: u64) -> Vec<(&'static str, u64)> {
    let mut files = vec![
        ("memory/manifest.json", MAX_MANIFEST),
        ("memory/vmstate.json", MAX_STATE),
        ("memory/memory.img", ram),
    ];
    match header.disk {
        Disk::Raw => files.push(("root.raw", disk_limit)),
        Disk::Layer => {
            if header.local_base.is_none() {
                files.push((layer::BASE_FILE, disk_limit));
            }
            files.push((
                layer::LAYER_FILE,
                disk_limit.saturating_mul(2).saturating_add(64 << 20),
            ));
        }
    }
    files
}

impl Runtime {
    /// Reads the transfer compatibility [`Profile`] for this runtime host.
    ///
    /// # Errors
    ///
    /// Returns an error if host CPU info or runtime binary digests cannot be read.
    pub async fn transfer_profile(&self) -> Result<Profile> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || Profile::read(&inner.config)).await?
    }

    /// Freeze once for a fork, then stream the private copy after resuming.
    /// For a move, hold the original disk read-only until the stream ends.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox has host mounts, is unsupported on this host, is not
    /// in a valid state for transfer, or fails verification or encoding.
    pub async fn send_memory(
        &self,
        sandbox: &mut Sandbox,
        fork: bool,
        base: Option<String>,
        host: serde_json::Value,
    ) -> Result<Outgoing> {
        // A host path names a local grant. Never serialize it or drop it
        // silently when moving a guest or forking it onto a different host.
        if !sandbox.config().mounts.is_empty() {
            return Err(invalid("cannot transfer host mounts"));
        }
        let (disk, dir) = sandbox.disk_files();
        if super::is_machine(&dir) {
            return Err(invalid("macOS saves must stay on the original Mac"));
        }
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(invalid("requires x86_64 Linux"));
        }
        sandbox.available()?;
        sandbox.ensure_reset_settled()?;
        let producer = if fork {
            Some(sandbox.producer()?)
        } else {
            None
        };
        let (checkpoint, guard, origin) = if fork {
            (Some(self.fork_checkpoint(sandbox).await?), None, None)
        } else {
            if !sandbox.is_hibernated() {
                return Err(invalid("sandbox is no longer hibernated"));
            }
            let saved = sandbox
                .manifest
                .memory
                .as_ref()
                .ok_or_else(|| invalid("sandbox is no longer hibernated"))?;
            if saved.fork || saved.checkpoint_id.is_some() {
                return Err(invalid(
                    "unstarted checkpoint sandboxes cannot be moved with memory; start and hibernate first, or create from the checkpoint on the target host",
                ));
            }
            let origin = saved.origin.clone().ok_or_else(|| {
                invalid("no producer fingerprint; resume and hibernate again on the original host")
            })?;
            (None, Some(sandbox.hold_disk()?), Some(origin))
        };
        let inner = self.inner.clone();
        let shape = sandbox.config().clone();
        tokio::task::spawn_blocking(move || {
            let path = checkpoint
                .as_ref()
                .map_or(dir.as_path(), tempfile::TempDir::path);
            let memory = path.join(MEMORY_DIR);
            let profile = match producer {
                Some(producer) => producer.profile(&inner.config)?,
                None => Profile::read(&inner.config)?,
            };
            let origin = match origin {
                Some(origin) => origin,
                None => Origin::capture(profile.clone(), &memory)?,
            };
            origin.verify(profile, &memory, &shape)?;
            let local_base = match (disk, base) {
                (Disk::Layer, Some(digest))
                    if inner.hash_file_cached(&path.join(layer::BASE_FILE))? == digest =>
                {
                    Some(digest)
                }
                _ => None,
            };
            let header = Header {
                origin,
                disk,
                local_base,
                fork,
                host,
            };
            let path = path.to_path_buf();
            encode(&path, &shape, &header, (checkpoint, guard))
        })
        .await?
    }
}

fn encode(
    path: &Path,
    shape: &SandboxConfig,
    header: &Header,
    keep: impl Send + 'static,
) -> Result<Outgoing> {
    let bytes = serde_json::to_vec(header)?;
    if bytes.len() > MAX_HEADER {
        return Err(invalid("settings too large"));
    }
    let mut prefix = MAGIC.to_vec();
    prefix.extend_from_slice(
        &u32::try_from(bytes.len())
            .expect("bounded header")
            .to_be_bytes(),
    );
    prefix.extend_from_slice(&bytes);
    let mut length = prefix.len() as u64;
    let mut plan = Vec::new();
    for (file, max) in parts(
        header,
        archive::MAX_DISK_BYTES,
        u64::from(shape.memory_mib) << 20,
    ) {
        let file = path.join(file);
        let (size, extents) = archive::raw_extents(&file)?;
        if size == 0 || size > max {
            return Err(invalid("file size"));
        }
        let info = crate::ArchiveInfo {
            guest_protocol: kumoba_protocol::VERSION,
            architecture: std::env::consts::ARCH.into(),
            disk_bytes: size,
            data_bytes: extents.iter().map(|e| e.length).sum(),
            vcpus: shape.vcpus,
            memory_mib: shape.memory_mib,
            host: serde_json::Map::default(),
        };
        length += archive::length(&info, &extents);
        plan.push((
            info,
            extents,
            archive::Files {
                raw: Some(File::open(file)?),
                base: None,
                layer: None,
            },
        ));
    }
    let (tx, chunks) = mpsc::channel(4);
    tokio::task::spawn_blocking(move || {
        let _keep = keep;
        let send = |chunk| {
            tx.blocking_send(Ok(chunk))
                .map_err(|_| io::Error::other("transfer closed"))
        };
        if send(Bytes::from(prefix)).is_err() {
            return;
        }
        for (info, extents, files) in plan {
            if let Err(e) = archive::write(&info, &extents, &files, send) {
                let _ = tx.blocking_send(Err(io::Error::other(e.to_string())));
                return;
            }
        }
    });
    Ok(Outgoing { length, chunks })
}

/// Read only the bounded metadata first, for policy and capacity checks.
pub struct Incoming<R> {
    reader: tokio::io::BufReader<R>,
    header: Header,
}
impl<R: AsyncRead + Unpin> Incoming<R> {
    /// Reads and parses the bounded transfer header from `reader`.
    ///
    /// # Errors
    ///
    /// Returns an error if the magic header is invalid, the header exceeds the size limit,
    /// deserialization fails, or reading fails.
    pub async fn read(reader: R) -> Result<Self> {
        let mut reader =
            tokio::io::BufReader::with_capacity(super::ARCHIVE_READ_BUFFER_BYTES, reader);
        let mut magic = [0; MAGIC.len()];
        reader.read_exact(&mut magic).await?;
        if magic != MAGIC {
            return Err(invalid("transfer format"));
        }
        let size = reader.read_u32().await? as usize;
        if size > MAX_HEADER {
            return Err(invalid("settings too large"));
        }
        let mut bytes = vec![0; size];
        reader.read_exact(&mut bytes).await?;
        Ok(Self {
            reader,
            header: serde_json::from_slice(&bytes)?,
        })
    }
    pub fn host(&self) -> &serde_json::Value {
        &self.header.host
    }
    pub fn fork(&self) -> bool {
        self.header.fork
    }

    /// Only for a trusted fleet. Never pass public archive uploads here.
    ///
    /// # Errors
    ///
    /// Returns an error if host compatibility checks fail, capacity is unavailable, the stream
    /// is invalid or truncated, or validation/boot fails.
    pub async fn receive(
        self,
        runtime: &Runtime,
        config: SandboxConfig,
        disk_limit: u64,
        count: usize,
    ) -> Result<Vec<Sandbox>> {
        let producer = Producer::stamp(&runtime.inner.config)?;
        let profile = runtime.transfer_profile().await?;
        producer.check(&runtime.inner.config)?;
        let fork = self.fork();
        let mut copies = self
            .install(runtime, config, disk_limit, count, profile, Some(&producer))
            .await?;
        let verify = async {
            if !fork {
                let (disk, source) = copies[0].disk_files();
                let inner = runtime.inner.clone();
                let scratch = tokio::task::spawn_blocking(move || {
                    let scratch = tempfile::Builder::new()
                        .prefix(".creating-")
                        .permissions(fs::Permissions::from_mode(0o700))
                        .tempdir_in(inner.config.state_dir.join("sandboxes"))?;
                    inner.copy_disk_files(disk, &source, scratch.path())?;
                    Ok::<_, Error>(scratch)
                })
                .await??;
                copies[0].validate_move(scratch.path()).await?;
            }
            producer.check(&runtime.inner.config)
        }
        .await;
        if let Err(error) = verify {
            for copy in &mut copies {
                let _ = copy.delete().await;
            }
            return Err(error);
        }
        Ok(copies)
    }

    async fn receive_parts(
        &mut self,
        staging: &Path,
        claim: &crate::DiskClaim,
        config: &SandboxConfig,
        disk_limit: u64,
    ) -> Result<()> {
        let ram = u64::from(config.memory_mib) << 20;
        for (name, max) in parts(&self.header, disk_limit.min(archive::MAX_DISK_BYTES), ram) {
            let part = archive::Reading::part(&mut self.reader).await?;
            let info = &part.info;
            if info.disk_bytes == 0
                || info.disk_bytes > max
                || info.data_bytes > info.disk_bytes
                || info.vcpus != config.vcpus
                || info.memory_mib != config.memory_mib
                || info.guest_protocol != kumoba_protocol::VERSION
                || info.architecture != std::env::consts::ARCH
            {
                return Err(invalid("file size or VM shape"));
            }
            claim.grow(info.data_bytes)?;
            let path = staging.join(name);
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            part.copy_part(&path).await?;
        }
        if self.reader.read(&mut [0]).await? != 0 {
            return Err(invalid("trailing bytes"));
        }
        Ok(())
    }

    async fn install(
        mut self,
        runtime: &Runtime,
        config: SandboxConfig,
        disk_limit: u64,
        count: usize,
        profile: Profile,
        expected: Option<&Producer>,
    ) -> Result<Vec<Sandbox>> {
        config.validate()?;
        if !config.secrets.is_empty()
            || !config.mounts.is_empty()
            || !(1..=super::MAX_FORKS).contains(&count)
            || (!self.header.fork && count != 1)
        {
            return Err(invalid("sandbox settings"));
        }
        self.header.origin.profile.check(&profile)?;
        let inner = runtime.inner.clone();
        inner.admission.check(config.memory_mib.into())?;
        let mut reservations = Vec::new();
        if self.header.fork {
            for _ in 0..count {
                reservations.push(runtime.reserve(&config, Duration::ZERO).await?);
            }
        }
        let parent = inner.config.state_dir.join("sandboxes");
        let staging = tempfile::Builder::new()
            .prefix(".creating-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&parent)?;
        let memory = staging.path().join(MEMORY_DIR);
        fs::create_dir(&memory)?;
        let claim = runtime.claim_disk(0)?;
        claim.writing_into(staging.path());
        self.receive_parts(staging.path(), &claim, &config, disk_limit)
            .await?;
        let header = self.header;
        let prepared = inner.clone();
        let shape = config.clone();
        let (staging, disk, origin) = tokio::task::spawn_blocking(move || {
            let path = staging.path();
            header.origin.verify(profile, &memory, &shape)?;
            File::open(&memory)?.sync_all()?;
            if header.disk == Disk::Layer {
                let base = path.join(layer::BASE_FILE);
                if let Some(digest) = header.local_base {
                    prepared.bases.with_base(
                        &shape.image,
                        &mut |from, to| {
                            prepared.copy_claimed(crate::disk_copy::copy_disk, from, to, 0)
                        },
                        |cached| {
                            prepared.bases.verify(cached, &digest)?;
                            fs::hard_link(cached, &base)?;
                            Ok(())
                        },
                    )?;
                } else {
                    fs::set_permissions(&base, fs::Permissions::from_mode(0o400))?;
                }
                layer::sources(&path.join(layer::LAYER_FILE), &base)?;
            }
            Ok::<_, Error>((staging, header.disk, header.origin))
        })
        .await??;
        if reservations.is_empty() {
            let id = crate::SandboxId(uuid::Uuid::new_v4());
            let directory = parent.join(id.to_string());
            let manifest = Manifest {
                version: disk.manifest_version(),
                id,
                config,
                clean: true,
                disk,
                mount_ids: Vec::new(),
                memory: Some(SavedMemory {
                    directory: directory.join(MEMORY_DIR),
                    fork: false,
                    origin: Some(origin),
                    transferred: true,
                    checkpoint_id: None,
                }),
                checkpoint_id: None,
            };
            save_manifest(staging.path(), &manifest)?;
            let lock = locked(&staging.path().join("disk.lock"))?;
            fs::rename(staging.path(), &directory)?;
            File::open(parent)?.sync_all()?;
            return Ok(vec![Sandbox::new(inner, directory, manifest, lock)]);
        }
        runtime
            .restore_forks(
                staging.path(),
                disk,
                config,
                reservations.into_iter().map(Some).collect(),
                expected,
                Vec::new(),
            )
            .await
    }
}

// A moved sandbox may be the last copy. Keep a rollback disk until the
// restored agent has answered and its clock is set. The manifest still points
// to memory during that window, so recovery after daemon exit also rolls back.
pub(crate) fn rollback(directory: &Path, disk: Disk) -> Result<()> {
    let backup = directory.join(MEMORY_DIR).join("rollback");
    if backup.try_exists()? {
        fs::rename(backup, disk.worker(directory).0)?;
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}

impl super::Inner {
    pub(crate) fn backup(&self, directory: &Path, disk: Disk) -> Result<()> {
        rollback(directory, disk)?;
        let memory = directory.join(MEMORY_DIR);
        let temp = tempfile::tempdir_in(&memory)?;
        let path = temp.path().join("disk");
        self.copy_claimed(
            crate::disk_copy::copy_disk,
            &disk.worker(directory).0,
            &path,
            0,
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        File::open(&path)?.sync_all()?;
        fs::rename(path, memory.join("rollback"))?;
        File::open(memory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

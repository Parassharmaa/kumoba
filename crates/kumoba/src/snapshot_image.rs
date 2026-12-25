use crate::{Error, Result, Runtime, Sandbox, SandboxConfig, Snapshot};
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

const FORMAT_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotImageInfo {
    pub format_version: u32,
    pub guest_protocol: u32,
    pub snapshot_id: String,
    pub architecture: String,
    pub disk_bytes: u64,
    pub sha256: String,
    pub vcpus: u8,
    pub memory_mib: u32,
}

#[derive(Debug, Clone)]
pub struct SnapshotImage {
    directory: PathBuf,
    info: SnapshotImageInfo,
}

impl SnapshotImage {
    /// Opens and validates a portable snapshot image directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory or manifest cannot be read, metadata is invalid, or
    /// the disk file size does not match the manifest.
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = std::fs::canonicalize(directory)?;
        let info: SnapshotImageInfo =
            read_manifest(&directory.join("image.json"), MAX_MANIFEST_BYTES)?;
        info.validate()?;
        if regular_file(&directory.join("root.raw"))?.metadata()?.len() != info.disk_bytes {
            return Err(Error::Integrity);
        }
        Ok(Self { directory, info })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.directory
    }

    #[must_use]
    pub fn info(&self) -> &SnapshotImageInfo {
        &self.info
    }
}

impl SnapshotImageInfo {
    fn validate(&self) -> Result<()> {
        if self.format_version != FORMAT_VERSION || self.guest_protocol != kumoba_protocol::VERSION
        {
            return Err(Error::InvalidInput(
                "unsupported snapshot image format or guest protocol".into(),
            ));
        }
        if !matches!(self.architecture.as_str(), "aarch64" | "x86_64")
            || uuid::Uuid::parse_str(&self.snapshot_id).is_err()
            || self.disk_bytes == 0
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::InvalidInput(
                "invalid snapshot image metadata".into(),
            ));
        }
        self.config(PathBuf::new()).validate()
    }

    fn config(&self, image: PathBuf) -> SandboxConfig {
        let mut config = SandboxConfig::new(image);
        config.vcpus = self.vcpus;
        config.memory_mib = self.memory_mib;
        config
    }
}

impl Snapshot {
    /// Exports this snapshot into a portable [`SnapshotImage`] directory at `destination`.
    ///
    /// # Errors
    ///
    /// Returns an error if the destination already exists, the snapshot manifest or disk fails
    /// integrity checks, or copying the disk fails.
    pub async fn export(&self, destination: impl AsRef<Path>) -> Result<SnapshotImage> {
        self.export_impl(destination, None).await
    }

    #[cfg(test)]
    async fn export_with_copy(
        &self,
        destination: impl AsRef<Path>,
        copy: crate::disk_copy::CopyHook,
    ) -> Result<SnapshotImage> {
        self.export_impl(destination, Some(copy)).await
    }

    async fn export_impl(
        &self,
        destination: impl AsRef<Path>,
        copy: Option<crate::disk_copy::CopyHook>,
    ) -> Result<SnapshotImage> {
        let source = self.directory.clone();
        let destination = destination.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let manifest: crate::runtime::SnapshotManifest = read_manifest(&source.join("snapshot.json"), 1024 * 1024)?;
            if manifest.version != 2 {
                return Err(Error::Integrity);
            }
            let architecture = manifest.architecture.ok_or_else(|| Error::InvalidInput(
                "legacy snapshot lacks architecture metadata; restore and snapshot it locally before export".into(),
            ))?;
            let file_name = destination.file_name().ok_or_else(|| Error::InvalidInput("snapshot destination needs a directory name".into()))?;
            let parent = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
            let parent = std::fs::canonicalize(parent)?;
            let destination = parent.join(file_name);
            if destination.try_exists()? {
                return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "snapshot destination already exists").into());
            }
            let staging = tempfile::Builder::new().prefix(".snapshot-")
                .permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(&parent)?;
            let source_disk = source.join("root.raw");
            let disk_bytes = regular_file(&source_disk)?.metadata()?.len();
            let target = staging.path().join("root.raw");
            let actual_sha256 = if let Some(copy) = copy {
                copy(&source_disk, &target, &mut || Ok(()))?;
                crate::runtime::hash_file(&target)?
            } else if crate::disk_copy::try_clone_file(&source_disk, &target) {
                crate::runtime::hash_file(&target)?
            } else {
                copy_and_hash_disk(&source_disk, &target, disk_bytes)?
            };
            if actual_sha256 != manifest.sha256 || std::fs::metadata(&target)?.len() != disk_bytes {
                return Err(Error::Integrity);
            }
            let info = SnapshotImageInfo {
                format_version: FORMAT_VERSION,
                guest_protocol: kumoba_protocol::VERSION,
                snapshot_id: source.file_name().and_then(|n| n.to_str()).unwrap_or_default().into(),
                architecture,
                disk_bytes,
                sha256: manifest.sha256,
                vcpus: manifest.config.vcpus,
                memory_mib: manifest.config.memory_mib,
            };
            info.validate()?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o400))?;
            File::open(&target)?.sync_all()?;
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o400).open(staging.path().join("image.json"))?;
            let mut manifest_bytes = serde_json::to_vec_pretty(&info)?;
            manifest_bytes.push(b'\n');
            file.write_all(&manifest_bytes)?;
            file.sync_all()?;
            File::open(staging.path())?.sync_all()?;
            publish(staging.path(), &destination)?;
            let _ = staging.keep();
            File::open(parent)?.sync_all()?;
            Ok(SnapshotImage { directory: destination, info })
        }).await?
    }
}

fn copy_and_hash_disk(source_path: &Path, target_path: &Path, expected_len: u64) -> Result<String> {
    const BUFFER_BYTES: usize = 256 * 1024;

    let mut source = regular_file(source_path)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(target_path)?;
    #[cfg(target_os = "linux")]
    if let Some(digest) = copy_and_hash_sparse(&source, &target, expected_len)? {
        return Ok(digest);
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Seek as _;
        source.seek(std::io::SeekFrom::Start(0))?;
        target.set_len(0)?;
        target.seek(std::io::SeekFrom::Start(0))?;
    }
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; BUFFER_BYTES];
    let mut copied = 0u64;
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        target.write_all(&buf[..n])?;
        copied += n as u64;
    }
    if copied != expected_len {
        return Err(Error::Integrity);
    }
    Ok(crate::runtime::format_digest(&hash.finish()))
}

#[cfg(target_os = "linux")]
fn copy_and_hash_sparse(source: &File, target: &File, expected_len: u64) -> Result<Option<String>> {
    use std::os::{fd::AsRawFd, unix::fs::FileExt as _};

    const BUFFER_BYTES: usize = 256 * 1024;
    static ZEROES: [u8; BUFFER_BYTES] = [0u8; BUFFER_BYTES];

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

    let update_zeroes = |hash: &mut ring::digest::Context, mut remaining: u64| {
        while remaining > 0 {
            let step = usize::try_from(remaining.min(BUFFER_BYTES as u64)).expect("chunk fits");
            hash.update(&ZEROES[..step]);
            remaining -= step as u64;
        }
    };

    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; BUFFER_BYTES];
    let mut offset = 0u64;
    while offset < expected_len {
        let data_start = match seek(offset, libc::SEEK_DATA) {
            Ok(Some(pos)) => pos.min(expected_len),
            Ok(None) => {
                update_zeroes(&mut hash, expected_len - offset);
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
            Err(error) => return Err(error.into()),
        };
        if data_start > offset {
            update_zeroes(&mut hash, data_start - offset);
        }
        if data_start >= expected_len {
            break;
        }
        let data_end = seek(data_start, libc::SEEK_HOLE)?
            .unwrap_or(expected_len)
            .min(expected_len);
        let mut cursor = data_start;
        while cursor < data_end {
            let want =
                usize::try_from((data_end - cursor).min(BUFFER_BYTES as u64)).expect("chunk fits");
            let read = source.read_at(&mut buf[..want], cursor)?;
            if read == 0 {
                return Err(Error::Integrity);
            }
            hash.update(&buf[..read]);
            target.write_all_at(&buf[..read], cursor)?;
            cursor += read as u64;
        }
        offset = data_end;
    }
    target.set_len(expected_len)?;
    if source.metadata()?.len() != expected_len {
        return Err(Error::Integrity);
    }
    Ok(Some(crate::runtime::format_digest(&hash.finish())))
}

impl Runtime {
    /// Creates a new sandbox restored from a portable [`SnapshotImage`].
    ///
    /// # Errors
    ///
    /// Returns an error if the image architecture does not match the host, the disk file
    /// fails integrity verification, or sandbox creation fails.
    pub async fn restore_image(&self, image: &SnapshotImage) -> Result<Sandbox> {
        self.restore_image_with_copy(image, crate::disk_copy::copy_disk)
            .await
    }

    async fn restore_image_with_copy(
        &self,
        image: &SnapshotImage,
        copy: crate::disk_copy::CopyHook,
    ) -> Result<Sandbox> {
        if image.info.architecture != std::env::consts::ARCH {
            return Err(Error::InvalidInput(
                "snapshot architecture does not match this host".into(),
            ));
        }
        let source = image.directory.join("root.raw");
        if regular_file(&source)?.metadata()?.len() != image.info.disk_bytes {
            return Err(Error::Integrity);
        }
        self.create_verified_with_copy(
            image.info.config(source),
            Some(image.info.sha256.clone()),
            copy,
        )
        .await
    }
}

fn regular_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::InvalidInput(
            "snapshot members must be regular files".into(),
        ));
    }
    Ok(file)
}

fn read_manifest<T: serde::de::DeserializeOwned>(path: &Path, limit: u64) -> Result<T> {
    let file = regular_file(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::InvalidInput(format!(
            "snapshot manifest exceeds {limit} bytes"
        )));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn publish(source: &Path, destination: &Path) -> Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidInput("NUL in snapshot path".into()))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidInput("NUL in snapshot path".into()))?;
    #[cfg(target_os = "macos")]
    // SAFETY: `source` and `destination` are valid NUL-terminated C strings.
    let result =
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    // SAFETY: `source` and `destination` are valid NUL-terminated C strings, and `AT_FDCWD` is valid.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;

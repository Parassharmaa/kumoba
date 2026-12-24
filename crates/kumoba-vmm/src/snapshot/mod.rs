//! Snapshot persistence, sparse memory I/O, and device serialization types.

pub mod format;
pub mod sparse;

use crate::{Result, VmmError};
use format::{MANIFEST_NAME, MEMORY_NAME, SnapshotManifest, VMSTATE_NAME};
use serde::{Deserialize, Serialize};
use sparse::{open_memory_image_checked, write_sparse_memory_with_options};
use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::Path,
};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// Serializable state of one Virtio split virtqueue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    /// Maximum queue size advertised by the device.
    pub max_size: u16,
    /// Guest-configured queue size.
    pub size: u16,
    /// Whether the guest set `QueueReady = 1`.
    pub ready: bool,
    /// Low 32 bits of descriptor table GPA.
    pub desc_low: u32,
    /// High 32 bits of descriptor table GPA.
    pub desc_high: u32,
    /// Low 32 bits of available ring GPA.
    pub avail_low: u32,
    /// High 32 bits of available ring GPA.
    pub avail_high: u32,
    /// Low 32 bits of used ring GPA.
    pub used_low: u32,
    /// High 32 bits of used ring GPA.
    pub used_high: u32,
    /// Host-side next available ring index.
    pub next_avail: u16,
    /// Host-side next used ring index.
    pub next_used: u16,
}

/// Serializable state of one Virtio-MMIO v2 transport and its attached device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmioTransportSnapshot {
    /// Virtio device ID (must match destination transport).
    pub device_id: u32,
    /// Full 64-bit feature set offered by the device at capture time.
    pub device_features: u64,
    /// Negotiated driver features.
    pub driver_features: u64,
    /// `DeviceFeaturesSel` register.
    pub device_features_sel: u32,
    /// `DriverFeaturesSel` register.
    pub driver_features_sel: u32,
    /// `QueueSel` register.
    pub queue_sel: u32,
    /// Virtio device `Status` register.
    pub status: u32,
    /// Pending `InterruptStatus` bits.
    pub interrupt_status: u32,
    /// Configuration generation counter.
    pub config_generation: u32,
    /// Per-queue configuration and ring progress indices.
    pub queues: Vec<QueueSnapshot>,
    /// Optional device-specific JSON payload (e.g. balloon counters, vsock keys).
    pub device_state: serde_json::Value,
}

/// Serializable state of the COM1 16550A serial registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialSnapshot {
    /// Interrupt Enable Register.
    pub ier: u8,
    /// Line Control Register.
    pub lcr: u8,
    /// Modem Control Register.
    pub mcr: u8,
    /// Scratch Register.
    pub scr: u8,
}

/// Writes `bytes` to `path` and calls `sync_all()` before returning.
///
/// # Errors
/// Returns [`VmmError::Io`] if creating, writing, or syncing the file fails.
pub fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    write_maybe_synced(path, bytes, true)
}

fn write_maybe_synced(path: &Path, bytes: &[u8], sync: bool) -> Result<()> {
    let file = File::create(path)?;
    file.write_all_at(bytes, 0)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

/// Writes a complete snapshot (`memory.img`, `vmstate.json`, `manifest.json`) into
/// `dir` and syncs the directory entry.
///
/// # Errors
/// Returns [`VmmError::Io`] on filesystem or sync failures, or
/// [`VmmError::InvalidConfig`] if memory size validation or JSON serialization fails.
pub fn write_snapshot_dir<S: Serialize>(
    dir: &Path,
    manifest: &SnapshotManifest,
    vmstate: &S,
    mem: &GuestMemoryMmap,
) -> Result<()> {
    write_snapshot_dir_with_options(dir, manifest, vmstate, mem, None, true)
}

/// Writes a complete snapshot (`memory.img`, `vmstate.json`, `manifest.json`) into
/// `dir`, using `backing` (when present for a restored `MAP_PRIVATE` VM) to skip
/// faulting untouched pages and optionally skipping `sync_all()` for ephemeral
/// checkpoints.
///
/// # Errors
/// Returns [`VmmError::Io`] on filesystem or sync failures, or
/// [`VmmError::InvalidConfig`] if memory size validation or JSON serialization fails.
pub fn write_snapshot_dir_with_options<S: Serialize>(
    dir: &Path,
    manifest: &SnapshotManifest,
    vmstate: &S,
    mem: &GuestMemoryMmap,
    backing: Option<&File>,
    sync: bool,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    let written_bytes =
        write_sparse_memory_with_options(mem, &dir.join(MEMORY_NAME), backing, sync)?;
    if written_bytes != manifest.memory_bytes {
        return Err(VmmError::InvalidConfig(format!(
            "sparse memory size {written_bytes} != manifest memory_bytes {}",
            manifest.memory_bytes
        )));
    }
    let vmstate_bytes = serde_json::to_vec(vmstate)
        .map_err(|e| VmmError::InvalidConfig(format!("serialize vmstate: {e}")))?;
    write_maybe_synced(&dir.join(VMSTATE_NAME), &vmstate_bytes, sync)?;
    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| VmmError::InvalidConfig(format!("serialize manifest: {e}")))?;
    write_maybe_synced(&dir.join(MANIFEST_NAME), &manifest_bytes, sync)?;
    if sync {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Loads and validates `manifest.json`, `vmstate.json`, and opens `memory.img`
/// from `dir`.
///
/// # Errors
/// Returns [`VmmError::Io`] if reading snapshot files fails, or
/// [`VmmError::InvalidConfig`] if JSON parsing or manifest compatibility validation fails.
pub fn load_snapshot_dir<S: for<'de> Deserialize<'de>>(
    dir: &Path,
    expected: &SnapshotManifest,
) -> Result<(SnapshotManifest, S, File)> {
    let manifest_raw = fs::read(dir.join(MANIFEST_NAME))?;
    let manifest: SnapshotManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|e| VmmError::InvalidConfig(format!("parse manifest.json: {e}")))?;

    let mem_path = dir.join(MEMORY_NAME);
    let mem_len = fs::metadata(&mem_path)?.len();
    manifest
        .validate_against(expected, mem_len)
        .map_err(VmmError::InvalidConfig)?;

    let mem_file = open_memory_image_checked(&mem_path, expected.memory_bytes)?;
    let vmstate_raw = fs::read(dir.join(VMSTATE_NAME))?;
    let vmstate: S = serde_json::from_slice(&vmstate_raw)
        .map_err(|e| VmmError::InvalidConfig(format!("parse vmstate.json: {e}")))?;

    Ok((manifest, vmstate, mem_file))
}

/// Maps `memory.img` privately (`MAP_PRIVATE | MAP_FIXED | MAP_NORESERVE`) over
/// each region of `mem` so restored and forked guests share clean pages via OS
/// copy-on-write without touching the snapshot file on disk.
///
/// # Errors
/// Returns [`VmmError::Io`] if `mmap` or fallback file reads fail, or
/// [`VmmError::InvalidConfig`] if region sizes or offsets overflow platform types.
#[cfg(unix)]
pub fn map_memory_image_private(mem: &GuestMemoryMmap, mem_file: &File) -> Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `_SC_PAGESIZE` is a standard POSIX sysconf query.
    let page_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = u64::try_from(page_raw).unwrap_or(4096).max(4096);
    let mut file_offset: u64 = 0;

    for region in mem.iter() {
        let len = region.len();
        let host = region.as_ptr();
        let aligned = (host as u64).is_multiple_of(page)
            && len.is_multiple_of(page)
            && file_offset.is_multiple_of(page);
        let len_usize = usize::try_from(len)
            .map_err(|_| VmmError::InvalidConfig("memory region size exceeds usize".into()))?;
        if aligned {
            let off_t = libc::off_t::try_from(file_offset)
                .map_err(|_| VmmError::InvalidConfig("memory file offset exceeds off_t".into()))?;
            // SAFETY: `host..host + len_usize` is an existing anonymous mapping
            // owned by `mem`; `MAP_PRIVATE | MAP_FIXED | MAP_NORESERVE` atomically
            // replaces it with a private copy-on-write mapping of `mem_file`.
            let mapped = unsafe {
                libc::mmap(
                    host.cast::<libc::c_void>(),
                    len_usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_FIXED | libc::MAP_NORESERVE,
                    mem_file.as_raw_fd(),
                    off_t,
                )
            };
            if mapped != host.cast::<libc::c_void>() {
                return Err(VmmError::Io(std::io::Error::last_os_error()));
            }
            #[cfg(target_os = "linux")]
            // SAFETY: `host..host + len_usize` is the valid guest RAM mapping just installed.
            unsafe {
                let _ = libc::madvise(host.cast::<libc::c_void>(), len_usize, libc::MADV_DONTDUMP);
            }
        } else {
            // SAFETY: `host..host + len_usize` is valid writable memory owned by `mem`.
            let slice = unsafe { std::slice::from_raw_parts_mut(host, len_usize) };
            mem_file.read_exact_at(slice, file_offset)?;
        }
        file_offset += len;
    }
    Ok(())
}

/// Advises the Linux kernel to exclude guest RAM mappings from host core dumps
/// (`MADV_DONTDUMP`), preventing multi-GiB crash dumps and accidental guest
/// memory disclosure if a worker process aborts.
#[cfg(target_os = "linux")]
pub fn advise_guest_memory_dontdump(mem: &GuestMemoryMmap) {
    for region in mem.iter() {
        if let Ok(len) = usize::try_from(region.len())
            && len > 0
        {
            // SAFETY: `region.as_ptr()..region.as_ptr() + len` is a valid mmap-backed
            // guest RAM region owned by `mem`.
            unsafe {
                let _ = libc::madvise(
                    region.as_ptr().cast::<libc::c_void>(),
                    len,
                    libc::MADV_DONTDUMP,
                );
            }
        }
    }
}

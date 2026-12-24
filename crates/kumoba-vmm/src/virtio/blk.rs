//! `virtio-blk` block device (`VIRTIO_ID_BLOCK = 2`) backed by raw files or
//! qcow2 images (via `imago`), with Verus-verified sector geometry bounds.

use crate::{
    Result, VmmError,
    virtio::{
        VIRTIO_F_VERSION_1,
        descriptor::valid_guest_buffers,
        device_id,
        mmio::{InterruptTrigger, VirtioDevice},
        queue::DescriptorWalkBudget,
    },
};
use imago::{
    DynStorage, Storage, StorageOpenOptions, SyncFormatAccess, file::File as ImagoFile,
    qcow2::Qcow2,
};
use kumoba_protocol::DiskFormat;
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::FileExt,
    path::Path,
    sync::Arc,
};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const IO_CHUNK_BYTES: usize = 1024 * 1024;

/// Verus-verified sector and byte-range geometry validation for `virtio-blk`.
pub mod geometry {
    use vstd::prelude::*;

    verus! {

    /// Standard Virtio block sector size in bytes.
    pub const SECTOR_SIZE: u64 = 512;

    /// Validated byte range `[offset, offset + len)` inside a disk of size `disk_bytes`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ValidatedBlkRange {
        /// Starting byte offset (`sector * 512`).
        pub offset: u64,
        /// Byte length (multiple of 512).
        pub len: u64,
    }

    /// Mathematical specification of a safe, in-bounds, sector-aligned block I/O range.
    pub open spec fn valid_blk_range_spec(sector: u64, byte_len: u64, disk_bytes: u64) -> bool {
        let offset = (sector as int) * (SECTOR_SIZE as int);
        let end = offset + (byte_len as int);
        &&& (byte_len as int) % (SECTOR_SIZE as int) == 0
        &&& offset <= u64::MAX as int
        &&& end <= disk_bytes as int
    }

    /// Validates a `virtio-blk` read/write request `(sector, byte_len)` against `disk_bytes`.
    ///
    /// Formally verified to guarantee no `u64` overflow, 512-byte sector alignment,
    /// and strict containment `sector * 512 + byte_len <= disk_bytes`.
    #[must_use]
    pub fn validate_blk_request(
        sector: u64,
        byte_len: u64,
        disk_bytes: u64,
    ) -> (res: Option<ValidatedBlkRange>)
        ensures
            match res {
                Some(r) => {
                    &&& valid_blk_range_spec(sector, byte_len, disk_bytes)
                    &&& r.offset as int == (sector as int) * (SECTOR_SIZE as int)
                    &&& r.len == byte_len
                    &&& r.offset as int + r.len as int <= disk_bytes as int
                }
                None => !valid_blk_range_spec(sector, byte_len, disk_bytes),
            },
    {
        if !byte_len.is_multiple_of(SECTOR_SIZE) {
            return None;
        }
        if sector > u64::MAX / SECTOR_SIZE {
            return None;
        }
        let offset = sector * SECTOR_SIZE;
        if offset > disk_bytes {
            return None;
        }
        if byte_len > disk_bytes - offset {
            return None;
        }
        Some(ValidatedBlkRange {
            offset,
            len: byte_len,
        })
    }

    } // verus!
}

pub use geometry::{SECTOR_SIZE, ValidatedBlkRange, validate_blk_request};

const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_DISCARD: u64 = 1 << 13;
const VIRTIO_BLK_F_WRITE_ZEROES: u64 = 1 << 14;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_T_DISCARD: u32 = 11;
const VIRTIO_BLK_T_WRITE_ZEROES: u32 = 13;

const VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP: u32 = 1;
const DISCARD_DESC_BYTES: usize = 16;
const MAX_DISCARD_SECTORS: u32 = 262_144; // 128 MiB per segment
const MAX_DISCARD_SEG: u32 = 16;
const MAX_DISCARD_CHAIN_BYTES: usize = (MAX_DISCARD_SEG as usize) * DISCARD_DESC_BYTES;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const QUEUE_SIZES: &[u16] = &[256];
const DISK_ID: &[u8] = b"root";

enum DiskBackend {
    Raw {
        file: File,
        size: u64,
    },
    Qcow2 {
        access: SyncFormatAccess<Box<dyn DynStorage>>,
        size: u64,
    },
}

// SAFETY: `DiskBackend` is accessed exclusively through a mutex-guarded `BlkCore`.
unsafe impl Send for DiskBackend {}

impl DiskBackend {
    fn open(path: &Path, format: &DiskFormat) -> Result<Self> {
        match format {
            DiskFormat::Raw => {
                let file = OpenOptions::new().read(true).write(true).open(path)?;
                let size = file.metadata()?.len();
                Ok(Self::Raw { file, size })
            }
            DiskFormat::Qcow2 { .. } => {
                let filename = path.to_str().ok_or_else(|| {
                    VmmError::InvalidConfig("qcow2 disk path must be valid UTF-8".into())
                })?;
                let file =
                    ImagoFile::open_sync(StorageOpenOptions::new().write(true).filename(filename))
                        .map_err(|e| {
                            VmmError::Io(std::io::Error::other(format!("open qcow2: {e}")))
                        })?;
                let mut qcow2 =
                    Qcow2::<Box<dyn DynStorage>, Arc<imago::FormatAccess<_>>>::open_image_sync(
                        Box::new(file),
                        true,
                    )
                    .map_err(|e| {
                        VmmError::Io(std::io::Error::other(format!("parse qcow2: {e}")))
                    })?;
                qcow2.open_implicit_dependencies_sync().map_err(|e| {
                    VmmError::Io(std::io::Error::other(format!(
                        "open qcow2 backing image: {e}"
                    )))
                })?;
                let access = SyncFormatAccess::new(qcow2).map_err(|e| {
                    VmmError::Io(std::io::Error::other(format!(
                        "init qcow2 sync access: {e}"
                    )))
                })?;
                let size = access.size();
                Ok(Self::Qcow2 { access, size })
            }
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::Raw { size, .. } | Self::Qcow2 { size, .. } => *size,
        }
    }

    fn discard_sector_alignment(&self) -> u32 {
        match self {
            Self::Raw { .. } => 8,     // 4 KiB filesystem block
            Self::Qcow2 { .. } => 128, // 64 KiB qcow2 cluster
        }
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Self::Raw { file, .. } => file.read_exact_at(buf, offset),
            Self::Qcow2 { access, .. } => access.read(buf, offset),
        }
    }

    fn write_chunk(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        match self {
            Self::Raw { file, .. } => file.write_all_at(buf, offset),
            Self::Qcow2 { access, .. } => access.write(buf, offset),
        }
    }

    fn flush(&self) -> std::io::Result<()> {
        match self {
            Self::Raw { file, .. } => file.sync_all(),
            Self::Qcow2 { access, .. } => {
                access.flush()?;
                access.sync()
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn punch_hole_raw(file: &File, offset: u64, len: u64) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;

        if len == 0 {
            return Ok(true);
        }
        let (Ok(off_t), Ok(len_t)) = (libc::off_t::try_from(offset), libc::off_t::try_from(len))
        else {
            return Ok(false);
        };
        // SAFETY: `file` is a valid open writable file descriptor.
        let rc = unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                off_t,
                len_t,
            )
        };
        if rc == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL)
        ) {
            Ok(false)
        } else {
            Err(err)
        }
    }

    fn discard(&mut self, offset: u64, len: u64) -> std::io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        match self {
            Self::Raw { file, .. } => {
                #[cfg(target_os = "linux")]
                {
                    let _ = Self::punch_hole_raw(file, offset, len)?;
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (file, offset, len);
                }
                Ok(())
            }
            Self::Qcow2 { access, .. } => match access.discard_to_zero(offset, len) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::Unsupported => Ok(()),
                Err(e) => Err(e),
            },
        }
    }

    fn write_zeroes(
        &mut self,
        offset: u64,
        len: u64,
        unmap: bool,
        io_buf: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        match self {
            Self::Raw { file, .. } => {
                #[cfg(target_os = "linux")]
                if unmap && Self::punch_hole_raw(file, offset, len)? {
                    return Ok(());
                }
                #[cfg(not(target_os = "linux"))]
                let _ = unmap;

                let chunk_len = usize::try_from(len.min(IO_CHUNK_BYTES as u64)).unwrap_or(0);
                if io_buf.len() < chunk_len {
                    io_buf.resize(chunk_len, 0);
                }
                io_buf[..chunk_len].fill(0);
                let mut cur = offset;
                let mut remaining = len;
                while remaining != 0 {
                    let n = usize::try_from(remaining.min(chunk_len as u64)).unwrap_or(0);
                    file.write_all_at(&io_buf[..n], cur)?;
                    cur += n as u64;
                    remaining -= n as u64;
                }
                Ok(())
            }
            Self::Qcow2 { access, .. } => {
                if unmap {
                    match access.discard_to_zero(offset, len) {
                        Ok(()) => return Ok(()),
                        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
                        Err(e) => return Err(e),
                    }
                }
                access.write_zeroes(offset, len)
            }
        }
    }
}

struct BlkCore {
    backend: DiskBackend,
    io_buf: Vec<u8>,
}

impl BlkCore {
    fn new(backend: DiskBackend) -> Self {
        Self {
            backend,
            io_buf: Vec::new(),
        }
    }

    fn ensure_buf(&mut self, len: usize) -> &mut [u8] {
        let cap = IO_CHUNK_BYTES.min(len);
        if self.io_buf.len() < cap {
            self.io_buf.resize(cap, 0);
        }
        &mut self.io_buf[..cap]
    }

    fn handle_read(
        &mut self,
        mem: &GuestMemoryMmap,
        sector: u64,
        data_descs: &[(GuestAddress, u32, bool)],
    ) -> (u8, u32) {
        let mut total: u64 = 0;
        for &(_, len, write_only) in data_descs {
            if !write_only {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
            total = total.saturating_add(u64::from(len));
        }
        let Some(range) = validate_blk_request(sector, total, self.backend.size()) else {
            return (VIRTIO_BLK_S_IOERR, 1);
        };
        let mut cur = range.offset;
        let mut written: u32 = 0;
        for &(addr, len, _) in data_descs {
            let mut remaining = u64::from(len);
            let mut guest_addr = addr.0;
            let want = usize::try_from(len).unwrap_or(0);
            let cap = IO_CHUNK_BYTES.min(want);
            if self.io_buf.len() < cap {
                self.io_buf.resize(cap, 0);
            }
            while remaining != 0 {
                let n = usize::try_from(remaining.min(IO_CHUNK_BYTES as u64)).unwrap();
                if self.backend.read_at(&mut self.io_buf[..n], cur).is_err()
                    || mem
                        .write_slice(&self.io_buf[..n], GuestAddress(guest_addr))
                        .is_err()
                {
                    return (VIRTIO_BLK_S_IOERR, 1);
                }
                cur += n as u64;
                guest_addr += n as u64;
                remaining -= n as u64;
            }
            written = written.saturating_add(len);
        }
        (VIRTIO_BLK_S_OK, written.saturating_add(1))
    }

    fn handle_write(
        &mut self,
        mem: &GuestMemoryMmap,
        sector: u64,
        data_descs: &[(GuestAddress, u32, bool)],
    ) -> (u8, u32) {
        let mut total: u64 = 0;
        for &(_, len, write_only) in data_descs {
            if write_only {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
            total = total.saturating_add(u64::from(len));
        }
        let Some(range) = validate_blk_request(sector, total, self.backend.size()) else {
            return (VIRTIO_BLK_S_IOERR, 1);
        };
        let mut cur = range.offset;
        for &(addr, len, _) in data_descs {
            let mut remaining = u64::from(len);
            let mut guest_addr = addr.0;
            let want = usize::try_from(len).unwrap_or(0);
            let cap = IO_CHUNK_BYTES.min(want);
            if self.io_buf.len() < cap {
                self.io_buf.resize(cap, 0);
            }
            while remaining != 0 {
                let n = usize::try_from(remaining.min(IO_CHUNK_BYTES as u64)).unwrap();
                if mem
                    .read_slice(&mut self.io_buf[..n], GuestAddress(guest_addr))
                    .is_err()
                    || self.backend.write_chunk(&self.io_buf[..n], cur).is_err()
                {
                    return (VIRTIO_BLK_S_IOERR, 1);
                }
                cur += n as u64;
                guest_addr += n as u64;
                remaining -= n as u64;
            }
        }
        (VIRTIO_BLK_S_OK, 1)
    }

    fn handle_discard_or_write_zeroes(
        &mut self,
        mem: &GuestMemoryMmap,
        data_descs: &[(GuestAddress, u32, bool)],
        is_write_zeroes: bool,
    ) -> (u8, u32) {
        let mut raw = Vec::new();
        for &(addr, len, write_only) in data_descs {
            if write_only {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
            let Ok(len_usize) = usize::try_from(len) else {
                return (VIRTIO_BLK_S_IOERR, 1);
            };
            if raw.len().saturating_add(len_usize) > MAX_DISCARD_CHAIN_BYTES {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
            let start = raw.len();
            raw.resize(start + len_usize, 0);
            if mem.read_slice(&mut raw[start..], addr).is_err() {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
        }
        if raw.is_empty() || !raw.len().is_multiple_of(DISCARD_DESC_BYTES) {
            return (VIRTIO_BLK_S_IOERR, 1);
        }
        let disk_size = self.backend.size();
        for seg in raw.as_chunks::<DISCARD_DESC_BYTES>().0 {
            let seg_sector = u64::from_le_bytes([
                seg[0], seg[1], seg[2], seg[3], seg[4], seg[5], seg[6], seg[7],
            ]);
            let num_sectors = u32::from_le_bytes([seg[8], seg[9], seg[10], seg[11]]);
            let flags = u32::from_le_bytes([seg[12], seg[13], seg[14], seg[15]]);
            if is_write_zeroes && (flags & !VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP) != 0 {
                return (VIRTIO_BLK_S_UNSUPP, 1);
            }
            if !is_write_zeroes && flags != 0 {
                return (VIRTIO_BLK_S_UNSUPP, 1);
            }
            let byte_len = u64::from(num_sectors) * SECTOR_SIZE;
            let Some(range) = validate_blk_request(seg_sector, byte_len, disk_size) else {
                return (VIRTIO_BLK_S_IOERR, 1);
            };
            let res = if is_write_zeroes {
                let unmap = (flags & VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP) != 0;
                self.backend
                    .write_zeroes(range.offset, range.len, unmap, &mut self.io_buf)
            } else {
                self.backend.discard(range.offset, range.len)
            };
            if res.is_err() {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
        }
        let _ = self.ensure_buf(0);
        (VIRTIO_BLK_S_OK, 1)
    }

    fn handle_chain(
        &mut self,
        mem: &GuestMemoryMmap,
        descs: &[(GuestAddress, u32, bool)],
    ) -> (u8, u32) {
        // Minimum valid virtio-blk chain: 16-byte header + trailing 1-byte status.
        if descs.len() < 2 {
            return (VIRTIO_BLK_S_IOERR, 0);
        }
        let (hdr_addr, hdr_len, hdr_write) = descs[0];
        let (status_addr, status_len, status_write) = descs[descs.len() - 1];
        if hdr_write || hdr_len < 16 || !status_write || status_len < 1 {
            return (VIRTIO_BLK_S_IOERR, 0);
        }
        let mut hdr = [0u8; 16];
        if mem.read_slice(&mut hdr, hdr_addr).is_err() {
            return (VIRTIO_BLK_S_IOERR, 0);
        }
        let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let sector = u64::from_le_bytes([
            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
        ]);
        let data_descs = &descs[1..descs.len() - 1];

        if !valid_guest_buffers(mem, data_descs, usize::MAX) {
            let _ = mem.write_slice(&[VIRTIO_BLK_S_IOERR], status_addr);
            return (VIRTIO_BLK_S_IOERR, 1);
        }

        let (status, written_bytes): (u8, u32) = match req_type {
            VIRTIO_BLK_T_IN => self.handle_read(mem, sector, data_descs),
            VIRTIO_BLK_T_OUT => self.handle_write(mem, sector, data_descs),
            VIRTIO_BLK_T_FLUSH => match self.backend.flush() {
                Ok(()) => (VIRTIO_BLK_S_OK, 1),
                Err(_) => (VIRTIO_BLK_S_IOERR, 1),
            },
            VIRTIO_BLK_T_DISCARD => self.handle_discard_or_write_zeroes(mem, data_descs, false),
            VIRTIO_BLK_T_WRITE_ZEROES => self.handle_discard_or_write_zeroes(mem, data_descs, true),
            VIRTIO_BLK_T_GET_ID => {
                if let Some(&(addr, len, write_only)) = data_descs.first()
                    && write_only
                {
                    let n = usize::try_from(len).unwrap_or(0).min(DISK_ID.len());
                    if mem.write_slice(&DISK_ID[..n], addr).is_ok() {
                        (
                            VIRTIO_BLK_S_OK,
                            u32::try_from(n).unwrap_or(0).saturating_add(1),
                        )
                    } else {
                        (VIRTIO_BLK_S_IOERR, 1)
                    }
                } else {
                    (VIRTIO_BLK_S_IOERR, 1)
                }
            }
            _ => (VIRTIO_BLK_S_UNSUPP, 1),
        };

        let _ = mem.write_slice(&[status], status_addr);
        (status, written_bytes)
    }
}

struct ActiveBlk {
    mem: Arc<GuestMemoryMmap>,
    queue: Queue,
    interrupt: Arc<InterruptTrigger>,
}

struct BlkData {
    core: BlkCore,
    active: Option<ActiveBlk>,
}

#[derive(Default, PartialEq, Eq)]
enum WorkerPhase {
    #[default]
    Running,
    Pausing,
    Paused,
    Stopped,
}

#[derive(Default)]
struct WorkerControl {
    phase: WorkerPhase,
    notified: bool,
}

struct BlkWorker {
    control: Arc<(std::sync::Mutex<WorkerControl>, std::sync::Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl BlkWorker {
    fn spawn(data: Arc<std::sync::Mutex<BlkData>>) -> Result<Self> {
        let control = Arc::new((
            std::sync::Mutex::new(WorkerControl::default()),
            std::sync::Condvar::new(),
        ));
        let ctrl_thread = Arc::clone(&control);
        let handle = std::thread::Builder::new()
            .name("kumoba-blk".into())
            .spawn(move || Self::run_loop(&data, &ctrl_thread))
            .map_err(VmmError::Io)?;
        Ok(Self {
            control,
            handle: Some(handle),
        })
    }

    fn run_loop(
        data: &Arc<std::sync::Mutex<BlkData>>,
        control: &Arc<(std::sync::Mutex<WorkerControl>, std::sync::Condvar)>,
    ) {
        let mut descs: Vec<(GuestAddress, u32, bool)> = Vec::new();
        loop {
            {
                let Ok(mut st) = control.0.lock() else {
                    return;
                };
                loop {
                    match st.phase {
                        WorkerPhase::Stopped => {
                            control.1.notify_all();
                            return;
                        }
                        WorkerPhase::Pausing | WorkerPhase::Paused => {
                            st.phase = WorkerPhase::Paused;
                            control.1.notify_all();
                            let Ok(next) = control.1.wait(st) else {
                                return;
                            };
                            st = next;
                        }
                        WorkerPhase::Running => {
                            if st.notified {
                                st.notified = false;
                                break;
                            }
                            let Ok(next) = control.1.wait(st) else {
                                return;
                            };
                            st = next;
                        }
                    }
                }
            }

            let Ok(mut guard) = data.lock() else {
                return;
            };
            let BlkData { core, active } = &mut *guard;
            let Some(active) = active.as_mut() else {
                continue;
            };
            let mem = Arc::clone(&active.mem);
            let queue_size = active.queue.size();
            let mut used_any = false;

            while let Some(chain) = active.queue.pop_descriptor_chain(mem.as_ref()) {
                let head = chain.head_index();
                let mut budget = DescriptorWalkBudget::new(queue_size);
                descs.clear();
                for desc in chain {
                    if !budget.step(head) {
                        break;
                    }
                    descs.push((desc.addr(), desc.len(), desc.is_write_only()));
                }
                let (_status, used_len) = core.handle_chain(mem.as_ref(), &descs);
                let _ = active.queue.add_used(mem.as_ref(), head, used_len);
                used_any = true;
            }
            if used_any {
                let _ = active.interrupt.signal_used_queue();
            }
        }
    }

    fn notify(&self) {
        if let Ok(mut st) = self.control.0.lock() {
            st.notified = true;
            self.control.1.notify_one();
        }
    }

    fn pause_wait(&self) {
        if let Ok(mut st) = self.control.0.lock() {
            if st.phase == WorkerPhase::Running {
                st.phase = WorkerPhase::Pausing;
            }
            self.control.1.notify_all();
            while st.phase == WorkerPhase::Pausing {
                let Ok(next) = self.control.1.wait(st) else {
                    return;
                };
                st = next;
            }
        }
    }

    fn resume(&self) {
        if let Ok(mut st) = self.control.0.lock()
            && st.phase != WorkerPhase::Stopped
        {
            st.phase = WorkerPhase::Running;
            st.notified = true;
            self.control.1.notify_all();
        }
    }

    fn stop(&mut self) {
        if let Ok(mut st) = self.control.0.lock() {
            st.phase = WorkerPhase::Stopped;
            self.control.1.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BlkWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Virtio block device supporting raw and qcow2 images with asynchronous host
/// I/O, `VIRTIO_BLK_F_FLUSH`, `VIRTIO_BLK_F_DISCARD`, and `VIRTIO_BLK_F_WRITE_ZEROES`.
pub struct VirtioBlk {
    size_bytes: u64,
    discard_sector_alignment: u32,
    data: Arc<std::sync::Mutex<BlkData>>,
    worker: Option<BlkWorker>,
    paused: bool,
}

impl Drop for VirtioBlk {
    fn drop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
    }
}

impl VirtioBlk {
    /// Opens a raw or qcow2 disk image for the guest root block device.
    ///
    /// # Errors
    /// Returns [`VmmError::Io`] if opening or parsing the disk image fails, or
    /// [`VmmError::InvalidConfig`] if a qcow2 path is not valid UTF-8.
    pub fn open(path: &Path, format: &DiskFormat) -> Result<Self> {
        let backend = DiskBackend::open(path, format)?;
        let size_bytes = backend.size();
        let discard_sector_alignment = backend.discard_sector_alignment();
        Ok(Self {
            size_bytes,
            discard_sector_alignment,
            data: Arc::new(std::sync::Mutex::new(BlkData {
                core: BlkCore::new(backend),
                active: None,
            })),
            worker: None,
            paused: false,
        })
    }

    /// Flushes and syncs all pending disk state and prevents new queue I/O until resumed.
    ///
    /// # Errors
    /// Returns [`VmmError::Io`] if flushing the disk backend fails.
    pub fn pause_and_sync(&mut self) -> Result<()> {
        self.paused = true;
        if let Some(worker) = &self.worker {
            worker.pause_wait();
        }
        let guard = self
            .data
            .lock()
            .map_err(|_| VmmError::Hypervisor("virtio-blk mutex poisoned".into()))?;
        guard.core.backend.flush()?;
        Ok(())
    }

    /// Resumes processing block requests after a pause.
    pub fn resume(&mut self) {
        self.paused = false;
        if let Some(worker) = &self.worker {
            worker.resume();
        }
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        device_id::BLOCK
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH | VIRTIO_BLK_F_DISCARD | VIRTIO_BLK_F_WRITE_ZEROES
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // Virtio 1.2 §5.2.4 `struct virtio_blk_config` (57 bytes through write_zeroes_may_unmap).
        let mut cfg = [0u8; 57];
        let capacity_sectors = self.size_bytes / SECTOR_SIZE;
        cfg[0..8].copy_from_slice(&capacity_sectors.to_le_bytes());
        cfg[36..40].copy_from_slice(&MAX_DISCARD_SECTORS.to_le_bytes());
        cfg[40..44].copy_from_slice(&MAX_DISCARD_SEG.to_le_bytes());
        cfg[44..48].copy_from_slice(&self.discard_sector_alignment.to_le_bytes());
        cfg[48..52].copy_from_slice(&MAX_DISCARD_SECTORS.to_le_bytes());
        cfg[52..56].copy_from_slice(&MAX_DISCARD_SEG.to_le_bytes());
        cfg[56] = 1; // write_zeroes_may_unmap = 1

        let start = usize::try_from(offset).unwrap_or(cfg.len());
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = start
                .checked_add(i)
                .and_then(|p| cfg.get(p).copied())
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        mut queues: Vec<Queue>,
        interrupt: Arc<InterruptTrigger>,
        _acked_features: u64,
    ) -> Result<()> {
        if let Some(mut old) = self.worker.take() {
            old.stop();
        }
        let queue = queues
            .pop()
            .ok_or_else(|| VmmError::InvalidConfig("virtio-blk requires 1 queue".into()))?;
        {
            let mut guard = self
                .data
                .lock()
                .map_err(|_| VmmError::Hypervisor("virtio-blk mutex poisoned".into()))?;
            guard.active = Some(ActiveBlk {
                mem,
                queue,
                interrupt,
            });
        }
        let worker = BlkWorker::spawn(Arc::clone(&self.data))?;
        if self.paused {
            worker.pause_wait();
        } else {
            worker.notify();
        }
        self.worker = Some(worker);
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        if queue_index != 0 || self.paused {
            return Ok(());
        }
        if let Some(worker) = &self.worker {
            worker.notify();
        }
        Ok(())
    }

    fn reset(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
        if let Ok(mut guard) = self.data.lock() {
            guard.active = None;
        }
        self.paused = false;
    }

    fn pause(&mut self) -> Result<()> {
        self.pause_and_sync()
    }

    fn resume(&mut self) -> Result<()> {
        Self::resume(self);
        Ok(())
    }

    fn queue_indices(&self) -> Vec<(u16, u16)> {
        if let Some(worker) = &self.worker {
            worker.pause_wait();
        }
        let indices = self
            .data
            .lock()
            .ok()
            .and_then(|g| {
                g.active
                    .as_ref()
                    .map(|a| vec![(a.queue.next_avail(), a.queue.next_used())])
            })
            .unwrap_or_default();
        if !self.paused
            && let Some(worker) = &self.worker
        {
            worker.resume();
        }
        indices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blk_geometry_checks_alignment_bounds_and_overflow() {
        let disk = 1024 * SECTOR_SIZE;
        let ok = validate_blk_request(0, 4096, disk).expect("valid read at 0");
        assert_eq!(ok.offset, 0);
        assert_eq!(ok.len, 4096);

        let end = validate_blk_request(1023, SECTOR_SIZE, disk).expect("valid last sector");
        assert_eq!(end.offset, 1023 * SECTOR_SIZE);

        // Unaligned byte length rejected.
        assert!(validate_blk_request(0, 100, disk).is_none());
        // Out of bounds rejected.
        assert!(validate_blk_request(1024, SECTOR_SIZE, disk).is_none());
        assert!(validate_blk_request(1020, 5 * SECTOR_SIZE, disk).is_none());
        // Sector multiplication overflow rejected.
        assert!(validate_blk_request(u64::MAX, SECTOR_SIZE, disk).is_none());
    }

    #[test]
    fn raw_disk_round_trips_writes_and_reports_capacity() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("kumoba-vmm-blk-test-{}.raw", std::process::id()));
        std::fs::write(&path, vec![0u8; 8 * 4096]).unwrap();

        let blk = VirtioBlk::open(&path, &DiskFormat::Raw).unwrap();
        let mut cap = [0u8; 8];
        blk.read_config(0, &mut cap);
        assert_eq!(u64::from_le_bytes(cap), 64);

        let payload = [0x5au8; 512];
        let guard = blk.data.lock().unwrap();
        guard.core.backend.write_chunk(&payload, 512).unwrap();
        guard.core.backend.flush().unwrap();
        let mut readback = [0u8; 512];
        guard.core.backend.read_at(&mut readback, 512).unwrap();
        assert_eq!(readback, payload);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn large_guest_io_streams_without_rejecting_valid_chain() {
        const FIRST_LEN: usize = IO_CHUNK_BYTES + 512;
        const SECOND_LEN: usize = 512;
        const LEN: usize = FIRST_LEN + SECOND_LEN;
        const SECTOR: u64 = 8;
        const DISK_OFFSET: u64 = SECTOR * SECTOR_SIZE;
        let path = std::env::temp_dir().join(format!(
            "kumoba-vmm-blk-large-{}-{}.raw",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let disk = File::create(&path).unwrap();
        disk.set_len(DISK_OFFSET + LEN as u64 + 4096).unwrap();
        drop(disk);
        let blk = VirtioBlk::open(&path, &DiskFormat::Raw).unwrap();
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), LEN + 4096)]).unwrap();
        let payload: Vec<u8> = (0..LEN)
            .map(|index| {
                u8::try_from(index & 0xff).unwrap()
                    ^ u8::try_from((index >> 12) & 0xff).unwrap()
                    ^ u8::try_from((index >> 20) & 0xff).unwrap()
            })
            .collect();
        mem.write_slice(&payload, GuestAddress(4096)).unwrap();

        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        header[8..16].copy_from_slice(&SECTOR.to_le_bytes());
        mem.write_slice(&header, GuestAddress(0)).unwrap();
        let data_len = u32::try_from(LEN).unwrap();
        let descs = [
            (GuestAddress(0), 16, false),
            (GuestAddress(4096), u32::try_from(FIRST_LEN).unwrap(), false),
            (
                GuestAddress(4096 + FIRST_LEN as u64),
                u32::try_from(SECOND_LEN).unwrap(),
                false,
            ),
            (GuestAddress(16), 1, true),
        ];
        let mut guard = blk.data.lock().unwrap();
        assert_eq!(guard.core.handle_chain(&mem, &descs), (VIRTIO_BLK_S_OK, 1));
        let mut on_disk = vec![0u8; LEN];
        guard
            .core
            .backend
            .read_at(&mut on_disk, DISK_OFFSET)
            .unwrap();
        assert_eq!(on_disk, payload);
        let mut before = [0u8; 512];
        guard.core.backend.read_at(&mut before, 0).unwrap();
        assert_eq!(before, [0u8; 512]);

        header[..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        mem.write_slice(&header, GuestAddress(0)).unwrap();
        mem.write_slice(&vec![0u8; LEN], GuestAddress(4096))
            .unwrap();
        let mut read_descs = descs;
        read_descs[1].2 = true;
        read_descs[2].2 = true;
        assert_eq!(
            guard.core.handle_chain(&mem, &read_descs),
            (VIRTIO_BLK_S_OK, data_len + 1)
        );
        let mut readback = vec![0u8; LEN];
        mem.read_slice(&mut readback, GuestAddress(4096)).unwrap();
        assert_eq!(readback, payload);
        drop(guard);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_zeroes_and_discard_clear_raw_sectors_and_expose_config() {
        let path = std::env::temp_dir().join(format!(
            "kumoba-vmm-blk-discard-{}-{}.raw",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, vec![0xccu8; 16 * 4096]).unwrap();

        let blk = VirtioBlk::open(&path, &DiskFormat::Raw).unwrap();
        assert_ne!(blk.device_features() & VIRTIO_BLK_F_DISCARD, 0);
        assert_ne!(blk.device_features() & VIRTIO_BLK_F_WRITE_ZEROES, 0);
        let mut cfg = [0u8; 57];
        blk.read_config(0, &mut cfg);
        assert_eq!(
            u32::from_le_bytes([cfg[36], cfg[37], cfg[38], cfg[39]]),
            MAX_DISCARD_SECTORS
        );
        assert_eq!(cfg[56], 1);

        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        let mut hdr = [0u8; 16];
        hdr[..4].copy_from_slice(&VIRTIO_BLK_T_WRITE_ZEROES.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0)).unwrap();
        let mut seg = [0u8; 16];
        seg[0..8].copy_from_slice(&8u64.to_le_bytes()); // sector 8 = offset 4096
        seg[8..12].copy_from_slice(&8u32.to_le_bytes()); // 8 sectors = 4096 bytes
        seg[12..16].copy_from_slice(&VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP.to_le_bytes());
        mem.write_slice(&seg, GuestAddress(64)).unwrap();

        let descs = [
            (GuestAddress(0), 16, false),
            (GuestAddress(64), 16, false),
            (GuestAddress(128), 1, true),
        ];
        let mut guard = blk.data.lock().unwrap();
        assert_eq!(guard.core.handle_chain(&mem, &descs), (VIRTIO_BLK_S_OK, 1));
        let mut check = [0u8; 4096];
        guard.core.backend.read_at(&mut check, 4096).unwrap();
        assert_eq!(check, [0u8; 4096]);
        guard.core.backend.read_at(&mut check, 0).unwrap();
        assert_eq!(check, [0xccu8; 4096]);

        // Discard sector 16..24 (flags must be 0).
        hdr[..4].copy_from_slice(&VIRTIO_BLK_T_DISCARD.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0)).unwrap();
        seg[0..8].copy_from_slice(&16u64.to_le_bytes());
        seg[8..12].copy_from_slice(&8u32.to_le_bytes());
        seg[12..16].copy_from_slice(&0u32.to_le_bytes());
        mem.write_slice(&seg, GuestAddress(64)).unwrap();
        assert_eq!(guard.core.handle_chain(&mem, &descs), (VIRTIO_BLK_S_OK, 1));
        drop(guard);
        let _ = std::fs::remove_file(&path);
    }
}

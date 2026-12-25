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
    DynStorage, Mapping, Storage, StorageOpenOptions, SyncFormatAccess, file::File as ImagoFile,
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
const RECLAIM_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;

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

    /// Specification of the largest `cluster_size`-aligned interior subrange of `[offset, offset + len)`.
    pub open spec fn is_cluster_aligned_subrange(
        offset: u64,
        len: u64,
        cluster_size: u64,
        aligned_offset: u64,
        aligned_len: u64,
    ) -> bool {
        &&& cluster_size > 0
        &&& aligned_len > 0
        &&& (aligned_offset as int) % (cluster_size as int) == 0
        &&& (aligned_len as int) % (cluster_size as int) == 0
        &&& (offset as int) <= (aligned_offset as int)
        &&& (aligned_offset as int) - (offset as int) < (cluster_size as int)
        &&& (aligned_offset as int) + (aligned_len as int) <= (offset as int) + (len as int)
        &&& ((offset as int) + (len as int)) - ((aligned_offset as int) + (aligned_len as int))
            < (cluster_size as int)
    }

    /// Computes the largest `cluster_size`-aligned interior subrange of `[offset, offset + len)`.
    ///
    /// Returns `None` if `cluster_size == 0`, `offset + len` overflows `u64`, or the range
    /// does not cover at least one complete aligned cluster.
    #[must_use]
    pub fn cluster_aligned_subrange(
        offset: u64,
        len: u64,
        cluster_size: u64,
    ) -> (res: Option<ValidatedBlkRange>)
        ensures
            match res {
                Some(r) => is_cluster_aligned_subrange(offset, len, cluster_size, r.offset, r.len),
                None => true,
            },
    {
        if cluster_size == 0 || len < cluster_size || len > u64::MAX - offset {
            return None;
        }
        let end = offset + len;
        let rem = offset % cluster_size;
        let aligned_start = if rem == 0 {
            offset
        } else {
            let bump = cluster_size - rem;
            if bump > len {
                return None;
            }
            offset + bump
        };
        let avail = end - aligned_start;
        if avail < cluster_size {
            return None;
        }
        let avail_rem = avail % cluster_size;
        let aligned_len = avail - avail_rem;
        proof {
            let cs = cluster_size as int;
            if rem != 0 {
                let q = (offset as int) / cs;
                vstd::arithmetic::div_mod::lemma_fundamental_div_mod(offset as int, cs);
                vstd::arithmetic::div_mod::lemma_mod_multiples_basic(q + 1, cs);
                assert(aligned_start as int == (q + 1) * cs) by (nonlinear_arith)
                    requires
                        offset as int == cs * q + (rem as int),
                        aligned_start as int == (offset as int) + (cs - (rem as int)),
                ;
            }
            let qa = (avail as int) / cs;
            vstd::arithmetic::div_mod::lemma_fundamental_div_mod(avail as int, cs);
            vstd::arithmetic::div_mod::lemma_mod_multiples_basic(qa, cs);
            assert(aligned_len as int == qa * cs) by (nonlinear_arith)
                requires
                    avail as int == cs * qa + (avail_rem as int),
                    aligned_len as int == (avail as int) - (avail_rem as int),
            ;
        }
        Some(ValidatedBlkRange {
            offset: aligned_start,
            len: aligned_len,
        })
    }

    } // verus!
}

pub use geometry::{
    SECTOR_SIZE, ValidatedBlkRange, cluster_aligned_subrange, validate_blk_request,
};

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
        raw_file: File,
        cluster_size: u64,
        size: u64,
    },
}

// SAFETY: `DiskBackend` is accessed exclusively through a mutex-guarded `BlkCore`.
unsafe impl Send for DiskBackend {}

fn coalesce_host_ranges(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable_by_key(|&(off, _)| off);
    let mut write = 0usize;
    for read in 0..ranges.len() {
        let (off, len) = ranges[read];
        if len == 0 {
            continue;
        }
        if write > 0 {
            let (prev_off, prev_len) = ranges[write - 1];
            let prev_end = prev_off.saturating_add(prev_len);
            if off <= prev_end {
                let new_end = prev_end.max(off.saturating_add(len));
                ranges[write - 1].1 = new_end - prev_off;
                continue;
            }
        }
        ranges[write] = (off, len);
        write += 1;
    }
    ranges.truncate(write);
}

struct Qcow2AlignedRuns {
    writable: Vec<(u64, u64, u64)>,
    non_writable: Vec<(u64, u64)>,
}

fn scan_qcow2_aligned_runs(
    access: &SyncFormatAccess<Box<dyn DynStorage>>,
    aligned: ValidatedBlkRange,
    cluster_size: u64,
) -> std::io::Result<Qcow2AlignedRuns> {
    let mut writable = Vec::new();
    let mut non_writable = Vec::new();
    let end = aligned.offset + aligned.len;
    let mut cur = aligned.offset;
    while cur < end {
        let (mapping, step) = access.get_mapping_sync(cur, end - cur)?;
        if step == 0 {
            break;
        }
        match mapping {
            Mapping::Raw {
                offset: host_off,
                writable: true,
                ..
            } => {
                if host_off.is_multiple_of(cluster_size) && step.is_multiple_of(cluster_size) {
                    writable.push((cur, host_off, step));
                } else {
                    non_writable.push((cur, step));
                }
            }
            Mapping::Zero { .. } | Mapping::Eof { .. } => {}
            _ => {
                non_writable.push((cur, step));
            }
        }
        cur = cur.saturating_add(step);
    }
    Ok(Qcow2AlignedRuns {
        writable,
        non_writable,
    })
}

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
                let raw_file = OpenOptions::new().read(true).write(true).open(path)?;
                let mut hdr = [0u8; 24];
                raw_file.read_exact_at(&mut hdr, 0)?;
                let cluster_bits = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
                if !(9..=21).contains(&cluster_bits) {
                    return Err(VmmError::InvalidConfig(format!(
                        "invalid qcow2 cluster_bits: {cluster_bits}"
                    )));
                }
                let cluster_size = 1u64 << cluster_bits;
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
                Ok(Self::Qcow2 {
                    access,
                    raw_file,
                    cluster_size,
                    size,
                })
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
            Self::Raw { .. } => 8, // 4 KiB filesystem block
            Self::Qcow2 { cluster_size, .. } => u32::try_from(*cluster_size / SECTOR_SIZE)
                .unwrap_or(128)
                .max(1),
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

    fn punch_hole_raw(file: &File, offset: u64, len: u64) -> std::io::Result<bool> {
        if len == 0 {
            return Ok(true);
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;

            let (Ok(off_t), Ok(len_t)) =
                (libc::off_t::try_from(offset), libc::off_t::try_from(len))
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
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;

            let (Ok(off_t), Ok(len_t)) =
                (libc::off_t::try_from(offset), libc::off_t::try_from(len))
            else {
                return Ok(false);
            };
            let mut arg = libc::fpunchhole_t {
                fp_flags: 0,
                reserved: 0,
                fp_offset: off_t,
                fp_length: len_t,
            };
            // SAFETY: `file` is a valid open writable file descriptor and `arg` matches `F_PUNCHHOLE`.
            let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &mut arg) };
            if rc == 0 {
                return Ok(true);
            }
            let err = std::io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(libc::EOPNOTSUPP | libc::ENOTSUP | libc::ENOSYS | libc::EINVAL)
            ) {
                Ok(false)
            } else {
                Err(err)
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (file, offset, len);
            Ok(false)
        }
    }

    /// Durably flushes qcow2 metadata (L2 zero entries and refcount decrements)
    /// before punching holes in unreferenced host clusters.
    fn reclaim_qcow2_holes(
        &self,
        freed_host_ranges: &mut Vec<(u64, u64)>,
        freed_host_bytes: &mut u64,
    ) -> std::io::Result<()> {
        if freed_host_ranges.is_empty() {
            *freed_host_bytes = 0;
            return Ok(());
        }
        if let Self::Qcow2 {
            access, raw_file, ..
        } = self
        {
            access.flush()?;
            access.sync()?;
            *freed_host_bytes = 0;
            coalesce_host_ranges(freed_host_ranges);
            for (host_off, len) in freed_host_ranges.drain(..) {
                let _ = Self::punch_hole_raw(raw_file, host_off, len)?;
            }
        } else {
            freed_host_ranges.clear();
            *freed_host_bytes = 0;
        }
        Ok(())
    }

    fn discard(
        &mut self,
        offset: u64,
        len: u64,
        freed_host_ranges: &mut Vec<(u64, u64)>,
        freed_host_bytes: &mut u64,
    ) -> std::io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        match self {
            Self::Raw { file, .. } => {
                let _ = Self::punch_hole_raw(file, offset, len)?;
                Ok(())
            }
            Self::Qcow2 {
                access,
                cluster_size,
                ..
            } => {
                let Some(aligned) = cluster_aligned_subrange(offset, len, *cluster_size) else {
                    return Ok(());
                };
                let runs = scan_qcow2_aligned_runs(access, aligned, *cluster_size)?;
                // Only discard clusters already allocated exclusively in the top-level
                // qcow2 layer (`writable: true`). Their L2 tables and refblocks already
                // exist, so `discard_to_zero` never allocates or reuses clusters during
                // a multi-segment discard batch.
                for (guest_off, host_off, step) in runs.writable {
                    match access.discard_to_zero(guest_off, step) {
                        Ok(()) => {
                            freed_host_ranges.push((host_off, step));
                            *freed_host_bytes = freed_host_bytes.saturating_add(step);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
        }
    }

    fn write_zeroes(
        &mut self,
        offset: u64,
        len: u64,
        unmap: bool,
        io_buf: &mut Vec<u8>,
        freed_host_ranges: &mut Vec<(u64, u64)>,
        freed_host_bytes: &mut u64,
    ) -> std::io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        match self {
            Self::Raw { file, .. } => {
                if unmap && Self::punch_hole_raw(file, offset, len)? {
                    return Ok(());
                }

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
            Self::Qcow2 { .. } => {
                if !unmap {
                    self.reclaim_qcow2_holes(freed_host_ranges, freed_host_bytes)?;
                    if let Self::Qcow2 { access, .. } = self {
                        return access.write_zeroes(offset, len);
                    }
                    unreachable!();
                }

                let cluster_size = match self {
                    Self::Qcow2 { cluster_size, .. } => *cluster_size,
                    Self::Raw { .. } => unreachable!(),
                };
                let Some(aligned) = cluster_aligned_subrange(offset, len, cluster_size) else {
                    self.reclaim_qcow2_holes(freed_host_ranges, freed_host_bytes)?;
                    if let Self::Qcow2 { access, .. } = self {
                        return access.write_zeroes(offset, len);
                    }
                    unreachable!();
                };

                let end = offset + len;
                let head_len = aligned.offset - offset;
                let aligned_end = aligned.offset + aligned.len;
                let tail_len = end - aligned_end;

                let runs = match self {
                    Self::Qcow2 { access, .. } => {
                        scan_qcow2_aligned_runs(access, aligned, cluster_size)?
                    }
                    Self::Raw { .. } => unreachable!(),
                };

                // Flush and punch any previously freed clusters before any operation
                // (partial-cluster zeroing or backing-cluster L2 creation) that could
                // allocate a cluster from the qcow2 free list.
                if head_len > 0 || tail_len > 0 || !runs.non_writable.is_empty() {
                    self.reclaim_qcow2_holes(freed_host_ranges, freed_host_bytes)?;
                }

                let Self::Qcow2 { access, .. } = self else {
                    unreachable!();
                };
                if head_len > 0 {
                    access.write_zeroes(offset, head_len)?;
                }
                if tail_len > 0 {
                    access.write_zeroes(aligned_end, tail_len)?;
                }
                for (guest_off, step) in runs.non_writable {
                    match access.discard_to_zero(guest_off, step) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                            access.write_zeroes(guest_off, step)?;
                        }
                        Err(e) => return Err(e),
                    }
                }
                for (guest_off, host_off, step) in runs.writable {
                    match access.discard_to_zero(guest_off, step) {
                        Ok(()) => {
                            freed_host_ranges.push((host_off, step));
                            *freed_host_bytes = freed_host_bytes.saturating_add(step);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                            access.write_zeroes(guest_off, step)?;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
        }
    }
}

struct BlkCore {
    backend: DiskBackend,
    io_buf: Vec<u8>,
    freed_host_ranges: Vec<(u64, u64)>,
    freed_host_bytes: u64,
}

impl Drop for BlkCore {
    fn drop(&mut self) {
        let _ = self.reclaim_pending_holes();
    }
}

impl BlkCore {
    fn new(backend: DiskBackend) -> Self {
        Self {
            backend,
            io_buf: Vec::new(),
            freed_host_ranges: Vec::new(),
            freed_host_bytes: 0,
        }
    }

    fn reclaim_pending_holes(&mut self) -> std::io::Result<()> {
        self.backend
            .reclaim_qcow2_holes(&mut self.freed_host_ranges, &mut self.freed_host_bytes)
    }

    fn flush_and_reclaim(&mut self) -> std::io::Result<()> {
        if !self.freed_host_ranges.is_empty() && matches!(self.backend, DiskBackend::Qcow2 { .. }) {
            // `reclaim_qcow2_holes` flushes and syncs qcow2 metadata before punching holes.
            self.reclaim_pending_holes()
        } else {
            self.backend.flush()
        }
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
        if total == 0 {
            return (VIRTIO_BLK_S_OK, 1);
        }
        let cap = IO_CHUNK_BYTES.min(usize::try_from(total).unwrap_or(IO_CHUNK_BYTES));
        if self.io_buf.len() < cap {
            self.io_buf.resize(cap, 0);
        }

        let mut cur = range.offset;
        let mut remaining_total = total;
        let mut desc_idx = 0usize;
        let mut desc_off = 0usize;
        while remaining_total != 0 {
            let chunk_len = usize::try_from(remaining_total.min(cap as u64)).unwrap();
            if self
                .backend
                .read_at(&mut self.io_buf[..chunk_len], cur)
                .is_err()
            {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
            let mut buf_off = 0usize;
            while buf_off < chunk_len {
                let (addr, len, _) = data_descs[desc_idx];
                let desc_len = usize::try_from(len).unwrap_or(0);
                let desc_avail = desc_len - desc_off;
                if desc_avail == 0 {
                    desc_idx += 1;
                    desc_off = 0;
                    continue;
                }
                let n = (chunk_len - buf_off).min(desc_avail);
                if mem
                    .write_slice(
                        &self.io_buf[buf_off..buf_off + n],
                        GuestAddress(addr.0 + desc_off as u64),
                    )
                    .is_err()
                {
                    return (VIRTIO_BLK_S_IOERR, 1);
                }
                buf_off += n;
                desc_off += n;
                if desc_off == desc_len {
                    desc_idx += 1;
                    desc_off = 0;
                }
            }
            cur += chunk_len as u64;
            remaining_total -= chunk_len as u64;
        }
        let written = u32::try_from(total).unwrap_or(u32::MAX);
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
        // Flush and punch any deferred qcow2 discards before an allocating write
        // can reuse a cluster from the qcow2 free list.
        if !self.freed_host_ranges.is_empty() && self.reclaim_pending_holes().is_err() {
            return (VIRTIO_BLK_S_IOERR, 1);
        }
        if total == 0 {
            return (VIRTIO_BLK_S_OK, 1);
        }
        let cap = IO_CHUNK_BYTES.min(usize::try_from(total).unwrap_or(IO_CHUNK_BYTES));
        if self.io_buf.len() < cap {
            self.io_buf.resize(cap, 0);
        }

        let mut cur = range.offset;
        let mut buffered = 0usize;
        for &(addr, len, _) in data_descs {
            let mut remaining = usize::try_from(len).unwrap_or(0);
            let mut guest_addr = addr.0;
            while remaining != 0 {
                let n = remaining.min(cap - buffered);
                if mem
                    .read_slice(
                        &mut self.io_buf[buffered..buffered + n],
                        GuestAddress(guest_addr),
                    )
                    .is_err()
                {
                    return (VIRTIO_BLK_S_IOERR, 1);
                }
                buffered += n;
                guest_addr += n as u64;
                remaining -= n;
                if buffered == cap {
                    if self
                        .backend
                        .write_chunk(&self.io_buf[..buffered], cur)
                        .is_err()
                    {
                        return (VIRTIO_BLK_S_IOERR, 1);
                    }
                    cur += buffered as u64;
                    buffered = 0;
                }
            }
        }
        if buffered != 0
            && self
                .backend
                .write_chunk(&self.io_buf[..buffered], cur)
                .is_err()
        {
            return (VIRTIO_BLK_S_IOERR, 1);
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
                self.backend.write_zeroes(
                    range.offset,
                    range.len,
                    unmap,
                    &mut self.io_buf,
                    &mut self.freed_host_ranges,
                    &mut self.freed_host_bytes,
                )
            } else {
                self.backend.discard(
                    range.offset,
                    range.len,
                    &mut self.freed_host_ranges,
                    &mut self.freed_host_bytes,
                )
            };
            if res.is_err() {
                return (VIRTIO_BLK_S_IOERR, 1);
            }
        }
        if self.freed_host_bytes >= RECLAIM_THRESHOLD_BYTES && self.reclaim_pending_holes().is_err()
        {
            return (VIRTIO_BLK_S_IOERR, 1);
        }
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
            VIRTIO_BLK_T_FLUSH => match self.flush_and_reclaim() {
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
        let mut guard = self
            .data
            .lock()
            .map_err(|_| VmmError::Hypervisor("virtio-blk mutex poisoned".into()))?;
        guard.core.flush_and_reclaim()?;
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
            let _ = guard.core.reclaim_pending_holes();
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

    #[test]
    fn cluster_aligned_subrange_and_coalesce_cover_edges() {
        const C: u64 = 65_536;
        assert_eq!(cluster_aligned_subrange(0, 0, C), None);
        assert_eq!(cluster_aligned_subrange(0, C, 0), None);
        assert_eq!(cluster_aligned_subrange(0, C - 512, C), None);
        assert_eq!(cluster_aligned_subrange(4096, C, C), None);
        assert_eq!(
            cluster_aligned_subrange(0, C, C),
            Some(ValidatedBlkRange { offset: 0, len: C })
        );
        assert_eq!(
            cluster_aligned_subrange(4096, 3 * C, C),
            Some(ValidatedBlkRange {
                offset: C,
                len: 2 * C,
            })
        );
        assert_eq!(cluster_aligned_subrange(u64::MAX - 512, 1024, C), None);

        let mut ranges = vec![
            (3 * C, C),
            (C, C),
            (2 * C, C),
            (6 * C, C),
            (6 * C, 2 * C),
            (0, 0),
        ];
        coalesce_host_ranges(&mut ranges);
        assert_eq!(ranges, vec![(C, 3 * C), (6 * C, 2 * C)]);
    }

    fn create_test_qcow2(path: &Path, size_bytes: u64, backing_name: &str) {
        const CLUSTER: u64 = 65_536;
        const CLUSTER_BITS: u32 = 16;
        const COPIED: u64 = 1 << 63;
        const BACKING_NAME_OFFSET: u64 = 128;

        let mut header = Vec::new();
        header.extend_from_slice(&0x5146_49fb_u32.to_be_bytes()); // magic
        header.extend_from_slice(&3_u32.to_be_bytes()); // version 3
        header.extend_from_slice(&BACKING_NAME_OFFSET.to_be_bytes());
        header.extend_from_slice(&u32::try_from(backing_name.len()).unwrap().to_be_bytes());
        header.extend_from_slice(&CLUSTER_BITS.to_be_bytes());
        header.extend_from_slice(&size_bytes.to_be_bytes());
        header.extend_from_slice(&0_u32.to_be_bytes()); // crypt_method
        header.extend_from_slice(&1_u32.to_be_bytes()); // l1_size (1 entry covers 512 MiB)
        header.extend_from_slice(&(3 * CLUSTER).to_be_bytes()); // l1_table_offset
        header.extend_from_slice(&CLUSTER.to_be_bytes()); // refcount_table_offset
        header.extend_from_slice(&1_u32.to_be_bytes()); // refcount_table_clusters
        header.extend_from_slice(&0_u32.to_be_bytes()); // nb_snapshots
        header.extend_from_slice(&0_u64.to_be_bytes()); // snapshots_offset
        header.extend_from_slice(&0_u64.to_be_bytes()); // incompatible_features
        header.extend_from_slice(&0_u64.to_be_bytes()); // compatible_features
        header.extend_from_slice(&0_u64.to_be_bytes()); // autoclear_features
        header.extend_from_slice(&4_u32.to_be_bytes()); // refcount_order (16-bit)
        header.extend_from_slice(&104_u32.to_be_bytes()); // header_length
        header.extend_from_slice(&0xe279_2aca_u32.to_be_bytes()); // backing format ext
        header.extend_from_slice(&3_u32.to_be_bytes());
        header.extend_from_slice(b"raw\0\0\0\0\0");
        header.extend_from_slice(&0_u64.to_be_bytes()); // end of extensions
        assert_eq!(header.len(), usize::try_from(BACKING_NAME_OFFSET).unwrap());
        header.extend_from_slice(backing_name.as_bytes());

        let file = File::create(path).unwrap();
        file.set_len(5 * CLUSTER).unwrap();
        file.write_all_at(&header, 0).unwrap();
        // Reftable at cluster 1 -> refblock at cluster 2.
        file.write_all_at(&(2 * CLUSTER).to_be_bytes(), CLUSTER)
            .unwrap();
        // Refblock at cluster 2: refcount = 1 for metadata clusters 0..5.
        let mut refblock = [0u8; 10];
        for i in 0..5 {
            refblock[i * 2..i * 2 + 2].copy_from_slice(&1_u16.to_be_bytes());
        }
        file.write_all_at(&refblock, 2 * CLUSTER).unwrap();
        // L1 table at cluster 3 -> L2 table at cluster 4 (preallocated, all zeros = backing).
        file.write_all_at(&((4 * CLUSTER) | COPIED).to_be_bytes(), 3 * CLUSTER)
            .unwrap();
        file.sync_all().unwrap();
    }

    fn send_discard_or_write_zeroes(
        core: &mut BlkCore,
        req_type: u32,
        offset: u64,
        len: u64,
        flags: u32,
    ) -> (u8, u32) {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        let mut hdr = [0u8; 16];
        hdr[..4].copy_from_slice(&req_type.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0)).unwrap();
        let mut seg = [0u8; 16];
        seg[0..8].copy_from_slice(&(offset / SECTOR_SIZE).to_le_bytes());
        seg[8..12].copy_from_slice(&u32::try_from(len / SECTOR_SIZE).unwrap().to_le_bytes());
        seg[12..16].copy_from_slice(&flags.to_le_bytes());
        mem.write_slice(&seg, GuestAddress(64)).unwrap();
        let descs = [
            (GuestAddress(0), 16, false),
            (GuestAddress(64), 16, false),
            (GuestAddress(128), 1, true),
        ];
        core.handle_chain(&mem, &descs)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn qcow2_discard_and_write_zeroes_reclaim_host_blocks() {
        use std::os::unix::fs::MetadataExt;

        const CLUSTER_USIZE: usize = 65_536;
        const CLUSTER: u64 = CLUSTER_USIZE as u64;
        const DISK_SIZE: usize = 4 * 1024 * 1024;
        const WRITE_LEN: usize = 16 * CLUSTER_USIZE; // 1 MiB

        let alloc_bytes = |p: &Path| std::fs::metadata(p).unwrap().blocks() * 512;

        let dir = std::env::temp_dir().join(format!(
            "kumoba-vmm-qcow2-discard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.raw");
        let qcow2_path = dir.join("root.qcow2");

        std::fs::write(&base_path, vec![0x5au8; DISK_SIZE]).unwrap();
        create_test_qcow2(&qcow2_path, DISK_SIZE as u64, "base.raw");

        let blk = VirtioBlk::open(&qcow2_path, &DiskFormat::Qcow2 { backing: base_path }).unwrap();
        let initial_alloc = alloc_bytes(&qcow2_path);

        let write_offset = 2 * CLUSTER;
        let payload: Vec<u8> = (0..WRITE_LEN)
            .map(|i| u8::try_from((i * 31 + 7) & 0xff).unwrap())
            .collect();
        let mut guard = blk.data.lock().unwrap();
        guard
            .core
            .backend
            .write_chunk(&payload, write_offset)
            .unwrap();
        guard.core.backend.flush().unwrap();
        let after_write_alloc = alloc_bytes(&qcow2_path);
        assert!(
            after_write_alloc >= initial_alloc + 768 * 1024,
            "expected qcow2 host blocks to grow: before={initial_alloc}, after={after_write_alloc}"
        );

        let discard_start = write_offset + 4096;
        let discard_len = u64::try_from(WRITE_LEN).unwrap() - 8192;
        assert_eq!(
            send_discard_or_write_zeroes(
                &mut guard.core,
                VIRTIO_BLK_T_DISCARD,
                discard_start,
                discard_len,
                0,
            ),
            (VIRTIO_BLK_S_OK, 1)
        );
        // Below the 16 MiB reclaim threshold, freed clusters are queued until FLUSH/write/pause/drop.
        assert!(guard.core.freed_host_bytes >= 768 * 1024);

        let flush_mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        let mut flush_hdr = [0u8; 16];
        flush_hdr[..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
        flush_mem.write_slice(&flush_hdr, GuestAddress(0)).unwrap();
        assert_eq!(
            guard.core.handle_chain(
                &flush_mem,
                &[(GuestAddress(0), 16, false), (GuestAddress(128), 1, true)],
            ),
            (VIRTIO_BLK_S_OK, 1)
        );
        assert_eq!(guard.core.freed_host_bytes, 0);

        let after_discard_alloc = alloc_bytes(&qcow2_path);
        assert!(
            after_discard_alloc + 768 * 1024 <= after_write_alloc,
            "expected qcow2 discard+flush to reclaim host blocks: after_write={after_write_alloc}, after_discard={after_discard_alloc}"
        );

        // Interior discarded clusters must read back as zeroes (not leaking base.raw's 0x5a).
        let mut zero_check = vec![0xffu8; CLUSTER_USIZE];
        guard
            .core
            .backend
            .read_at(&mut zero_check, 3 * CLUSTER)
            .unwrap();
        assert!(zero_check.iter().all(|&b| b == 0));

        // Partial head cluster 2 must retain its written data untouched.
        let mut head_check = vec![0u8; 4096];
        guard
            .core
            .backend
            .read_at(&mut head_check, write_offset)
            .unwrap();
        assert_eq!(head_check, payload[..4096]);

        // Unwritten backing cluster 0 must still read 0x5a from base.raw.
        let mut base_check = [0u8; 4096];
        guard.core.backend.read_at(&mut base_check, 0).unwrap();
        assert_eq!(base_check, [0x5au8; 4096]);

        // Writing new data to a previously discarded cluster must succeed cleanly.
        let rewrite = vec![0xa5u8; CLUSTER_USIZE];
        guard
            .core
            .backend
            .write_chunk(&rewrite, 3 * CLUSTER)
            .unwrap();
        guard
            .core
            .backend
            .read_at(&mut zero_check, 3 * CLUSTER)
            .unwrap();
        assert_eq!(zero_check, rewrite);

        // WRITE_ZEROES with UNMAP across an unaligned head (in backing cluster 0),
        // full cluster 1 (backing), cluster 2 (written), and cluster 3 (rewritten)
        // must zero all bytes including unaligned edges and reclaim clusters 2..4.
        let wz_start = 4096_u64;
        let wz_len = 4 * CLUSTER - 8192;
        assert_eq!(
            send_discard_or_write_zeroes(
                &mut guard.core,
                VIRTIO_BLK_T_WRITE_ZEROES,
                wz_start,
                wz_len,
                VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP,
            ),
            (VIRTIO_BLK_S_OK, 1)
        );

        let mut wz_read = vec![0xffu8; usize::try_from(wz_len).unwrap()];
        guard.core.backend.read_at(&mut wz_read, wz_start).unwrap();
        assert!(wz_read.iter().all(|&b| b == 0));
        // Bytes before wz_start in cluster 0 remain 0x5a from base.raw.
        guard.core.backend.read_at(&mut base_check, 0).unwrap();
        assert_eq!(base_check, [0x5au8; 4096]);

        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sg_coalesced_read_write_round_trip_raw_and_qcow2() {
        const PAGES: usize = 64;
        const PAGE: usize = 4096;
        const TOTAL: usize = PAGES * PAGE; // 256 KiB
        const DISK_SIZE: u64 = 4 * 1024 * 1024;

        let dir = std::env::temp_dir().join(format!(
            "kumoba-vmm-blk-sg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_path = dir.join("disk.raw");
        let base_path = dir.join("base.raw");
        let qcow2_path = dir.join("root.qcow2");
        File::create(&raw_path).unwrap().set_len(DISK_SIZE).unwrap();
        File::create(&base_path)
            .unwrap()
            .set_len(DISK_SIZE)
            .unwrap();
        create_test_qcow2(&qcow2_path, DISK_SIZE, "base.raw");

        let payload: Vec<u8> = (0..TOTAL)
            .map(|i| u8::try_from((i * 17 + (i >> 8)) & 0xff).unwrap())
            .collect();
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), TOTAL + 8192)]).unwrap();
        let data_base = 4096u64;

        let mut write_descs = Vec::with_capacity(PAGES + 3);
        write_descs.push((GuestAddress(0), 16u32, false));
        write_descs.push((GuestAddress(data_base), 0u32, false)); // zero-len segment skipped
        for i in 0..PAGES {
            write_descs.push((
                GuestAddress(data_base + u64::try_from(i * PAGE).unwrap()),
                u32::try_from(PAGE).unwrap(),
                false,
            ));
        }
        write_descs.push((GuestAddress(64), 1u32, true));

        let mut read_descs = write_descs.clone();
        for d in &mut read_descs[1..=PAGES + 1] {
            d.2 = true;
        }

        for (path, fmt) in [
            (raw_path.as_path(), DiskFormat::Raw),
            (
                qcow2_path.as_path(),
                DiskFormat::Qcow2 { backing: base_path },
            ),
        ] {
            let blk = VirtioBlk::open(path, &fmt).unwrap();
            let mut guard = blk.data.lock().unwrap();
            mem.write_slice(&payload, GuestAddress(data_base)).unwrap();

            let mut hdr = [0u8; 16];
            hdr[..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
            hdr[8..16].copy_from_slice(&16u64.to_le_bytes()); // sector 16
            mem.write_slice(&hdr, GuestAddress(0)).unwrap();
            assert_eq!(
                guard.core.handle_chain(&mem, &write_descs),
                (VIRTIO_BLK_S_OK, 1)
            );

            mem.write_slice(&vec![0u8; TOTAL], GuestAddress(data_base))
                .unwrap();
            hdr[..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
            mem.write_slice(&hdr, GuestAddress(0)).unwrap();
            assert_eq!(
                guard.core.handle_chain(&mem, &read_descs),
                (VIRTIO_BLK_S_OK, u32::try_from(TOTAL + 1).unwrap())
            );

            let mut readback = vec![0u8; TOTAL];
            mem.read_slice(&mut readback, GuestAddress(data_base))
                .unwrap();
            assert_eq!(readback, payload);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn qcow2_deferred_discard_reclaims_on_pause_write_threshold_and_drop() {
        use std::os::unix::fs::MetadataExt;

        const CLUSTER_USIZE: usize = 65_536;
        const CLUSTER: u64 = CLUSTER_USIZE as u64;
        const DISK_SIZE: u64 = 32 * 1024 * 1024; // 32 MiB

        let alloc_bytes = |p: &Path| std::fs::metadata(p).unwrap().blocks() * 512;
        let dir = std::env::temp_dir().join(format!(
            "kumoba-vmm-qcow2-batch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.raw");
        let qcow2_path = dir.join("root.qcow2");
        File::create(&base_path)
            .unwrap()
            .set_len(DISK_SIZE)
            .unwrap();
        create_test_qcow2(&qcow2_path, DISK_SIZE, "base.raw");

        let mut blk =
            VirtioBlk::open(&qcow2_path, &DiskFormat::Qcow2 { backing: base_path }).unwrap();

        // Populate 20 MiB (320 clusters) in qcow2.
        let one_mib = vec![0x77u8; 1024 * 1024];
        {
            let guard = blk.data.lock().unwrap();
            for m in 0..20u64 {
                guard
                    .core
                    .backend
                    .write_chunk(&one_mib, m * 1024 * 1024)
                    .unwrap();
            }
            guard.core.backend.flush().unwrap();
        }
        let alloc_full = alloc_bytes(&qcow2_path);
        assert!(alloc_full >= 18 * 1024 * 1024);

        // 1. Reclaim on pause_and_sync (1 MiB discard < 16 MiB threshold).
        {
            let mut guard = blk.data.lock().unwrap();
            assert_eq!(
                send_discard_or_write_zeroes(
                    &mut guard.core,
                    VIRTIO_BLK_T_DISCARD,
                    0,
                    16 * CLUSTER,
                    0,
                ),
                (VIRTIO_BLK_S_OK, 1)
            );
            assert_eq!(guard.core.freed_host_bytes, 16 * CLUSTER);
        }
        blk.pause_and_sync().unwrap();
        blk.resume();
        assert_eq!(blk.data.lock().unwrap().core.freed_host_bytes, 0);
        let alloc_after_pause = alloc_bytes(&qcow2_path);
        assert!(alloc_after_pause + 768 * 1024 <= alloc_full);

        // 2. Reclaim automatically before an allocating VIRTIO_BLK_T_OUT write.
        {
            let mut guard = blk.data.lock().unwrap();
            assert_eq!(
                send_discard_or_write_zeroes(
                    &mut guard.core,
                    VIRTIO_BLK_T_DISCARD,
                    16 * CLUSTER,
                    16 * CLUSTER,
                    0,
                ),
                (VIRTIO_BLK_S_OK, 1)
            );
            assert_eq!(guard.core.freed_host_bytes, 16 * CLUSTER);

            let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 8192)]).unwrap();
            let mut hdr = [0u8; 16];
            hdr[..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
            hdr[8..16].copy_from_slice(&0u64.to_le_bytes());
            mem.write_slice(&hdr, GuestAddress(0)).unwrap();
            mem.write_slice(&[0x33u8; 512], GuestAddress(4096)).unwrap();
            assert_eq!(
                guard.core.handle_chain(
                    &mem,
                    &[
                        (GuestAddress(0), 16, false),
                        (GuestAddress(4096), 512, false),
                        (GuestAddress(128), 1, true),
                    ],
                ),
                (VIRTIO_BLK_S_OK, 1)
            );
            assert_eq!(guard.core.freed_host_bytes, 0);
        }

        // 3. Reclaim automatically on >= 16 MiB threshold (256 consecutive 64 KiB discards).
        let alloc_before_256 = alloc_bytes(&qcow2_path);
        {
            let mut guard = blk.data.lock().unwrap();
            for c in 0..256u64 {
                assert_eq!(
                    send_discard_or_write_zeroes(
                        &mut guard.core,
                        VIRTIO_BLK_T_DISCARD,
                        (32 + c) * CLUSTER,
                        CLUSTER,
                        0,
                    ),
                    (VIRTIO_BLK_S_OK, 1)
                );
            }
            assert_eq!(guard.core.freed_host_bytes, 0);
        }
        let alloc_after_256 = alloc_bytes(&qcow2_path);
        assert!(
            alloc_after_256 + 14 * 1024 * 1024 <= alloc_before_256,
            "expected >=14 MiB reclaimed at threshold: before={alloc_before_256}, after={alloc_after_256}"
        );

        // 4. Reclaim remaining pending discards on Drop.
        {
            let mut guard = blk.data.lock().unwrap();
            assert_eq!(
                send_discard_or_write_zeroes(
                    &mut guard.core,
                    VIRTIO_BLK_T_DISCARD,
                    288 * CLUSTER,
                    32 * CLUSTER,
                    0,
                ),
                (VIRTIO_BLK_S_OK, 1)
            );
            assert_eq!(guard.core.freed_host_bytes, 32 * CLUSTER);
        }
        let alloc_before_drop = alloc_bytes(&qcow2_path);
        drop(blk);
        let alloc_after_drop = alloc_bytes(&qcow2_path);
        assert!(alloc_after_drop + 1024 * 1024 <= alloc_before_drop);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

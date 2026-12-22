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
use vstd::prelude::*;

const IO_CHUNK_BYTES: usize = 1024 * 1024;

/// Verus-verified sector and byte-range geometry validation for `virtio-blk`.
pub mod geometry {
    use super::*;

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

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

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

// SAFETY: `VirtioBlk` is owned exclusively by the mutex-guarded `MmioTransport`
// and never accessed concurrently across threads.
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

    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Self::Raw { file, .. } => file.read_exact_at(buf, offset),
            Self::Qcow2 { access, .. } => access.read(buf, offset),
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.write_chunk(buf, offset)?;
        self.sync_written()
    }

    fn write_chunk(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        match self {
            Self::Raw { file, .. } => file.write_all_at(buf, offset),
            Self::Qcow2 { access, .. } => access.write(buf, offset),
        }
    }

    fn sync_written(&self) -> std::io::Result<()> {
        // Full sync mode: guarantee durable writes even on abrupt worker kill.
        match self {
            Self::Raw { file, .. } => file.sync_data(),
            Self::Qcow2 { access, .. } => access.flush(),
        }
    }

    fn flush(&self) -> std::io::Result<()> {
        match self {
            Self::Raw { file, .. } => file.sync_all(),
            Self::Qcow2 { access, .. } => access.flush(),
        }
    }
}

struct ActiveBlk {
    mem: Arc<GuestMemoryMmap>,
    queue: Queue,
    interrupt: Arc<InterruptTrigger>,
}

/// Virtio block device supporting raw and qcow2 images with full sync durability.
pub struct VirtioBlk {
    backend: DiskBackend,
    paused: bool,
    active: Option<ActiveBlk>,
}

impl VirtioBlk {
    /// Opens a raw or qcow2 disk image for the guest root block device.
    pub fn open(path: &Path, format: &DiskFormat) -> Result<Self> {
        let backend = DiskBackend::open(path, format)?;
        Ok(Self {
            backend,
            paused: false,
            active: None,
        })
    }

    /// Flushes and syncs all pending disk state and prevents new queue I/O until resumed.
    pub fn pause_and_sync(&mut self) -> Result<()> {
        self.paused = true;
        self.backend.flush()?;
        Ok(())
    }

    /// Resumes processing block requests after a pause.
    pub fn resume(&mut self) {
        self.paused = false;
    }

    fn handle_chain(
        &self,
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
            VIRTIO_BLK_T_IN => {
                let mut total: u64 = 0;
                for &(_, len, write_only) in data_descs {
                    if !write_only {
                        let _ = mem.write_slice(&[VIRTIO_BLK_S_IOERR], status_addr);
                        return (VIRTIO_BLK_S_IOERR, 1);
                    }
                    total = total.saturating_add(u64::from(len));
                }
                let Some(range) = validate_blk_request(sector, total, self.backend.size()) else {
                    let _ = mem.write_slice(&[VIRTIO_BLK_S_IOERR], status_addr);
                    return (VIRTIO_BLK_S_IOERR, 1);
                };
                let mut cur = range.offset;
                let mut written: u32 = 0;
                let mut ok = true;
                for &(addr, len, _) in data_descs {
                    let mut remaining = u64::from(len);
                    let mut guest_addr = addr.0;
                    let mut buf = vec![0u8; IO_CHUNK_BYTES.min(usize::try_from(len).unwrap_or(0))];
                    while remaining != 0 {
                        let n = usize::try_from(remaining.min(IO_CHUNK_BYTES as u64)).unwrap();
                        if self.backend.read_at(&mut buf[..n], cur).is_err()
                            || mem
                                .write_slice(&buf[..n], GuestAddress(guest_addr))
                                .is_err()
                        {
                            ok = false;
                            break;
                        }
                        cur += n as u64;
                        guest_addr += n as u64;
                        remaining -= n as u64;
                    }
                    if !ok {
                        break;
                    }
                    written = written.saturating_add(len);
                }
                if ok {
                    (VIRTIO_BLK_S_OK, written.saturating_add(1))
                } else {
                    (VIRTIO_BLK_S_IOERR, 1)
                }
            }
            VIRTIO_BLK_T_OUT => {
                let mut total: u64 = 0;
                for &(_, len, write_only) in data_descs {
                    if write_only {
                        let _ = mem.write_slice(&[VIRTIO_BLK_S_IOERR], status_addr);
                        return (VIRTIO_BLK_S_IOERR, 1);
                    }
                    total = total.saturating_add(u64::from(len));
                }
                let Some(range) = validate_blk_request(sector, total, self.backend.size()) else {
                    let _ = mem.write_slice(&[VIRTIO_BLK_S_IOERR], status_addr);
                    return (VIRTIO_BLK_S_IOERR, 1);
                };
                let mut cur = range.offset;
                let mut ok = true;
                for &(addr, len, _) in data_descs {
                    let mut remaining = u64::from(len);
                    let mut guest_addr = addr.0;
                    let mut buf = vec![0u8; IO_CHUNK_BYTES.min(usize::try_from(len).unwrap_or(0))];
                    while remaining != 0 {
                        let n = usize::try_from(remaining.min(IO_CHUNK_BYTES as u64)).unwrap();
                        if mem
                            .read_slice(&mut buf[..n], GuestAddress(guest_addr))
                            .is_err()
                        {
                            ok = false;
                            break;
                        }
                        let write_result = if remaining == n as u64 {
                            self.backend.write_at(&buf[..n], cur)
                        } else {
                            self.backend.write_chunk(&buf[..n], cur)
                        };
                        if write_result.is_err() {
                            ok = false;
                            break;
                        }
                        cur += n as u64;
                        guest_addr += n as u64;
                        remaining -= n as u64;
                    }
                    if !ok || (len == 0 && self.backend.sync_written().is_err()) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    (VIRTIO_BLK_S_OK, 1)
                } else {
                    (VIRTIO_BLK_S_IOERR, 1)
                }
            }
            VIRTIO_BLK_T_FLUSH => match self.backend.flush() {
                Ok(()) => (VIRTIO_BLK_S_OK, 1),
                Err(_) => (VIRTIO_BLK_S_IOERR, 1),
            },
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

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        device_id::BLOCK
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let capacity_sectors = self.backend.size() / SECTOR_SIZE;
        let cfg = capacity_sectors.to_le_bytes();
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
        let queue = queues
            .pop()
            .ok_or_else(|| VmmError::InvalidConfig("virtio-blk requires 1 queue".into()))?;
        self.active = Some(ActiveBlk {
            mem,
            queue,
            interrupt,
        });
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        if queue_index != 0 || self.paused {
            return Ok(());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let mem = Arc::clone(&active.mem);
        let queue_size = active.queue.size();
        let mut used_any = false;

        type CollectedChain = (u16, Vec<(GuestAddress, u32, bool)>);
        let mut collected: Vec<CollectedChain> = Vec::new();
        while let Some(chain) = active.queue.pop_descriptor_chain(mem.as_ref()) {
            let head = chain.head_index();
            let mut budget = DescriptorWalkBudget::new(queue_size);
            let mut descs = Vec::new();
            for desc in chain {
                if !budget.step(head) {
                    break;
                }
                descs.push((desc.addr(), desc.len(), desc.is_write_only()));
            }
            collected.push((head, descs));
        }

        let interrupt = Arc::clone(&active.interrupt);
        for (head, descs) in collected {
            let (_status, used_len) = self.handle_chain(mem.as_ref(), &descs);
            if let Some(a) = self.active.as_mut() {
                let _ = a.queue.add_used(mem.as_ref(), head, used_len);
                used_any = true;
            }
        }

        if used_any {
            interrupt.signal_used_queue()?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.active = None;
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
        self.active
            .as_ref()
            .map(|a| vec![(a.queue.next_avail(), a.queue.next_used())])
            .unwrap_or_default()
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
        blk.backend.write_at(&payload, 512).unwrap();
        blk.backend.flush().unwrap();
        let mut readback = [0u8; 512];
        blk.backend.read_at(&mut readback, 512).unwrap();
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
        assert_eq!(blk.handle_chain(&mem, &descs), (VIRTIO_BLK_S_OK, 1));
        let mut on_disk = vec![0u8; LEN];
        blk.backend.read_at(&mut on_disk, DISK_OFFSET).unwrap();
        assert_eq!(on_disk, payload);
        let mut before = [0u8; 512];
        blk.backend.read_at(&mut before, 0).unwrap();
        assert_eq!(before, [0u8; 512]);

        header[..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        mem.write_slice(&header, GuestAddress(0)).unwrap();
        mem.write_slice(&vec![0u8; LEN], GuestAddress(4096))
            .unwrap();
        let mut read_descs = descs;
        read_descs[1].2 = true;
        read_descs[2].2 = true;
        assert_eq!(
            blk.handle_chain(&mem, &read_descs),
            (VIRTIO_BLK_S_OK, data_len + 1)
        );
        let mut readback = vec![0u8; LEN];
        mem.read_slice(&mut readback, GuestAddress(4096)).unwrap();
        assert_eq!(readback, payload);
        let _ = std::fs::remove_file(&path);
    }
}

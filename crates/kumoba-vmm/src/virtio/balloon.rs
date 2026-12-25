//! `virtio-balloon` device (`VIRTIO_ID_BALLOON = 5`) supporting inflate,
//! deflate, deflate-on-OOM (`VIRTIO_BALLOON_F_DEFLATE_ON_OOM`), and free page
//! reporting (`VIRTIO_BALLOON_F_REPORTING`) to reclaim unused guest pages via
//! `MADV_DONTNEED`.

use crate::{
    Result, VmmError,
    virtio::{
        VIRTIO_F_VERSION_1,
        descriptor::append_guest_bytes,
        device_id,
        mmio::{InterruptTrigger, VirtioDevice},
        queue::DescriptorWalkBudget,
    },
};
use std::sync::Arc;
use virtio_queue::{Queue, QueueT};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// Feature bit: guest may deflate the balloon automatically under OOM pressure
/// instead of killing guest processes.
const VIRTIO_BALLOON_F_DEFLATE_ON_OOM: u64 = 1 << 1;
/// Feature bit: guest may report free pages asynchronously for host reclamation.
const VIRTIO_BALLOON_F_REPORTING: u64 = 1 << 5;

const QUEUE_SIZES: &[u16] = &[256, 256, 256];
const INFLATE_QUEUE: usize = 0;
// Queue 1 is deflate: pages are demand-faulted back in automatically on guest write.
const REPORTING_QUEUE: usize = 2;
const BALLOON_PAGE_SHIFT: u32 = 12;
const BALLOON_PAGE_SIZE: usize = 4096;
const MAX_INFLATE_CHAIN_BYTES: usize = 1024 * 1024;

/// Verus-verified balloon target conversion helpers.
pub mod target {
    use vstd::prelude::*;

    verus! {

    /// Number of 4 KiB balloon pages per MiB (`1 MiB / 4 KiB`).
    pub const PAGES_PER_MIB: u32 = 256;

    /// Converts a balloon inflation target in MiB into 4 KiB pages, rejecting
    /// targets that equal or exceed `memory_mib` (which would starve the guest)
    /// or overflow `u32`.
    #[must_use]
    pub fn balloon_pages_for_mib(target_mib: u32, memory_mib: u32) -> (res: Option<u32>)
        ensures
            match res {
                Some(pages) => {
                    &&& target_mib < memory_mib
                    &&& pages as int == target_mib as int * PAGES_PER_MIB as int
                }
                None => {
                    target_mib >= memory_mib
                        || target_mib as int * PAGES_PER_MIB as int > u32::MAX as int
                }
            },
    {
        if target_mib >= memory_mib {
            return None;
        }
        target_mib.checked_mul(PAGES_PER_MIB)
    }

    } // verus!
}

/// Converts a balloon inflation target in MiB into 4 KiB pages, returning
/// [`VmmError::InvalidConfig`] if `target_mib >= memory_mib`.
///
/// # Errors
/// Returns [`VmmError::InvalidConfig`] if `target_mib` is not strictly less
/// than `memory_mib` or overflows `u32` page count.
pub fn validate_balloon_target_mib(target_mib: u32, memory_mib: u32) -> Result<u32> {
    target::balloon_pages_for_mib(target_mib, memory_mib).ok_or_else(|| {
        VmmError::InvalidConfig(format!(
            "balloon target {target_mib} MiB must be strictly less than guest RAM {memory_mib} MiB"
        ))
    })
}

struct ActiveBalloon {
    mem: Arc<GuestMemoryMmap>,
    queues: Vec<Queue>,
    interrupt: Arc<InterruptTrigger>,
}

/// Memory balloon device supporting inflate/deflate, deflate-on-OOM, and free
/// page reporting.
pub struct VirtioBalloon {
    num_pages: u32,
    actual_pages: u32,
    pfns_scratch: Vec<u8>,
    pfn_values_scratch: Vec<u32>,
    ranges_scratch: Vec<(u64, usize)>,
    active: Option<ActiveBalloon>,
}

impl VirtioBalloon {
    /// Creates a new balloon device with zero initial inflation target.
    #[must_use]
    pub fn new() -> Self {
        Self {
            num_pages: 0,
            actual_pages: 0,
            pfns_scratch: Vec::new(),
            pfn_values_scratch: Vec::new(),
            ranges_scratch: Vec::new(),
            active: None,
        }
    }

    fn advise_dontneed_range(mem: &GuestMemoryMmap, mut gpa: u64, mut len: usize) {
        while len > 0 {
            let Some(region) = mem.find_region(GuestAddress(gpa)) else {
                break;
            };
            let Some(offset) = gpa.checked_sub(region.start_addr().0) else {
                break;
            };
            let Ok(offset_usize) = usize::try_from(offset) else {
                break;
            };
            let avail = usize::try_from(region.len().saturating_sub(offset)).unwrap_or(usize::MAX);
            let chunk = len.min(avail);
            if chunk == 0 || offset_usize.checked_add(chunk).is_none() {
                break;
            }
            let hva = region.as_ptr().cast::<u8>().wrapping_add(offset_usize);
            // SAFETY: `chunk <= region.len() - offset` guarantees `hva..hva + chunk` lies
            // strictly inside `region`, which is an mmap-backed guest RAM allocation owned
            // by `mem`.
            unsafe {
                let _ = libc::madvise(hva.cast::<libc::c_void>(), chunk, libc::MADV_DONTNEED);
            }
            len -= chunk;
            let Some(next_gpa) = gpa.checked_add(u64::try_from(chunk).unwrap_or(u64::MAX)) else {
                break;
            };
            gpa = next_gpa;
        }
    }

    /// Sorts, deduplicates, and coalesces contiguous 4 KiB PFNs into single
    /// `madvise(MADV_DONTNEED)` ranges to minimize syscall overhead even when
    /// the guest submits descending or interleaved PFN batches.
    fn coalesce_pfn_ranges_into(
        pfns: &[u8],
        pfn_values: &mut Vec<u32>,
        ranges: &mut Vec<(u64, usize)>,
    ) {
        pfn_values.clear();
        ranges.clear();
        let chunks = pfns.as_chunks::<4>().0;
        if chunks.is_empty() {
            return;
        }
        pfn_values.extend(chunks.iter().map(|&chunk| u32::from_le_bytes(chunk)));
        pfn_values.sort_unstable();

        let mut iter = pfn_values.iter().copied();
        let Some(first) = iter.next() else {
            return;
        };
        let mut run_start_pfn = u64::from(first);
        let mut run_end_pfn = run_start_pfn + 1;
        let mut run_len = BALLOON_PAGE_SIZE;

        for pfn in iter {
            let pfn_u64 = u64::from(pfn);
            if pfn_u64 < run_end_pfn {
                // Duplicate PFN in the same batch; already covered by the active run.
                continue;
            }
            if pfn_u64 == run_end_pfn
                && let Some(next_len) = run_len.checked_add(BALLOON_PAGE_SIZE)
            {
                run_end_pfn += 1;
                run_len = next_len;
                continue;
            }
            ranges.push((run_start_pfn << BALLOON_PAGE_SHIFT, run_len));
            run_start_pfn = pfn_u64;
            run_end_pfn = pfn_u64 + 1;
            run_len = BALLOON_PAGE_SIZE;
        }
        ranges.push((run_start_pfn << BALLOON_PAGE_SHIFT, run_len));
    }

    #[cfg(test)]
    fn coalesce_pfn_ranges(pfns: &[u8]) -> Vec<(u64, usize)> {
        let mut pfn_values = Vec::new();
        let mut ranges = Vec::new();
        Self::coalesce_pfn_ranges_into(pfns, &mut pfn_values, &mut ranges);
        ranges
    }
}

impl Default for VirtioBalloon {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioBalloon {
    fn device_id(&self) -> u32 {
        device_id::BALLOON
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_BALLOON_F_DEFLATE_ON_OOM | VIRTIO_BALLOON_F_REPORTING
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        cfg[0..4].copy_from_slice(&self.num_pages.to_le_bytes());
        cfg[4..8].copy_from_slice(&self.actual_pages.to_le_bytes());
        let start = usize::try_from(offset).unwrap_or(cfg.len());
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = start
                .checked_add(i)
                .and_then(|p| cfg.get(p).copied())
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.len() == 4 {
            self.actual_pages = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        }
    }

    fn set_balloon_pages(&mut self, num_pages: u32) -> Result<bool> {
        if self.num_pages == num_pages {
            return Ok(false);
        }
        self.num_pages = num_pages;
        Ok(true)
    }

    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        queues: Vec<Queue>,
        interrupt: Arc<InterruptTrigger>,
        _acked_features: u64,
    ) -> Result<()> {
        if queues.len() < 2 {
            return Err(VmmError::InvalidConfig(
                "virtio-balloon requires at least 2 queues".into(),
            ));
        }
        self.active = Some(ActiveBalloon {
            mem,
            queues,
            interrupt,
        });
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let Some(queue) = active.queues.get_mut(queue_index) else {
            return Ok(());
        };
        let mem = active.mem.as_ref();
        let queue_size = queue.size();
        let mut used_any = false;

        let mut chains = Vec::new();
        while let Some(chain) = queue.pop_descriptor_chain(mem) {
            chains.push(chain);
        }

        for chain in chains {
            let head = chain.head_index();
            let mut budget = DescriptorWalkBudget::new(queue_size);
            self.pfns_scratch.clear();
            let mut valid = true;
            for desc in chain {
                if !budget.step(head) {
                    break;
                }
                match queue_index {
                    INFLATE_QUEUE => {
                        if !append_guest_bytes(
                            mem,
                            &mut self.pfns_scratch,
                            desc.addr(),
                            desc.len(),
                            MAX_INFLATE_CHAIN_BYTES,
                        ) {
                            valid = false;
                            break;
                        }
                    }
                    REPORTING_QUEUE => {
                        if let Ok(len) = usize::try_from(desc.len()) {
                            Self::advise_dontneed_range(mem, desc.addr().0, len);
                        }
                    }
                    // Deflate pages are demand-faulted back in automatically on guest write.
                    _ => {}
                }
            }
            if queue_index == INFLATE_QUEUE && valid {
                Self::coalesce_pfn_ranges_into(
                    &self.pfns_scratch,
                    &mut self.pfn_values_scratch,
                    &mut self.ranges_scratch,
                );
                for &(gpa, len) in &self.ranges_scratch {
                    Self::advise_dontneed_range(mem, gpa, len);
                }
            }
            let _ = queue.add_used(mem, head, 0);
            used_any = true;
        }

        if used_any {
            active.interrupt.signal_used_queue()?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.num_pages = 0;
        self.actual_pages = 0;
        self.pfns_scratch.clear();
        self.pfn_values_scratch.clear();
        self.ranges_scratch.clear();
        self.active = None;
    }

    fn queue_indices(&self) -> Vec<(u16, u16)> {
        self.active
            .as_ref()
            .map(|a| {
                a.queues
                    .iter()
                    .map(|q| (q.next_avail(), q.next_used()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn snapshot_device_state(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({
            "num_pages": self.num_pages,
            "actual_pages": self.actual_pages,
        }))
    }

    fn restore_device_state(&mut self, state: &serde_json::Value) -> Result<()> {
        if let Some(obj) = state.as_object() {
            if let Some(v) = obj.get("num_pages").and_then(serde_json::Value::as_u64) {
                self.num_pages = u32::try_from(v).unwrap_or(0);
            }
            if let Some(v) = obj.get("actual_pages").and_then(serde_json::Value::as_u64) {
                self.actual_pages = u32::try_from(v).unwrap_or(0);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::Bytes;

    fn encode_pfns(pfns: impl IntoIterator<Item = u32>) -> Vec<u8> {
        let mut raw = Vec::new();
        for pfn in pfns {
            raw.extend_from_slice(&pfn.to_le_bytes());
        }
        raw
    }

    #[test]
    fn advertises_deflate_on_oom_and_reporting() {
        let balloon = VirtioBalloon::new();
        let features = balloon.device_features();
        assert_ne!(features & VIRTIO_F_VERSION_1, 0);
        assert_ne!(features & VIRTIO_BALLOON_F_DEFLATE_ON_OOM, 0);
        assert_ne!(features & VIRTIO_BALLOON_F_REPORTING, 0);
    }

    #[test]
    fn target_validation_converts_mib_and_rejects_full_ram() {
        assert_eq!(validate_balloon_target_mib(0, 512).unwrap(), 0);
        assert_eq!(validate_balloon_target_mib(128, 512).unwrap(), 128 * 256);
        assert!(validate_balloon_target_mib(512, 512).is_err());
        assert!(validate_balloon_target_mib(1024, 512).is_err());
    }

    #[test]
    fn set_balloon_pages_updates_config_and_reports_changes() {
        let mut balloon = VirtioBalloon::new();
        assert!(!balloon.set_balloon_pages(0).unwrap());
        assert!(balloon.set_balloon_pages(1024).unwrap());
        assert!(!balloon.set_balloon_pages(1024).unwrap());

        let mut cfg = [0u8; 8];
        balloon.read_config(0, &mut cfg);
        assert_eq!(u32::from_le_bytes(cfg[0..4].try_into().unwrap()), 1024);
        assert_eq!(u32::from_le_bytes(cfg[4..8].try_into().unwrap()), 0);
    }

    #[test]
    fn coalesces_contiguous_pfns_into_sorted_runs() {
        let pfns = encode_pfns([10, 11, 12, 20, 21, 5]);
        let ranges = VirtioBalloon::coalesce_pfn_ranges(&pfns);
        assert_eq!(
            ranges,
            vec![
                (5 * 4096, 4096),
                (10 * 4096, 3 * 4096),
                (20 * 4096, 2 * 4096),
            ]
        );
    }

    #[test]
    fn coalesces_descending_and_interleaved_256_pfn_batches_into_single_run() {
        let descending = encode_pfns((1000..1256).rev());
        assert_eq!(
            VirtioBalloon::coalesce_pfn_ranges(&descending),
            vec![(1000 * 4096, 256 * 4096)]
        );

        let mut interleaved_pfns = Vec::with_capacity(256);
        for p in (2000..2256).step_by(2).rev() {
            interleaved_pfns.push(p);
        }
        for p in (2001..2256).step_by(2).rev() {
            interleaved_pfns.push(p);
        }
        let interleaved = encode_pfns(interleaved_pfns);
        assert_eq!(
            VirtioBalloon::coalesce_pfn_ranges(&interleaved),
            vec![(2000 * 4096, 256 * 4096)]
        );
    }

    #[test]
    fn deduplicates_duplicate_pfns_and_handles_edge_inputs() {
        let dupes = encode_pfns([12, 10, 11, 10, 12, 11, 50, 50, u32::MAX, u32::MAX]);
        assert_eq!(
            VirtioBalloon::coalesce_pfn_ranges(&dupes),
            vec![
                (10 * 4096, 3 * 4096),
                (50 * 4096, 4096),
                (u64::from(u32::MAX) * 4096, 4096),
            ]
        );
        assert_eq!(VirtioBalloon::coalesce_pfn_ranges(&[]), vec![]);
        assert_eq!(VirtioBalloon::coalesce_pfn_ranges(&[1, 2, 3]), vec![]);
    }

    #[test]
    fn advise_dontneed_range_handles_cross_region_and_out_of_bounds_safely() {
        // Two adjacent 64 KiB regions plus a third region after a 64 KiB MMIO gap.
        let mem = GuestMemoryMmap::from_ranges(&[
            (GuestAddress(0), 16 * 4096),
            (GuestAddress(16 * 4096), 16 * 4096),
            (GuestAddress(48 * 4096), 16 * 4096),
        ])
        .unwrap();
        for pfn in [14u64, 15, 16, 17, 48] {
            mem.write_slice(&[0xab; 4096], GuestAddress(pfn * 4096))
                .unwrap();
        }
        // Untouched page that must NOT be reclaimed.
        mem.write_slice(&[0xcd; 4096], GuestAddress(0)).unwrap();

        // Cross-region range spanning region 0 (PFNs 14..16) and region 1 (PFNs 16..18).
        VirtioBalloon::advise_dontneed_range(&mem, 14 * 4096, 4 * 4096);
        // Range extending past region 2 into unmapped guest address space.
        VirtioBalloon::advise_dontneed_range(&mem, 48 * 4096, 32 * 4096);
        // Completely out-of-bounds range.
        VirtioBalloon::advise_dontneed_range(&mem, 0x1000_0000, 16 * 4096);

        let mut buf = [0u8; 4096];
        mem.read_slice(&mut buf, GuestAddress(0)).unwrap();
        assert_eq!(buf, [0xcd; 4096]);

        #[cfg(target_os = "linux")]
        for pfn in [14u64, 15, 16, 17, 48] {
            mem.read_slice(&mut buf, GuestAddress(pfn * 4096)).unwrap();
            assert_eq!(buf, [0u8; 4096], "PFN {pfn} was not reclaimed");
        }
    }
}

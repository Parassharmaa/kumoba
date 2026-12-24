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
            active: None,
        }
    }

    fn advise_dontneed(mem: &GuestMemoryMmap, gpa: u64, len: usize) {
        if len == 0 {
            return;
        }
        let Some(region) = mem.find_region(GuestAddress(gpa)) else {
            return;
        };
        let Some(offset) = gpa.checked_sub(region.start_addr().0) else {
            return;
        };
        let Some(end) = offset.checked_add(u64::try_from(len).unwrap_or(u64::MAX)) else {
            return;
        };
        if end > region.len() {
            return;
        }
        let Some(hva) = region
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(usize::try_from(offset).unwrap_or(0))
            .into()
        else {
            return;
        };
        let hva: *mut u8 = hva;
        // SAFETY: `hva..hva + len` lies strictly inside `region`, which is an
        // mmap-backed guest RAM allocation owned by `mem`.
        unsafe {
            let _ = libc::madvise(hva.cast::<libc::c_void>(), len, libc::MADV_DONTNEED);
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
            let avail = usize::try_from(region.len().saturating_sub(offset)).unwrap_or(usize::MAX);
            let chunk = len.min(avail);
            if chunk == 0 {
                break;
            }
            Self::advise_dontneed(mem, gpa, chunk);
            len -= chunk;
            let Some(next_gpa) = gpa.checked_add(u64::try_from(chunk).unwrap_or(u64::MAX)) else {
                break;
            };
            gpa = next_gpa;
        }
    }

    /// Coalesces contiguous 4 KiB PFNs into single `madvise(MADV_DONTNEED)`
    /// ranges to minimize syscall overhead during large balloon inflations.
    fn coalesce_pfn_ranges(pfns: &[u8]) -> Vec<(u64, usize)> {
        let mut ranges = Vec::new();
        let mut run_start: Option<u64> = None;
        let mut run_len: usize = 0;

        for &chunk in pfns.as_chunks::<4>().0 {
            let pfn = u32::from_le_bytes(chunk);
            let gpa = u64::from(pfn) << BALLOON_PAGE_SHIFT;
            if let Some(start) = run_start
                && start.checked_add(u64::try_from(run_len).unwrap_or(u64::MAX)) == Some(gpa)
                && let Some(next_len) = run_len.checked_add(BALLOON_PAGE_SIZE)
            {
                run_len = next_len;
                continue;
            }
            if let Some(start) = run_start {
                ranges.push((start, run_len));
            }
            run_start = Some(gpa);
            run_len = BALLOON_PAGE_SIZE;
        }
        if let Some(start) = run_start {
            ranges.push((start, run_len));
        }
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
                for (gpa, len) in Self::coalesce_pfn_ranges(&self.pfns_scratch) {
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
    fn coalesces_contiguous_pfns_into_runs() {
        let mut pfns = Vec::new();
        for pfn in [10u32, 11, 12, 20, 21, 5] {
            pfns.extend_from_slice(&pfn.to_le_bytes());
        }
        let ranges = VirtioBalloon::coalesce_pfn_ranges(&pfns);
        assert_eq!(
            ranges,
            vec![
                (10 * 4096, 3 * 4096),
                (20 * 4096, 2 * 4096),
                (5 * 4096, 4096),
            ]
        );
    }
}

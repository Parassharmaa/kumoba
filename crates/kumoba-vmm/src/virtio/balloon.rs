//! `virtio-balloon` device (`VIRTIO_ID_BALLOON = 5`) supporting inflate,
//! deflate, and free page reporting (`VIRTIO_BALLOON_F_REPORTING`) to reclaim
//! unused guest pages via `MADV_DONTNEED`.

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

/// Feature bit: guest may report free pages asynchronously for host reclamation.
const VIRTIO_BALLOON_F_REPORTING: u64 = 1 << 5;

const QUEUE_SIZES: &[u16] = &[256, 256, 256];
const INFLATE_QUEUE: usize = 0;
// Queue 1 is deflate: pages are demand-faulted back in automatically on guest write.
const REPORTING_QUEUE: usize = 2;
const BALLOON_PAGE_SHIFT: u32 = 12;
const MAX_INFLATE_CHAIN_BYTES: usize = 1024 * 1024;

struct ActiveBalloon {
    mem: Arc<GuestMemoryMmap>,
    queues: Vec<Queue>,
    interrupt: Arc<InterruptTrigger>,
}

/// Memory balloon device supporting inflate/deflate and free page reporting.
pub struct VirtioBalloon {
    num_pages: u32,
    actual_pages: u32,
    active: Option<ActiveBalloon>,
}

impl VirtioBalloon {
    /// Creates a new balloon device with zero initial inflation target.
    #[must_use]
    pub fn new() -> Self {
        Self {
            num_pages: 0,
            actual_pages: 0,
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
        VIRTIO_F_VERSION_1 | VIRTIO_BALLOON_F_REPORTING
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
            let mut pfns = Vec::new();
            let mut valid = true;
            for desc in chain {
                if !budget.step(head) {
                    break;
                }
                match queue_index {
                    INFLATE_QUEUE => {
                        if !append_guest_bytes(
                            mem,
                            &mut pfns,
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
                            Self::advise_dontneed(mem, desc.addr().0, len);
                        }
                    }
                    // Deflate pages are demand-faulted back in automatically on guest write.
                    _ => {}
                }
            }
            if queue_index == INFLATE_QUEUE && valid {
                for &chunk in pfns.as_chunks::<4>().0 {
                    let pfn = u32::from_le_bytes(chunk);
                    let gpa = u64::from(pfn) << BALLOON_PAGE_SHIFT;
                    Self::advise_dontneed(mem, gpa, 4096);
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

//! `virtio-rng` entropy device (`VIRTIO_ID_RNG = 4`) backed by host `/dev/urandom`.

use crate::{
    Result, VmmError,
    virtio::{
        VIRTIO_F_VERSION_1, device_id,
        mmio::{InterruptTrigger, VirtioDevice},
        queue::DescriptorWalkBudget,
    },
};
use std::{fs::File, io::Read, sync::Arc};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestMemoryMmap};

const QUEUE_SIZES: &[u16] = &[256];
const MAX_ENTROPY_CHUNK: usize = 64 * 1024;

struct ActiveRng {
    mem: Arc<GuestMemoryMmap>,
    queue: Queue,
    interrupt: Arc<InterruptTrigger>,
}

/// Virtio entropy source reading random bytes from `/dev/urandom`.
pub struct VirtioRng {
    random: File,
    active: Option<ActiveRng>,
}

impl VirtioRng {
    /// Opens `/dev/urandom` and constructs a new `virtio-rng` device.
    ///
    /// # Errors
    /// Returns [`VmmError::Io`] if `/dev/urandom` cannot be opened.
    pub fn new() -> Result<Self> {
        let random = File::open("/dev/urandom")?;
        Ok(Self {
            random,
            active: None,
        })
    }
}

impl VirtioDevice for VirtioRng {
    fn device_id(&self) -> u32 {
        device_id::RNG
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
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
            .ok_or_else(|| VmmError::InvalidConfig("virtio-rng requires 1 queue".into()))?;
        self.active = Some(ActiveRng {
            mem,
            queue,
            interrupt,
        });
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        if queue_index != 0 {
            return Ok(());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let queue = &mut active.queue;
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
            let mut total_written: u32 = 0;

            for desc in chain {
                if !budget.step(head) {
                    break;
                }
                if !desc.is_write_only() {
                    continue;
                }
                let len = usize::try_from(desc.len())
                    .unwrap_or(0)
                    .min(MAX_ENTROPY_CHUNK);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u8; len];
                if self.random.read_exact(&mut buf).is_ok()
                    && mem.write_slice(&buf, desc.addr()).is_ok()
                    && let Ok(written) = u32::try_from(len)
                {
                    total_written = total_written.saturating_add(written);
                }
            }
            let _ = queue.add_used(mem, head, total_written);
            used_any = true;
        }

        if used_any {
            active.interrupt.signal_used_queue()?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.active = None;
    }

    fn queue_indices(&self) -> Vec<(u16, u16)> {
        self.active
            .as_ref()
            .map(|a| vec![(a.queue.next_avail(), a.queue.next_used())])
            .unwrap_or_default()
    }
}

//! `virtio-console` device (`VIRTIO_ID_CONSOLE = 3`) forwarding guest console
//! output to a host writer (typically the sandbox console log file).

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
use std::{
    io::Write,
    sync::{Arc, Mutex},
};
use virtio_queue::{Queue, QueueT};
use vm_memory::GuestMemoryMmap;

const QUEUE_SIZES: &[u16] = &[256, 256];
const TX_QUEUE: usize = 1;
const MAX_TX_CHAIN_BYTES: usize = 64 * 1024;

struct ActiveConsole {
    mem: Arc<GuestMemoryMmap>,
    queues: Vec<Queue>,
    interrupt: Arc<InterruptTrigger>,
}

/// Single-port `virtio-console` device writing guest TX data into a host sink.
pub struct VirtioConsole {
    sink: Arc<Mutex<Box<dyn Write + Send>>>,
    active: Option<ActiveConsole>,
}

impl VirtioConsole {
    /// Creates a console device backed by any `Write + Send` sink.
    #[must_use]
    pub fn new(sink: Box<dyn Write + Send>) -> Self {
        Self {
            sink: Arc::new(Mutex::new(sink)),
            active: None,
        }
    }

    /// Creates a console device backed by a shared sink (useful in tests and
    /// capturing console output).
    pub fn with_shared_sink(sink: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
        Self { sink, active: None }
    }
}

impl VirtioDevice for VirtioConsole {
    fn device_id(&self) -> u32 {
        device_id::CONSOLE
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // Basic console config: cols=80, rows=25, max_nr_ports=1, emerg_wr=0.
        let mut cfg = [0u8; 12];
        cfg[0..2].copy_from_slice(&80u16.to_le_bytes());
        cfg[2..4].copy_from_slice(&25u16.to_le_bytes());
        cfg[4..8].copy_from_slice(&1u32.to_le_bytes());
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
        queues: Vec<Queue>,
        interrupt: Arc<InterruptTrigger>,
        _acked_features: u64,
    ) -> Result<()> {
        if queues.len() < 2 {
            return Err(VmmError::InvalidConfig(
                "virtio-console requires 2 queues (rx, tx)".into(),
            ));
        }
        self.active = Some(ActiveConsole {
            mem,
            queues,
            interrupt,
        });
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        if queue_index != TX_QUEUE {
            // Host does not inject stdin into console; RX buffers remain unused.
            return Ok(());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let queue = &mut active.queues[TX_QUEUE];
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
            let mut buf = Vec::new();
            let mut valid = true;
            for desc in chain {
                if !budget.step(head) {
                    break;
                }
                if desc.is_write_only() {
                    continue;
                }
                if !append_guest_bytes(mem, &mut buf, desc.addr(), desc.len(), MAX_TX_CHAIN_BYTES) {
                    valid = false;
                    break;
                }
            }
            if valid
                && !buf.is_empty()
                && let Ok(mut sink) = self.sink.lock()
            {
                let _ = sink.write_all(&buf);
                let _ = sink.flush();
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
}

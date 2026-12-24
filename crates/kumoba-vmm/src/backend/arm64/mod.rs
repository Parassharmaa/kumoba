//! Shared ARM64 guest platform components (FDT builder, PL011 UART, PL031 RTC,
//! Verus-verified register/vtimer helpers, and ARM64 MMIO bus) used by both
//! Linux ARM64 KVM and macOS Apple Silicon HVF.

pub mod decode;
pub mod fdt;
pub mod pl011;
pub mod pl031;
pub mod regs;

use crate::{
    Result, VmmError,
    layout::{ARM64_PL011_BASE, ARM64_PL031_BASE, MmioSlot, PAGE_SIZE},
    snapshot::MmioTransportSnapshot,
    virtio::mmio::MmioTransport,
};
use pl011::{Pl011Snapshot, Pl011Uart};
use pl031::{Pl031Rtc, Pl031Snapshot};
use std::{
    io::Write,
    sync::{Arc, Mutex},
};

/// Routes ARM64 MMIO accesses to PL011 UART, PL031 RTC, and `virtio-mmio` transports.
pub struct Arm64MmioBus {
    pl011: Mutex<Pl011Uart>,
    pl031: Mutex<Pl031Rtc>,
    devices: Vec<(MmioSlot, Arc<Mutex<MmioTransport>>)>,
}

impl Arm64MmioBus {
    /// Creates an ARM64 MMIO bus with PL011 (backed by `console_sink`) and PL031.
    pub fn new(console_sink: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
        Self {
            pl011: Mutex::new(Pl011Uart::new(console_sink)),
            pl031: Mutex::new(Pl031Rtc::new()),
            devices: Vec::new(),
        }
    }

    /// Registers a `virtio-mmio` transport at `slot`.
    pub fn register(&mut self, slot: MmioSlot, transport: Arc<Mutex<MmioTransport>>) {
        self.devices.push((slot, transport));
    }

    /// Returns all allocated `virtio-mmio` slots (for FDT generation).
    pub fn slots(&self) -> Vec<MmioSlot> {
        self.devices.iter().map(|(s, _)| *s).collect()
    }

    /// Returns ordered Virtio device IDs attached to this bus.
    pub fn device_ids(&self) -> Vec<u32> {
        self.devices
            .iter()
            .map(|(_, t)| t.lock().map_or(0, |d| d.device_id()))
            .collect()
    }

    /// Captures PL011 and PL031 peripheral states.
    ///
    /// # Errors
    /// Returns [`VmmError::Hypervisor`] if a peripheral mutex is poisoned.
    pub fn snapshot_peripherals(&self) -> Result<(Pl011Snapshot, Pl031Snapshot)> {
        let p11 = self
            .pl011
            .lock()
            .map_err(|_| VmmError::Hypervisor("PL011 mutex poisoned".into()))?
            .snapshot();
        let p31 = self
            .pl031
            .lock()
            .map_err(|_| VmmError::Hypervisor("PL031 mutex poisoned".into()))?
            .snapshot();
        Ok((p11, p31))
    }

    /// Restores PL011 and PL031 peripheral states.
    ///
    /// # Errors
    /// Returns [`VmmError::Hypervisor`] if a peripheral mutex is poisoned.
    pub fn restore_peripherals(&self, p11: Pl011Snapshot, p31: Pl031Snapshot) -> Result<()> {
        self.pl011
            .lock()
            .map_err(|_| VmmError::Hypervisor("PL011 mutex poisoned".into()))?
            .restore(p11);
        self.pl031
            .lock()
            .map_err(|_| VmmError::Hypervisor("PL031 mutex poisoned".into()))?
            .restore(p31);
        Ok(())
    }

    /// Pauses all virtio devices synchronously, rolling back on error.
    ///
    /// # Errors
    /// Returns an error if any device fails to pause or its mutex is poisoned.
    pub fn pause_all(&self) -> Result<()> {
        for (paused, (_, transport)) in self.devices.iter().enumerate() {
            let res = transport
                .lock()
                .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))
                .and_then(|mut dev| dev.pause());
            if let Err(e) = res {
                for (_, prev) in &self.devices[..paused] {
                    if let Ok(mut dev) = prev.lock() {
                        let _ = dev.resume();
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Resumes all virtio devices synchronously.
    ///
    /// # Errors
    /// Returns an error if any device fails to resume or its mutex is poisoned.
    pub fn resume_all(&self) -> Result<()> {
        for (_, transport) in &self.devices {
            let mut dev = transport
                .lock()
                .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
            dev.resume()?;
        }
        Ok(())
    }

    /// Updates the `virtio-balloon` target (in 4 KiB pages) on the bus.
    ///
    /// # Errors
    /// Returns an error if the balloon transport mutex is poisoned or IRQ
    /// injection fails.
    pub fn set_balloon_pages(&self, num_pages: u32) -> Result<()> {
        for (_, transport) in &self.devices {
            let mut dev = transport
                .lock()
                .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
            if dev.device_id() == crate::virtio::device_id::BALLOON {
                let _ = dev.set_balloon_pages(num_pages)?;
            }
        }
        Ok(())
    }

    /// Captures snapshots for all registered `virtio-mmio` transports.
    ///
    /// # Errors
    /// Returns an error if any device fails to snapshot or its mutex is poisoned.
    pub fn snapshot_all(&self) -> Result<Vec<MmioTransportSnapshot>> {
        let mut out = Vec::with_capacity(self.devices.len());
        for (_, transport) in &self.devices {
            let dev = transport
                .lock()
                .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
            out.push(dev.snapshot_state()?);
        }
        Ok(out)
    }

    /// Validates and stages saved transport snapshots behind the restore barrier.
    ///
    /// # Errors
    /// Returns [`VmmError::InvalidConfig`] if `snaps.len()` does not match the
    /// bus device count, or propagates any device restore validation error.
    pub fn prepare_restore_all(&self, snaps: &[MmioTransportSnapshot]) -> Result<()> {
        if snaps.len() != self.devices.len() {
            return Err(VmmError::InvalidConfig(format!(
                "snapshot device count {} != bus device count {}",
                snaps.len(),
                self.devices.len()
            )));
        }
        for ((_, transport), snap) in self.devices.iter().zip(snaps.iter()) {
            let mut dev = transport
                .lock()
                .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
            dev.prepare_restore(snap)?;
        }
        Ok(())
    }

    /// Commits all staged device restores after `COMMIT_RESTORE`.
    ///
    /// # Errors
    /// Returns an error if any device fails to commit restore or its mutex is poisoned.
    pub fn commit_restore_all(&self) -> Result<()> {
        for (_, transport) in &self.devices {
            let mut dev = transport
                .lock()
                .map_err(|_| VmmError::Hypervisor("device mutex poisoned".into()))?;
            dev.commit_restore()?;
        }
        Ok(())
    }

    /// Dispatches a guest MMIO read at `addr`.
    pub fn read(&self, addr: u64, data: &mut [u8]) {
        if (ARM64_PL011_BASE..ARM64_PL011_BASE + PAGE_SIZE).contains(&addr) {
            if let Ok(u) = self.pl011.lock() {
                u.read(addr - ARM64_PL011_BASE, data);
            }
            return;
        }
        if (ARM64_PL031_BASE..ARM64_PL031_BASE + PAGE_SIZE).contains(&addr) {
            if let Ok(r) = self.pl031.lock() {
                r.read(addr - ARM64_PL031_BASE, data);
            }
            return;
        }
        for (slot, transport) in &self.devices {
            if addr >= slot.addr && addr < slot.addr + slot.size {
                if let Ok(mut dev) = transport.lock() {
                    dev.read(addr - slot.addr, data);
                }
                return;
            }
        }
        data.fill(0);
    }

    /// Dispatches a guest MMIO write at `addr`.
    pub fn write(&self, addr: u64, data: &[u8]) {
        if (ARM64_PL011_BASE..ARM64_PL011_BASE + PAGE_SIZE).contains(&addr) {
            if let Ok(mut u) = self.pl011.lock() {
                u.write(addr - ARM64_PL011_BASE, data);
            }
            return;
        }
        if (ARM64_PL031_BASE..ARM64_PL031_BASE + PAGE_SIZE).contains(&addr) {
            if let Ok(mut r) = self.pl031.lock() {
                r.write(addr - ARM64_PL031_BASE, data);
            }
            return;
        }
        for (slot, transport) in &self.devices {
            if addr >= slot.addr && addr < slot.addr + slot.size {
                if let Ok(mut dev) = transport.lock() {
                    dev.write(addr - slot.addr, data);
                }
                return;
            }
        }
    }
}

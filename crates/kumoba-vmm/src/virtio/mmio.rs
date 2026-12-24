//! Virtio-MMIO v2 transport with a Verus-verified register and device-status
//! state machine.

use crate::{
    Result, VmmError,
    backend::IrqController,
    layout::X86RamLayout,
    snapshot::{MmioTransportSnapshot, QueueSnapshot},
    virtio::queue::validate_queue_geometry,
};
use std::sync::{Arc, Mutex};
use virtio_queue::{Queue, QueueT};
use vm_memory::GuestMemoryMmap;

/// Verus-verified Virtio-MMIO v2 register state machine.
pub mod state {
    use vstd::prelude::*;

    verus! {

    /// Little-endian `"virt"` magic value (`0x7472_6976`).
    pub const MMIO_MAGIC_VALUE: u32 = 0x7472_6976;
    /// Virtio-MMIO specification version 2 (modern, non-legacy).
    pub const MMIO_VERSION: u32 = 2;
    /// Vendor ID (`"KUMO"`).
    pub const MMIO_VENDOR_ID: u32 = 0x4b55_4d4f;

    /// Virtio 1.2 device status flag: guest OS recognized the device.
    pub const STATUS_ACKNOWLEDGE: u32 = 1;
    /// Virtio 1.2 device status flag: guest OS found a driver.
    pub const STATUS_DRIVER: u32 = 2;
    /// Virtio 1.2 device status flag: driver is ready to drive the device.
    pub const STATUS_DRIVER_OK: u32 = 4;
    /// Virtio 1.2 device status flag: feature negotiation completed.
    pub const STATUS_FEATURES_OK: u32 = 8;
    /// Virtio 1.2 device status flag: device experienced an unrecoverable error.
    pub const STATUS_DEVICE_NEEDS_RESET: u32 = 64;
    /// Virtio 1.2 device status flag: guest gave up on the device.
    pub const STATUS_FAILED: u32 = 128;

    /// Interrupt status bit: at least one used buffer notification is pending.
    pub const IRQ_USED_BUFFER: u32 = 1;
    /// Interrupt status bit: device configuration space changed.
    pub const IRQ_CONFIG_CHANGE: u32 = 2;

    /// Start of device-specific configuration space in the 4 KiB MMIO window.
    pub const REG_CONFIG_BASE: u64 = 0x100;

    /// Pure register state for one Virtio-MMIO v2 transport.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MmioRegisterState {
        /// Virtio device ID (e.g. 2 = blk, 3 = console, 4 = rng, 5 = balloon, 19 = vsock).
        pub device_id: u32,
        /// Full 64-bit feature set offered by the device.
        pub device_features: u64,
        /// Subset of features accepted by the guest driver (always `<= device_features`).
        pub driver_features: u64,
        /// Page selector for reading `device_features` (0 = low 32 bits, 1 = high 32 bits).
        pub device_features_sel: u32,
        /// Page selector for writing `driver_features` (0 = low 32 bits, 1 = high 32 bits).
        pub driver_features_sel: u32,
        /// Currently selected virtqueue index.
        pub queue_sel: u32,
        /// Number of virtqueues exposed by this device.
        pub num_queues: u32,
        /// Virtio device status register.
        pub status: u32,
        /// Pending interrupt status bits (`IRQ_USED_BUFFER | IRQ_CONFIG_CHANGE`).
        pub interrupt_status: u32,
        /// Monotonic configuration generation counter.
        pub config_generation: u32,
    }

    /// Core invariant maintained across every register write on `MmioRegisterState`:
    /// - Driver features are always a subset of `device_features` (`(driver & !device) == 0`).
    /// - `DRIVER_OK` is never set while `FAILED` is set or without `FEATURES_OK`.
    pub open spec fn valid_mmio_state(s: MmioRegisterState) -> bool {
        &&& (s.driver_features & !s.device_features) == 0
        &&& ((s.status & STATUS_DRIVER_OK) != 0 ==> ((s.status & STATUS_FEATURES_OK) != 0 && (s.status & STATUS_FAILED) == 0))
    }

    /// Outcome of a write to the `Status` MMIO register (`0x070`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StatusAction {
        /// No activation or reset needed.
        None,
        /// Guest wrote `0`: reset the device and all queues.
        Reset,
        /// Guest transitioned cleanly into `DRIVER_OK`: validate and activate queues.
        Activate,
    }

    impl MmioRegisterState {
        /// Constructs a fresh, reset MMIO register state for a device.
        #[must_use]
        pub fn new(device_id: u32, device_features: u64, num_queues: u32) -> (s: Self)
            ensures
                valid_mmio_state(s),
                s.status == 0,
                s.driver_features == 0,
                s.device_id == device_id,
                s.device_features == device_features,
                s.num_queues == num_queues,
        {
            proof {
                assert((0u64 & !device_features) == 0u64 && (0u32 & STATUS_DRIVER_OK) == 0u32)
                    by (bit_vector);
            }
            Self {
                device_id,
                device_features,
                driver_features: 0,
                device_features_sel: 0,
                driver_features_sel: 0,
                queue_sel: 0,
                num_queues,
                status: 0,
                interrupt_status: 0,
                config_generation: 0,
            }
        }

        /// Reads the currently selected 32-bit half of `device_features`.
        #[must_use]
        pub fn read_device_features(&self) -> (val: u32)
            requires
                valid_mmio_state(*self),
        {
            if self.device_features_sel == 0 {
                (self.device_features & 0xffff_ffffu64) as u32
            } else if self.device_features_sel == 1 {
                ((self.device_features >> 32) & 0xffff_ffffu64) as u32
            } else {
                0
            }
        }

        /// Writes a 32-bit half of `driver_features`, masking against `device_features`
        /// and ignoring writes once `FEATURES_OK` or `DRIVER_OK` has been reached.
        #[allow(clippy::cast_lossless)]
        pub fn write_driver_features(&mut self, value: u32)
            requires
                valid_mmio_state(*old(self)),
            ensures
                valid_mmio_state(*final(self)),
                // Features are frozen once FEATURES_OK is latched.
                ((old(self).status & STATUS_FEATURES_OK) != 0) ==> final(self).driver_features == old(self).driver_features,
        {
            let st = self.status;
            if (st & (STATUS_FEATURES_OK | STATUS_DRIVER_OK | STATUS_FAILED)) != 0 {
                proof {
                    assert(((st & STATUS_FEATURES_OK) != 0) ==> ((st & (STATUS_FEATURES_OK | STATUS_DRIVER_OK | STATUS_FAILED)) != 0))
                        by (bit_vector);
                }
                return;
            }
            proof {
                assert((st & STATUS_FEATURES_OK) == 0) by (bit_vector)
                    requires
                        (st & (STATUS_FEATURES_OK | STATUS_DRIVER_OK | STATUS_FAILED)) == 0,
                ;
            }
            let raw = if self.driver_features_sel == 0 {
                (self.driver_features & 0xffff_ffff_0000_0000u64) | (value as u64)
            } else if self.driver_features_sel == 1 {
                (self.driver_features & 0x0000_0000_ffff_ffffu64) | ((value as u64) << 32)
            } else {
                return;
            };
            let devf = self.device_features;
            let masked = raw & devf;
            self.driver_features = masked;
            assert((masked & !devf) == 0u64) by (bit_vector)
                requires
                    masked == (raw & devf),
            ;
        }

        /// Returns whether `queue_sel` points to an existing queue (`< num_queues`).
        #[must_use]
        pub fn queue_selected_valid(&self) -> (ok: bool)
            ensures
                ok == (self.queue_sel < self.num_queues),
        {
            self.queue_sel < self.num_queues
        }

        /// Updates the Virtio 1.2 status register and returns any required
        /// lifecycle action (`Reset` or `Activate`).
        pub fn write_status(&mut self, new_status: u32) -> (action: StatusAction)
            requires
                valid_mmio_state(*old(self)),
            ensures
                valid_mmio_state(*final(self)),
                (new_status == 0) ==> (action == StatusAction::Reset && final(self).status == 0 && final(self).driver_features == 0 && final(self).interrupt_status == 0),
                (action == StatusAction::Activate) ==> ((final(self).status & STATUS_DRIVER_OK) != 0 && (final(self).status & STATUS_FEATURES_OK) != 0 && (final(self).status & STATUS_FAILED) == 0),
        {
            if new_status == 0 {
                proof {
                    let devf = self.device_features;
                    assert((0u64 & !devf) == 0u64 && (0u32 & STATUS_DRIVER_OK) == 0u32)
                        by (bit_vector);
                }
                self.status = 0;
                self.driver_features = 0;
                self.device_features_sel = 0;
                self.driver_features_sel = 0;
                self.queue_sel = 0;
                self.interrupt_status = 0;
                return StatusAction::Reset;
            }
            // Once FAILED is latched, only a full reset (0) recovers the device.
            let prev = self.status;
            if (prev & STATUS_FAILED) != 0 {
                return StatusAction::None;
            }
            // If guest writes FAILED, strip DRIVER_OK and latch FAILED.
            if (new_status & STATUS_FAILED) != 0 {
                let next = (prev | new_status) & !STATUS_DRIVER_OK;
                self.status = next;
                assert((next & STATUS_DRIVER_OK) == 0u32) by (bit_vector)
                    requires
                        next == ((prev | new_status) & !STATUS_DRIVER_OK),
                ;
                return StatusAction::None;
            }
            // Guest cannot set DRIVER_OK unless FEATURES_OK is present (either previously or now).
            let combined = prev | new_status;
            if (combined & STATUS_DRIVER_OK) != 0 && (combined & STATUS_FEATURES_OK) == 0 {
                let next = (combined | STATUS_FAILED) & !STATUS_DRIVER_OK;
                self.status = next;
                assert((next & STATUS_DRIVER_OK) == 0u32) by (bit_vector)
                    requires
                        next == ((combined | STATUS_FAILED) & !STATUS_DRIVER_OK),
                ;
                return StatusAction::None;
            }
            assert((combined & STATUS_FAILED) == 0u32) by (bit_vector)
                requires
                    combined == (prev | new_status),
                    (prev & STATUS_FAILED) == 0u32,
                    (new_status & STATUS_FAILED) == 0u32,
            ;
            let was_active = (prev & STATUS_DRIVER_OK) != 0;
            self.status = combined;
            let now_active = (combined & STATUS_DRIVER_OK) != 0;
            if !was_active && now_active {
                StatusAction::Activate
            } else {
                StatusAction::None
            }
        }

        /// Marks the device as needing reset (e.g. if queue validation fails on activation).
        pub fn fail_activation(&mut self)
            requires
                valid_mmio_state(*old(self)),
            ensures
                valid_mmio_state(*final(self)),
                (final(self).status & STATUS_DRIVER_OK) == 0,
                (final(self).status & STATUS_FAILED) != 0,
        {
            let prev = self.status;
            let next = (prev | STATUS_FAILED | STATUS_DEVICE_NEEDS_RESET) & !STATUS_DRIVER_OK;
            self.status = next;
            assert((next & STATUS_DRIVER_OK) == 0u32 && (next & STATUS_FAILED) != 0u32)
                by (bit_vector)
                requires
                    next == ((prev | STATUS_FAILED | STATUS_DEVICE_NEEDS_RESET) & !STATUS_DRIVER_OK),
                    STATUS_FAILED == 128u32,
                    STATUS_DRIVER_OK == 4u32,
                    STATUS_DEVICE_NEEDS_RESET == 64u32,
            ;
        }

        /// Raises one or more interrupt status bits.
        pub fn raise_interrupt(&mut self, bits: u32)
            requires
                valid_mmio_state(*old(self)),
            ensures
                valid_mmio_state(*final(self)),
                final(self).interrupt_status == (old(self).interrupt_status | bits),
        {
            self.interrupt_status |= bits;
        }

        /// Acknowledges and clears the specified interrupt status bits.
        pub fn ack_interrupt(&mut self, bits: u32)
            requires
                valid_mmio_state(*old(self)),
            ensures
                valid_mmio_state(*final(self)),
                final(self).interrupt_status == (old(self).interrupt_status & !bits),
        {
            self.interrupt_status &= !bits;
        }

        /// Advances `config_generation` (wrapping) and sets `IRQ_CONFIG_CHANGE`
        /// when the guest driver is active (`STATUS_DRIVER_OK`).
        pub fn notify_config_change(&mut self)
            requires
                valid_mmio_state(*old(self)),
            ensures
                valid_mmio_state(*final(self)),
                final(self).config_generation == old(self).config_generation.wrapping_add(1),
                ((old(self).status & STATUS_DRIVER_OK) != 0)
                    ==> final(self).interrupt_status == (old(self).interrupt_status | IRQ_CONFIG_CHANGE),
                ((old(self).status & STATUS_DRIVER_OK) == 0)
                    ==> final(self).interrupt_status == old(self).interrupt_status,
        {
            self.config_generation = self.config_generation.wrapping_add(1);
            if (self.status & STATUS_DRIVER_OK) != 0 {
                self.interrupt_status |= IRQ_CONFIG_CHANGE;
            }
        }

        /// Reconstructs an `MmioRegisterState` from untrusted snapshot registers,
        /// rejecting any state that violates `valid_mmio_state` or mismatches
        /// `expected_device_id` / `expected_device_features` / `expected_num_queues`.
        #[must_use]
        #[allow(clippy::too_many_arguments)]
        pub fn from_snapshot(
            expected_device_id: u32,
            expected_device_features: u64,
            expected_num_queues: u32,
            saved_device_id: u32,
            driver_features: u64,
            device_features_sel: u32,
            driver_features_sel: u32,
            queue_sel: u32,
            status: u32,
            interrupt_status: u32,
            config_generation: u32,
        ) -> (res: Option<Self>)
            ensures
                match res {
                    Some(s) => {
                        &&& valid_mmio_state(s)
                        &&& s.device_id == expected_device_id
                        &&& s.device_features == expected_device_features
                        &&& s.num_queues == expected_num_queues
                        &&& s.driver_features == driver_features
                        &&& s.status == status
                    }
                    None => true,
                },
        {
            if saved_device_id != expected_device_id {
                return None;
            }
            if (driver_features & !expected_device_features) != 0 {
                return None;
            }
            if (status & STATUS_DRIVER_OK) != 0
                && ((status & STATUS_FEATURES_OK) == 0 || (status & STATUS_FAILED) != 0)
            {
                return None;
            }
            Some(Self {
                device_id: expected_device_id,
                device_features: expected_device_features,
                driver_features,
                device_features_sel,
                driver_features_sel,
                queue_sel,
                num_queues: expected_num_queues,
                status,
                interrupt_status,
                config_generation,
            })
        }
    }

    } // verus!
}

use state::{
    IRQ_USED_BUFFER, MMIO_MAGIC_VALUE, MMIO_VENDOR_ID, MMIO_VERSION, MmioRegisterState,
    REG_CONFIG_BASE, StatusAction,
};

/// Callback allowing a Virtio device to signal the guest after pushing used
/// descriptors.
pub struct InterruptTrigger {
    gsi: u32,
    irq: Arc<dyn IrqController>,
    interrupt_status: Arc<Mutex<u32>>,
}

impl InterruptTrigger {
    #[cfg(test)]
    pub(crate) fn new(
        gsi: u32,
        irq: Arc<dyn IrqController>,
        interrupt_status: Arc<Mutex<u32>>,
    ) -> Self {
        Self {
            gsi,
            irq,
            interrupt_status,
        }
    }

    /// Signals a used-buffer interrupt to the guest.
    ///
    /// # Errors
    /// Returns an error if the underlying [`IrqController`] fails to inject the interrupt.
    pub fn signal_used_queue(&self) -> Result<()> {
        if let Ok(mut status) = self.interrupt_status.lock() {
            *status |= IRQ_USED_BUFFER;
        }
        self.irq.trigger_irq(self.gsi)
    }
}

/// Device-specific callbacks plugged into [`MmioTransport`].
pub trait VirtioDevice: Send {
    /// Virtio device ID (e.g. `device_id::CONSOLE`).
    fn device_id(&self) -> u32;

    /// Full 64-bit feature mask offered by this device (should include `VIRTIO_F_VERSION_1`).
    fn device_features(&self) -> u64;

    /// Maximum size for each virtqueue exposed by this device.
    fn queue_max_sizes(&self) -> &[u16];

    /// Reads device-specific configuration space at byte `offset` (`0` = MMIO `0x100`).
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Writes device-specific configuration space at byte `offset` (`0` = MMIO `0x100`).
    fn write_config(&mut self, offset: u64, data: &[u8]);

    /// Activates the device once the guest sets `DRIVER_OK` and all ready queues
    /// pass Verus-verified geometry validation.
    ///
    /// # Errors
    /// Returns an error if the queue count is invalid or device worker startup fails.
    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        queues: Vec<Queue>,
        interrupt: Arc<InterruptTrigger>,
        acked_features: u64,
    ) -> Result<()>;

    /// Notifies the device that the guest kicked `queue_index` via `QUEUE_NOTIFY`.
    ///
    /// # Errors
    /// Returns an error if handling the virtqueue or signaling an interrupt fails.
    fn process_queue(&mut self, queue_index: usize) -> Result<()>;

    /// Resets device runtime state when the guest writes `0` to `Status`.
    fn reset(&mut self);

    /// Quiesces the device (flushes storage, stops background pollers) before a
    /// snapshot capture. Must be idempotent.
    ///
    /// # Errors
    /// Returns an error if flushing or pausing device activity fails.
    fn pause(&mut self) -> Result<()> {
        Ok(())
    }

    /// Resumes device activity after a pause. Must be idempotent.
    ///
    /// # Errors
    /// Returns an error if resuming device workers fails.
    fn resume(&mut self) -> Result<()> {
        Ok(())
    }

    /// Returns `(next_avail, next_used)` for each active virtqueue in queue-index
    /// order, or empty if the device is not currently activated.
    fn queue_indices(&self) -> Vec<(u16, u16)> {
        Vec::new()
    }

    /// Captures any device-specific state beyond MMIO registers and virtqueues.
    ///
    /// # Errors
    /// Returns an error if capturing or serializing device state fails.
    fn snapshot_device_state(&self) -> Result<serde_json::Value> {
        Ok(serde_json::Value::Null)
    }

    /// Validates and stages device-specific snapshot state behind the restore
    /// barrier (before `RESTORE_READY`), e.g. verifying and reopening confined
    /// `virtio-fs` host descriptors.
    ///
    /// # Errors
    /// Returns an error if saved device state is invalid or cannot be staged.
    fn validate_and_stage_restore(&mut self, _state: &serde_json::Value) -> Result<()> {
        Ok(())
    }

    /// Restores device-specific state prior to post-restore activation.
    ///
    /// # Errors
    /// Returns an error if restoring saved device state fails.
    fn restore_device_state(&mut self, _state: &serde_json::Value) -> Result<()> {
        Ok(())
    }

    /// Invoked immediately after post-restore `activate()` (e.g. for
    /// `virtio-vsock` to inject a transport reset event).
    ///
    /// # Errors
    /// Returns an error if post-restore device notification fails.
    fn on_post_restore(&mut self) -> Result<()> {
        Ok(())
    }

    /// Updates the desired memory balloon target in 4 KiB pages (no-op for
    /// non-balloon devices). Returns `Ok(true)` if the device configuration
    /// changed and the transport should bump `config_generation` and raise
    /// `IRQ_CONFIG_CHANGE`.
    ///
    /// # Errors
    /// Returns an error if the device cannot apply the target update.
    fn set_balloon_pages(&mut self, _num_pages: u32) -> Result<bool> {
        Ok(false)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct QueueConfigSlot {
    max_size: u16,
    size: u16,
    ready: bool,
    desc_low: u32,
    desc_high: u32,
    avail_low: u32,
    avail_high: u32,
    used_low: u32,
    used_high: u32,
}

impl QueueConfigSlot {
    fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ..Self::default()
        }
    }

    fn desc_addr(self) -> u64 {
        u64::from(self.desc_low) | (u64::from(self.desc_high) << 32)
    }

    fn avail_addr(self) -> u64 {
        u64::from(self.avail_low) | (u64::from(self.avail_high) << 32)
    }

    fn used_addr(self) -> u64 {
        u64::from(self.used_low) | (u64::from(self.used_high) << 32)
    }
}

struct PendingRestore {
    queues: Option<Vec<Queue>>,
    device_state: serde_json::Value,
}

/// Virtio-MMIO v2 transport wrapping one [`VirtioDevice`].
pub struct MmioTransport {
    regs: MmioRegisterState,
    queues: Vec<QueueConfigSlot>,
    interrupt_status: Arc<Mutex<u32>>,
    irq: Arc<dyn IrqController>,
    gsi: u32,
    ram_layout: X86RamLayout,
    mem: Arc<GuestMemoryMmap>,
    device: Box<dyn VirtioDevice>,
    pending_restore: Option<PendingRestore>,
}

impl MmioTransport {
    /// Creates a new MMIO transport for `device` bound to `gsi`.
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: Arc<GuestMemoryMmap>,
        ram_layout: X86RamLayout,
        irq: Arc<dyn IrqController>,
        gsi: u32,
    ) -> Self {
        let queue_slots: Vec<QueueConfigSlot> = device
            .queue_max_sizes()
            .iter()
            .map(|&max| QueueConfigSlot::new(max))
            .collect();
        let num_queues = u32::try_from(queue_slots.len()).unwrap_or(0);
        let regs = MmioRegisterState::new(device.device_id(), device.device_features(), num_queues);
        Self {
            regs,
            queues: queue_slots,
            interrupt_status: Arc::new(Mutex::new(0)),
            irq,
            gsi,
            ram_layout,
            mem,
            device,
            pending_restore: None,
        }
    }

    /// Returns the Virtio device ID.
    #[must_use]
    pub fn device_id(&self) -> u32 {
        self.regs.device_id
    }

    /// Returns the assigned GSI line.
    #[must_use]
    pub fn gsi(&self) -> u32 {
        self.gsi
    }

    /// Pauses and quiesces the underlying device synchronously.
    ///
    /// # Errors
    /// Propagates any error returned by [`VirtioDevice::pause`].
    pub fn pause(&mut self) -> Result<()> {
        self.device.pause()
    }

    /// Resumes the underlying device synchronously.
    ///
    /// # Errors
    /// Propagates any error returned by [`VirtioDevice::resume`].
    pub fn resume(&mut self) -> Result<()> {
        self.device.resume()
    }

    /// Updates the memory balloon target (in 4 KiB pages) if this transport
    /// wraps a `virtio-balloon` device, advancing `config_generation` and
    /// raising `IRQ_CONFIG_CHANGE` when the driver is active.
    ///
    /// # Errors
    /// Propagates any error returned by the device or [`IrqController`].
    pub fn set_balloon_pages(&mut self, num_pages: u32) -> Result<bool> {
        if !self.device.set_balloon_pages(num_pages)? {
            return Ok(false);
        }
        self.regs.notify_config_change();
        if (self.regs.status & state::STATUS_DRIVER_OK) != 0 {
            if let Ok(mut status) = self.interrupt_status.lock() {
                *status |= state::IRQ_CONFIG_CHANGE;
            }
            self.irq.trigger_irq(self.gsi)?;
        }
        Ok(true)
    }

    /// Captures a complete serializable snapshot of this MMIO transport and device.
    /// Caller must pause the VM and device before calling this method.
    ///
    /// # Errors
    /// Propagates any error returned by [`VirtioDevice::snapshot_device_state`].
    pub fn snapshot_state(&self) -> Result<MmioTransportSnapshot> {
        let indices = self.device.queue_indices();
        let interrupt_status = self
            .interrupt_status
            .lock()
            .map_or(self.regs.interrupt_status, |s| *s);
        let queues = self
            .queues
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let (next_avail, next_used) = indices.get(idx).copied().unwrap_or((0, 0));
                QueueSnapshot {
                    max_size: slot.max_size,
                    size: slot.size,
                    ready: slot.ready,
                    desc_low: slot.desc_low,
                    desc_high: slot.desc_high,
                    avail_low: slot.avail_low,
                    avail_high: slot.avail_high,
                    used_low: slot.used_low,
                    used_high: slot.used_high,
                    next_avail,
                    next_used,
                }
            })
            .collect();
        let device_state = self.device.snapshot_device_state()?;
        Ok(MmioTransportSnapshot {
            device_id: self.regs.device_id,
            device_features: self.regs.device_features,
            driver_features: self.regs.driver_features,
            device_features_sel: self.regs.device_features_sel,
            driver_features_sel: self.regs.driver_features_sel,
            queue_sel: self.regs.queue_sel,
            status: self.regs.status,
            interrupt_status,
            config_generation: self.regs.config_generation,
            queues,
            device_state,
        })
    }

    /// Validates and stages a snapshot behind the restore barrier without
    /// activating queues, binding sockets, or spawning device threads.
    ///
    /// # Errors
    /// Returns [`VmmError::InvalidConfig`] if saved register, queue, or device
    /// state fails validation, or [`VmmError::Hypervisor`] if queue creation fails.
    pub fn prepare_restore(&mut self, snap: &MmioTransportSnapshot) -> Result<()> {
        if snap.queues.len() != self.queues.len() {
            return Err(VmmError::InvalidConfig(format!(
                "device {} queue count mismatch: saved {} != expected {}",
                self.regs.device_id,
                snap.queues.len(),
                self.queues.len()
            )));
        }
        let regs = MmioRegisterState::from_snapshot(
            self.regs.device_id,
            self.regs.device_features,
            self.regs.num_queues,
            snap.device_id,
            snap.driver_features,
            snap.device_features_sel,
            snap.driver_features_sel,
            snap.queue_sel,
            snap.status,
            snap.interrupt_status,
            snap.config_generation,
        )
        .ok_or_else(|| {
            VmmError::InvalidConfig(format!(
                "invalid saved MMIO register state for device {}",
                self.regs.device_id
            ))
        })?;

        let mut new_slots = Vec::with_capacity(self.queues.len());
        let mut built_queues = Vec::with_capacity(self.queues.len());
        let driver_ok = (regs.status & state::STATUS_DRIVER_OK) != 0;

        for (existing, saved_q) in self.queues.iter().zip(snap.queues.iter()) {
            if saved_q.max_size != existing.max_size {
                return Err(VmmError::InvalidConfig(format!(
                    "device {} queue max_size mismatch: saved {} != expected {}",
                    self.regs.device_id, saved_q.max_size, existing.max_size
                )));
            }
            let slot = QueueConfigSlot {
                max_size: existing.max_size,
                size: saved_q.size,
                ready: saved_q.ready,
                desc_low: saved_q.desc_low,
                desc_high: saved_q.desc_high,
                avail_low: saved_q.avail_low,
                avail_high: saved_q.avail_high,
                used_low: saved_q.used_low,
                used_high: saved_q.used_high,
            };
            if driver_ok {
                let mut queue = Queue::new(slot.max_size)
                    .map_err(|e| VmmError::Hypervisor(format!("create restored queue: {e:?}")))?;
                if slot.ready {
                    let validated = validate_queue_geometry(
                        slot.size,
                        slot.max_size,
                        slot.desc_addr(),
                        slot.avail_addr(),
                        slot.used_addr(),
                        self.ram_layout,
                    )
                    .ok_or_else(|| {
                        VmmError::InvalidConfig(format!(
                            "saved virtqueue geometry invalid for device {}",
                            self.regs.device_id
                        ))
                    })?;
                    queue.set_size(validated.size);
                    queue.set_desc_table_address(Some(slot.desc_low), Some(slot.desc_high));
                    queue.set_avail_ring_address(Some(slot.avail_low), Some(slot.avail_high));
                    queue.set_used_ring_address(Some(slot.used_low), Some(slot.used_high));
                    queue.set_next_avail(saved_q.next_avail);
                    queue.set_next_used(saved_q.next_used);
                    queue.set_ready(true);
                    if !queue.is_valid(self.mem.as_ref()) {
                        return Err(VmmError::InvalidConfig(format!(
                            "virtio-queue rejected restored ring for device {}",
                            self.regs.device_id
                        )));
                    }
                }
                built_queues.push(queue);
            }
            new_slots.push(slot);
        }

        self.device.validate_and_stage_restore(&snap.device_state)?;
        self.regs = regs;
        self.queues = new_slots;
        if let Ok(mut st) = self.interrupt_status.lock() {
            *st = snap.interrupt_status;
        }
        self.pending_restore = Some(PendingRestore {
            queues: driver_ok.then_some(built_queues),
            device_state: snap.device_state.clone(),
        });
        Ok(())
    }

    /// Commits a previously staged restore after `COMMIT_RESTORE` arrives:
    /// restores device-specific state, activates queues, and runs post-restore hooks.
    ///
    /// # Errors
    /// Propagates any error from restoring device state, activating the device,
    /// or running post-restore hooks.
    pub fn commit_restore(&mut self) -> Result<()> {
        let Some(pending) = self.pending_restore.take() else {
            return Ok(());
        };
        self.device.restore_device_state(&pending.device_state)?;
        if let Some(queues) = pending.queues {
            let trigger = Arc::new(InterruptTrigger {
                gsi: self.gsi,
                irq: Arc::clone(&self.irq),
                interrupt_status: Arc::clone(&self.interrupt_status),
            });
            self.device.activate(
                Arc::clone(&self.mem),
                queues,
                trigger,
                self.regs.driver_features,
            )?;
            self.device.on_post_restore()?;
        }
        Ok(())
    }

    /// Handles a guest MMIO read at `offset` within this device's 4 KiB window.
    pub fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= REG_CONFIG_BASE {
            self.device.read_config(offset - REG_CONFIG_BASE, data);
            return;
        }
        if data.len() != 4 {
            data.fill(0);
            return;
        }
        let val = match offset {
            0x000 => MMIO_MAGIC_VALUE,
            0x004 => MMIO_VERSION,
            0x008 => self.regs.device_id,
            0x00c => MMIO_VENDOR_ID,
            0x010 => self.regs.read_device_features(),
            0x034 => self.selected_queue().map_or(0, |q| u32::from(q.max_size)),
            0x044 => self.selected_queue().map_or(0, |q| u32::from(q.ready)),
            0x060 => self
                .interrupt_status
                .lock()
                .map_or(self.regs.interrupt_status, |s| *s),
            0x070 => self.regs.status,
            // Virtio 1.2 §4.2.2: `SHMLenLow`/`SHMLenHigh` MUST return `0xffff_ffff`
            // (`-1` as `u64`) when the selected shared memory region does not exist.
            // Returning `0` tricks Linux's `vm_get_shm_region()` into reporting a
            // 0-byte DAX cache window at GPA 0, causing `virtio_fs_probe()` to fail.
            0x0b0 | 0x0b4 | 0x0b8 | 0x0bc => u32::MAX,
            0x0fc => self.regs.config_generation,
            _ => 0,
        };
        data.copy_from_slice(&val.to_le_bytes());
    }

    /// Handles a guest MMIO write at `offset` within this device's 4 KiB window.
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= REG_CONFIG_BASE {
            self.device.write_config(offset - REG_CONFIG_BASE, data);
            return;
        }
        if data.len() != 4 {
            return;
        }
        let val = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        match offset {
            0x014 => self.regs.device_features_sel = val,
            0x020 => self.regs.write_driver_features(val),
            0x024 => self.regs.driver_features_sel = val,
            0x030 => self.regs.queue_sel = val,
            0x038 => {
                if let Some(q) = self.selected_queue_mut()
                    && let Ok(size) = u16::try_from(val)
                {
                    q.size = size;
                }
            }
            0x044 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.ready = val == 1;
                }
            }
            0x050 => {
                if let Ok(index) = usize::try_from(val)
                    && index < self.queues.len()
                    && (self.regs.status & state::STATUS_DRIVER_OK) != 0
                {
                    let _ = self.device.process_queue(index);
                }
            }
            0x064 => {
                self.regs.ack_interrupt(val);
                if let Ok(mut status) = self.interrupt_status.lock() {
                    *status &= !val;
                }
            }
            0x070 => match self.regs.write_status(val) {
                StatusAction::None => {}
                StatusAction::Reset => {
                    self.device.reset();
                    for q in &mut self.queues {
                        *q = QueueConfigSlot::new(q.max_size);
                    }
                    if let Ok(mut status) = self.interrupt_status.lock() {
                        *status = 0;
                    }
                }
                StatusAction::Activate => {
                    if self.activate_device().is_err() {
                        self.regs.fail_activation();
                    }
                }
            },
            0x080 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.desc_low = val;
                }
            }
            0x084 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.desc_high = val;
                }
            }
            0x090 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.avail_low = val;
                }
            }
            0x094 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.avail_high = val;
                }
            }
            0x0a0 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.used_low = val;
                }
            }
            0x0a4 => {
                if let Some(q) = self.selected_queue_mut() {
                    q.used_high = val;
                }
            }
            _ => {}
        }
    }

    fn selected_queue(&self) -> Option<&QueueConfigSlot> {
        if !self.regs.queue_selected_valid() {
            return None;
        }
        usize::try_from(self.regs.queue_sel)
            .ok()
            .and_then(|idx| self.queues.get(idx))
    }

    fn selected_queue_mut(&mut self) -> Option<&mut QueueConfigSlot> {
        if !self.regs.queue_selected_valid() {
            return None;
        }
        usize::try_from(self.regs.queue_sel)
            .ok()
            .and_then(|idx| self.queues.get_mut(idx))
    }

    fn activate_device(&mut self) -> Result<()> {
        let mut built = Vec::with_capacity(self.queues.len());
        for slot in &self.queues {
            let mut queue = Queue::new(slot.max_size)
                .map_err(|e| VmmError::Hypervisor(format!("create virtqueue: {e:?}")))?;
            if slot.ready {
                let validated = validate_queue_geometry(
                    slot.size,
                    slot.max_size,
                    slot.desc_addr(),
                    slot.avail_addr(),
                    slot.used_addr(),
                    self.ram_layout,
                )
                .ok_or_else(|| {
                    VmmError::InvalidConfig("guest configured invalid virtqueue geometry".into())
                })?;
                queue.set_size(validated.size);
                queue.set_desc_table_address(Some(slot.desc_low), Some(slot.desc_high));
                queue.set_avail_ring_address(Some(slot.avail_low), Some(slot.avail_high));
                queue.set_used_ring_address(Some(slot.used_low), Some(slot.used_high));
                queue.set_ready(true);
                if !queue.is_valid(self.mem.as_ref()) {
                    return Err(VmmError::InvalidConfig(
                        "virtio-queue rejected guest ring configuration".into(),
                    ));
                }
            }
            built.push(queue);
        }
        let trigger = Arc::new(InterruptTrigger {
            gsi: self.gsi,
            irq: Arc::clone(&self.irq),
            interrupt_status: Arc::clone(&self.interrupt_status),
        });
        self.device.activate(
            Arc::clone(&self.mem),
            built,
            trigger,
            self.regs.driver_features,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::state::*;

    #[test]
    fn status_state_machine_enforces_virtio_transitions() {
        let mut regs = MmioRegisterState::new(3, 1u64 << 32 | 1, 2);
        // Driver cannot negotiate unsupported feature bits.
        regs.driver_features_sel = 0;
        regs.write_driver_features(0xffff_ffff);
        assert_eq!(regs.driver_features, 1);
        regs.driver_features_sel = 1;
        regs.write_driver_features(0xffff_ffff);
        assert_eq!(regs.driver_features, (1u64 << 32) | 1);

        // Normal activation: ACK -> DRIVER -> FEATURES_OK -> DRIVER_OK
        assert_eq!(regs.write_status(STATUS_ACKNOWLEDGE), StatusAction::None);
        assert_eq!(
            regs.write_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER),
            StatusAction::None
        );
        assert_eq!(
            regs.write_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK),
            StatusAction::None
        );
        // Feature writes after FEATURES_OK are ignored.
        regs.driver_features_sel = 0;
        regs.write_driver_features(0);
        assert_eq!(regs.driver_features, (1u64 << 32) | 1);

        assert_eq!(
            regs.write_status(
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK
            ),
            StatusAction::Activate
        );
        // Subsequent write with DRIVER_OK does not re-activate.
        assert_eq!(
            regs.write_status(
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK
            ),
            StatusAction::None
        );
        // Reset clears everything.
        assert_eq!(regs.write_status(0), StatusAction::Reset);
        assert_eq!(regs.status, 0);
        assert_eq!(regs.driver_features, 0);
    }

    #[test]
    fn driver_ok_without_features_ok_latches_failed() {
        let mut regs = MmioRegisterState::new(3, 1u64 << 32, 2);
        assert_eq!(
            regs.write_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_DRIVER_OK),
            StatusAction::None
        );
        assert_ne!(regs.status & STATUS_FAILED, 0);
        assert_eq!(regs.status & STATUS_DRIVER_OK, 0);
    }

    #[test]
    fn unimplemented_shm_registers_return_all_ones() {
        use super::*;
        use crate::{layout::plan_x86_64_ram, virtio::rng::VirtioRng};
        use vm_memory::GuestAddress;

        struct NoopIrq;
        impl IrqController for NoopIrq {
            fn trigger_irq(&self, _irq: u32) -> Result<()> {
                Ok(())
            }
        }

        let mem =
            Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 64 * 1024 * 1024)]).unwrap());
        let mut transport = MmioTransport::new(
            Box::new(VirtioRng::new().unwrap()),
            mem,
            plan_x86_64_ram(64).unwrap(),
            Arc::new(NoopIrq),
            5,
        );
        for offset in [0x0b0u64, 0x0b4, 0x0b8, 0x0bc] {
            let mut buf = [0u8; 4];
            transport.read(offset, &mut buf);
            assert_eq!(u32::from_le_bytes(buf), u32::MAX);
        }
    }

    #[test]
    fn balloon_target_update_bumps_config_generation_and_signals_irq_when_active() {
        use super::*;
        use crate::{layout::plan_x86_64_ram, virtio::balloon::VirtioBalloon};
        use std::sync::atomic::{AtomicU32, Ordering};
        use vm_memory::GuestAddress;

        struct CountingIrq(AtomicU32);
        impl IrqController for CountingIrq {
            fn trigger_irq(&self, _irq: u32) -> Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let irq = Arc::new(CountingIrq(AtomicU32::new(0)));
        let mem =
            Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 64 * 1024 * 1024)]).unwrap());
        let mut transport = MmioTransport::new(
            Box::new(VirtioBalloon::new()),
            mem,
            plan_x86_64_ram(64).unwrap(),
            irq.clone(),
            7,
        );

        // Before DRIVER_OK: config_generation bumps, config space updates, no IRQ yet.
        assert!(transport.set_balloon_pages(256).unwrap());
        let mut buf = [0u8; 4];
        transport.read(0x0fc, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), 1);
        transport.read(0x100, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), 256);
        assert_eq!(irq.0.load(Ordering::SeqCst), 0);

        // Activate driver (FEATURES_OK | DRIVER_OK).
        transport.write(
            0x070,
            &(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK)
                .to_le_bytes(),
        );
        // Same target is a no-op.
        assert!(!transport.set_balloon_pages(256).unwrap());
        assert_eq!(irq.0.load(Ordering::SeqCst), 0);

        // Changing target while active bumps generation and raises IRQ_CONFIG_CHANGE.
        assert!(transport.set_balloon_pages(512).unwrap());
        transport.read(0x0fc, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), 2);
        transport.read(0x060, &mut buf);
        assert_ne!(u32::from_le_bytes(buf) & IRQ_CONFIG_CHANGE, 0);
        assert_eq!(irq.0.load(Ordering::SeqCst), 1);
    }
}

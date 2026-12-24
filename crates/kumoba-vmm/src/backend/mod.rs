//! Platform-agnostic hypervisor traits implemented by each host backend
//! (`kvm_x86_64`, `kvm_aarch64`, and `hvf_aarch64`).

pub mod arm64;
pub mod hvf_aarch64;
pub mod kvm_aarch64;
pub mod kvm_x86_64;

use crate::{GuestArch, Result};

/// A contiguous guest physical memory slot registered with the hypervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestMemoryRegion {
    /// Backend slot identifier.
    pub slot: u32,
    /// Starting guest physical address.
    pub guest_addr: u64,
    /// Size in bytes (page-aligned).
    pub size: u64,
    /// Host virtual address backing this slot.
    pub host_addr: usize,
    /// Whether the mapping is read-only to the guest.
    pub read_only: bool,
}

/// Architecture-neutral exit reason returned by a single vCPU run iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuExit {
    /// Guest read `len` bytes from an MMIO address.
    MmioRead {
        /// Guest physical address accessed.
        addr: u64,
        /// Access width in bytes (1, 2, 4, or 8).
        len: u8,
    },
    /// Guest wrote `data[..len]` to an MMIO address.
    MmioWrite {
        /// Guest physical address accessed.
        addr: u64,
        /// Up to 8 bytes of little-endian write payload.
        data: [u8; 8],
        /// Access width in bytes (1, 2, 4, or 8).
        len: u8,
    },
    /// Guest read from an x86 I/O port.
    IoIn {
        /// I/O port number.
        port: u16,
        /// Access width in bytes (1, 2, or 4).
        len: u8,
    },
    /// Guest wrote to an x86 I/O port.
    IoOut {
        /// I/O port number.
        port: u16,
        /// Up to 4 bytes of little-endian write payload.
        data: [u8; 4],
        /// Access width in bytes (1, 2, or 4).
        len: u8,
    },
    /// Guest requested clean shutdown or poweroff (e.g. ACPI/PSCI/triple-fault halt).
    Shutdown,
    /// Guest requested system reset.
    Reset,
    /// vCPU was interrupted (e.g. pause request or signal) and should check lifecycle state.
    Interrupted,
}

/// Interrupt injection interface exposed to virtio and legacy devices.
pub trait IrqController: Send + Sync {
    /// Asserts or pulses an interrupt line / GSI to the guest.
    ///
    /// # Errors
    /// Returns an error if the hypervisor fails to inject the interrupt.
    fn trigger_irq(&self, irq: u32) -> Result<()>;
}

/// Per-vCPU execution and state handle.
pub trait VcpuBackend: Send {
    /// Zero-based vCPU index.
    fn id(&self) -> u8;

    /// Runs the vCPU until the next guest exit or host interruption.
    ///
    /// # Errors
    /// Returns an error if the hypervisor reports a fatal vCPU run failure.
    fn run(&mut self) -> Result<VcpuExit>;

    /// Completes a pending MMIO read by supplying little-endian response bytes.
    ///
    /// # Errors
    /// Returns an error if no MMIO read is pending or `data` has an invalid length.
    fn complete_mmio_read(&mut self, data: &[u8]) -> Result<()>;

    /// Completes a pending I/O port read by supplying little-endian response bytes.
    ///
    /// # Errors
    /// Returns an error if no I/O port read is pending or `data` has an invalid length.
    fn complete_io_in(&mut self, data: &[u8]) -> Result<()>;
}

/// VM-level hypervisor handle owning guest memory slots and interrupt routing.
pub trait VmBackend: Send + Sync {
    /// Concrete vCPU type created by this VM.
    type Vcpu: VcpuBackend;

    /// Target architecture of this VM.
    fn arch(&self) -> GuestArch;

    /// Registers a guest physical memory region with the hypervisor.
    ///
    /// # Safety
    /// The caller must guarantee that `region.host_addr..region.host_addr + region.size`
    /// refers to a valid, page-aligned allocation that outlives this VM.
    ///
    /// # Errors
    /// Returns an error if the hypervisor rejects the memory region mapping.
    unsafe fn register_memory(&self, region: GuestMemoryRegion) -> Result<()>;

    /// Creates vCPU `id` (`0..vcpu_count`).
    ///
    /// # Errors
    /// Returns an error if the hypervisor fails to allocate or initialize the vCPU.
    fn create_vcpu(&self, id: u8) -> Result<Self::Vcpu>;

    /// Returns a handle for injecting interrupts into this VM.
    fn irq_controller(&self) -> &dyn IrqController;
}

/// Top-level hypervisor entry point (e.g. `/dev/kvm` or `Hypervisor.framework`).
pub trait Hypervisor: Send + Sync {
    /// Concrete VM type created by this hypervisor.
    type Vm: VmBackend;

    /// Opens or initializes a new VM instance.
    ///
    /// # Errors
    /// Returns an error if the hypervisor cannot create or configure the VM.
    fn create_vm(&self, vcpus: u8) -> Result<Self::Vm>;
}

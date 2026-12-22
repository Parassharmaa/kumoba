//! Virtio-MMIO v2 transport, Verus-verified virtqueue/register policies, and
//! MMIO device implementations (`console`, `rng`, `balloon`, and later `blk`,
//! `vsock`, `fs`).

pub mod balloon;
pub mod blk;
pub mod console;
mod descriptor;
pub mod fs;
pub mod mmio;
pub mod queue;
pub mod rng;
pub mod vsock;

/// Standard Virtio device IDs (Virtio 1.2 specification, section 5).
pub mod device_id {
    /// Block device (`virtio-blk`).
    pub const BLOCK: u32 = 2;
    /// Console device (`virtio-console`).
    pub const CONSOLE: u32 = 3;
    /// Entropy source (`virtio-rng`).
    pub const RNG: u32 = 4;
    /// Traditional memory balloon (`virtio-balloon`).
    pub const BALLOON: u32 = 5;
    /// Socket device (`virtio-vsock`).
    pub const VSOCK: u32 = 19;
    /// Filesystem device (`virtio-fs`).
    pub const FS: u32 = 26;
}

/// Virtio 1.2 common feature bit: compliant with Virtio 1.0+ specification.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

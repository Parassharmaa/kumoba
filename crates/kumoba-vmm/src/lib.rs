//! In-tree, Verus-verified Rust VMM for kumoba Linux sandboxes.
//!
//! Security-critical layout, wire-protocol, confinement, and lifecycle logic is
//! factored into pure Verus-verified submodules (`verus!`), while thin
//! hypervisor backends implement [`backend::Hypervisor`], [`backend::VmBackend`],
//! and [`backend::VcpuBackend`].

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

pub mod backend;
pub mod cmdline;
pub mod kernel;
pub mod layout;
pub mod lifecycle;
pub mod snapshot;
pub mod virtio;

use kumoba_protocol::{DiskFormat, HostMount, MountIdentity};
use std::path::PathBuf;

/// Result alias for VMM operations.
pub type Result<T> = std::result::Result<T, VmmError>;

/// Errors returned by `kumoba-vmm`.
#[derive(Debug, thiserror::Error)]
pub enum VmmError {
    /// I/O failure while reading a kernel, disk, socket, or snapshot file.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Failure loading a dynamic library payload such as `libkrunfw`.
    #[error("library error: {0}")]
    Library(#[from] libloading::Error),
    /// Configuration or kernel/layout validation rejected invalid parameters.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    /// A requested hypervisor backend or operation is unsupported on this host.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Hypervisor or device runtime failure.
    #[error("hypervisor error: {0}")]
    Hypervisor(String),
}

/// Target guest CPU architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestArch {
    /// 64-bit x86 Linux guest (KVM on Linux `x86_64`).
    X86_64,
    /// 64-bit ARM Linux guest (KVM on Linux aarch64 or HVF on macOS arm64).
    Aarch64,
}

impl GuestArch {
    /// Returns the native guest architecture for the current host.
    ///
    /// # Errors
    /// Returns [`VmmError::Unsupported`] if the host CPU architecture is not
    /// `x86_64` or `aarch64`.
    pub fn host_native() -> Result<Self> {
        match std::env::consts::ARCH {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            other => Err(VmmError::Unsupported(format!(
                "unsupported host architecture: {other}"
            ))),
        }
    }
}

/// Configuration for booting or restoring a single Linux sandbox VM.
#[derive(Debug, Clone)]
pub struct VmmConfig {
    /// Path to `libkrunfw` shared library or raw uncompressed kernel image.
    pub kernel: PathBuf,
    /// Path to the ext4 root disk (raw or qcow2).
    pub disk: PathBuf,
    /// Format of `disk`.
    pub disk_format: DiskFormat,
    /// Host Unix socket path bridged to vsock `AGENT_PORT`.
    pub agent_socket: PathBuf,
    /// Optional host Unix socket path bridged to vsock `EGRESS_PORT`.
    pub egress_socket: Option<PathBuf>,
    /// Path to the console output log file.
    pub console: PathBuf,
    /// Number of vCPUs.
    pub vcpus: u8,
    /// Guest RAM size in MiB.
    pub memory_mib: u32,
    /// Configured host folder mounts.
    pub mounts: Vec<HostMount>,
    /// Pinned host mount identities corresponding 1:1 with `mounts`.
    pub mount_ids: Vec<MountIdentity>,
    /// Optional snapshot directory to restore from.
    pub restore: Option<PathBuf>,
}

/// Synchronous control commands handled by a running VMM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    /// Pause all vCPUs and quiesce devices synchronously.
    Pause,
    /// Resume a paused VM synchronously.
    Resume,
    /// Capture a durable sparse RAM + device + vCPU snapshot into the given directory.
    Snapshot(PathBuf),
    /// Capture an ephemeral sparse RAM + device + vCPU snapshot (for forks) without calling `fsync`.
    SnapshotEphemeral(PathBuf),
    /// Adjust the `virtio-balloon` inflation target to the given size in MiB (`0` deflates completely).
    Balloon(u32),
}

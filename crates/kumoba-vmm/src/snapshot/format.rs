//! Verus-verified snapshot manifest format and compatibility checks.

use crate::layout::MIB;
use serde::{Deserialize, Serialize};
use vstd::prelude::*;

/// Snapshot manifest filename inside a checkpoint directory.
pub const MANIFEST_NAME: &str = "manifest.json";
/// Serialized vCPU, irqchip, and virtio device state filename.
pub const VMSTATE_NAME: &str = "vmstate.json";
/// Sparse guest physical RAM image filename.
pub const MEMORY_NAME: &str = "memory.img";
/// VMM engine identifier recorded in snapshot manifests.
pub const VMM_ENGINE_ID: &str = "kumoba-vmm";

verus! {

/// Current `kumoba-vmm` snapshot format version (distinct from libkrun format 3).
pub const SNAPSHOT_FORMAT_VERSION: u32 = 4;

/// Numeric architecture code used inside Verus compatibility checks.
pub const ARCH_X86_64: u32 = 1;
/// Numeric architecture code for ARM64 KVM.
pub const ARCH_AARCH64_KVM: u32 = 2;
/// Numeric architecture code for ARM64 macOS HVF.
pub const ARCH_AARCH64_HVF: u32 = 3;

/// Core compatibility header checked before decoding `vmstate.json` or mapping
/// `memory.img`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestHeader {
    /// Snapshot format version (must equal `SNAPSHOT_FORMAT_VERSION`).
    pub format_version: u32,
    /// Host backend/architecture identifier (`ARCH_*`).
    pub arch_id: u32,
    /// Number of vCPUs.
    pub vcpus: u8,
    /// Guest RAM size in MiB.
    pub memory_mib: u32,
    /// Number of attached MMIO devices.
    pub device_count: u32,
    /// Whether ACPI `VMGenID` is enabled for this guest.
    pub has_vmgenid: bool,
    /// Actual byte size of `memory.img` on disk.
    pub memory_file_bytes: u64,
}

/// Specific reason a snapshot manifest was rejected prior to state decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatibilityError {
    /// Format version does not equal `SNAPSHOT_FORMAT_VERSION` (e.g. legacy 1/2/3).
    VersionMismatch,
    /// Saved architecture/backend does not match this host.
    ArchMismatch,
    /// vCPU count differs from destination VM configuration.
    VcpuMismatch,
    /// Guest RAM size differs from destination VM configuration.
    MemorySizeMismatch,
    /// Attached device count differs from destination VM configuration.
    DeviceLayoutMismatch,
    /// `VMGenID` capability differs from destination VM configuration.
    VmGenIdMismatch,
    /// Saved `memory.img` is truncated or oversized relative to `memory_mib * 1 MiB`.
    MemoryImageSizeMismatch,
}

/// Mathematical specification of manifest compatibility before restore.
pub open spec fn manifest_compatible_spec(saved: ManifestHeader, expected: ManifestHeader) -> bool {
    &&& saved.format_version == SNAPSHOT_FORMAT_VERSION
    &&& expected.format_version == SNAPSHOT_FORMAT_VERSION
    &&& saved.arch_id == expected.arch_id
    &&& saved.vcpus == expected.vcpus
    &&& saved.memory_mib == expected.memory_mib
    &&& saved.device_count == expected.device_count
    &&& saved.has_vmgenid == expected.has_vmgenid
    &&& saved.memory_file_bytes as int == (expected.memory_mib as int) * (MIB as int)
}

/// Validates a snapshot manifest header against the destination VM's expected
/// configuration.
///
/// Formally verified to return `Ok(())` **if and only if** `manifest_compatible_spec`
/// holds (rejecting old format versions, cross-architecture snapshots, vCPU/RAM/device
/// mismatches, and truncated RAM images before any state decoding).
///
/// # Errors
/// Returns a [`CompatibilityError`] describing the first field that differs
/// between `saved` and `expected`.
#[allow(clippy::cast_lossless)]
pub fn validate_manifest_compatibility(
    saved: ManifestHeader,
    expected: ManifestHeader,
) -> (res: Result<(), CompatibilityError>)
    ensures
        res.is_ok() <==> manifest_compatible_spec(saved, expected),
{
    if saved.format_version != SNAPSHOT_FORMAT_VERSION
        || expected.format_version != SNAPSHOT_FORMAT_VERSION
    {
        return Err(CompatibilityError::VersionMismatch);
    }
    if saved.arch_id != expected.arch_id {
        return Err(CompatibilityError::ArchMismatch);
    }
    if saved.vcpus != expected.vcpus {
        return Err(CompatibilityError::VcpuMismatch);
    }
    if saved.memory_mib != expected.memory_mib {
        return Err(CompatibilityError::MemorySizeMismatch);
    }
    if saved.device_count != expected.device_count {
        return Err(CompatibilityError::DeviceLayoutMismatch);
    }
    if saved.has_vmgenid != expected.has_vmgenid {
        return Err(CompatibilityError::VmGenIdMismatch);
    }
    let expected_bytes: u64 = (expected.memory_mib as u64) * MIB;
    if saved.memory_file_bytes != expected_bytes {
        return Err(CompatibilityError::MemoryImageSizeMismatch);
    }
    Ok(())
}

} // verus!

/// JSON-serialized snapshot manifest stored at `<snapshot_dir>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    /// Snapshot format version (`SNAPSHOT_FORMAT_VERSION`).
    pub manifest_version: u32,
    /// VMM engine name (`"kumoba-vmm"`).
    pub vmm: String,
    /// Backend/architecture ID (`ARCH_*`).
    pub arch_id: u32,
    /// Number of vCPUs.
    pub vcpus: u8,
    /// Guest RAM size in MiB.
    pub memory_mib: u32,
    /// Ordered list of Virtio device IDs attached to the MMIO bus.
    pub device_ids: Vec<u32>,
    /// Whether ACPI `VMGenID` is enabled.
    pub has_vmgenid: bool,
    /// Total RAM size in bytes recorded at capture time.
    pub memory_bytes: u64,
}

impl SnapshotManifest {
    /// Converts this JSON manifest and the actual `memory.img` file length into
    /// a Verus-verifiable [`ManifestHeader`].
    #[must_use]
    pub fn to_header(&self, actual_memory_file_bytes: u64) -> Option<ManifestHeader> {
        let device_count = u32::try_from(self.device_ids.len()).ok()?;
        Some(ManifestHeader {
            format_version: self.manifest_version,
            arch_id: self.arch_id,
            vcpus: self.vcpus,
            memory_mib: self.memory_mib,
            device_count,
            has_vmgenid: self.has_vmgenid,
            memory_file_bytes: actual_memory_file_bytes,
        })
    }

    /// Validates both the Verus-verified header and exact device-ID ordering and
    /// VMM engine tag.
    ///
    /// # Errors
    /// Returns a descriptive error string if the VMM engine, header fields,
    /// memory file length, or device-ID layout do not match `expected`.
    pub fn validate_against(
        &self,
        expected: &Self,
        actual_memory_file_bytes: u64,
    ) -> Result<(), String> {
        if self.vmm != VMM_ENGINE_ID {
            return Err(format!(
                "unsupported snapshot VMM engine {:?} (expected {VMM_ENGINE_ID:?})",
                self.vmm
            ));
        }
        let saved_hdr = self
            .to_header(actual_memory_file_bytes)
            .ok_or_else(|| "snapshot device count exceeds u32".to_string())?;
        let exp_hdr = expected
            .to_header(expected.memory_bytes)
            .ok_or_else(|| "expected device count exceeds u32".to_string())?;
        validate_manifest_compatibility(saved_hdr, exp_hdr)
            .map_err(|e| format!("snapshot incompatible: {e:?}"))?;
        if self.device_ids != expected.device_ids {
            return Err(format!(
                "snapshot device layout mismatch: saved {:?} != expected {:?}",
                self.device_ids, expected.device_ids
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_header() -> ManifestHeader {
        ManifestHeader {
            format_version: SNAPSHOT_FORMAT_VERSION,
            arch_id: ARCH_X86_64,
            vcpus: 2,
            memory_mib: 512,
            device_count: 5,
            has_vmgenid: true,
            memory_file_bytes: 512 * MIB,
        }
    }

    #[test]
    fn rejects_downgraded_versions_and_truncated_memory() {
        let exp = sample_header();
        assert_eq!(validate_manifest_compatibility(exp, exp), Ok(()));

        for old_ver in [1, 2, 3] {
            let mut old = exp;
            old.format_version = old_ver;
            assert_eq!(
                validate_manifest_compatibility(old, exp),
                Err(CompatibilityError::VersionMismatch)
            );
        }

        let mut truncated = exp;
        truncated.memory_file_bytes -= 4096;
        assert_eq!(
            validate_manifest_compatibility(truncated, exp),
            Err(CompatibilityError::MemoryImageSizeMismatch)
        );
    }
}

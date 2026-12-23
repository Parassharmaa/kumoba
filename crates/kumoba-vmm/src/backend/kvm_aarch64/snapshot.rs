//! Linux ARM64 KVM vCPU (`KVM_GET_REG_LIST`/`ONE_REG`), `VGICv3`, and continuous
//! virtual timer state capture and restore.

use crate::{
    Result, VmmError,
    backend::arm64::{
        pl011::Pl011Snapshot,
        pl031::Pl031Snapshot,
        regs::{arm64_reg_byte_size, pack_vgic_mpidr_affinity, validate_sorted_unique_reg_ids},
    },
    layout::ARM64_GIC_NR_IRQS,
    snapshot::MmioTransportSnapshot,
};
use kvm_bindings::{
    KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS as ICC, KVM_DEV_ARM_VGIC_GRP_DIST_REGS as DIST,
    KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO as LEVEL, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS as REDIST,
    KVM_REG_ARM64, KVM_REG_ARM64_SVE, KVM_REG_ARM64_SYSREG, KVM_REG_SIZE_U64, KVM_REG_SIZE_U512,
    kvm_device_attr, kvm_mp_state, kvm_vcpu_events,
};
use kvm_ioctls::{DeviceFd, VcpuFd};
use serde::{Deserialize, Serialize};
use vmm_sys_util::{ioctl::ioctl_with_mut_ptr, ioctl_iowr_nr};

/// `KVM_REG_ARM_TIMER_CNT` (`CNTVCT_EL0`) encoding (historically swapped with CVAL in KVM UAPI).
#[allow(clippy::cast_lossless)]
pub const KVM_REG_ARM64_TIMER_CNT: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM64_SYSREG as u64) | 0xdf1a;
/// `CNTPCT_EL0` encoding.
#[allow(clippy::cast_lossless)]
pub const KVM_REG_ARM64_TIMER_PCNT: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM64_SYSREG as u64) | 0xdf01;
/// `MPIDR_EL1` system register encoding.
#[allow(clippy::cast_lossless)]
pub const KVM_REG_ARM64_MPIDR_EL1: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM64_SYSREG as u64) | 0xc005;

#[allow(clippy::cast_lossless)]
const KVM_REG_ARM64_SVE_VLS: u64 =
    KVM_REG_ARM64 | (KVM_REG_ARM64_SVE as u64) | KVM_REG_SIZE_U512 | 0xffff;

ioctl_iowr_nr!(KVM_GET_REG_LIST, kvm_bindings::KVMIO, 0xb0, u64);

/// Serialized KVM state for one ARM64 vCPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Arm64KvmVcpuState {
    /// Zero-based vCPU ID.
    pub id: u8,
    /// `MPIDR_EL1` affinity value.
    pub mpidr: u64,
    /// `kvm_mp_state.mp_state`.
    pub mp_state: u32,
    /// Sorted, unique `(reg_id, bytes)` list from `KVM_GET_REG_LIST`.
    pub regs: Vec<(u64, Vec<u8>)>,
    /// Pending SError flag.
    pub serror_pending: u8,
    /// Pending SError ESR validity flag.
    pub serror_has_esr: u8,
    /// Pending SError ESR syndrome value.
    pub serror_esr: u64,
    /// External data abort pending flag.
    pub ext_dabt_pending: u8,
}

/// One `VGICv3` register `(group, attr, value)` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VgicReg {
    /// KVM device attribute group (`DIST`, `REDIST`, `ICC`, or `LEVEL`).
    pub group: u32,
    /// Group-specific attribute offset/affinity.
    pub attr: u64,
    /// Captured 32-bit or 64-bit register value.
    pub value: u64,
}

/// Complete serialized state stored in `<snapshot_dir>/vmstate.json` for ARM64 KVM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Arm64KvmVmState {
    /// Captured guest virtual counter `CNTVCT_EL0` (restored VM-wide across vCPUs).
    pub virtual_counter: u64,
    /// Per-vCPU KVM state ordered by `id`.
    pub vcpus: Vec<Arm64KvmVcpuState>,
    /// KVM `VGICv3` distributor, redistributor, ICC, and level-info state.
    pub gic: Vec<VgicReg>,
    /// PL011 UART state.
    pub pl011: Pl011Snapshot,
    /// PL031 RTC state.
    pub pl031: Pl031Snapshot,
    /// Ordered Virtio-MMIO device states.
    pub devices: Vec<MmioTransportSnapshot>,
}

/// Reads the full sorted, duplicate-free `KVM_GET_REG_LIST` for `vcpu`.
///
/// # Errors
///
/// Returns an error if the `KVM_GET_REG_LIST` ioctl fails or returns a list
/// that is missing the virtual timer counter or contains duplicates.
pub fn get_reg_list(vcpu: &VcpuFd) -> Result<Vec<u64>> {
    let mut words = vec![0u64; 513];
    loop {
        let cap = words.len() - 1;
        words[0] = u64::try_from(cap).unwrap_or(0);
        // SAFETY: `words` is `u64`-aligned with room for `cap` register IDs after header word 0.
        let rc = unsafe { ioctl_with_mut_ptr(vcpu, KVM_GET_REG_LIST(), words.as_mut_ptr()) };
        let n = usize::try_from(words[0]).unwrap_or(0);
        if rc == 0 && n <= cap {
            let mut list = words[1..1 + n].to_vec();
            list.sort_unstable();
            if !validate_sorted_unique_reg_ids(&list, KVM_REG_ARM64_TIMER_CNT) {
                return Err(VmmError::Hypervisor(
                    "KVM_GET_REG_LIST missing virtual timer counter or contains duplicates".into(),
                ));
            }
            return Ok(list);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::E2BIG) || n <= cap || n > 65_536 {
            return Err(VmmError::Hypervisor(format!("KVM_GET_REG_LIST: {err}")));
        }
        words.resize(n + 1, 0);
    }
}

/// Reads a single 64-bit `MPIDR_EL1` register from `vcpu`.
///
/// # Errors
///
/// Returns an error if `KVM_GET_ONE_REG` fails for `MPIDR_EL1`.
pub fn read_mpidr(vcpu: &VcpuFd) -> Result<u64> {
    let mut bytes = [0u8; 8];
    vcpu.get_one_reg(KVM_REG_ARM64_MPIDR_EL1, &mut bytes)
        .map_err(|e| VmmError::Hypervisor(format!("get MPIDR_EL1: {e}")))?;
    Ok(u64::from_le_bytes(bytes))
}

/// Captures complete KVM register, MP state, and exception state for one parked ARM64 vCPU.
///
/// # Errors
///
/// Returns an error if querying the register list, register values, `MPIDR_EL1`,
/// vCPU events, or MP state fails.
pub fn capture_vcpu_state(id: u8, vcpu: &VcpuFd) -> Result<Arm64KvmVcpuState> {
    let reg_ids = get_reg_list(vcpu)?;
    let mut regs = Vec::with_capacity(reg_ids.len());
    for reg_id in reg_ids {
        let len = arm64_reg_byte_size(reg_id).ok_or_else(|| {
            VmmError::Hypervisor(format!("unsupported ARM64 reg width for {reg_id:#x}"))
        })?;
        let mut data = vec![0u8; len];
        vcpu.get_one_reg(reg_id, &mut data)
            .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_ONE_REG({reg_id:#x}): {e}")))?;
        regs.push((reg_id, data));
    }
    let mpidr = read_mpidr(vcpu)?;
    let exc = vcpu
        .get_vcpu_events()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_VCPU_EVENTS: {e}")))?
        .exception;
    let mp_state = vcpu
        .get_mp_state()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_MP_STATE: {e}")))?
        .mp_state;
    Ok(Arm64KvmVcpuState {
        id,
        mpidr,
        mp_state,
        regs,
        serror_pending: exc.serror_pending,
        serror_has_esr: exc.serror_has_esr,
        serror_esr: exc.serror_esr,
        ext_dabt_pending: exc.ext_dabt_pending,
    })
}

/// Restores complete KVM register, MP state, and exception state for one parked ARM64 vCPU.
///
/// # Errors
///
/// Returns an error if the saved affinity or register list is incompatible with
/// the host vCPU or any KVM state-restore ioctl fails.
pub fn restore_vcpu_state(vcpu: &VcpuFd, state: &Arm64KvmVcpuState) -> Result<()> {
    let host_mpidr = read_mpidr(vcpu)?;
    let host_regs = get_reg_list(vcpu)?;
    let saved_ids: Vec<u64> = state.regs.iter().map(|&(id, _)| id).collect();
    if host_mpidr != state.mpidr
        || !validate_sorted_unique_reg_ids(&saved_ids, KVM_REG_ARM64_TIMER_CNT)
        || saved_ids != host_regs
    {
        return Err(VmmError::InvalidConfig(
            "incompatible ARM64 vCPU affinity or KVM register list".into(),
        ));
    }
    for (reg_id, value) in &state.regs {
        let expected_len = arm64_reg_byte_size(*reg_id).ok_or_else(|| {
            VmmError::InvalidConfig(format!("invalid ARM64 register size for {reg_id:#x}"))
        })?;
        if value.len() != expected_len {
            return Err(VmmError::InvalidConfig(format!(
                "ARM64 reg {reg_id:#x} length {} != expected {expected_len}",
                value.len()
            )));
        }
        if *reg_id == KVM_REG_ARM64_TIMER_CNT || *reg_id == KVM_REG_ARM64_TIMER_PCNT {
            continue;
        }
        if *reg_id == KVM_REG_ARM64_SVE_VLS {
            let mut cur = vec![0u8; value.len()];
            vcpu.get_one_reg(*reg_id, &mut cur)
                .map_err(|e| VmmError::Hypervisor(format!("get SVE_VLS: {e}")))?;
            if cur != *value {
                return Err(VmmError::InvalidConfig(
                    "incompatible SVE vector lengths".into(),
                ));
            }
            continue;
        }
        vcpu.set_one_reg(*reg_id, value)
            .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_ONE_REG({reg_id:#x}): {e}")))?;
    }
    let mut events = kvm_vcpu_events::default();
    events.exception.serror_pending = state.serror_pending;
    events.exception.serror_has_esr = state.serror_has_esr;
    events.exception.serror_esr = state.serror_esr;
    events.exception.ext_dabt_pending = state.ext_dabt_pending;
    vcpu.set_vcpu_events(&events)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_VCPU_EVENTS: {e}")))?;
    vcpu.set_mp_state(kvm_mp_state {
        mp_state: state.mp_state,
    })
    .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_MP_STATE: {e}")))?;
    Ok(())
}

/// Writes the VM-wide virtual counter (`CNTVCT_EL0`) onto `vcpu0` so uptime
/// remains continuous without advancing across hibernation.
///
/// # Errors
///
/// Returns an error if `KVM_SET_ONE_REG` fails for `CNTVCT_EL0`.
pub fn restore_virtual_counter(vcpu0: &VcpuFd, virtual_counter: u64) -> Result<()> {
    vcpu0
        .set_one_reg(KVM_REG_ARM64_TIMER_CNT, &virtual_counter.to_le_bytes())
        .map_err(|e| VmmError::Hypervisor(format!("restore CNTVCT_EL0: {e}")))?;
    Ok(())
}

fn read_vgic_attr(gic: &DeviceFd, group: u32, attr: u64) -> Result<u64> {
    let mut value = 0u64;
    let mut dev_attr = kvm_device_attr {
        group,
        attr,
        addr: std::ptr::addr_of_mut!(value) as u64,
        flags: 0,
    };
    // SAFETY: `value` is aligned writable 8-byte storage for u32/u64 KVM VGIC attributes.
    unsafe { gic.get_device_attr(&mut dev_attr) }
        .map_err(|e| VmmError::Hypervisor(format!("get VGIC ({group}, {attr:#x}): {e}")))?;
    Ok(value)
}

fn write_vgic_attr(gic: &DeviceFd, group: u32, attr: u64, value: u64) -> Result<()> {
    let dev_attr = kvm_device_attr {
        group,
        attr,
        addr: std::ptr::addr_of!(value) as u64,
        flags: 0,
    };
    gic.set_device_attr(&dev_attr)
        .map_err(|e| VmmError::Hypervisor(format!("set VGIC ({group}, {attr:#x}): {e}")))
}

fn vgic_register_layout(gic: &DeviceFd, mpidrs: &[u64]) -> Result<Vec<(u32, u64)>> {
    let nr = u64::from(ARM64_GIC_NR_IRQS);
    let mut layout = vec![(DIST, 8u64), (DIST, 0x10u64)];
    for (base, bits) in [
        (0x80u64, 1u64),
        (0xc00, 2),
        (0x6000, 64),
        (0x400, 8),
        (0x300, 1),
        (0x200, 1),
        (0x100, 1),
    ] {
        let start = base + 32 * bits / 8;
        let end = base + nr * bits / 8;
        for off in (start..end).step_by(4) {
            layout.push((DIST, off));
        }
    }
    for irq in (32..nr).step_by(32) {
        layout.push((LEVEL, irq));
    }
    for &mpidr in mpidrs {
        let a = pack_vgic_mpidr_affinity(mpidr);
        for off in [
            0x10u64, 0x14, 0x70, 0x74, 0x78, 0x7c, 0, 0x1_0080, 0x1_0c00, 0x1_0c04, 0x1_0300,
            0x1_0200, 0x1_0100,
        ] {
            layout.push((REDIST, a | off));
        }
        for off in (0x1_0400u64..0x1_0420).step_by(4) {
            layout.push((REDIST, a | off));
        }
        layout.push((LEVEL, a));

        let ctl = read_vgic_attr(gic, ICC, a | 0xc664)?;
        let priority_bits = ((ctl >> 8) & 7) + 1;
        if !(5..=7).contains(&priority_bits) {
            return Err(VmmError::Hypervisor(format!(
                "unsupported GICv3 ICC priority width: {priority_bits}"
            )));
        }
        for id in [0xc665u64, 0xc664, 0xc230, 0xc643, 0xc663] {
            layout.push((ICC, a | id));
        }
        let ap_count = 1u64 << (priority_bits - 5);
        for n in 0..ap_count {
            layout.push((ICC, a | 0xc644 | n));
            layout.push((ICC, a | 0xc648 | n));
        }
        layout.push((ICC, a | 0xc666));
        layout.push((ICC, a | 0xc667));
    }
    layout.push((DIST, 0));
    Ok(layout)
}

/// Captures complete KVM `VGICv3` distributor, redistributor, ICC, and level-info state.
///
/// # Errors
///
/// Returns an error if reading any `VGICv3` device attribute fails or the ICC
/// priority width is unsupported.
pub fn capture_vgic_state(gic: &DeviceFd, mpidrs: &[u64]) -> Result<Vec<VgicReg>> {
    let layout = vgic_register_layout(gic, mpidrs)?;
    let mut out = Vec::with_capacity(layout.len());
    for (group, attr) in layout {
        let value = read_vgic_attr(gic, group, attr)?;
        out.push(VgicReg { group, attr, value });
    }
    Ok(out)
}

/// Validates and restores KVM `VGICv3` state using the destination VM's trusted
/// register layout (never trusting arbitrary snapshot attribute IDs).
///
/// # Errors
///
/// Returns an error if the saved register list does not match the destination
/// `VGICv3` layout or writing any device attribute fails.
pub fn restore_vgic_state(gic: &DeviceFd, mpidrs: &[u64], saved: &[VgicReg]) -> Result<()> {
    let expected = vgic_register_layout(gic, mpidrs)?;
    if saved.len() != expected.len() {
        return Err(VmmError::InvalidConfig(format!(
            "VGICv3 snapshot register count {} != expected {}",
            saved.len(),
            expected.len()
        )));
    }
    for (reg, &(exp_group, exp_attr)) in saved.iter().zip(expected.iter()) {
        if reg.group != exp_group || reg.attr != exp_attr {
            return Err(VmmError::InvalidConfig(format!(
                "VGICv3 snapshot register ({}, {:#x}) != expected ({exp_group}, {exp_attr:#x})",
                reg.group, reg.attr
            )));
        }
        write_vgic_attr(gic, exp_group, exp_attr, reg.value)?;
    }
    Ok(())
}

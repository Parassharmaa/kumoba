//! Linux `x86_64` KVM VM-wide and per-vCPU state capture and restore.

use crate::{
    Result, VmmError,
    snapshot::{MmioTransportSnapshot, SerialSnapshot},
};
use kvm_bindings::{
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, Msrs, Xsave, kvm_clock_data,
    kvm_debugregs, kvm_irqchip, kvm_lapic_state, kvm_mp_state, kvm_msr_entry, kvm_pit_state2,
    kvm_regs, kvm_sregs, kvm_vcpu_events, kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::{Cap, Kvm, VcpuFd, VmFd};
use serde::{Deserialize, Serialize};
use std::mem::{size_of, zeroed};

const MSR_IA32_TSC: u32 = 0x10;
const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;

/// Serialized KVM state for one `x86_64` vCPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X86VcpuState {
    /// Zero-based vCPU identifier.
    pub id: u8,
    /// Raw bytes of `kvm_regs`.
    pub regs: Vec<u8>,
    /// Raw bytes of `kvm_sregs`.
    pub sregs: Vec<u8>,
    /// Raw bytes of `kvm_xsave` / `XSAVE2` buffer.
    pub xsave: Vec<u8>,
    /// Raw bytes of `kvm_xcrs`.
    pub xcrs: Vec<u8>,
    /// Raw bytes of `kvm_debugregs`.
    pub debug_regs: Vec<u8>,
    /// Raw bytes of `kvm_lapic_state`.
    pub lapic: Vec<u8>,
    /// Raw bytes of `kvm_mp_state`.
    pub mp_state: Vec<u8>,
    /// Raw bytes of `kvm_vcpu_events`.
    pub vcpu_events: Vec<u8>,
    /// Readable `(index, value)` MSR pairs.
    pub msrs: Vec<(u32, u64)>,
}

/// Serialized VM-wide KVM state (PIC master/slave, IOAPIC, PIT2, KVM clock).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X86VmWideState {
    /// Master 8259 PIC state (`kvm_irqchip`).
    pub pic_master: Vec<u8>,
    /// Slave 8259 PIC state (`kvm_irqchip`).
    pub pic_slave: Vec<u8>,
    /// IOAPIC state (`kvm_irqchip`).
    pub ioapic: Vec<u8>,
    /// PIT2 timer state (`kvm_pit_state2`).
    pub pit2: Vec<u8>,
    /// KVM clock state (`kvm_clock_data`).
    pub clock: Vec<u8>,
}

/// Complete serialized state stored in `<snapshot_dir>/vmstate.json` for `x86_64`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X86VmState {
    /// VM-wide KVM irqchip, PIT2, and clock state.
    pub vm_wide: X86VmWideState,
    /// Per-vCPU state ordered by `vcpu.id`.
    pub vcpus: Vec<X86VcpuState>,
    /// COM1 serial registers.
    pub serial: SerialSnapshot,
    /// Ordered Virtio-MMIO device states matching the bus slot order.
    pub devices: Vec<MmioTransportSnapshot>,
}

fn pod_to_bytes<T: Copy>(value: &T) -> Vec<u8> {
    let len = size_of::<T>();
    let ptr = std::ptr::from_ref(value).cast::<u8>();
    // SAFETY: `T` is a plain-old-data C struct (`Copy`) valid for `len` bytes.
    unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
}

fn bytes_to_pod<T: Copy>(bytes: &[u8], label: &str) -> Result<T> {
    let expected = size_of::<T>();
    if bytes.len() != expected {
        return Err(VmmError::InvalidConfig(format!(
            "snapshot {label} byte length {} != expected {expected}",
            bytes.len()
        )));
    }
    // SAFETY: `T` is a `#[repr(C)]` plain-old-data KVM struct; copying `expected`
    // bytes into a zeroed `T` produces a valid value.
    unsafe {
        let mut out: T = zeroed();
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            std::ptr::from_mut(&mut out).cast::<u8>(),
            expected,
        );
        Ok(out)
    }
}

fn xsave_size(vm: &VmFd) -> usize {
    let ext = vm.check_extension_int(Cap::Xsave2);
    if ext > 0 {
        usize::try_from(ext)
            .unwrap_or(size_of::<kvm_xsave>())
            .max(size_of::<kvm_xsave>())
    } else {
        size_of::<kvm_xsave>()
    }
}

fn allocate_xsave_wrapper(total_bytes: usize) -> Result<Xsave> {
    let extra_u32s = total_bytes
        .saturating_sub(size_of::<kvm_xsave>())
        .div_ceil(4);
    Xsave::new(extra_u32s).map_err(|e| VmmError::Hypervisor(format!("alloc Xsave: {e:?}")))
}

fn save_xsave(vm: &VmFd, vcpu: &VcpuFd) -> Result<Vec<u8>> {
    let size = xsave_size(vm);
    if size <= size_of::<kvm_xsave>() {
        let xsave = vcpu
            .get_xsave()
            .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_XSAVE: {e}")))?;
        return Ok(pod_to_bytes(&xsave.region));
    }
    let mut xsave = allocate_xsave_wrapper(size)?;
    // SAFETY: `xsave` was allocated with `size >= KVM_CAP_XSAVE2` bytes.
    unsafe { vcpu.get_xsave2(&mut xsave) }
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_XSAVE2: {e}")))?;
    let mut bytes = pod_to_bytes(&xsave.as_fam_struct_ref().xsave.region);
    for &word in xsave.as_slice() {
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
    bytes.truncate(size);
    Ok(bytes)
}

fn load_xsave(vm: &VmFd, vcpu: &VcpuFd, bytes: &[u8]) -> Result<()> {
    let base_len = size_of::<[u32; 1024]>();
    if bytes.len() == base_len {
        let region: [u32; 1024] = bytes_to_pod(bytes, "xsave")?;
        let xsave = kvm_xsave {
            region,
            ..Default::default()
        };
        // SAFETY: `xsave` is a valid `kvm_xsave` struct restored from snapshot.
        unsafe { vcpu.set_xsave(&xsave) }
            .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_XSAVE: {e}")))?;
        return Ok(());
    }
    let host_size = xsave_size(vm);
    if bytes.len() < base_len || bytes.len() > host_size || !bytes.len().is_multiple_of(4) {
        return Err(VmmError::InvalidConfig(format!(
            "snapshot xsave size {} incompatible with host xsave size {host_size}",
            bytes.len()
        )));
    }
    let mut xsave = allocate_xsave_wrapper(host_size)?;
    let region: [u32; 1024] = bytes_to_pod(&bytes[..base_len], "xsave base")?;
    // SAFETY: `region` has identical layout and does not change the FAM length.
    unsafe {
        xsave.as_mut_fam_struct().xsave.region = region;
    }
    let tail_words = xsave.as_mut_slice();
    for (dst, chunk) in tail_words
        .iter_mut()
        .zip(bytes[base_len..].as_chunks::<4>().0)
    {
        *dst = u32::from_ne_bytes(*chunk);
    }
    // SAFETY: `xsave` matches `KVM_CAP_XSAVE2` size and contains validated bytes.
    unsafe { vcpu.set_xsave2(&xsave) }
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_XSAVE2: {e}")))?;
    Ok(())
}

fn read_all_readable_msrs(kvm: &Kvm, vcpu: &VcpuFd) -> Result<Vec<(u32, u64)>> {
    let msr_list = kvm
        .get_msr_index_list()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_MSR_INDEX_LIST: {e}")))?;
    let mut entries: Vec<kvm_msr_entry> = msr_list
        .as_slice()
        .iter()
        .map(|&index| kvm_msr_entry {
            index,
            ..Default::default()
        })
        .collect();
    loop {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let mut msrs = Msrs::from_entries(&entries)
            .map_err(|e| VmmError::Hypervisor(format!("build Msrs: {e:?}")))?;
        let read = vcpu
            .get_msrs(&mut msrs)
            .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_MSRS: {e}")))?;
        if read == entries.len() {
            return Ok(msrs
                .as_slice()
                .iter()
                .map(|entry| (entry.index, entry.data))
                .collect());
        }
        entries.remove(read);
    }
}

/// Captures complete state for one paused `x86_64` vCPU.
///
/// # Errors
/// Returns [`VmmError::Hypervisor`] if any KVM state-capture ioctl fails.
pub fn capture_vcpu_state(kvm: &Kvm, vm: &VmFd, id: u8, vcpu: &VcpuFd) -> Result<X86VcpuState> {
    let regs = vcpu
        .get_regs()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_REGS: {e}")))?;
    let sregs = vcpu
        .get_sregs()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_SREGS: {e}")))?;
    let xsave = save_xsave(vm, vcpu)?;
    let xcrs = vcpu
        .get_xcrs()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_XCRS: {e}")))?;
    let debug_regs = vcpu
        .get_debug_regs()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_DEBUGREGS: {e}")))?;
    let lapic = vcpu
        .get_lapic()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_LAPIC: {e}")))?;
    let mp_state = vcpu
        .get_mp_state()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_MP_STATE: {e}")))?;
    let vcpu_events = vcpu
        .get_vcpu_events()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_VCPU_EVENTS: {e}")))?;
    let msrs = read_all_readable_msrs(kvm, vcpu)?;

    Ok(X86VcpuState {
        id,
        regs: pod_to_bytes(&regs),
        sregs: pod_to_bytes(&sregs),
        xsave,
        xcrs: pod_to_bytes(&xcrs),
        debug_regs: pod_to_bytes(&debug_regs),
        lapic: pod_to_bytes(&lapic),
        mp_state: pod_to_bytes(&mp_state),
        vcpu_events: pod_to_bytes(&vcpu_events),
        msrs,
    })
}

/// Restores complete KVM state for one parked `x86_64` vCPU (must be called
/// after `set_cpuid2`).
///
/// # Errors
/// Returns [`VmmError::InvalidConfig`] if saved register blobs or MSRs are
/// invalid or rejected, or [`VmmError::Hypervisor`] if a KVM ioctl fails.
pub fn restore_vcpu_state(vm: &VmFd, vcpu: &VcpuFd, state: &X86VcpuState) -> Result<()> {
    let mp_state: kvm_mp_state = bytes_to_pod(&state.mp_state, "mp_state")?;
    let regs: kvm_regs = bytes_to_pod(&state.regs, "regs")?;
    let sregs: kvm_sregs = bytes_to_pod(&state.sregs, "sregs")?;
    let xcrs: kvm_xcrs = bytes_to_pod(&state.xcrs, "xcrs")?;
    let debug_regs: kvm_debugregs = bytes_to_pod(&state.debug_regs, "debug_regs")?;
    let lapic: kvm_lapic_state = bytes_to_pod(&state.lapic, "lapic")?;
    let vcpu_events: kvm_vcpu_events = bytes_to_pod(&state.vcpu_events, "vcpu_events")?;

    vcpu.set_mp_state(mp_state)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_MP_STATE: {e}")))?;
    vcpu.set_regs(&regs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_REGS: {e}")))?;
    vcpu.set_sregs(&sregs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_SREGS: {e}")))?;
    load_xsave(vm, vcpu, &state.xsave)?;
    vcpu.set_xcrs(&xcrs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_XCRS: {e}")))?;
    vcpu.set_debug_regs(&debug_regs)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_DEBUGREGS: {e}")))?;
    vcpu.set_lapic(&lapic)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_LAPIC: {e}")))?;

    // Apply all MSRs except `MSR_IA32_TSC_DEADLINE` first, then apply the
    // deadline MSR last (after `LAPIC` and `MSR_IA32_TSC` are loaded).
    let tsc = state
        .msrs
        .iter()
        .find(|&&(index, _)| index == MSR_IA32_TSC)
        .map(|&(_, data)| data);
    let mut first = Vec::with_capacity(state.msrs.len());
    let mut deferred = Vec::new();
    for &(index, mut data) in &state.msrs {
        if index == MSR_IA32_TSC_DEADLINE {
            if data == 0
                && let Some(tsc_val) = tsc
            {
                data = tsc_val;
            }
            deferred.push(kvm_msr_entry {
                index,
                data,
                ..Default::default()
            });
        } else {
            first.push(kvm_msr_entry {
                index,
                data,
                ..Default::default()
            });
        }
    }
    for batch in [first, deferred] {
        if batch.is_empty() {
            continue;
        }
        let msrs = Msrs::from_entries(&batch)
            .map_err(|e| VmmError::Hypervisor(format!("build restore Msrs: {e:?}")))?;
        let set = vcpu
            .set_msrs(&msrs)
            .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_MSRS: {e}")))?;
        if set != batch.len() {
            return Err(VmmError::InvalidConfig(format!(
                "KVM rejected MSR {:#x} during restore (set {set} of {})",
                batch[set].index,
                batch.len()
            )));
        }
    }

    vcpu.set_vcpu_events(&vcpu_events)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_VCPU_EVENTS: {e}")))?;
    Ok(())
}

fn get_irqchip(vm: &VmFd, chip_id: u32) -> Result<Vec<u8>> {
    let mut chip = kvm_irqchip {
        chip_id,
        ..Default::default()
    };
    vm.get_irqchip(&mut chip)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_IRQCHIP({chip_id}): {e}")))?;
    Ok(pod_to_bytes(&chip))
}

fn set_irqchip(vm: &VmFd, bytes: &[u8], expected_chip_id: u32) -> Result<()> {
    let chip: kvm_irqchip = bytes_to_pod(bytes, "irqchip")?;
    if chip.chip_id != expected_chip_id {
        return Err(VmmError::InvalidConfig(format!(
            "snapshot irqchip id {} != expected {expected_chip_id}",
            chip.chip_id
        )));
    }
    vm.set_irqchip(&chip)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_IRQCHIP({expected_chip_id}): {e}")))?;
    Ok(())
}

/// Captures VM-wide KVM state (PIC master/slave, IOAPIC, PIT2, KVM clock).
///
/// # Errors
/// Returns [`VmmError::Hypervisor`] if any KVM irqchip, PIT2, or clock ioctl fails.
pub fn capture_vm_wide_state(vm: &VmFd) -> Result<X86VmWideState> {
    let pic_master = get_irqchip(vm, KVM_IRQCHIP_PIC_MASTER)?;
    let pic_slave = get_irqchip(vm, KVM_IRQCHIP_PIC_SLAVE)?;
    let ioapic = get_irqchip(vm, KVM_IRQCHIP_IOAPIC)?;
    let pit2 = vm
        .get_pit2()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_PIT2: {e}")))?;
    let clock = vm
        .get_clock()
        .map_err(|e| VmmError::Hypervisor(format!("KVM_GET_CLOCK: {e}")))?;
    Ok(X86VmWideState {
        pic_master,
        pic_slave,
        ioapic,
        pit2: pod_to_bytes(&pit2),
        clock: pod_to_bytes(&clock),
    })
}

/// Restores VM-wide KVM state (PIC master/slave, IOAPIC, PIT2, KVM clock).
///
/// # Errors
/// Returns [`VmmError::InvalidConfig`] if serialized blob sizes or irqchip IDs
/// are invalid, or [`VmmError::Hypervisor`] if a KVM ioctl fails.
pub fn restore_vm_wide_state(vm: &VmFd, state: &X86VmWideState) -> Result<()> {
    set_irqchip(vm, &state.pic_master, KVM_IRQCHIP_PIC_MASTER)?;
    set_irqchip(vm, &state.pic_slave, KVM_IRQCHIP_PIC_SLAVE)?;
    set_irqchip(vm, &state.ioapic, KVM_IRQCHIP_IOAPIC)?;
    let pit2: kvm_pit_state2 = bytes_to_pod(&state.pit2, "pit2")?;
    vm.set_pit2(&pit2)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_PIT2: {e}")))?;
    let mut clock: kvm_clock_data = bytes_to_pod(&state.clock, "clock")?;
    // KVM rejects nonzero clock flags on `KVM_SET_CLOCK`.
    clock.flags = 0;
    vm.set_clock(&clock)
        .map_err(|e| VmmError::Hypervisor(format!("KVM_SET_CLOCK: {e}")))?;
    Ok(())
}

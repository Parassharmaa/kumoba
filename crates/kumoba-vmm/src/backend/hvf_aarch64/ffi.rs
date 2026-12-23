//! Raw FFI bindings to Apple `Hypervisor.framework` (`aarch64-apple-darwin`)
//! including our C SIMD Q0–Q31 pointer-ABI shim and macOS 15+ kernel `GICv3` APIs.

#![allow(non_camel_case_types)]

use crate::{Result, VmmError};
use libloading::{Library, Symbol};
use std::ffi::c_void;

pub type hv_return_t = i32;
pub type hv_vcpu_t = u64;
pub type hv_ipa_t = u64;
pub type hv_memory_flags_t = u64;
pub type hv_reg_t = u32;
pub type hv_sys_reg_t = u16;
pub type hv_gic_config_t = *mut c_void;
pub type hv_gic_state_t = *mut c_void;
pub type hv_gic_icc_reg_t = u16;

pub const HV_SUCCESS: hv_return_t = 0;

pub const HV_MEMORY_READ: hv_memory_flags_t = 1 << 0;
pub const HV_MEMORY_WRITE: hv_memory_flags_t = 1 << 1;
pub const HV_MEMORY_EXEC: hv_memory_flags_t = 1 << 2;

pub const HV_EXIT_REASON_CANCELED: u32 = 0;
pub const HV_EXIT_REASON_EXCEPTION: u32 = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: u32 = 2;

pub const HV_REG_X0: hv_reg_t = 0;
pub const HV_REG_PC: hv_reg_t = 31;
pub const HV_REG_FPCR: hv_reg_t = 32;
pub const HV_REG_FPSR: hv_reg_t = 33;
pub const HV_REG_CPSR: hv_reg_t = 34;

/// `MPIDR_EL1` encoding (`HV_SYS_REG_MPIDR_EL1` in `hv_vcpu_types.h`).
pub const HV_SYS_REG_MPIDR_EL1: hv_sys_reg_t = 0xc005;

/// Saved ARM64 system registers captured and restored across HVF snapshots.
pub const SAVED_SYS_REGS: &[hv_sys_reg_t] = &[
    0x8012, // MDSCR_EL1
    0xc080, // SCTLR_EL1
    0xc082, // CPACR_EL1
    0xc100, // TTBR0_EL1
    0xc101, // TTBR1_EL1
    0xc102, // TCR_EL1
    // Pointer-authentication keys. Return addresses saved in guest RAM are signed
    // with these, so a guest restored without them faults on its next return.
    0xc108, // APIAKEYLO_EL1
    0xc109, // APIAKEYHI_EL1
    0xc10a, // APIBKEYLO_EL1
    0xc10b, // APIBKEYHI_EL1
    0xc110, // APDAKEYLO_EL1
    0xc111, // APDAKEYHI_EL1
    0xc112, // APDBKEYLO_EL1
    0xc113, // APDBKEYHI_EL1
    0xc118, // APGAKEYLO_EL1
    0xc119, // APGAKEYHI_EL1
    0xc200, // SPSR_EL1
    0xc201, // ELR_EL1
    0xc208, // SP_EL0
    0xe208, // SP_EL1
    0xc288, // AFSR0_EL1
    0xc289, // AFSR1_EL1
    0xc290, // ESR_EL1
    0xc300, // FAR_EL1
    0xc3a0, // PAR_EL1
    0xc510, // MAIR_EL1
    0xc518, // AMAIR_EL1
    0xc600, // VBAR_EL1
    0xc681, // CONTEXTIDR_EL1
    0xc684, // TPIDR_EL1
    0xc708, // CNTKCTL_EL1
    0xde82, // TPIDR_EL0
    0xde83, // TPIDRRO_EL0
    0xdf19, // CNTV_CTL_EL0
    0xdf1a, // CNTV_CVAL_EL0
];

/// Saved macOS 15+ kernel `GICv3` ICC CPU-interface registers per vCPU.
pub const SAVED_ICC_REGS: &[hv_gic_icc_reg_t] = &[
    0xc665, // ICC_SRE_EL1
    0xc664, // ICC_CTLR_EL1
    0xc230, // ICC_PMR_EL1
    0xc643, // ICC_BPR0_EL1
    0xc663, // ICC_BPR1_EL1
    0xc666, // ICC_IGRPEN0_EL1
    0xc667, // ICC_IGRPEN1_EL1
    0xc644, // ICC_AP0R0_EL1
    0xc648, // ICC_AP1R0_EL1
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct hv_vcpu_exit_exception_t {
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct hv_vcpu_exit_t {
    pub reason: u32,
    pub _pad: u32,
    pub exception: hv_vcpu_exit_exception_t,
}

unsafe extern "C" {
    pub fn hv_vm_create(config: *mut c_void) -> hv_return_t;
    pub fn hv_vm_destroy() -> hv_return_t;
    pub fn hv_vm_map(
        addr: *mut c_void,
        ipa: hv_ipa_t,
        size: usize,
        flags: hv_memory_flags_t,
    ) -> hv_return_t;
    pub fn hv_vcpu_create(
        vcpu: *mut hv_vcpu_t,
        exit: *mut *mut hv_vcpu_exit_t,
        config: *mut c_void,
    ) -> hv_return_t;
    pub fn hv_vcpu_destroy(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpu_run(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpus_exit(vcpus: *const hv_vcpu_t, vcpu_count: u32) -> hv_return_t;
    pub fn hv_vcpu_get_reg(vcpu: hv_vcpu_t, reg: hv_reg_t, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_reg(vcpu: hv_vcpu_t, reg: hv_reg_t, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_sys_reg(vcpu: hv_vcpu_t, reg: hv_sys_reg_t, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_sys_reg(vcpu: hv_vcpu_t, reg: hv_sys_reg_t, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_vtimer_offset(vcpu: hv_vcpu_t, vtimer_offset: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_offset(vcpu: hv_vcpu_t, vtimer_offset: u64) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_mask(vcpu: hv_vcpu_t, vtimer_is_masked: bool) -> hv_return_t;
    pub fn os_release(object: *mut c_void);
    pub fn mach_absolute_time() -> u64;

    // C SIMD pointer-ABI shim compiled by build.rs (`simd.c`).
    pub fn kumoba_hvf_get_q(cpu: hv_vcpu_t, reg: u32, bytes: *mut u8) -> hv_return_t;
    pub fn kumoba_hvf_set_q(cpu: hv_vcpu_t, reg: u32, bytes: *const u8) -> hv_return_t;
}

/// Dynamically resolved macOS 15+ kernel `GICv3` functions from `Hypervisor.framework`.
pub struct HvfGicApi {
    _lib: Library,
    create_config: unsafe extern "C" fn() -> hv_gic_config_t,
    set_dist_base: unsafe extern "C" fn(hv_gic_config_t, hv_ipa_t) -> hv_return_t,
    set_redist_base: unsafe extern "C" fn(hv_gic_config_t, hv_ipa_t) -> hv_return_t,
    create_gic: unsafe extern "C" fn(hv_gic_config_t) -> hv_return_t,
    set_spi: unsafe extern "C" fn(u32, bool) -> hv_return_t,
    state_create: unsafe extern "C" fn() -> hv_gic_state_t,
    state_get_size: unsafe extern "C" fn(hv_gic_state_t, *mut usize) -> hv_return_t,
    state_get_data: unsafe extern "C" fn(hv_gic_state_t, *mut c_void) -> hv_return_t,
    set_state: unsafe extern "C" fn(*const c_void, usize) -> hv_return_t,
    get_icc_reg: unsafe extern "C" fn(hv_vcpu_t, hv_gic_icc_reg_t, *mut u64) -> hv_return_t,
    set_icc_reg: unsafe extern "C" fn(hv_vcpu_t, hv_gic_icc_reg_t, u64) -> hv_return_t,
}

impl HvfGicApi {
    /// Loads the macOS 15+ HVF `GICv3` symbols from the system `Hypervisor.framework`.
    ///
    /// # Errors
    ///
    /// Returns an error if `Hypervisor.framework` cannot be opened or any required
    /// `GICv3` symbol is missing.
    pub fn load() -> Result<Self> {
        let path = "/System/Library/Frameworks/Hypervisor.framework/Hypervisor";
        // SAFETY: Loads the system Apple Hypervisor framework and resolves documented GICv3 C symbols.
        unsafe {
            let lib = Library::new(path)?;
            let create_config: Symbol<'_, unsafe extern "C" fn() -> hv_gic_config_t> =
                lib.get(b"hv_gic_config_create")?;
            let set_dist_base: Symbol<
                '_,
                unsafe extern "C" fn(hv_gic_config_t, hv_ipa_t) -> hv_return_t,
            > = lib.get(b"hv_gic_config_set_distributor_base")?;
            let set_redist_base: Symbol<
                '_,
                unsafe extern "C" fn(hv_gic_config_t, hv_ipa_t) -> hv_return_t,
            > = lib.get(b"hv_gic_config_set_redistributor_base")?;
            let create_gic: Symbol<'_, unsafe extern "C" fn(hv_gic_config_t) -> hv_return_t> =
                lib.get(b"hv_gic_create")?;
            let set_spi: Symbol<'_, unsafe extern "C" fn(u32, bool) -> hv_return_t> =
                lib.get(b"hv_gic_set_spi")?;
            let state_create: Symbol<'_, unsafe extern "C" fn() -> hv_gic_state_t> =
                lib.get(b"hv_gic_state_create")?;
            let state_get_size: Symbol<
                '_,
                unsafe extern "C" fn(hv_gic_state_t, *mut usize) -> hv_return_t,
            > = lib.get(b"hv_gic_state_get_size")?;
            let state_get_data: Symbol<
                '_,
                unsafe extern "C" fn(hv_gic_state_t, *mut c_void) -> hv_return_t,
            > = lib.get(b"hv_gic_state_get_data")?;
            let set_state: Symbol<'_, unsafe extern "C" fn(*const c_void, usize) -> hv_return_t> =
                lib.get(b"hv_gic_set_state")?;
            let get_icc_reg: Symbol<
                '_,
                unsafe extern "C" fn(hv_vcpu_t, hv_gic_icc_reg_t, *mut u64) -> hv_return_t,
            > = lib.get(b"hv_gic_get_icc_reg")?;
            let set_icc_reg: Symbol<
                '_,
                unsafe extern "C" fn(hv_vcpu_t, hv_gic_icc_reg_t, u64) -> hv_return_t,
            > = lib.get(b"hv_gic_set_icc_reg")?;

            let api = Self {
                create_config: *create_config,
                set_dist_base: *set_dist_base,
                set_redist_base: *set_redist_base,
                create_gic: *create_gic,
                set_spi: *set_spi,
                state_create: *state_create,
                state_get_size: *state_get_size,
                state_get_data: *state_get_data,
                set_state: *set_state,
                get_icc_reg: *get_icc_reg,
                set_icc_reg: *set_icc_reg,
                _lib: lib,
            };
            Ok(api)
        }
    }

    /// Creates and configures the in-kernel `GICv3` distributor and redistributor.
    ///
    /// # Errors
    ///
    /// Returns an error if HVF fails to allocate the config object or initialize the GIC.
    pub fn create(&self, dist_base: u64, redist_base: u64) -> Result<()> {
        // SAFETY: Creates and releases an HVF GIC config object around `hv_gic_create`.
        unsafe {
            let cfg = (self.create_config)();
            if cfg.is_null() {
                return Err(VmmError::Hypervisor(
                    "hv_gic_config_create returned null".into(),
                ));
            }
            let r1 = (self.set_dist_base)(cfg, dist_base);
            let r2 = (self.set_redist_base)(cfg, redist_base);
            let r3 = if r1 == HV_SUCCESS && r2 == HV_SUCCESS {
                (self.create_gic)(cfg)
            } else {
                r1.min(r2)
            };
            os_release(cfg);
            hv_check("hv_gic_create", r3)
        }
    }

    /// Pulses the given SPI line high then low in the in-kernel GIC.
    ///
    /// # Errors
    ///
    /// Returns an error if `hv_gic_set_spi` reports a non-success return code.
    pub fn pulse_spi(&self, spi: u32) -> Result<()> {
        let intid = spi + 32;
        // SAFETY: Valid SPI INTID `>= 32` passed to `hv_gic_set_spi`.
        unsafe {
            hv_check("hv_gic_set_spi(true)", (self.set_spi)(intid, true))?;
            hv_check("hv_gic_set_spi(false)", (self.set_spi)(intid, false))
        }
    }

    /// Captures the opaque in-kernel GIC state blob.
    ///
    /// # Errors
    ///
    /// Returns an error if HVF fails to allocate or serialize the GIC state.
    pub fn save_state(&self) -> Result<Vec<u8>> {
        // SAFETY: Allocates, queries, reads, and releases an opaque HVF GIC state blob.
        unsafe {
            let state = (self.state_create)();
            if state.is_null() {
                return Err(VmmError::Hypervisor(
                    "hv_gic_state_create returned null".into(),
                ));
            }
            let mut size: usize = 0;
            let rc1 = (self.state_get_size)(state, &raw mut size);
            let mut buf = vec![0u8; size];
            let rc2 = if rc1 == HV_SUCCESS {
                (self.state_get_data)(state, buf.as_mut_ptr().cast::<c_void>())
            } else {
                rc1
            };
            os_release(state);
            hv_check("hv_gic_state_get_data", rc2)?;
            Ok(buf)
        }
    }

    /// Restores GIC state. All vCPUs must exist with their affinity, created in the
    /// same order as in the saved VM, and none may have run.
    ///
    /// # Errors
    ///
    /// Returns an error if `hv_gic_set_state` rejects the serialized state blob.
    pub fn restore_state(&self, blob: &[u8]) -> Result<()> {
        // SAFETY: Passes validated snapshot GIC blob to `hv_gic_set_state`.
        unsafe {
            hv_check(
                "hv_gic_set_state",
                (self.set_state)(blob.as_ptr().cast::<c_void>(), blob.len()),
            )
        }
    }

    /// Reads all saved GIC ICC CPU-interface registers for `vcpu`.
    ///
    /// # Errors
    ///
    /// Returns an error if `hv_gic_get_icc_reg` fails for any register.
    pub fn save_icc(&self, vcpu: hv_vcpu_t) -> Result<Vec<(u16, u64)>> {
        let mut out = Vec::with_capacity(SAVED_ICC_REGS.len());
        for &reg in SAVED_ICC_REGS {
            let mut val = 0u64;
            // SAFETY: Valid vCPU handle and documented ICC register ID.
            let rc = unsafe { (self.get_icc_reg)(vcpu, reg, &raw mut val) };
            hv_check("hv_gic_get_icc_reg", rc)?;
            out.push((reg, val));
        }
        Ok(out)
    }

    /// Restores saved GIC ICC CPU-interface registers onto `vcpu`.
    ///
    /// # Errors
    ///
    /// Returns an error if `regs` contains an unknown ICC register ID or
    /// `hv_gic_set_icc_reg` fails.
    pub fn restore_icc(&self, vcpu: hv_vcpu_t, regs: &[(u16, u64)]) -> Result<()> {
        for &(reg, val) in regs {
            if !SAVED_ICC_REGS.contains(&reg) {
                return Err(VmmError::InvalidConfig(format!(
                    "unexpected HVF GIC ICC register {reg:#x}"
                )));
            }
            // SAFETY: Valid vCPU handle and validated ICC register ID.
            let rc = unsafe { (self.set_icc_reg)(vcpu, reg, val) };
            hv_check("hv_gic_set_icc_reg", rc)?;
        }
        Ok(())
    }
}

/// Converts a raw `Hypervisor.framework` return code into a [`Result`].
///
/// # Errors
///
/// Returns [`VmmError::Hypervisor`] when `rc != HV_SUCCESS`.
pub fn hv_check(call: &str, rc: hv_return_t) -> Result<()> {
    if rc == HV_SUCCESS {
        Ok(())
    } else {
        Err(VmmError::Hypervisor(format!("{call} failed: {rc:#x}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_save_pointer_authentication_keys_but_derive_affinity() {
        for key in (0xc108..=0xc10b)
            .chain(0xc110..=0xc113)
            .chain(0xc118..=0xc119)
        {
            assert!(SAVED_SYS_REGS.contains(&key), "key register {key:#x}");
        }
        assert!(!SAVED_SYS_REGS.contains(&HV_SYS_REG_MPIDR_EL1));
    }
}

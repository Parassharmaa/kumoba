//! Verus-verified ARM64 `ESR_EL2` exception syndrome decoder, MMIO sign/zero
//! extension, and PSCI HVC call classifier (used by macOS Apple Silicon HVF).

use vstd::prelude::*;

verus! {

/// ARM64 `ESR_EL2` Exception Class: Trapped WFI or WFE instruction execution.
pub const EC_WFX: u8 = 0x01;
/// ARM64 `ESR_EL2` Exception Class: HVC instruction execution in `AArch64` state.
pub const EC_HVC64: u8 = 0x16;
/// ARM64 `ESR_EL2` Exception Class: Trapped MSR, MRS, or System instruction in `AArch64`.
pub const EC_SYSREG: u8 = 0x18;
/// ARM64 `ESR_EL2` Exception Class: Data Abort from a lower Exception level.
pub const EC_DATA_ABORT_LOWER: u8 = 0x24;

/// Decoded ARM64 MMIO Data Abort syndrome (`EC == 0x24`, `ISV == 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataAbortInfo {
    /// True for a store (MMIO write), false for a load (MMIO read).
    pub is_write: bool,
    /// Access width in bytes (strictly `1`, `2`, `4`, or `8`).
    pub access_size: u8,
    /// Whether an MMIO load should sign-extend the returned bytes.
    pub sign_extend: bool,
    /// Transfer register index (`0..=30` for `X0..X30`, `31` for `XZR`).
    pub srt: u8,
    /// True if targeting a 64-bit register (`Xt`), false for 32-bit (`Wt`).
    pub sixty_four_bit: bool,
}

/// Decoded PSCI 0.2/1.0 HVC function identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsciCall {
    /// `PSCI_VERSION` (`0x8400_0000`).
    Version,
    /// `CPU_SUSPEND` (`0x8400_0001` / `0xc400_0001`).
    CpuSuspend,
    /// `CPU_OFF` (`0x8400_0002`).
    CpuOff,
    /// `CPU_ON` (`0x8400_0003` / `0xc400_0003`).
    CpuOn,
    /// `AFFINITY_INFO` (`0x8400_0004` / `0xc400_0004`).
    AffinityInfo,
    /// `SYSTEM_OFF` (`0x8400_0008`).
    SystemOff,
    /// `SYSTEM_RESET` (`0x8400_0009`).
    SystemReset,
    /// `PSCI_FEATURES` (`0x8400_000a`).
    Features,
    /// Unrecognized HVC function ID.
    Unknown(u32),
}

/// Specification: valid ARM64 MMIO access width (`1`, `2`, `4`, or `8` bytes).
pub open spec fn valid_mmio_size_spec(sz: u8) -> bool {
    sz == 1 || sz == 2 || sz == 4 || sz == 8
}

/// Extracts the 6-bit Exception Class (`EC`, bits `31:26`) from `ESR_EL2`.
#[must_use]
pub fn decode_esr_ec(esr: u64) -> (ec: u8)
    ensures
        ec < 64,
{
    let raw: u64 = (esr >> 26) & 0x3fu64;
    proof {
        assert(raw < 64u64) by (bit_vector)
            requires
                raw == ((esr >> 26) & 0x3fu64),
        ;
    }
    raw as u8
}

/// Decodes an ARM64 `ESR_EL2` Data Abort with Instruction Syndrome Valid (`ISV = 1`).
///
/// Formally verified to return `Some(info)` only when `EC == 0x24` and `ISV == 1`,
/// with `info.access_size` strictly in `{1, 2, 4, 8}` and `info.srt <= 31`.
#[must_use]
pub fn decode_data_abort_isv(esr: u64) -> (res: Option<DataAbortInfo>)
    ensures
        match res {
            Some(info) => {
                &&& valid_mmio_size_spec(info.access_size)
                &&& info.srt <= 31
            }
            None => true,
        },
{
    if decode_esr_ec(esr) != EC_DATA_ABORT_LOWER {
        return None;
    }
    // Bit 24: ISV (Instruction Syndrome Valid)
    if ((esr >> 24) & 1u64) == 0 {
        return None;
    }
    let sas: u64 = (esr >> 22) & 0x3u64;
    let access_size: u8 = if sas == 0 {
        1
    } else if sas == 1 {
        2
    } else if sas == 2 {
        4
    } else {
        8
    };
    let sign_extend = ((esr >> 21) & 1u64) != 0;
    let srt_raw: u64 = (esr >> 16) & 0x1fu64;
    proof {
        assert(srt_raw <= 31u64) by (bit_vector)
            requires
                srt_raw == ((esr >> 16) & 0x1fu64),
        ;
    }
    let sixty_four_bit = ((esr >> 15) & 1u64) != 0;
    let is_write = ((esr >> 6) & 1u64) != 0;
    Some(DataAbortInfo {
        is_write,
        access_size,
        sign_extend,
        srt: srt_raw as u8,
        sixty_four_bit,
    })
}

/// Applies ARM64 Data Abort sign-extension or zero-extension and target register
/// width masking (`Wt` vs `Xt`) to a raw little-endian MMIO read value.
///
/// Formally verified to guarantee:
/// - When `!sixty_four_bit` (32-bit `Wt` target), the upper 32 bits are always 0.
/// - When `!sign_extend`, all bits above `access_size * 8` are always 0.
#[must_use]
#[allow(clippy::if_not_else)]
pub fn finalize_mmio_read(
    raw: u64,
    access_size: u8,
    sign_extend: bool,
    sixty_four_bit: bool,
) -> (val: u64)
    requires
        valid_mmio_size_spec(access_size),
    ensures
        !sixty_four_bit ==> (val >> 32) == 0u64,
        (!sign_extend && access_size == 1) ==> (val & !0xffu64) == 0u64,
        (!sign_extend && access_size == 2) ==> (val & !0xffffu64) == 0u64,
        (!sign_extend && access_size == 4) ==> (val & !0xffff_ffffu64) == 0u64,
{
    let extended: u64 = if !sign_extend {
        if access_size == 1 {
            let v = raw & 0xffu64;
            proof {
                assert((v & !0xffu64) == 0u64) by (bit_vector)
                    requires
                        v == (raw & 0xffu64),
                ;
            }
            v
        } else if access_size == 2 {
            let v = raw & 0xffffu64;
            proof {
                assert((v & !0xffffu64) == 0u64) by (bit_vector)
                    requires
                        v == (raw & 0xffffu64),
                ;
            }
            v
        } else if access_size == 4 {
            let v = raw & 0xffff_ffffu64;
            proof {
                assert((v & !0xffff_ffffu64) == 0u64) by (bit_vector)
                    requires
                        v == (raw & 0xffff_ffffu64),
                ;
            }
            v
        } else {
            raw
        }
    } else if access_size == 1 {
        let v = raw & 0xffu64;
        if (v & 0x80u64) != 0 {
            v | 0xffff_ffff_ffff_ff00u64
        } else {
            v
        }
    } else if access_size == 2 {
        let v = raw & 0xffffu64;
        if (v & 0x8000u64) != 0 {
            v | 0xffff_ffff_ffff_0000u64
        } else {
            v
        }
    } else if access_size == 4 {
        let v = raw & 0xffff_ffffu64;
        if (v & 0x8000_0000u64) != 0 {
            v | 0xffff_ffff_0000_0000u64
        } else {
            v
        }
    } else {
        raw
    };

    if !sixty_four_bit {
        let masked = extended & 0xffff_ffffu64;
        proof {
            assert((masked >> 32) == 0u64) by (bit_vector)
                requires
                    masked == (extended & 0xffff_ffffu64),
            ;
            assert(((extended & !0xffu64) == 0u64) ==> ((masked & !0xffu64) == 0u64))
                by (bit_vector)
                requires
                    masked == (extended & 0xffff_ffffu64),
            ;
            assert(((extended & !0xffffu64) == 0u64) ==> ((masked & !0xffffu64) == 0u64))
                by (bit_vector)
                requires
                    masked == (extended & 0xffff_ffffu64),
            ;
            assert(((extended & !0xffff_ffffu64) == 0u64) ==> ((masked & !0xffff_ffffu64) == 0u64))
                by (bit_vector)
                requires
                    masked == (extended & 0xffff_ffffu64),
            ;
        }
        masked
    } else {
        extended
    }
}

/// Classifies an ARM64 PSCI 0.2/1.0 HVC function ID passed in `X0`.
#[must_use]
pub fn decode_psci_function(x0: u64) -> (call: PsciCall) {
    let fn_id: u32 = (x0 & 0xffff_ffffu64) as u32;
    match fn_id {
        0x8400_0000 => PsciCall::Version,
        0x8400_0001 | 0xc400_0001 => PsciCall::CpuSuspend,
        0x8400_0002 => PsciCall::CpuOff,
        0x8400_0003 | 0xc400_0003 => PsciCall::CpuOn,
        0x8400_0004 | 0xc400_0004 => PsciCall::AffinityInfo,
        0x8400_0008 => PsciCall::SystemOff,
        0x8400_0009 => PsciCall::SystemReset,
        0x8400_000a => PsciCall::Features,
        other => PsciCall::Unknown(other),
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_mmio_data_aborts_and_sign_extends() {
        // EC=0x24, ISV=1, SAS=2 (4 bytes), SSE=0, SRT=5, SF=0, WNR=1 (write)
        let esr_write: u64 = (0x24u64 << 26) | (1 << 24) | (2 << 22) | (5 << 16) | (1 << 6);
        let info = decode_data_abort_isv(esr_write).unwrap();
        assert!(info.is_write);
        assert_eq!(info.access_size, 4);
        assert!(!info.sign_extend);
        assert_eq!(info.srt, 5);
        assert!(!info.sixty_four_bit);

        // Missing ISV -> None.
        assert!(decode_data_abort_isv(0x24u64 << 26).is_none());

        // Sign extension to 64-bit vs 32-bit target.
        assert_eq!(
            finalize_mmio_read(0x80, 1, true, true),
            0xffff_ffff_ffff_ff80
        );
        assert_eq!(finalize_mmio_read(0x80, 1, true, false), 0xffff_ff80);
        assert_eq!(finalize_mmio_read(0xdead_beef, 1, false, true), 0xef);
    }

    #[test]
    fn classifies_psci_hvc_calls() {
        assert_eq!(decode_psci_function(0x8400_0000), PsciCall::Version);
        assert_eq!(decode_psci_function(0xc400_0003), PsciCall::CpuOn);
        assert_eq!(decode_psci_function(0x8400_0008), PsciCall::SystemOff);
        assert_eq!(decode_psci_function(0x8400_0009), PsciCall::SystemReset);
        assert_eq!(decode_psci_function(0x1234), PsciCall::Unknown(0x1234));
    }
}

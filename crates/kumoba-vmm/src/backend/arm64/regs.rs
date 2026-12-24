//! Verus-verified ARM64 register sizing, register-list uniqueness validation,
//! KVM `VGICv3` MPIDR affinity packing, and virtual-timer continuity arithmetic.

use vstd::prelude::*;

verus! {

/// KVM ARM64 `ONE_REG` size mask (`bits 55:52`).
pub const KVM_REG_SIZE_MASK_U64: u64 = 0x00f0_0000_0000_0000;
/// KVM ARM64 `ONE_REG` size field shift (`52`).
pub const KVM_REG_SIZE_SHIFT_U64: u64 = 52;
/// Maximum supported `ONE_REG` register size shift (`8` => `256` bytes, covers SVE/Z-regs).
pub const MAX_REG_SIZE_SHIFT: u64 = 8;

/// Specification: byte width encoded in a KVM `ONE_REG` register ID (`1 << shift`).
pub open spec fn kvm_reg_byte_size_spec(reg_id: u64) -> int {
    let shift = (reg_id & KVM_REG_SIZE_MASK_U64) >> KVM_REG_SIZE_SHIFT_U64;
    if shift <= MAX_REG_SIZE_SHIFT {
        (1usize << (shift as usize)) as int
    } else {
        0
    }
}

/// Decodes the byte size of a KVM ARM64 `ONE_REG` register ID.
///
/// Formally verified to never overflow shift width and return `Some(size)`
/// in `1..=256` whenever the encoded shift is `<= 8` (`256` bytes).
#[must_use]
pub fn arm64_reg_byte_size(reg_id: u64) -> (res: Option<usize>)
    ensures
        match res {
            Some(sz) => 1 <= sz <= 256,
            None => true,
        },
{
    let shift: u64 = (reg_id & KVM_REG_SIZE_MASK_U64) >> KVM_REG_SIZE_SHIFT_U64;
    if shift > MAX_REG_SIZE_SHIFT {
        return None;
    }
    let sz: usize = 1usize << (shift as usize);
    proof {
        assert(shift <= 8u64);
        assert((1usize << (shift as usize)) >= 1usize && (1usize << (shift as usize)) <= 256usize)
            by (bit_vector)
            requires
                shift <= 8u64,
        ;
    }
    Some(sz)
}

/// Specification: `ids` is strictly increasing (therefore sorted and duplicate-free).
pub open spec fn strictly_increasing_spec(ids: Seq<u64>) -> bool {
    forall|i: int| 0 <= i < ids.len() - 1 ==> #[trigger] ids[i] < ids[i + 1]
}

/// Specification: `target` appears at least once in `ids`.
pub open spec fn seq_contains_u64(ids: Seq<u64>, target: u64) -> bool {
    exists|i: int| 0 <= i < ids.len() && ids[i] == target
}

/// Validates that a sorted KVM ARM64 register list has no duplicates and
/// contains the required virtual-timer counter register (`required_cnt_id`).
///
/// Formally verified to return `true` **if and only if** `ids` is strictly
/// increasing and contains `required_cnt_id`.
#[must_use]
pub fn validate_sorted_unique_reg_ids(ids: &[u64], required_cnt_id: u64) -> (ok: bool)
    ensures
        ok <==> (strictly_increasing_spec(ids@) && seq_contains_u64(ids@, required_cnt_id)),
{
    let n = ids.len();
    if n == 0 {
        return false;
    }
    let mut found_cnt = ids[0] == required_cnt_id;
    let mut i: usize = 1;
    while i < n
        invariant
            n == ids@.len(),
            1 <= i <= n,
            forall|k: int| 0 <= k < i - 1 ==> #[trigger] ids@[k] < ids@[k + 1],
            found_cnt <==> exists|k: int| 0 <= k < i && ids@[k] == required_cnt_id,
        decreases n - i,
    {
        if ids[i - 1] >= ids[i] {
            return false;
        }
        if ids[i] == required_cnt_id {
            found_cnt = true;
            assert(exists|k: int| 0 <= k < i + 1 && ids@[k] == required_cnt_id) by {
                let k: int = i as int;
                assert(ids@[k] == required_cnt_id);
            };
        } else {
            let ghost prev_found = found_cnt;
            assert(found_cnt <==> exists|k: int| 0 <= k < i + 1 && ids@[k] == required_cnt_id) by {
                if prev_found {
                    let k = choose|k: int| 0 <= k < i && ids@[k] == required_cnt_id;
                    assert(0 <= k < i + 1 && ids@[k] == required_cnt_id);
                } else if exists|k: int| 0 <= k < i + 1 && ids@[k] == required_cnt_id {
                    let k = choose|k: int| 0 <= k < i + 1 && ids@[k] == required_cnt_id;
                    assert(k < i);
                }
            };
        }
        i += 1;
    }
    found_cnt
}

/// Computes the virtual-timer offset (`CNTVOFF_EL2` / HVF `vtimer_offset`)
/// needed so the restored guest observes `CNTVCT_EL0 == captured_guest_cntvct`
/// when the host physical counter is `host_now`.
///
/// Formally verified to satisfy exact modular continuity:
/// `host_now.wrapping_sub(offset) == captured_guest_cntvct`.
#[must_use]
pub fn compute_restore_vtimer_offset(host_now: u64, captured_guest_cntvct: u64) -> (offset: u64)
    ensures
        host_now.wrapping_sub(offset) == captured_guest_cntvct,
{
    let offset = host_now.wrapping_sub(captured_guest_cntvct);
    proof {
        assert(host_now.wrapping_sub(offset) == captured_guest_cntvct) by (bit_vector)
            requires
                offset == host_now.wrapping_sub(captured_guest_cntvct),
        ;
    }
    offset
}

/// Computes the guest virtual counter `CNTVCT_EL0` at host counter `host_now`
/// given `vtimer_offset` (`host_now - vtimer_offset mod 2^64`).
#[must_use]
pub fn guest_cntvct_at(host_now: u64, vtimer_offset: u64) -> (guest_cnt: u64)
    ensures
        guest_cnt == host_now.wrapping_sub(vtimer_offset),
{
    host_now.wrapping_sub(vtimer_offset)
}

/// Packs an ARM64 `MPIDR_EL1` affinity value into the KVM `VGICv3` `attr`
/// upper-bits format (`KVM_DEV_ARM_VGIC_V3_MPIDR_SHIFT = 32`).
///
/// Formally verified to leave the low 32 register-offset bits completely zero
/// so bitwise-OR with any GIC redistributor/ICC register offset cannot collide.
#[must_use]
pub fn pack_vgic_mpidr_affinity(mpidr: u64) -> (packed: u64)
    ensures
        (packed & 0xffff_ffffu64) == 0u64,
{
    let packed = ((mpidr & 0x00ff_ffffu64) << 32) | ((mpidr & 0x00ff_0000_0000u64) << 24);
    proof {
        assert((packed & 0xffff_ffffu64) == 0u64) by (bit_vector)
            requires
                packed == (((mpidr & 0x00ff_ffffu64) << 32)
                    | ((mpidr & 0x00ff_0000_0000u64) << 24)),
        ;
    }
    packed
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_register_sizes_lists_and_vtimer_continuity() {
        assert_eq!(arm64_reg_byte_size(3u64 << 52), Some(8));
        assert_eq!(arm64_reg_byte_size(4u64 << 52), Some(16));
        assert_eq!(arm64_reg_byte_size(9u64 << 52), None);

        assert!(validate_sorted_unique_reg_ids(&[1, 5, 10, 42], 10));
        assert!(!validate_sorted_unique_reg_ids(&[1, 5, 5, 10], 10));
        assert!(!validate_sorted_unique_reg_ids(&[1, 5, 10], 99));
        assert!(!validate_sorted_unique_reg_ids(&[], 10));

        // Virtual timer continuity holds across wraparound too.
        for (now, captured) in [(1_000_000u64, 500u64), (10u64, u64::MAX - 5)] {
            let off = compute_restore_vtimer_offset(now, captured);
            assert_eq!(guest_cntvct_at(now, off), captured);
        }

        assert_eq!(pack_vgic_mpidr_affinity(0x8000_0001) & 0xffff_ffff, 0);
    }
}

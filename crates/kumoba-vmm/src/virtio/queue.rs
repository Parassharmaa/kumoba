//! Verus-verified Virtio split-virtqueue geometry validation and descriptor
//! chain termination budget.
//!
//! Before activating any guest-configured virtqueue in `virtio-queue`, the
//! VMM validates ring alignment, power-of-two size bounds, overflow-free byte
//! lengths, and full containment inside guest RAM.

#[cfg(verus_keep_ghost)]
use crate::layout::range_in_ram_spec;
use crate::layout::{X86RamLayout, range_in_ram};
use vstd::prelude::*;

verus! {

/// Maximum virtqueue size permitted by the Virtio 1.2 split-queue specification.
pub const MAX_VIRTIO_QUEUE_SIZE: u16 = 32768;

/// Byte size of one split-virtqueue descriptor entry (`struct virtq_desc`).
pub const DESC_ENTRY_BYTES: u64 = 16;

/// Required alignment of the descriptor table in guest physical memory.
pub const DESC_ALIGN: u64 = 16;

/// Required alignment of the available ring in guest physical memory.
pub const AVAIL_ALIGN: u64 = 2;

/// Required alignment of the used ring in guest physical memory.
pub const USED_ALIGN: u64 = 4;

/// Specification: `n` is a non-zero power of two.
pub open spec fn is_power_of_two_u16_spec(n: u16) -> bool {
    n > 0 && (n & sub(n, 1)) == 0
}

/// Specification: exact byte length of the descriptor table (`16 * size`).
pub open spec fn desc_table_bytes_spec(size: u16) -> int {
    (size as int) * (DESC_ENTRY_BYTES as int)
}

/// Specification: exact byte length of the available ring (`6 + 2 * size`).
pub open spec fn avail_ring_bytes_spec(size: u16) -> int {
    6 + (size as int) * 2
}

/// Specification: exact byte length of the used ring (`6 + 8 * size`).
pub open spec fn used_ring_bytes_spec(size: u16) -> int {
    6 + (size as int) * 8
}

/// Validated split-virtqueue configuration ready to be passed to `virtio-queue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedQueueConfig {
    /// Configured queue size (power of two, `1..=max_size`).
    pub size: u16,
    /// Descriptor table guest physical address (16-byte aligned).
    pub desc_table: u64,
    /// Available ring guest physical address (2-byte aligned).
    pub avail_ring: u64,
    /// Used ring guest physical address (4-byte aligned).
    pub used_ring: u64,
}

/// Specification of a valid split-virtqueue placement in guest RAM.
pub open spec fn valid_queue_geometry_spec(
    size: u16,
    max_size: u16,
    desc_table: u64,
    avail_ring: u64,
    used_ring: u64,
    ram: X86RamLayout,
) -> bool {
    &&& is_power_of_two_u16_spec(size)
    &&& size <= max_size
    &&& max_size <= MAX_VIRTIO_QUEUE_SIZE
    &&& (desc_table as int) % (DESC_ALIGN as int) == 0
    &&& (avail_ring as int) % (AVAIL_ALIGN as int) == 0
    &&& (used_ring as int) % (USED_ALIGN as int) == 0
    &&& range_in_ram_spec(ram, desc_table, desc_table_bytes_spec(size) as u64)
    &&& range_in_ram_spec(ram, avail_ring, avail_ring_bytes_spec(size) as u64)
    &&& range_in_ram_spec(ram, used_ring, used_ring_bytes_spec(size) as u64)
}

/// Validates guest-supplied split-virtqueue addresses and size before queue
/// activation.
///
/// Formally verified to check power-of-two sizing, alignment, non-overflow, and
/// containment of all three rings inside guest RAM.
#[must_use]
#[allow(clippy::cast_lossless)]
pub fn validate_queue_geometry(
    size: u16,
    max_size: u16,
    desc_table: u64,
    avail_ring: u64,
    used_ring: u64,
    ram: X86RamLayout,
) -> (res: Option<ValidatedQueueConfig>)
    requires
        ram.low.base as int + ram.low.size as int <= u64::MAX as int,
        match ram.high {
            Some(h) => h.base as int + h.size as int <= u64::MAX as int,
            None => true,
        },
    ensures
        match res {
            Some(cfg) => {
                &&& valid_queue_geometry_spec(size, max_size, desc_table, avail_ring, used_ring, ram)
                &&& cfg.size == size
                &&& cfg.desc_table == desc_table
                &&& cfg.avail_ring == avail_ring
                &&& cfg.used_ring == used_ring
            }
            None => !valid_queue_geometry_spec(
                size,
                max_size,
                desc_table,
                avail_ring,
                used_ring,
                ram,
            ),
        },
{
    if size == 0 || (size & (size - 1)) != 0 || size > max_size || max_size > MAX_VIRTIO_QUEUE_SIZE {
        return None;
    }
    if !desc_table.is_multiple_of(DESC_ALIGN)
        || !avail_ring.is_multiple_of(AVAIL_ALIGN)
        || !used_ring.is_multiple_of(USED_ALIGN)
    {
        return None;
    }
    let desc_bytes: u64 = (size as u64) * DESC_ENTRY_BYTES;
    let avail_bytes: u64 = 6 + (size as u64) * 2;
    let used_bytes: u64 = 6 + (size as u64) * 8;
    if !range_in_ram(ram, desc_table, desc_bytes)
        || !range_in_ram(ram, avail_ring, avail_bytes)
        || !range_in_ram(ram, used_ring, used_bytes)
    {
        return None;
    }
    Some(ValidatedQueueConfig {
        size,
        desc_table,
        avail_ring,
        used_ring,
    })
}

/// Strictly decreasing budget bounding descriptor chain traversal length.
///
/// Guarantees a malicious guest crafting circular `VIRTQ_DESC_F_NEXT` chains
/// can force at most `queue_size` steps before traversal terminates with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorWalkBudget {
    remaining: u16,
    queue_size: u16,
}

impl DescriptorWalkBudget {
    /// Spec accessor for remaining descriptor steps.
    pub closed spec fn remaining_spec(self) -> u16 {
        self.remaining
    }

    /// Spec accessor for configured queue size.
    pub closed spec fn queue_size_spec(self) -> u16 {
        self.queue_size
    }

    /// Creates a walk budget bounded by `queue_size`.
    #[must_use]
    pub fn new(queue_size: u16) -> (budget: Self)
        ensures
            budget.remaining_spec() == queue_size,
            budget.queue_size_spec() == queue_size,
    {
        Self {
            remaining: queue_size,
            queue_size,
        }
    }

    /// Remaining descriptor steps allowed in the current chain.
    #[must_use]
    pub fn remaining(&self) -> (rem: u16)
        ensures
            rem == self.remaining_spec(),
    {
        self.remaining
    }

    /// Consumes one descriptor step and verifies that `desc_index < queue_size`.
    ///
    /// Returns `false` if the index is out of bounds or the chain exceeds
    /// `queue_size` descriptors (cycle detected).
    pub fn step(&mut self, desc_index: u16) -> (ok: bool)
        ensures
            ok ==> (desc_index < old(self).queue_size_spec()
                && old(self).remaining_spec() > 0
                && final(self).remaining_spec() == old(self).remaining_spec() - 1),
            !ok ==> (desc_index >= old(self).queue_size_spec()
                || old(self).remaining_spec() == 0),
            final(self).queue_size_spec() == old(self).queue_size_spec(),
            final(self).remaining_spec() <= old(self).remaining_spec(),
    {
        if desc_index >= self.queue_size || self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::plan_x86_64_ram;

    #[test]
    fn validates_well_formed_queue_and_rejects_bad_geometry() {
        let ram = plan_x86_64_ram(256).unwrap();
        let cfg = validate_queue_geometry(256, 256, 0x10_0000, 0x10_1000, 0x10_2000, ram)
            .expect("valid queue geometry");
        assert_eq!(cfg.size, 256);

        // Non-power-of-two size
        assert!(validate_queue_geometry(200, 256, 0x10_0000, 0x10_1000, 0x10_2000, ram).is_none());
        // Size exceeds max_size
        assert!(validate_queue_geometry(512, 256, 0x10_0000, 0x10_1000, 0x10_2000, ram).is_none());
        // Misaligned descriptor table
        assert!(validate_queue_geometry(256, 256, 0x10_0008, 0x10_1000, 0x10_2000, ram).is_none());
        // Ring outside RAM
        assert!(
            validate_queue_geometry(256, 256, 0x1000_0000, 0x10_1000, 0x10_2000, ram).is_none()
        );
    }

    #[test]
    fn walk_budget_terminates_cycles_and_oob_indices() {
        let mut budget = DescriptorWalkBudget::new(4);
        assert!(budget.step(0));
        assert!(budget.step(1));
        assert!(budget.step(2));
        assert!(budget.step(3));
        assert!(!budget.step(0)); // cycle stopped after 4 steps

        let mut b2 = DescriptorWalkBudget::new(4);
        assert!(!b2.step(4)); // out-of-bounds descriptor index rejected
    }
}

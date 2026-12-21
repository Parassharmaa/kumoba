//! Verus-verified guest physical address (GPA) layout, MMIO slot allocator, and
//! GSI/IRQ allocator for `kumoba-vmm`.
//!
//! All address-space invariants—non-overlap, alignment, RAM hole separation,
//! reserved VMGenID/ACPI boundaries, and collision-free IRQ assignment—are
//! formally verified in Verus.

use vstd::prelude::*;

verus! {

/// Guest page size (4 KiB).
pub const PAGE_SIZE: u64 = 4096;

/// One MiB in bytes.
pub const MIB: u64 = 1024 * 1024;

/// Start of low guest RAM on `x86_64`.
pub const X86_LOW_RAM_BASE: u64 = 0;

/// GDT table address in low memory on `x86_64`.
pub const X86_GDT_ADDR: u64 = 0x0000_0500;

/// Linux `boot_params` ("zero page") address on `x86_64`.
pub const X86_ZERO_PAGE_ADDR: u64 = 0x0000_7000;

/// 64-bit identity page tables (PML4, PDPT, PD) on `x86_64`.
pub const X86_PML4_ADDR: u64 = 0x0000_9000;
/// Page Directory Pointer Table address on `x86_64`.
pub const X86_PDPTE_ADDR: u64 = 0x0000_a000;
/// Page Directory addresses (4 consecutive 4 KiB pages covering 0..4 GiB).
pub const X86_PDE_ADDR: u64 = 0x0000_b000;

/// Kernel command-line address on `x86_64`.
pub const X86_CMDLINE_ADDR: u64 = 0x0002_0000;

/// Start of the BIOS/EBDA reserved window on `x86_64`.
pub const X86_EBDA_START: u64 = 0x0009_fc00;

/// Dedicated 4 KiB page for the 16-byte ACPI VM Generation ID (`VMGENCTR`).
pub const X86_VMGENID_ADDR: u64 = 0x000d_f000;

/// Root System Description Pointer (RSDP) address for hardware-reduced ACPI.
pub const X86_RSDP_ADDR: u64 = 0x000e_0000;

/// Start of extended memory (1 MiB) on `x86_64`.
pub const X86_HIMEM_START: u64 = 0x0010_0000;

/// Start of the 32-bit MMIO hole on `x86_64` (3.25 GiB).
pub const X86_MMIO_GAP_START: u64 = 0xd000_0000;

/// End of the 32-bit MMIO hole / start of high RAM on `x86_64` (4 GiB).
pub const X86_MMIO_GAP_END: u64 = 0x1_0000_0000;

/// Base guest physical address for `virtio-mmio` register windows on `x86_64`.
pub const X86_MMIO_DEVICE_BASE: u64 = X86_MMIO_GAP_START;

/// Register window size per `virtio-mmio` device (4 KiB).
pub const X86_MMIO_DEVICE_STRIDE: u64 = 0x1000;

/// First allocatable IOAPIC GSI for `virtio-mmio` devices on `x86_64`.
pub const X86_DEVICE_GSI_BASE: u32 = 5;

/// Last allocatable IOAPIC GSI for `virtio-mmio` devices (GSI 23 is reserved for VMGenID GED).
pub const X86_DEVICE_GSI_MAX: u32 = 22;

/// IOAPIC GSI reserved for the ACPI Generic Event Device (`ACPI0013`) notifying `VMGENCTR`.
pub const X86_VMGENID_GSI: u32 = 23;

/// Maximum number of `virtio-mmio` devices allocatable on `x86_64` (`5..=22`).
pub const X86_MAX_MMIO_DEVICES: u32 = X86_DEVICE_GSI_MAX - X86_DEVICE_GSI_BASE + 1;

/// Minimum guest RAM size in MiB (must accommodate the kernel and early structures).
pub const MIN_MEMORY_MIB: u32 = 64;

/// Maximum guest RAM size in MiB (1 TiB ceiling prevents overflow and extreme maps).
pub const MAX_MEMORY_MIB: u32 = 1024 * 1024;

/// A contiguous guest physical address range `[base, base + size)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpaRange {
    /// Inclusive start address.
    pub base: u64,
    /// Length in bytes.
    pub size: u64,
}

/// Planned `x86_64` guest RAM regions (low RAM below the 32-bit MMIO hole, plus
/// optional high RAM starting at 4 GiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct X86RamLayout {
    /// Total requested RAM in bytes.
    pub total_bytes: u64,
    /// Low RAM `[0, low.size)`, strictly `<= X86_MMIO_GAP_START`.
    pub low: GpaRange,
    /// Optional high RAM `[X86_MMIO_GAP_END, X86_MMIO_GAP_END + high.size)`.
    pub high: Option<GpaRange>,
}

/// Allocated `virtio-mmio` device slot (register window + GSI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmioSlot {
    /// Zero-based device slot index.
    pub index: u32,
    /// Base GPA of the 4 KiB MMIO register window.
    pub addr: u64,
    /// Size in bytes (`X86_MMIO_DEVICE_STRIDE`).
    pub size: u64,
    /// IOAPIC GSI assigned to this device.
    pub gsi: u32,
}

/// Specification: two ranges `[a.base, a.base + a.size)` and `[b.base, b.base + b.size)`
/// are valid (non-overflowing) and pairwise disjoint.
pub open spec fn ranges_disjoint(a: GpaRange, b: GpaRange) -> bool {
    a.base as int + a.size as int <= b.base as int
        || b.base as int + b.size as int <= a.base as int
}

/// Specification: `r` is non-empty, 4 KiB page-aligned, and does not overflow `u64`.
pub open spec fn valid_page_range(r: GpaRange) -> bool {
    r.size > 0
        && r.base as int % PAGE_SIZE as int == 0
        && r.size as int % PAGE_SIZE as int == 0
        && r.base as int + r.size as int <= u64::MAX as int
}

/// Specification of a valid `x86_64` RAM layout for `memory_mib`.
pub open spec fn valid_x86_ram_layout(memory_mib: u32, layout: X86RamLayout) -> bool {
    let mmio_gap = GpaRange {
        base: X86_MMIO_GAP_START,
        size: (X86_MMIO_GAP_END - X86_MMIO_GAP_START) as u64,
    };
    let expected_total = memory_mib as int * MIB as int;
    &&& MIN_MEMORY_MIB <= memory_mib <= MAX_MEMORY_MIB
    &&& layout.total_bytes as int == expected_total
    &&& layout.low.base == X86_LOW_RAM_BASE
    &&& valid_page_range(layout.low)
    &&& layout.low.size <= X86_MMIO_GAP_START
    &&& ranges_disjoint(layout.low, mmio_gap)
    &&& match layout.high {
        None => {
            layout.low.size as int == expected_total
        }
        Some(h) => {
            &&& layout.low.size == X86_MMIO_GAP_START
            &&& h.base == X86_MMIO_GAP_END
            &&& valid_page_range(h)
            &&& ranges_disjoint(h, mmio_gap)
            &&& ranges_disjoint(layout.low, h)
            &&& layout.low.size as int + h.size as int == expected_total
        }
    }
}

/// Computes the `x86_64` guest RAM layout for `memory_mib`.
///
/// Formally verified to split RAM cleanly around the 32-bit MMIO hole
/// `[0xd000_0000, 0x1_0000_0000)` with 4 KiB alignment, exact total byte count,
/// and no `u64` overflow.
pub fn plan_x86_64_ram(memory_mib: u32) -> (res: Option<X86RamLayout>)
    ensures
        match res {
            Some(layout) => valid_x86_ram_layout(memory_mib, layout),
            None => memory_mib < MIN_MEMORY_MIB || memory_mib > MAX_MEMORY_MIB,
        },
{
    if memory_mib < MIN_MEMORY_MIB {
        return None;
    }
    if memory_mib > MAX_MEMORY_MIB {
        return None;
    }
    let total_bytes: u64 = (memory_mib as u64) * MIB;
    if total_bytes <= X86_MMIO_GAP_START {
        let low = GpaRange {
            base: X86_LOW_RAM_BASE,
            size: total_bytes,
        };
        Some(X86RamLayout {
            total_bytes,
            low,
            high: None,
        })
    } else {
        let low = GpaRange {
            base: X86_LOW_RAM_BASE,
            size: X86_MMIO_GAP_START,
        };
        let high = GpaRange {
            base: X86_MMIO_GAP_END,
            size: total_bytes - X86_MMIO_GAP_START,
        };
        Some(X86RamLayout {
            total_bytes,
            low,
            high: Some(high),
        })
    }
}

/// Checks whether a guest physical byte slice `[addr, addr + len)` is completely
/// contained within the planned `x86_64` RAM layout.
pub open spec fn range_in_ram_spec(layout: X86RamLayout, addr: u64, len: u64) -> bool {
    let end = addr as int + len as int;
    len > 0 && end <= u64::MAX as int && (
        (layout.low.base as int <= addr as int && end <= layout.low.base as int + layout.low.size as int)
            || match layout.high {
                Some(h) => h.base as int <= addr as int && end <= h.base as int + h.size as int,
                None => false,
            }
    )
}

/// Runtime check matching `range_in_ram_spec`.
pub fn range_in_ram(layout: X86RamLayout, addr: u64, len: u64) -> (ok: bool)
    requires
        layout.low.base as int + layout.low.size as int <= u64::MAX as int,
        match layout.high {
            Some(h) => h.base as int + h.size as int <= u64::MAX as int,
            None => true,
        },
    ensures
        ok == range_in_ram_spec(layout, addr, len),
{
    if len == 0 || addr > u64::MAX - len {
        return false;
    }
    let end = addr + len;
    let low_end = layout.low.base + layout.low.size;
    if addr >= layout.low.base && end <= low_end {
        return true;
    }
    match layout.high {
        Some(h) => {
            let high_end = h.base + h.size;
            addr >= h.base && end <= high_end
        }
        None => false,
    }
}

/// Specification of a valid `x86_64` MMIO device slot at `index`.
pub open spec fn valid_mmio_slot(slot: MmioSlot) -> bool {
    let mmio_end = slot.addr as int + slot.size as int;
    &&& slot.index < X86_MAX_MMIO_DEVICES
    &&& slot.size == X86_MMIO_DEVICE_STRIDE
    &&& slot.addr as int == X86_MMIO_DEVICE_BASE as int + slot.index as int * X86_MMIO_DEVICE_STRIDE as int
    &&& slot.addr as int % PAGE_SIZE as int == 0
    &&& X86_MMIO_GAP_START as int <= slot.addr as int
    &&& mmio_end <= X86_MMIO_GAP_END as int
    &&& slot.gsi == X86_DEVICE_GSI_BASE + slot.index
    &&& X86_DEVICE_GSI_BASE <= slot.gsi <= X86_DEVICE_GSI_MAX
    &&& slot.gsi != X86_VMGENID_GSI
}

/// Deterministic `x86_64` MMIO slot and GSI allocator.
///
/// Guarantees every allocated device receives a unique, 4 KiB-aligned MMIO
/// window inside `[X86_MMIO_GAP_START, X86_MMIO_GAP_END)` and a unique IOAPIC
/// GSI in `5..=22` (never colliding with `X86_VMGENID_GSI = 23`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct X86MmioAllocator {
    next: u32,
}

impl X86MmioAllocator {
    /// Spec accessor for the number of allocated slots.
    pub closed spec fn allocated_spec(self) -> u32 {
        self.next
    }

    /// Creates an empty allocator starting at slot 0 / GSI 5.
    pub fn new() -> (alloc: Self)
        ensures
            alloc.allocated_spec() == 0,
    {
        Self { next: 0 }
    }

    /// Number of slots allocated so far.
    pub fn allocated(&self) -> (count: u32)
        ensures
            count == self.allocated_spec(),
    {
        self.next
    }

    /// Allocates the next MMIO slot and GSI, or returns `None` when all
    /// `X86_MAX_MMIO_DEVICES` lines are in use.
    pub fn alloc(&mut self) -> (slot: Option<MmioSlot>)
        requires
            old(self).allocated_spec() <= X86_MAX_MMIO_DEVICES,
        ensures
            final(self).allocated_spec() <= X86_MAX_MMIO_DEVICES,
            match slot {
                Some(s) => {
                    &&& valid_mmio_slot(s)
                    &&& s.index == old(self).allocated_spec()
                    &&& final(self).allocated_spec() == old(self).allocated_spec() + 1
                }
                None => {
                    &&& old(self).allocated_spec() == X86_MAX_MMIO_DEVICES
                    &&& final(self).allocated_spec() == old(self).allocated_spec()
                }
            },
    {
        if self.next >= X86_MAX_MMIO_DEVICES {
            return None;
        }
        let index = self.next;
        self.next = index + 1;
        let addr = X86_MMIO_DEVICE_BASE + (index as u64) * X86_MMIO_DEVICE_STRIDE;
        let gsi = X86_DEVICE_GSI_BASE + index;
        Some(MmioSlot {
            index,
            addr,
            size: X86_MMIO_DEVICE_STRIDE,
            gsi,
        })
    }
}

/// Proof lemma: any two distinct valid `MmioSlot`s have disjoint MMIO address
/// ranges and distinct GSI lines.
pub proof fn lemma_distinct_mmio_slots_disjoint(a: MmioSlot, b: MmioSlot)
    requires
        valid_mmio_slot(a),
        valid_mmio_slot(b),
        a.index != b.index,
    ensures
        a.gsi != b.gsi,
        ranges_disjoint(
            GpaRange { base: a.addr, size: a.size },
            GpaRange { base: b.addr, size: b.size },
        ),
{
    if a.index < b.index {
        assert(a.index + 1 <= b.index);
        assert(a.addr as int + a.size as int <= b.addr as int) by (nonlinear_arith)
            requires
                a.size == X86_MMIO_DEVICE_STRIDE,
                a.addr as int == X86_MMIO_DEVICE_BASE as int + a.index as int * X86_MMIO_DEVICE_STRIDE as int,
                b.addr as int == X86_MMIO_DEVICE_BASE as int + b.index as int * X86_MMIO_DEVICE_STRIDE as int,
                a.index + 1 <= b.index,
        ;
    } else {
        assert(b.index + 1 <= a.index);
        assert(b.addr as int + b.size as int <= a.addr as int) by (nonlinear_arith)
            requires
                b.size == X86_MMIO_DEVICE_STRIDE,
                a.addr as int == X86_MMIO_DEVICE_BASE as int + a.index as int * X86_MMIO_DEVICE_STRIDE as int,
                b.addr as int == X86_MMIO_DEVICE_BASE as int + b.index as int * X86_MMIO_DEVICE_STRIDE as int,
                b.index + 1 <= a.index,
        ;
    }
}

/// Proof lemma: the VMGenID page `[X86_VMGENID_ADDR, X86_VMGENID_ADDR + 4096)`
/// lies inside the EBDA..HIMEM reserved window and is strictly below `X86_RSDP_ADDR`.
pub proof fn lemma_vmgenid_reserved_and_disjoint_from_rsdp()
    ensures
        X86_EBDA_START <= X86_VMGENID_ADDR,
        X86_VMGENID_ADDR + PAGE_SIZE == X86_RSDP_ADDR,
        X86_RSDP_ADDR < X86_HIMEM_START,
{
}

} // verus!

impl Default for X86MmioAllocator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_layout_below_and_above_mmio_hole() {
        let small = plan_x86_64_ram(512).unwrap();
        assert_eq!(small.total_bytes, 512 * MIB);
        assert_eq!(small.low.base, 0);
        assert_eq!(small.low.size, 512 * MIB);
        assert!(small.high.is_none());
        assert!(range_in_ram(small, 0x100_0000, 0x100_0000));
        assert!(!range_in_ram(small, X86_MMIO_GAP_START, 4096));

        let large = plan_x86_64_ram(4096).unwrap();
        assert_eq!(large.total_bytes, 4096 * MIB);
        assert_eq!(large.low.size, X86_MMIO_GAP_START);
        let high = large.high.expect("4 GiB splits above MMIO hole");
        assert_eq!(high.base, X86_MMIO_GAP_END);
        assert_eq!(high.size, 4096 * MIB - X86_MMIO_GAP_START);
        assert!(range_in_ram(large, X86_MMIO_GAP_END, 4096));
        assert!(!range_in_ram(large, X86_MMIO_GAP_START, 4096));

        assert!(plan_x86_64_ram(MIN_MEMORY_MIB - 1).is_none());
        assert!(plan_x86_64_ram(MAX_MEMORY_MIB + 1).is_none());
    }

    #[test]
    fn mmio_allocator_exhausts_without_touching_vmgenid_gsi() {
        let mut alloc = X86MmioAllocator::new();
        let mut seen = Vec::new();
        while let Some(slot) = alloc.alloc() {
            assert_ne!(slot.gsi, X86_VMGENID_GSI);
            assert!(slot.addr >= X86_MMIO_GAP_START);
            assert!(slot.addr + slot.size <= X86_MMIO_GAP_END);
            seen.push(slot);
        }
        assert_eq!(seen.len(), X86_MAX_MMIO_DEVICES as usize);
        assert_eq!(seen.first().unwrap().gsi, X86_DEVICE_GSI_BASE);
        assert_eq!(seen.last().unwrap().gsi, X86_DEVICE_GSI_MAX);
        assert!(alloc.alloc().is_none());
    }
}

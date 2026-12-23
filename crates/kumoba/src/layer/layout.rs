#[cfg(verus_keep_ghost)]
use vstd::arithmetic::div_mod::lemma_fundamental_div_mod_converse;
use vstd::prelude::*;

verus! {

pub(crate) const CLUSTER: u64 = 0x1_0000;
pub(crate) const ENTRY_BYTES: u64 = 8;
pub(crate) const L2_ENTRIES: u64 = 0x2000;
pub(crate) const L2_BYTES: u64 = 0x2000_0000;
pub(crate) const REFBLOCK_ENTRIES: u64 = 0x8000;
pub(crate) const COPIED: u64 = 0x8000_0000_0000_0000;
pub(crate) const COMPRESSED: u64 = 0x4000_0000_0000_0000;
pub(crate) const ZERO: u64 = 1;
pub(crate) const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
pub(crate) const SPARE_DATA_FACTOR: u64 = 2;
pub(crate) const SPARE_CLUSTERS: u64 = 64;
pub(crate) const MAX_SIZE: u64 = 0x007f_ffff_ffff_8000;
pub(crate) spec const MAX_REFBLOCKS: u64 = 0x400_0000;

pub(crate) open spec fn ceil(a: int, b: int) -> int {
    (a + b - 1) / b
}

pub(crate) open spec fn l1_entries_for(size: int) -> int {
    ceil(size, L2_BYTES as int)
}

pub(crate) open spec fn l1_clusters_for(size: int) -> int {
    ceil(l1_entries_for(size) * ENTRY_BYTES, CLUSTER as int)
}

pub(crate) open spec fn reftable_clusters_for(refblocks: int) -> int {
    ceil(refblocks * ENTRY_BYTES, CLUSTER as int)
}

pub(crate) open spec fn data_clusters(size: int) -> int {
    ceil(size, CLUSTER as int) * SPARE_DATA_FACTOR + SPARE_CLUSTERS
}

pub(crate) open spec fn enough(size: int, refblocks: int) -> bool {
    refblocks * REFBLOCK_ENTRIES >= 1 + reftable_clusters_for(refblocks) + refblocks + l1_clusters_for(size)
        + l1_entries_for(size) + data_clusters(size)
}

proof fn ceil_bounds(a: int, b: int)
    requires
        0 <= a,
        0 < b,
    ensures
        a == (a / b) * b + a % b,
        0 <= a % b < b,
        ceil(a, b) == a / b + if a % b == 0 { 0int } else { 1int },
        a <= ceil(a, b) * b,
        ceil(a, b) * b < a + b,
{
    let q = a / b;
    let r = a % b;
    assert(a == q * b + r && 0 <= r < b) by (nonlinear_arith)
        requires
            0 < b,
            q == a / b,
            r == a % b,
    ;
    if r == 0 {
        lemma_fundamental_div_mod_converse(a + b - 1, b, q, b - 1);
    } else {
        assert(a + b - 1 == (q + 1) * b + (r - 1)) by (nonlinear_arith)
            requires
                a == q * b + r,
        ;
        lemma_fundamental_div_mod_converse(a + b - 1, b, q + 1, r - 1);
    }
    assert((q + 1) * b == q * b + b) by (nonlinear_arith);
}

#[allow(clippy::bool_to_int_with_if)]
fn div_ceil(a: u64, b: u64) -> (r: u64)
    requires
        b > 0,
    ensures
        r == ceil(a as int, b as int),
{
    proof {
        ceil_bounds(a as int, b as int);
        let q = a / b;
        let r = a % b;
        if r != 0 {
            assert(q < a) by (nonlinear_arith)
                requires
                    a == q * b + r,
                    1 <= r < b,
                    q >= 0,
            ;
        }
    }
    a / b + if a.is_multiple_of(b) { 0 } else { 1 }
}

proof fn enough_at_most_refblocks(size: int)
    requires
        0 < size <= MAX_SIZE,
    ensures
        enough(size, MAX_REFBLOCKS as int),
        l1_entries_for(size) <= 0x400_0000,
        l1_clusters_for(size) <= 0x2000,
        data_clusters(size) <= 0x100_0000_0040,
{
    ceil_bounds(size, L2_BYTES as int);
    ceil_bounds(size, CLUSTER as int);
    ceil_bounds(l1_entries_for(size) * ENTRY_BYTES, CLUSTER as int);
    ceil_bounds(MAX_REFBLOCKS * ENTRY_BYTES, CLUSTER as int);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) size: u64,
    pub(crate) l1_entries: u64,
    pub(crate) l1_clusters: u64,
    pub(crate) reftable_clusters: u64,
    pub(crate) refblocks: u64,
}

impl Layout {
    pub(crate) open spec fn shaped(self) -> bool {
        &&& 0 < self.size <= MAX_SIZE
        &&& self.l1_entries == l1_entries_for(self.size as int)
        &&& self.l1_clusters == l1_clusters_for(self.size as int)
        &&& self.reftable_clusters == reftable_clusters_for(self.refblocks as int)
        &&& 1 <= self.refblocks <= MAX_REFBLOCKS
        &&& enough(self.size as int, self.refblocks as int)
        &&& forall|r: int| 1 <= r < self.refblocks ==> !#[trigger] enough(self.size as int, r)
    }

    #[verifier::type_invariant]
    spec fn sound(self) -> bool {
        self.shaped()
    }

    pub(crate) open spec fn l1_start(self) -> int {
        1 + self.reftable_clusters + self.refblocks
    }

    pub(crate) open spec fn metadata(self) -> int {
        self.l1_start() + self.l1_clusters + self.l1_entries
    }

    pub(crate) open spec fn covered(self) -> int {
        self.refblocks * REFBLOCK_ENTRIES
    }

    pub(crate) open spec fn guests(self) -> int {
        ceil(self.size as int, CLUSTER as int)
    }

    #[allow(clippy::use_self)]
    pub(crate) fn for_size(size: u64) -> (r: Option<Layout>)
        ensures
            r is Some == (0 < size <= MAX_SIZE),
            r matches Some(layout) ==> layout.size == size && layout.shaped(),
    {
        if size == 0 || size > MAX_SIZE {
            return None;
        }
        proof {
            enough_at_most_refblocks(size as int);
        }
        let l1_entries = div_ceil(size, L2_BYTES);
        let l1_clusters = div_ceil(l1_entries * ENTRY_BYTES, CLUSTER);
        let data = div_ceil(size, CLUSTER) * SPARE_DATA_FACTOR + SPARE_CLUSTERS;
        let mut refblocks: u64 = 1;
        loop
            invariant
                0 < size <= MAX_SIZE,
                1 <= refblocks <= MAX_REFBLOCKS,
                l1_entries == l1_entries_for(size as int),
                l1_clusters == l1_clusters_for(size as int),
                data == data_clusters(size as int),
                enough(size as int, MAX_REFBLOCKS as int),
                l1_entries <= 0x400_0000,
                l1_clusters <= 0x2000,
                data <= 0x100_0000_0040,
                forall|r: int| 1 <= r < refblocks ==> !#[trigger] enough(size as int, r),
            decreases MAX_REFBLOCKS - refblocks,
        {
            let reftable_clusters = div_ceil(refblocks * ENTRY_BYTES, CLUSTER);
            proof {
                ceil_bounds(refblocks * ENTRY_BYTES, CLUSTER as int);
            }
            if refblocks * REFBLOCK_ENTRIES >= 1 + reftable_clusters + refblocks + l1_clusters + l1_entries + data {
                return Some(Layout { size, l1_entries, l1_clusters, reftable_clusters, refblocks });
            }
            refblocks += 1;
        }
    }

    pub(crate) proof fn fits_its_disk(self)
        requires
            self.shaped(),
        ensures
            self.refblocks * ENTRY_BYTES <= self.reftable_clusters * CLUSTER,
            self.l1_entries * ENTRY_BYTES <= self.l1_clusters * CLUSTER,
            self.size <= self.guests() * CLUSTER,
            self.guests() <= self.l1_entries * L2_ENTRIES,
            self.metadata() + data_clusters(self.size as int) <= self.covered(),
            self.metadata() <= 0x800_6001,
            self.covered() <= 0x200_0000_0000,
            self.covered() * CLUSTER <= u64::MAX,
    {
        enough_at_most_refblocks(self.size as int);
        ceil_bounds(self.size as int, L2_BYTES as int);
        ceil_bounds(self.size as int, CLUSTER as int);
        ceil_bounds(self.l1_entries * ENTRY_BYTES, CLUSTER as int);
        ceil_bounds(self.refblocks * ENTRY_BYTES, CLUSTER as int);
    }

    #[allow(clippy::unused_self)]
    pub(crate) fn reftable(&self) -> (r: u64)
        ensures
            r == 1,
    {
        1
    }

    pub(crate) fn l1(&self) -> (r: u64)
        ensures
            r == self.l1_start(),
    {
        proof {
            use_type_invariant(self);
            self.fits_its_disk();
        }
        1 + self.reftable_clusters + self.refblocks
    }

    pub(crate) fn metadata_clusters(&self) -> (r: u64)
        ensures
            r == self.metadata(),
    {
        proof {
            use_type_invariant(self);
            self.fits_its_disk();
        }
        self.l1() + self.l1_clusters + self.l1_entries
    }

    pub(crate) fn covered_clusters(&self) -> (r: u64)
        ensures
            r == self.covered(),
    {
        proof {
            use_type_invariant(self);
            self.fits_its_disk();
        }
        self.refblocks * REFBLOCK_ENTRIES
    }

    pub(crate) fn guest_clusters(&self) -> (r: u64)
        ensures
            r == self.guests(),
    {
        div_ceil(self.size, CLUSTER)
    }

    pub(crate) fn extent(&self, guest: u64) -> (r: (u64, u64))
        ensures
            r.0 + r.1 <= self.size,
            r.1 <= CLUSTER,
            guest < self.guests() ==> r.0 == guest * CLUSTER && 0 < r.1 && (r.1 == CLUSTER || r.0 + r.1 == self.size),
    {
        proof {
            use_type_invariant(self);
            ceil_bounds(self.size as int, CLUSTER as int);
        }
        if guest >= self.guest_clusters() {
            return (self.size, 0);
        }
        proof {
            assert(guest * CLUSTER < self.size) by (nonlinear_arith)
                requires
                    guest + 1 <= self.guests(),
                    self.guests() * CLUSTER < self.size + CLUSTER,
            ;
        }
        let offset = guest * CLUSTER;
        let rest = self.size - offset;
        (offset, if rest < CLUSTER { rest } else { CLUSTER })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mapping {
    Data(u64),
    Zero,
    ZeroAt(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Damage {
    BeyondDisk,
    Compressed,
    Reserved,
    Unaligned,
    OutsideData,
    Shared,
}

pub(crate) open spec fn host(mapping: Mapping) -> Option<u64> {
    match mapping {
        Mapping::Data(host) => Some(host),
        Mapping::ZeroAt(host) => Some(host),
        Mapping::Zero => None,
    }
}

pub(crate) open spec fn in_data(layout: Layout, referenced: Seq<bool>, mapping: Mapping) -> bool {
    match host(mapping) {
        Some(host) => layout.metadata() <= host < layout.covered() && referenced[host as int],
        None => true,
    }
}

pub(crate) open spec fn apart(a: Mapping, b: Mapping) -> bool {
    match (host(a), host(b)) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

pub(crate) open spec fn mapped(layout: Layout, referenced: Seq<bool>, mappings: Seq<(u64, Mapping)>, end: int) -> bool {
    &&& referenced.len() == layout.covered()
    &&& forall|i: int| 0 <= i < mappings.len() ==> #[trigger] mappings[i].0 < end && mappings[i].0 < layout.guests()
    &&& forall|i: int, j: int| 0 <= i < j < mappings.len() ==> #[trigger] mappings[i].0 < #[trigger] mappings[j].0
    &&& forall|i: int| 0 <= i < mappings.len() ==> in_data(layout, referenced, #[trigger] mappings[i].1)
    &&& forall|i: int, j: int| 0 <= i < j < mappings.len() ==> apart(#[trigger] mappings[i].1, #[trigger] mappings[j].1)
    &&& forall|h: int| 0 <= h < referenced.len() && #[trigger] referenced[h] ==> layout.metadata() <= h
}

pub(crate) struct Mapper {
    pub(crate) layout: Layout,
    pub(crate) tables: u64,
    pub(crate) referenced: Vec<bool>,
    pub(crate) mappings: Vec<(u64, Mapping)>,
}

#[allow(clippy::cast_possible_truncation)]
impl Mapper {
    pub(crate) open spec fn consistent(self) -> bool {
        &&& self.layout.shaped()
        &&& self.tables <= self.layout.l1_entries
        &&& self.layout.covered() <= usize::MAX
        &&& mapped(self.layout, self.referenced@, self.mappings@, self.tables * L2_ENTRIES)
    }

    #[verifier::type_invariant]
    spec fn sound(self) -> bool {
        self.consistent()
    }

    #[allow(clippy::use_self)]
    pub(crate) fn new(layout: Layout) -> (r: Option<Mapper>)
        ensures
            r matches Some(mapper) ==> mapper.layout == layout && mapper.tables == 0 && mapper.mappings@.len() == 0,
    {
        proof {
            use_type_invariant(&layout);
        }
        let covered = layout.covered_clusters();
        if covered > usize::MAX as u64 {
            return None;
        }
        let referenced = vec![false; covered as usize];
        Some(Mapper { layout, tables: 0, referenced, mappings: Vec::new() })
    }

    #[allow(clippy::use_self)]
    pub(crate) fn table(self, entries: &[u64]) -> (r: Result<Mapper, Damage>)
        ensures
            r matches Ok(next) ==> next.layout == self.layout && next.tables == self.tables + 1
                && self.mappings@.is_prefix_of(next.mappings@),
    {
        proof {
            use_type_invariant(&self);
            self.layout.fits_its_disk();
        }
        let ghost before = self.mappings@;
        let layout = self.layout;
        let tables = self.tables;
        let mut referenced = self.referenced;
        let mut mappings = self.mappings;
        if tables >= layout.l1_entries {
            return Err(Damage::BeyondDisk);
        }
        let first = tables * L2_ENTRIES;
        let guests = layout.guest_clusters();
        let metadata = layout.metadata_clusters();
        let covered = layout.covered_clusters();
        let count = if entries.len() < L2_ENTRIES as usize { entries.len() } else { L2_ENTRIES as usize };
        let mut slot: usize = 0;
        while slot < count
            invariant
                layout.shaped(),
                tables < layout.l1_entries,
                first == tables * L2_ENTRIES,
                guests == layout.guests(),
                metadata == layout.metadata(),
                covered == layout.covered(),
                covered <= usize::MAX,
                count <= entries.len(),
                count <= L2_ENTRIES,
                slot <= count,
                before.is_prefix_of(mappings@),
                mapped(layout, referenced@, mappings@, first + slot),
            decreases count - slot,
        {
            let entry = entries[slot];
            let guest = first + slot as u64;
            slot += 1;
            if entry == 0 {
                continue;
            }
            if guest >= guests {
                return Err(Damage::BeyondDisk);
            }
            if entry & COMPRESSED != 0 {
                return Err(Damage::Compressed);
            }
            if entry & !(OFFSET_MASK | COPIED | ZERO) != 0 {
                return Err(Damage::Reserved);
            }
            let offset = entry & OFFSET_MASK;
            if offset == 0 {
                if entry & ZERO != 0 {
                    mappings.push((guest, Mapping::Zero));
                }
                continue;
            }
            if !offset.is_multiple_of(CLUSTER) {
                return Err(Damage::Unaligned);
            }
            let host = offset / CLUSTER;
            if host < metadata || host >= covered {
                return Err(Damage::OutsideData);
            }
            let index = host as usize;
            if referenced[index] {
                return Err(Damage::Shared);
            }
            let ghost old_referenced = referenced@;
            referenced[index] = true;
            proof {
                assert forall|i: int| 0 <= i < mappings@.len() implies in_data(layout, referenced@, #[trigger] mappings@[i].1) by {
                    assert(in_data(layout, old_referenced, mappings@[i].1));
                }
                assert forall|i: int| 0 <= i < mappings@.len() implies apart(#[trigger] mappings@[i].1, Mapping::Data(host))
                    && apart(mappings@[i].1, Mapping::ZeroAt(host)) by {
                    assert(in_data(layout, old_referenced, mappings@[i].1));
                }
            }
            mappings.push((guest, if entry & ZERO != 0 { Mapping::ZeroAt(host) } else { Mapping::Data(host) }));
        }
        Ok(Mapper { layout, tables: tables + 1, referenced, mappings })
    }

    #[allow(clippy::bool_to_int_with_if)]
    pub(crate) fn refcounts(&self) -> (r: (Vec<u16>, u64))
        ensures
            r.0@.len() == self.layout.covered(),
            forall|i: int| 0 <= i < r.0@.len() ==> #[trigger] r.0@[i] == if i < self.layout.metadata() || self.referenced@[i] { 1u16 } else { 0u16 },
            forall|k: int| 0 <= k < self.mappings@.len() ==> match host(#[trigger] self.mappings@[k].1) {
                Some(host) => r.0@[host as int] == 1 && (host + 1) * CLUSTER <= r.1,
                None => true,
            },
            self.layout.metadata() * CLUSTER <= r.1 <= self.layout.covered() * CLUSTER,
    {
        proof {
            use_type_invariant(self);
            self.layout.fits_its_disk();
        }
        let metadata = self.layout.metadata_clusters();
        let covered = self.layout.covered_clusters();
        let mut counts: Vec<u16> = Vec::new();
        let mut last = metadata;
        let mut cluster: u64 = 0;
        while cluster < covered
            invariant
                self.consistent(),
                metadata == self.layout.metadata(),
                covered == self.layout.covered(),
                covered <= 0x200_0000_0000,
                covered <= usize::MAX,
                cluster <= covered,
                counts@.len() == cluster,
                metadata <= last <= covered,
                forall|i: int| 0 <= i < cluster ==> #[trigger] counts@[i] == if i < metadata || self.referenced@[i] { 1u16 } else { 0u16 },
                forall|h: int| 0 <= h < cluster && #[trigger] self.referenced@[h] ==> h < last,
            decreases covered - cluster,
        {
            let referenced = self.referenced[cluster as usize];
            proof {
                assert(referenced == self.referenced@[cluster as int]);
            }
            counts.push(if cluster < metadata || referenced { 1 } else { 0 });
            if referenced {
                last = cluster + 1;
            }
            cluster += 1;
        }
        proof {
            assert forall|k: int| 0 <= k < self.mappings@.len() implies match host(#[trigger] self.mappings@[k].1) {
                Some(host) => counts@[host as int] == 1 && (host + 1) * CLUSTER <= last * CLUSTER,
                None => true,
            } by {
                assert(in_data(self.layout, self.referenced@, self.mappings@[k].1));
            }
        }
        (counts, last * CLUSTER)
    }
}

}

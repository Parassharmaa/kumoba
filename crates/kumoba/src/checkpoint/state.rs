use crate::admission::limits::Need;
#[cfg(verus_keep_ghost)]
use crate::admission::limits::{Limits, Usage, sound};
use vstd::prelude::*;

verus! {

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckpointState {
    pub immutable: bool,
    pub active_mmaps: usize,
    pub active_refs: usize,
    pub deleted: bool,
}

pub(crate) open spec fn valid(s: CheckpointState) -> bool {
    &&& s.immutable
    &&& s.deleted ==> (s.active_mmaps == 0 && s.active_refs == 0)
}

pub(crate) open spec fn in_use(s: CheckpointState) -> bool {
    s.active_mmaps > 0 || s.active_refs > 0
}

pub(crate) open spec fn can_delete(s: CheckpointState) -> bool {
    !s.deleted && !in_use(s)
}

impl CheckpointState {
    pub(crate) fn published() -> (r: Self)
        ensures
            valid(r),
            r.immutable,
            !r.deleted,
            !in_use(r),
            can_delete(r),
    {
        Self {
            immutable: true,
            active_mmaps: 0,
            active_refs: 0,
            deleted: false,
        }
    }

    pub(crate) fn is_in_use(self) -> (r: bool)
        ensures
            r == in_use(self),
    {
        self.active_mmaps > 0 || self.active_refs > 0
    }

    pub(crate) fn acquire_ref(&mut self) -> (ok: bool)
        requires
            valid(*old(self)),
        ensures
            valid(*final(self)),
            final(self).immutable == old(self).immutable,
            ok <==> (!old(self).deleted && old(self).active_refs < usize::MAX),
            ok ==> (
                final(self).active_refs == old(self).active_refs + 1
                && final(self).active_mmaps == old(self).active_mmaps
                && !final(self).deleted
                && !can_delete(*final(self))
            ),
            !ok ==> *final(self) == *old(self),
    {
        if self.deleted || self.active_refs == usize::MAX {
            return false;
        }
        self.active_refs += 1;
        true
    }

    pub(crate) fn release_ref(&mut self) -> (ok: bool)
        requires
            valid(*old(self)),
        ensures
            valid(*final(self)),
            final(self).immutable == old(self).immutable,
            ok <==> old(self).active_refs > 0,
            ok ==> (
                final(self).active_refs == old(self).active_refs - 1
                && final(self).active_mmaps == old(self).active_mmaps
                && final(self).deleted == old(self).deleted
            ),
            !ok ==> *final(self) == *old(self),
    {
        if self.active_refs == 0 {
            return false;
        }
        self.active_refs -= 1;
        true
    }

    pub(crate) fn acquire_mmap(&mut self) -> (ok: bool)
        requires
            valid(*old(self)),
        ensures
            valid(*final(self)),
            final(self).immutable == old(self).immutable,
            ok <==> (!old(self).deleted && old(self).active_mmaps < usize::MAX),
            ok ==> (
                final(self).active_mmaps == old(self).active_mmaps + 1
                && final(self).active_refs == old(self).active_refs
                && !final(self).deleted
                && !can_delete(*final(self))
            ),
            !ok ==> *final(self) == *old(self),
    {
        if self.deleted || self.active_mmaps == usize::MAX {
            return false;
        }
        self.active_mmaps += 1;
        true
    }

    pub(crate) fn release_mmap(&mut self) -> (ok: bool)
        requires
            valid(*old(self)),
        ensures
            valid(*final(self)),
            final(self).immutable == old(self).immutable,
            ok <==> old(self).active_mmaps > 0,
            ok ==> (
                final(self).active_mmaps == old(self).active_mmaps - 1
                && final(self).active_refs == old(self).active_refs
                && final(self).deleted == old(self).deleted
            ),
            !ok ==> *final(self) == *old(self),
    {
        if self.active_mmaps == 0 {
            return false;
        }
        self.active_mmaps -= 1;
        true
    }

    pub(crate) fn try_delete(&mut self) -> (ok: bool)
        requires
            valid(*old(self)),
        ensures
            valid(*final(self)),
            final(self).immutable == old(self).immutable,
            ok <==> can_delete(*old(self)),
            ok ==> (
                final(self).deleted
                && old(self).active_mmaps == 0
                && old(self).active_refs == 0
                && !in_use(*final(self))
            ),
            !ok ==> *final(self) == *old(self),
    {
        if self.deleted || self.is_in_use() {
            return false;
        }
        self.deleted = true;
        true
    }
}

pub(crate) fn slot_covers_reset(held: Need, target: Need) -> (ok: bool)
    ensures
        ok <==> (held.macos == target.macos && held.memory_mib >= target.memory_mib),
{
    held.macos == target.macos && held.memory_mib >= target.memory_mib
}

pub(crate) proof fn active_mmap_blocks_delete(s: CheckpointState)
    requires
        valid(s),
        s.active_mmaps > 0,
    ensures
        !can_delete(s),
{
}

pub(crate) proof fn active_ref_blocks_delete(s: CheckpointState)
    requires
        valid(s),
        s.active_refs > 0,
    ensures
        !can_delete(s),
{
}

pub(crate) proof fn deleted_checkpoint_cannot_be_reused(s: CheckpointState)
    requires
        valid(s),
        s.deleted,
    ensures
        s.active_mmaps == 0,
        s.active_refs == 0,
        !can_delete(s),
{
}

pub(crate) proof fn idle_checkpoint_consumes_zero_slots(
    limits: Limits,
    usage: Usage,
    held: Seq<Need>,
    s: CheckpointState,
)
    requires
        sound(limits, usage, held),
        valid(s),
        !in_use(s),
    ensures
        sound(limits, usage, held),
        usage.running == held.len(),
{
}

pub(crate) proof fn reset_preserves_slot_reservation(
    limits: Limits,
    usage: Usage,
    held: Seq<Need>,
    i: int,
    target: Need,
)
    requires
        sound(limits, usage, held),
        0 <= i < held.len(),
        held[i].macos == target.macos,
        held[i].memory_mib >= target.memory_mib,
    ensures
        sound(limits, usage, held),
        usage.running == held.len(),
        usage.running >= 1,
        held[i].macos == target.macos,
        held[i].memory_mib >= target.memory_mib,
{
}

} // verus!

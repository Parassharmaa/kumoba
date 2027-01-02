use crate::admission::limits::Need;
#[cfg(verus_keep_ghost)]
use crate::admission::limits::{
    Limits, Usage, a_release_of_a_held_slot_never_underflows, macos_of, memory_of, returned, sound,
};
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

pub(crate) proof fn acquire_then_release_ref_restores_deletable(s: CheckpointState)
    requires
        valid(s),
        can_delete(s),
    ensures
        ({
            let s1 = CheckpointState { active_refs: (s.active_refs + 1) as usize, ..s };
            let s2 = CheckpointState { active_refs: (s1.active_refs - 1) as usize, ..s1 };
            valid(s1) && !can_delete(s1) && s2 == s && can_delete(s2)
        }),
{
}

pub(crate) proof fn acquire_then_release_mmap_restores_deletable(s: CheckpointState)
    requires
        valid(s),
        can_delete(s),
    ensures
        ({
            let s1 = CheckpointState { active_mmaps: (s.active_mmaps + 1) as usize, ..s };
            let s2 = CheckpointState { active_mmaps: (s1.active_mmaps - 1) as usize, ..s1 };
            valid(s1) && !can_delete(s1) && s2 == s && can_delete(s2)
        }),
{
}

proof fn replace_slot_usage(held: Seq<Need>, i: int, target: Need)
    requires
        0 <= i < held.len(),
        held[i].macos == target.macos,
        held[i].memory_mib >= target.memory_mib,
    ensures
        held.update(i, target).len() == held.len(),
        macos_of(held.update(i, target)) == macos_of(held),
        memory_of(held.update(i, target)) == memory_of(held) - held[i].memory_mib + target.memory_mib,
        memory_of(held.update(i, target)) <= memory_of(held),
    decreases held.len(),
{
    let updated = held.update(i, target);
    if i == held.len() - 1 {
        assert(updated.drop_last() =~= held.drop_last());
        assert(updated.last() == target);
    } else {
        replace_slot_usage(held.drop_last(), i, target);
        assert(updated.drop_last() =~= held.drop_last().update(i, target));
        assert(updated.last() == held.last());
    }
}

pub(crate) proof fn reset_reusing_slot_preserves_soundness(
    limits: Limits,
    usage: Usage,
    held: Seq<Need>,
    i: int,
    target: Need,
    after: Usage,
)
    requires
        sound(limits, usage, held),
        0 <= i < held.len(),
        held[i].macos == target.macos,
        held[i].memory_mib >= target.memory_mib,
        after.running == usage.running,
        after.macos == usage.macos,
        after.memory_mib == usage.memory_mib - held[i].memory_mib + target.memory_mib,
    ensures
        sound(limits, after, held.update(i, target)),
        after.memory_mib <= usage.memory_mib,
{
    replace_slot_usage(held, i, target);
}

pub(crate) proof fn reset_failure_release_keeps_ledger_sound(
    limits: Limits,
    usage: Usage,
    held: Seq<Need>,
    i: int,
    released: Usage,
)
    requires
        sound(limits, usage, held),
        0 <= i < held.len(),
        returned(usage, held[i], released),
    ensures
        sound(limits, released, held.remove(i)),
{
    a_release_of_a_held_slot_never_underflows(limits, usage, held, i, released);
}

} // verus!

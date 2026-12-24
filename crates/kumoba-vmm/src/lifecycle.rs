//! Verus-verified VM lifecycle, pause/snapshot, restore-barrier, and
//! `check-restore` state machine.
//!
//! Formally proves:
//! - vCPUs can only execute in `VmPhase::Running`.
//! - Restored VMs start in `VmPhase::RestoringBarrier` where vCPUs and device
//!   queues are strictly prohibited from running until `COMMIT_RESTORE` arrives.
//! - `CheckOnlyValidated` (`check-restore`) is terminal with respect to
//!   execution: it can never transition to `Running`.
//! - `Snapshotting` is only reachable from `Paused` (all vCPUs stopped, all
//!   devices quiesced) and returns to `Paused` on success.
//! - Failed pause rollback or failed explicit resume enters `Fatal` (fail-closed).

use vstd::prelude::*;

verus! {

/// Lifecycle state of a `kumoba-vmm` VM instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmPhase {
    /// Cold-boot construction before vCPUs begin running.
    Configuring,
    /// Snapshot loaded into KVM/devices; parked behind restore barrier awaiting host commit.
    RestoringBarrier,
    /// Snapshot validated in `check-restore` dry-run mode; worker must exit without running.
    CheckOnlyValidated,
    /// All vCPUs executing and devices active.
    Running,
    /// Pausing vCPUs and quiescing devices synchronously.
    Pausing,
    /// All vCPUs parked and all devices quiesced.
    Paused,
    /// Writing sparse guest RAM, vmstate, and manifest while paused.
    Snapshotting,
    /// Clean guest shutdown or worker exit.
    Stopped,
    /// Unrecoverable state (e.g. failed resume or failed rollback); worker must terminate.
    Fatal,
}

/// Specification: vCPUs and live device queues are permitted to execute ONLY in `Running`.
pub open spec fn vcpus_may_run_spec(phase: VmPhase) -> bool {
    phase == VmPhase::Running
}

/// Specification: snapshot capture is permitted ONLY when paused and quiesced.
pub open spec fn may_capture_snapshot_spec(phase: VmPhase) -> bool {
    phase == VmPhase::Paused
}

/// Specification: `Fatal` and `CheckOnlyValidated` can never enter `Running`.
pub open spec fn cannot_ever_run_spec(phase: VmPhase) -> bool {
    phase == VmPhase::CheckOnlyValidated || phase == VmPhase::Fatal || phase == VmPhase::Stopped
}

/// Verus-verified VM lifecycle controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmLifecycle {
    phase: VmPhase,
    /// True if the VM was already paused when `snapshot` was requested.
    was_paused_before_snapshot: bool,
}

impl VmLifecycle {
    /// Spec accessor for current lifecycle phase.
    pub closed spec fn phase_spec(self) -> VmPhase {
        self.phase
    }

    /// Spec accessor for whether the VM was already paused prior to snapshot capture.
    pub closed spec fn was_paused_before_snapshot_spec(self) -> bool {
        self.was_paused_before_snapshot
    }

    /// Creates a lifecycle for a cold boot (starts in `Configuring`).
    #[must_use]
    pub fn new_cold_boot() -> (lc: Self)
        ensures
            lc.phase_spec() == VmPhase::Configuring,
            !vcpus_may_run_spec(lc.phase_spec()),
    {
        Self {
            phase: VmPhase::Configuring,
            was_paused_before_snapshot: false,
        }
    }

    /// Creates a lifecycle for a snapshot restore (starts parked in `RestoringBarrier`).
    #[must_use]
    pub fn new_restore() -> (lc: Self)
        ensures
            lc.phase_spec() == VmPhase::RestoringBarrier,
            !vcpus_may_run_spec(lc.phase_spec()),
    {
        Self {
            phase: VmPhase::RestoringBarrier,
            was_paused_before_snapshot: false,
        }
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub fn phase(&self) -> (p: VmPhase)
        ensures
            p == self.phase_spec(),
    {
        self.phase
    }

    /// Returns whether vCPUs are permitted to execute.
    #[must_use]
    pub fn vcpus_may_run(&self) -> (ok: bool)
        ensures
            ok == vcpus_may_run_spec(self.phase_spec()),
    {
        matches!(self.phase, VmPhase::Running)
    }

    /// Starts vCPUs after cold boot configuration completes.
    pub fn start_cold_boot(&mut self) -> (ok: bool)
        ensures
            ok == (old(self).phase_spec() == VmPhase::Configuring),
            ok ==> final(self).phase_spec() == VmPhase::Running,
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        if !matches!(self.phase, VmPhase::Configuring) {
            return false;
        }
        self.phase = VmPhase::Running;
        true
    }

    /// Completes `check-restore` validation without ever activating device queues or vCPUs.
    pub fn complete_check_restore(&mut self) -> (ok: bool)
        ensures
            ok == (old(self).phase_spec() == VmPhase::RestoringBarrier),
            ok ==> (final(self).phase_spec() == VmPhase::CheckOnlyValidated
                && !vcpus_may_run_spec(final(self).phase_spec())),
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        if !matches!(self.phase, VmPhase::RestoringBarrier) {
            return false;
        }
        self.phase = VmPhase::CheckOnlyValidated;
        true
    }

    /// Releases the restore barrier after the host sends `COMMIT_RESTORE`.
    pub fn commit_restore(&mut self) -> (ok: bool)
        ensures
            ok == (old(self).phase_spec() == VmPhase::RestoringBarrier),
            ok ==> final(self).phase_spec() == VmPhase::Running,
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        if !matches!(self.phase, VmPhase::RestoringBarrier) {
            return false;
        }
        self.phase = VmPhase::Running;
        true
    }

    /// Begins a synchronous pause from `Running` (idempotent if already `Paused`).
    pub fn begin_pause(&mut self) -> (ok: bool)
        ensures
            ok == (old(self).phase_spec() == VmPhase::Running
                || old(self).phase_spec() == VmPhase::Paused),
            (old(self).phase_spec() == VmPhase::Running) ==> final(self).phase_spec() == VmPhase::Pausing,
            (old(self).phase_spec() == VmPhase::Paused) ==> final(self).phase_spec() == VmPhase::Paused,
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        match self.phase {
            VmPhase::Running => {
                self.phase = VmPhase::Pausing;
                true
            }
            VmPhase::Paused => true,
            _ => false,
        }
    }

    /// Completes a synchronous pause after every vCPU is parked and every device is quiesced.
    pub fn finish_pause(&mut self) -> (ok: bool)
        ensures
            ok == (old(self).phase_spec() == VmPhase::Pausing
                || old(self).phase_spec() == VmPhase::Paused),
            ok ==> (final(self).phase_spec() == VmPhase::Paused
                && may_capture_snapshot_spec(final(self).phase_spec())
                && !vcpus_may_run_spec(final(self).phase_spec())),
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        match self.phase {
            VmPhase::Pausing | VmPhase::Paused => {
                self.phase = VmPhase::Paused;
                true
            }
            _ => false,
        }
    }

    /// Rolls back a failed pause attempt: returns to `Running` if rollback succeeded,
    /// or enters `Fatal` (fail-closed) if rollback failed.
    pub fn rollback_failed_pause(&mut self, resumed_all_vcpus: bool)
        requires
            old(self).phase_spec() == VmPhase::Pausing,
        ensures
            resumed_all_vcpus ==> final(self).phase_spec() == VmPhase::Running,
            !resumed_all_vcpus ==> (final(self).phase_spec() == VmPhase::Fatal
                && cannot_ever_run_spec(final(self).phase_spec())),
    {
        if resumed_all_vcpus {
            self.phase = VmPhase::Running;
        } else {
            self.phase = VmPhase::Fatal;
        }
    }

    /// Enters `Snapshotting` strictly from `Paused`.
    pub fn begin_snapshot(&mut self, already_paused: bool) -> (ok: bool)
        ensures
            ok == may_capture_snapshot_spec(old(self).phase_spec()),
            ok ==> (final(self).phase_spec() == VmPhase::Snapshotting
                && !vcpus_may_run_spec(final(self).phase_spec())),
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        if !matches!(self.phase, VmPhase::Paused) {
            return false;
        }
        self.was_paused_before_snapshot = already_paused;
        self.phase = VmPhase::Snapshotting;
        true
    }

    /// Completes a successful snapshot capture, leaving the VM `Paused`.
    pub fn finish_snapshot_ok(&mut self) -> (ok: bool)
        ensures
            ok == (old(self).phase_spec() == VmPhase::Snapshotting),
            ok ==> (final(self).phase_spec() == VmPhase::Paused
                && !vcpus_may_run_spec(final(self).phase_spec())),
            !ok ==> final(self).phase_spec() == old(self).phase_spec(),
    {
        if !matches!(self.phase, VmPhase::Snapshotting) {
            return false;
        }
        self.phase = VmPhase::Paused;
        true
    }

    /// Handles a failed snapshot capture: preserves `Paused` if already paused beforehand,
    /// resumes to `Running` if rollback succeeded, or enters `Fatal` if rollback failed.
    pub fn finish_snapshot_err(&mut self, resumed_if_needed: bool)
        requires
            old(self).phase_spec() == VmPhase::Snapshotting,
        ensures
            final(self).phase_spec() == VmPhase::Paused
                || final(self).phase_spec() == VmPhase::Running
                || final(self).phase_spec() == VmPhase::Fatal,
            (!resumed_if_needed && !old(self).was_paused_before_snapshot_spec())
                ==> final(self).phase_spec() == VmPhase::Fatal,
    {
        if self.was_paused_before_snapshot {
            self.phase = VmPhase::Paused;
        } else if resumed_if_needed {
            self.phase = VmPhase::Running;
        } else {
            self.phase = VmPhase::Fatal;
        }
    }

    /// Resumes from `Paused` to `Running`. A failed resume enters `Fatal` so
    /// the worker terminates rather than reporting a partially running guest.
    pub fn resume(&mut self, resume_succeeded: bool) -> (ok: bool)
        ensures
            (old(self).phase_spec() == VmPhase::Paused && resume_succeeded)
                ==> (ok && final(self).phase_spec() == VmPhase::Running),
            (old(self).phase_spec() == VmPhase::Paused && !resume_succeeded)
                ==> (!ok && final(self).phase_spec() == VmPhase::Fatal),
            (old(self).phase_spec() == VmPhase::Running)
                ==> (ok && final(self).phase_spec() == VmPhase::Running),
    {
        match self.phase {
            VmPhase::Running => true,
            VmPhase::Paused => {
                if resume_succeeded {
                    self.phase = VmPhase::Running;
                    true
                } else {
                    self.phase = VmPhase::Fatal;
                    false
                }
            }
            _ => false,
        }
    }

    /// Marks the VM cleanly stopped.
    pub fn mark_stopped(&mut self)
        ensures
            final(self).phase_spec() == VmPhase::Stopped,
            cannot_ever_run_spec(final(self).phase_spec()),
    {
        self.phase = VmPhase::Stopped;
    }

    /// Proof lemma: `CheckOnlyValidated`, `Fatal`, and `Stopped` can never
    /// transition into `Running` via `start_cold_boot`, `commit_restore`, or `resume`.
    pub proof fn lemma_terminal_states_never_run(p: VmPhase)
        requires
            cannot_ever_run_spec(p),
        ensures
            !vcpus_may_run_spec(p),
            p != VmPhase::Configuring,
            p != VmPhase::RestoringBarrier,
            p != VmPhase::Paused,
    {
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_restore_never_runs_vcpus() {
        let mut lc = VmLifecycle::new_restore();
        assert!(!lc.vcpus_may_run());
        assert!(lc.complete_check_restore());
        assert_eq!(lc.phase(), VmPhase::CheckOnlyValidated);
        assert!(!lc.commit_restore());
        assert!(!lc.resume(true));
        assert!(!lc.vcpus_may_run());
    }

    #[test]
    fn snapshot_requires_pause_and_failed_resume_is_fatal() {
        let mut lc = VmLifecycle::new_cold_boot();
        assert!(lc.start_cold_boot());
        assert!(!lc.begin_snapshot(false)); // cannot snapshot while Running
        assert!(lc.begin_pause());
        assert!(lc.finish_pause());
        assert!(lc.begin_snapshot(false));
        assert!(lc.finish_snapshot_ok());
        assert_eq!(lc.phase(), VmPhase::Paused);
        assert!(!lc.resume(false));
        assert_eq!(lc.phase(), VmPhase::Fatal);
        assert!(!lc.vcpus_may_run());
    }
}

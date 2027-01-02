use vstd::prelude::*;

verus! {

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapState {
    Running,
    Stopped,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryCause {
    MaxLifetime,
    LeaseExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapAction {
    Stop,
    Hibernate,
    Delete,
    ForceExpire {
        cause: ExpiryCause,
        delete: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntrySnapshot {
    pub activity_ms: u64,
    pub stopped_at_ms: u64,
    pub operations: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadlinePolicy {
    pub auto_stop_minutes: u32,
    pub auto_hibernate_minutes: u32,
    pub auto_delete_minutes: Option<u32>,
    pub expires_at_ms: Option<u64>,
    pub lease_expires_at_ms: Option<u64>,
    pub delete_on_expiry: bool,
}

pub open spec fn max_lifetime_due(policy: DeadlinePolicy, now_ms: u64) -> bool {
    policy.expires_at_ms matches Some(exp) && now_ms >= exp
}

pub open spec fn lease_due(policy: DeadlinePolicy, now_ms: u64) -> bool {
    policy.lease_expires_at_ms matches Some(exp) && now_ms >= exp
}

pub open spec fn immediate_delete(policy: DeadlinePolicy) -> bool {
    policy.delete_on_expiry || policy.auto_delete_minutes == Some(0u32)
}

pub open spec fn hard_reap_due(state: ReapState, policy: DeadlinePolicy, now_ms: u64) -> bool {
    match state {
        ReapState::Running => max_lifetime_due(policy, now_ms) || lease_due(policy, now_ms),
        ReapState::Stopped => {
            immediate_delete(policy)
                && (max_lifetime_due(policy, now_ms) || lease_due(policy, now_ms))
        }
        ReapState::Deleted => false,
    }
}

pub open spec fn idle_due(snapshot: EntrySnapshot, now_ms: u64, idle_ms: u64) -> bool {
    let elapsed = if now_ms >= snapshot.activity_ms {
        (now_ms - snapshot.activity_ms) as int
    } else {
        0int
    };
    snapshot.operations == 0 && elapsed >= idle_ms as int
}

pub open spec fn stopped_delete_due(snapshot: EntrySnapshot, policy: DeadlinePolicy, now_ms: u64) -> bool {
    match policy.auto_delete_minutes {
        Some(delete_after) => {
            let threshold = (delete_after as u64) * 60_000;
            let elapsed = if now_ms >= snapshot.stopped_at_ms {
                (now_ms - snapshot.stopped_at_ms) as int
            } else {
                0int
            };
            snapshot.operations == 0 && snapshot.stopped_at_ms > 0 && elapsed >= threshold as int
        }
        None => false,
    }
}

pub fn hard_deadline_elapsed(
    expires_at_ms: Option<u64>,
    lease_expires_at_ms: Option<u64>,
    now_ms: u64,
) -> (r: bool)
    ensures
        r <==> ((expires_at_ms matches Some(exp) && now_ms >= exp)
            || (lease_expires_at_ms matches Some(exp) && now_ms >= exp)),
{
    let exp_due = match expires_at_ms {
        Some(exp) => now_ms >= exp,
        None => false,
    };
    let lease_due = match lease_expires_at_ms {
        Some(exp) => now_ms >= exp,
        None => false,
    };
    exp_due || lease_due
}

pub fn compute_deadline_ms(now_ms: u64, duration_seconds: u64) -> (r: u64)
    ensures
        r >= now_ms,
        now_ms as int + duration_seconds as int * 1000 <= u64::MAX as int
            ==> r as int == now_ms as int + duration_seconds as int * 1000,
        now_ms as int + duration_seconds as int * 1000 > u64::MAX as int
            ==> r == u64::MAX,
{
    let delta = duration_seconds.saturating_mul(1000);
    now_ms.saturating_add(delta)
}

pub fn idle_for(snapshot: EntrySnapshot, now_ms: u64, idle_ms: u64) -> (r: bool)
    ensures
        r == idle_due(snapshot, now_ms, idle_ms),
{
    snapshot.operations == 0 && now_ms.saturating_sub(snapshot.activity_ms) >= idle_ms
}

#[allow(clippy::cast_lossless)]
pub fn decide_reap(
    state: ReapState,
    policy: DeadlinePolicy,
    snapshot: EntrySnapshot,
    now_ms: u64,
) -> (r: Option<ReapAction>)
    ensures
        state == ReapState::Deleted ==> r is None,
        (r matches Some(ReapAction::ForceExpire { .. })) <==> hard_reap_due(state, policy, now_ms),
        state == ReapState::Running && max_lifetime_due(policy, now_ms)
            ==> r == Some(ReapAction::ForceExpire {
                cause: ExpiryCause::MaxLifetime,
                delete: immediate_delete(policy),
            }),
        state == ReapState::Running
            && !max_lifetime_due(policy, now_ms)
            && lease_due(policy, now_ms)
            ==> r == Some(ReapAction::ForceExpire {
                cause: ExpiryCause::LeaseExpired,
                delete: immediate_delete(policy),
            }),
        state == ReapState::Stopped
            && immediate_delete(policy)
            && max_lifetime_due(policy, now_ms)
            ==> r == Some(ReapAction::ForceExpire {
                cause: ExpiryCause::MaxLifetime,
                delete: true,
            }),
        state == ReapState::Stopped
            && immediate_delete(policy)
            && !max_lifetime_due(policy, now_ms)
            && lease_due(policy, now_ms)
            ==> r == Some(ReapAction::ForceExpire {
                cause: ExpiryCause::LeaseExpired,
                delete: true,
            }),
        (r == Some(ReapAction::Hibernate)) <==> (
            state == ReapState::Running
            && !hard_reap_due(state, policy, now_ms)
            && policy.auto_hibernate_minutes > 0
            && idle_due(snapshot, now_ms, ((policy.auto_hibernate_minutes as u64) * 60_000u64) as u64)
        ),
        (r == Some(ReapAction::Stop)) <==> (
            state == ReapState::Running
            && !hard_reap_due(state, policy, now_ms)
            && policy.auto_hibernate_minutes == 0
            && policy.auto_stop_minutes > 0
            && idle_due(snapshot, now_ms, ((policy.auto_stop_minutes as u64) * 60_000u64) as u64)
        ),
        (r == Some(ReapAction::Delete)) <==> (
            state == ReapState::Stopped
            && !hard_reap_due(state, policy, now_ms)
            && stopped_delete_due(snapshot, policy, now_ms)
        ),
        matches!(r, Some(ReapAction::Stop | ReapAction::Hibernate | ReapAction::Delete))
            ==> snapshot.operations == 0,
        snapshot.operations > 0 && !hard_reap_due(state, policy, now_ms)
            ==> r is None,
{
    if matches!(state, ReapState::Deleted) {
        return None;
    }

    let delete_now = policy.delete_on_expiry
        || match policy.auto_delete_minutes {
            Some(m) => m == 0,
            None => false,
        };
    let lifetime_expired = match policy.expires_at_ms {
        Some(exp) => now_ms >= exp,
        None => false,
    };
    let lease_expired = match policy.lease_expires_at_ms {
        Some(exp) => now_ms >= exp,
        None => false,
    };

    match state {
        ReapState::Running => {
            if lifetime_expired {
                return Some(ReapAction::ForceExpire {
                    cause: ExpiryCause::MaxLifetime,
                    delete: delete_now,
                });
            }
            if lease_expired {
                return Some(ReapAction::ForceExpire {
                    cause: ExpiryCause::LeaseExpired,
                    delete: delete_now,
                });
            }
        }
        ReapState::Stopped => {
            if delete_now {
                if lifetime_expired {
                    return Some(ReapAction::ForceExpire {
                        cause: ExpiryCause::MaxLifetime,
                        delete: true,
                    });
                }
                if lease_expired {
                    return Some(ReapAction::ForceExpire {
                        cause: ExpiryCause::LeaseExpired,
                        delete: true,
                    });
                }
            }
        }
        ReapState::Deleted => return None,
    }

    if snapshot.operations > 0 {
        return None;
    }

    match state {
        ReapState::Running => {
            if policy.auto_hibernate_minutes > 0 {
                let threshold = (policy.auto_hibernate_minutes as u64) * 60_000;
                if idle_for(snapshot, now_ms, threshold) {
                    Some(ReapAction::Hibernate)
                } else {
                    None
                }
            } else if policy.auto_stop_minutes > 0 {
                let threshold = (policy.auto_stop_minutes as u64) * 60_000;
                if idle_for(snapshot, now_ms, threshold) {
                    Some(ReapAction::Stop)
                } else {
                    None
                }
            } else {
                None
            }
        }
        ReapState::Stopped => match policy.auto_delete_minutes {
            Some(delete_after) => {
                let threshold = (delete_after as u64) * 60_000;
                if snapshot.stopped_at_ms > 0
                    && now_ms.saturating_sub(snapshot.stopped_at_ms) >= threshold
                {
                    Some(ReapAction::Delete)
                } else {
                    None
                }
            }
            None => None,
        },
        ReapState::Deleted => None,
    }
}

} // verus!

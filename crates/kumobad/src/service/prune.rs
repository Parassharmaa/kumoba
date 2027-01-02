use super::{
    ApiError, ApiResult, Entry, ExpiryCause, Pruned, PrunedSandbox, ReapAction, Service, Stale,
    log, now_ms, reap_action, stopped_since,
};
use crate::{
    events::{DeleteReason, StopReason},
    model::Meta,
};
use kumoba::State;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

#[cfg(test)]
const REAP_PARALLEL: usize = 32;
const MAINTENANCE_INTERVAL_MS: u64 = 30_000;
const EXPIRY_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const EXPIRY_GRACE_STOP: Duration = Duration::from_secs(5);

struct InFlightGuard<'a> {
    set: &'a std::sync::Mutex<std::collections::HashSet<String>>,
    id: String,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl Service {
    #[cfg(test)]
    pub async fn reap(self: &Arc<Self>) {
        self.reap_hard_deadlines_awaited(REAP_PARALLEL).await;
        self.reap_idle_inner(REAP_PARALLEL, true).await;
    }

    pub async fn reap_with_parallelism(self: &Arc<Self>, parallel: usize) {
        self.reap_idle_inner(parallel.max(1), false).await;
    }

    pub fn reap_hard_deadlines(self: &Arc<Self>, parallel: usize) {
        let service = self.clone();
        let parallel = parallel.max(1);
        tokio::spawn(async move {
            service.spawn_hard_deadline_reaps(parallel, false).await;
        });
    }

    #[cfg(test)]
    async fn reap_hard_deadlines_awaited(self: &Arc<Self>, parallel: usize) {
        self.spawn_hard_deadline_reaps(parallel.max(1), true).await;
    }

    async fn spawn_hard_deadline_reaps(self: &Arc<Self>, parallel: usize, wait: bool) {
        let now = now_ms();
        let due: Vec<(String, Arc<Entry>)> = self
            .entries
            .read()
            .await
            .iter()
            .filter(|(_, entry)| entry.hard_deadline_due(now))
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        if due.is_empty() {
            return;
        }
        let slots = Arc::new(tokio::sync::Semaphore::new(parallel));
        let mut tasks = tokio::task::JoinSet::new();
        for (id, entry) in due {
            {
                let mut in_flight = self
                    .hard_reap_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !in_flight.insert(id.clone()) {
                    continue;
                }
            }
            let service = self.clone();
            let slots = slots.clone();
            let fut = async move {
                let _guard = InFlightGuard {
                    set: &service.hard_reap_in_flight,
                    id: id.clone(),
                };
                let _permit = slots
                    .acquire_owned()
                    .await
                    .expect("hard reap semaphore is never closed");
                service.reap_hard_entry(&id, &entry, now).await;
            };
            if wait {
                tasks.spawn(fut);
            } else {
                tokio::spawn(fut);
            }
        }
        if wait {
            while tasks.join_next().await.is_some() {}
        }
    }

    async fn stop_for_expiry(
        &self,
        entry: &Entry,
        sandbox: &mut kumoba::Sandbox,
        reason: StopReason,
    ) -> kumoba::Result<State> {
        let graceful =
            tokio::time::timeout(EXPIRY_GRACE_STOP, self.halt(entry, sandbox, reason)).await;
        if let Ok(Ok(state)) = graceful {
            Ok(state)
        } else {
            if matches!(sandbox.state(), Ok(State::Running)) {
                sandbox.force_stop().await?;
            }
            self.stopped_async(entry, sandbox, reason).await
        }
    }

    async fn reap_hard_entry(self: &Arc<Self>, id: &str, entry: &Arc<Entry>, now: u64) {
        let Ok(mut sandbox) = tokio::time::timeout(EXPIRY_LOCK_TIMEOUT, entry.sandbox.lock()).await
        else {
            return;
        };
        let Ok(state) = self.observe_async(entry, &mut sandbox).await else {
            return;
        };
        let Some(ReapAction::ForceExpire { cause, delete }) =
            reap_action(state, &entry.meta(), entry.snapshot(), now)
        else {
            return;
        };
        let (stop_reason, delete_reason, stop_event, delete_event) = match cause {
            ExpiryCause::MaxLifetime => (
                StopReason::MaxLifetime,
                DeleteReason::MaxLifetime,
                "max_lifetime_stop",
                "max_lifetime_delete",
            ),
            ExpiryCause::LeaseExpired => (
                StopReason::LeaseExpired,
                DeleteReason::LeaseExpired,
                "lease_expired_stop",
                "lease_expired_delete",
            ),
        };
        if state == State::Running {
            let result = self.stop_for_expiry(entry, &mut sandbox, stop_reason).await;
            let failed = result.is_err();
            log(stop_event, id, result.err().map(ApiError::from));
            if failed {
                return;
            }
        }
        if delete {
            let result = sandbox.delete().await;
            if result.is_ok() {
                entry.set_last_state(State::Deleted);
                self.unmark_running(entry);
            }
            drop(sandbox);
            #[cfg(test)]
            let _gate = self.delete_gate.read().await;
            if result.is_ok() {
                self.forget(id, entry, Some(delete_reason)).await;
            }
            log(delete_event, id, result.err().map(ApiError::from));
        }
    }

    async fn run_reap_maintenance(&self) {
        self.beat_async().await;
        self.flush_dropped_markers().await;
        let access_log = self.access_log.clone();
        let now = now_ms();
        if let Ok(Err(error)) =
            tokio::task::spawn_blocking(move || access_log.prune(now, crate::access_log::RETENTION))
                .await
        {
            log("access_log_prune_failed", "", Some(ApiError::Io(error)));
        }
        self.events.flush_dropped_async(now_ms()).await;
        let events = self.events.clone();
        let now = now_ms();
        if let Ok(Err(error)) = tokio::task::spawn_blocking(move || events.prune(now)).await {
            log("event_log_prune_failed", "", Some(ApiError::Io(error)));
        }
    }

    async fn reap_entry(self: &Arc<Self>, id: &str, entry: &Arc<Entry>, now: u64) {
        let Ok(mut sandbox) = entry.sandbox.try_lock() else {
            return;
        };
        let Ok(state) = self.observe_async(entry, &mut sandbox).await else {
            return;
        };
        match reap_action(state, &entry.meta(), entry.snapshot(), now) {
            Some(ReapAction::ForceExpire { .. }) => {
                drop(sandbox);
                self.reap_hard_entry(id, entry, now).await;
                return;
            }
            Some(ReapAction::Stop) => {
                let result = self.halt(entry, &mut sandbox, StopReason::AutoStop).await;
                log("auto_stop", id, result.err().map(ApiError::from));
                return;
            }
            Some(ReapAction::Hibernate) => {
                let result = self.hibernate_locked(entry, &mut sandbox).await;
                log("auto_hibernate", id, result.err());
                return;
            }
            Some(ReapAction::Delete) => {}
            None => return,
        }
        let stopped_at = entry.stopped_at_ms.load(Ordering::SeqCst);
        drop(sandbox);
        if let Some(result) = self
            .delete_if_stopped(id, entry, None, |entry| {
                entry.stopped_at_ms.load(Ordering::SeqCst) == stopped_at
                    && reap_action(State::Stopped, &entry.meta(), entry.snapshot(), now)
                        == Some(ReapAction::Delete)
            })
            .await
        {
            log("auto_delete", id, result.err());
        }
    }

    async fn reap_idle_inner(self: &Arc<Self>, parallel: usize, force_maintenance: bool) {
        let now = now_ms();
        let last = self.last_maintenance_ms.load(Ordering::SeqCst);
        if force_maintenance || last == 0 || now.saturating_sub(last) >= MAINTENANCE_INTERVAL_MS {
            self.last_maintenance_ms.store(now, Ordering::SeqCst);
            self.run_reap_maintenance().await;
        }
        let entries: Vec<(String, Arc<Entry>)> = self
            .entries
            .read()
            .await
            .iter()
            .filter(|(_, entry)| {
                entry.in_running.load(Ordering::SeqCst)
                    || entry
                        .meta
                        .lock()
                        .expect("meta lock")
                        .auto_delete_minutes
                        .is_some()
            })
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        let now = now_ms();
        let slots = Arc::new(tokio::sync::Semaphore::new(parallel));
        let mut tasks = tokio::task::JoinSet::new();
        for (id, entry) in entries {
            let service = self.clone();
            let slots = slots.clone();
            tasks.spawn(async move {
                let _permit = slots
                    .acquire_owned()
                    .await
                    .expect("reap semaphore is never closed");
                service.reap_entry(&id, &entry, now).await;
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    async fn delete_if_stopped(
        &self,
        id: &str,
        entry: &Entry,
        reason: Option<DeleteReason>,
        unchanged: impl FnOnce(&Entry) -> bool,
    ) -> Option<ApiResult<()>> {
        let Ok(mut sandbox) = entry.sandbox.try_lock() else {
            return None;
        };
        if !matches!(sandbox.state(), Ok(State::Stopped))
            || !unchanged(entry)
            || entry.operations.load(Ordering::SeqCst) > 0
        {
            return None;
        }
        let result = sandbox.delete().await;
        if result.is_ok() {
            entry.set_last_state(State::Deleted);
            self.unmark_running(entry);
        }
        drop(sandbox);
        #[cfg(test)]
        let _gate = self.delete_gate.read().await;
        if result.is_ok() {
            self.forget(id, entry, reason).await;
        }
        Some(result.map_err(ApiError::from))
    }

    pub async fn disk(&self) -> Option<crate::host::Disk> {
        let space = match self.runtime.disk_space() {
            Ok(space) => {
                if self.disk_unreadable.swap(false, Ordering::SeqCst) {
                    log("disk_space_readable", "", None);
                }
                space
            }
            Err(error) => {
                if !self.disk_unreadable.swap(true, Ordering::SeqCst) {
                    log("disk_space_unreadable", "", Some(error.into()));
                }
                return None;
            }
        };
        let stopped_sandbox_bytes = self
            .entries
            .read()
            .await
            .values()
            .map(|entry| entry.stopped_disk_bytes.load(Ordering::SeqCst))
            .sum();
        Some(crate::host::Disk {
            free_bytes: space.free_bytes,
            total_bytes: space.total_bytes,
            stopped_sandbox_bytes,
            min_free_bytes: self.runtime.min_free_disk_bytes(),
        })
    }

    pub(super) async fn stale_stopped(
        &self,
        older_than_ms: u64,
        since: fn(&Meta) -> u64,
    ) -> Vec<Stale> {
        let entries: Vec<(String, Arc<Entry>)> = self
            .entries
            .read()
            .await
            .iter()
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        let now = now_ms();
        let mut stale = Vec::new();
        for (id, entry) in entries {
            let meta = entry.meta();
            let counted_from = since(&meta);
            if meta.ephemeral
                || meta.running()
                || now.saturating_sub(counted_from) < older_than_ms
                || !matches!(self.try_observe(&entry), Ok(Some(State::Stopped)))
            {
                continue;
            }
            stale.push(Stale {
                since: counted_from,
                stopped: stopped_since(&meta),
                id,
                entry,
            });
        }
        stale.sort_by(|left, right| {
            left.since
                .cmp(&right.since)
                .then_with(|| left.id.cmp(&right.id))
        });
        stale
    }

    pub(super) async fn delete_stale(
        &self,
        stale: &Stale,
        reason: Option<DeleteReason>,
    ) -> Option<ApiResult<()>> {
        self.delete_if_stopped(&stale.id, &stale.entry, reason, |entry| {
            let meta = entry.meta();
            !meta.ephemeral && !meta.running() && stopped_since(&meta) == stale.stopped
        })
        .await
    }

    pub async fn prune_stopped(&self, older_than_ms: u64, dry_run: bool) -> ApiResult<Pruned> {
        self.admit_lifecycle()?;
        let mut pruned = Pruned {
            dry_run,
            sandboxes: Vec::new(),
            freed_bytes: 0,
        };
        for stale in self.stale_stopped(older_than_ms, stopped_since).await {
            let meta = stale.entry.meta();
            let bytes = stale.entry.stopped_disk_bytes.load(Ordering::SeqCst);
            if !dry_run {
                match self.delete_stale(&stale, None).await {
                    Some(Ok(())) => log("pruned", &stale.id, None),
                    Some(Err(error)) => {
                        log("prune_failed", &stale.id, Some(error));
                        continue;
                    }
                    None => continue,
                }
            }
            pruned.freed_bytes += bytes;
            pruned.sandboxes.push(PrunedSandbox {
                id: stale.id,
                created_at_ms: meta.created_at_ms,
                stopped_at_ms: meta.stopped_at_ms,
                bytes,
            });
        }
        Ok(pruned)
    }
}

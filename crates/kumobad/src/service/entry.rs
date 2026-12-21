use super::{ApiError, ApiResult, Drain, state_name};
use crate::{
    events::StopReason,
    model::{Meta, Summary},
};
use kumoba::{Sandbox, SecretId, State};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

pub const UPLOAD_SLOTS: usize = 8;

pub fn now_ms() -> u64 {
    crate::access_log::epoch_ms(SystemTime::now())
}

pub struct Entry {
    pub meta: std::sync::Mutex<Meta>,
    pub desktop: Mutex<Option<crate::desktop::Observation>>,
    pub desktop_epoch: AtomicU64,
    pub(super) restored: tokio::sync::watch::Sender<()>,
    pub sandbox: Arc<Mutex<Sandbox>>,
    pub(super) activity_ms: AtomicU64,
    pub(super) stopped_at_ms: AtomicU64,
    pub(super) operations: AtomicUsize,
    pub(super) previews: AtomicUsize,
    pub(super) last_state: std::sync::Mutex<State>,
    pub(super) secrets: std::sync::Mutex<BTreeMap<String, (SecretId, Vec<String>)>>,
    pub(super) uploads: Semaphore,
    pub(super) deleted: AtomicBool,
    pub(super) stop_intent: std::sync::Mutex<Option<(StopReason, SystemTime)>>,
    pub(super) stopped_disk_bytes: AtomicU64,
    pub(super) memory: std::sync::atomic::AtomicU8,
}

pub(super) const MEMORY_LIVE: u8 = 0;
pub(super) const MEMORY_PAUSED: u8 = 1;
pub(super) const MEMORY_HIBERNATED: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntrySnapshot {
    pub activity_ms: u64,
    pub stopped_at_ms: u64,
    pub operations: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapAction {
    Stop,
    Hibernate,
    Delete,
}

pub fn reap_action(
    state: State,
    meta: &Meta,
    snapshot: EntrySnapshot,
    now_ms: u64,
) -> Option<ReapAction> {
    let minutes = |value: u32| u64::from(value) * 60_000;
    if snapshot.operations > 0 {
        return None;
    }
    match state {
        State::Running if meta.auto_hibernate_minutes > 0 => {
            idle_for(snapshot, now_ms, minutes(meta.auto_hibernate_minutes))
                .then_some(ReapAction::Hibernate)
        }
        State::Running => (meta.auto_stop_minutes > 0
            && idle_for(snapshot, now_ms, minutes(meta.auto_stop_minutes)))
        .then_some(ReapAction::Stop),
        State::Stopped => meta
            .auto_delete_minutes
            .filter(|delete_after| {
                snapshot.stopped_at_ms > 0
                    && now_ms.saturating_sub(snapshot.stopped_at_ms) >= minutes(*delete_after)
            })
            .map(|_| ReapAction::Delete),
        State::Deleted => None,
    }
}

pub struct OperationGuard {
    pub(super) entry: Arc<Entry>,
    preview: bool,
}

impl OperationGuard {
    pub fn entry(&self) -> &Arc<Entry> {
        &self.entry
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.entry.touch();
        if self.preview {
            self.entry.previews.fetch_sub(1, Ordering::SeqCst);
        }
        self.entry.operations.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn idle_for(snapshot: EntrySnapshot, now_ms: u64, idle_ms: u64) -> bool {
    snapshot.operations == 0 && now_ms.saturating_sub(snapshot.activity_ms) >= idle_ms
}

pub(super) fn listed_idle(summary: &Summary, now_ms: u64, idle_ms: u64) -> bool {
    let seen = EntrySnapshot {
        activity_ms: summary.last_activity_at_ms,
        stopped_at_ms: 0,
        operations: summary.active_operations,
    };
    summary.state == state_name(State::Running) && idle_for(seen, now_ms, idle_ms)
}

impl Entry {
    pub(super) fn new(meta: Meta, sandbox: Sandbox, stopped_at_ms: u64) -> Arc<Self> {
        let memory = if sandbox.is_hibernated() {
            MEMORY_HIBERNATED
        } else {
            MEMORY_LIVE
        };
        let stopped_disk_bytes = AtomicU64::new(sandbox.disk_bytes().unwrap_or(0));
        Arc::new(Self {
            meta: std::sync::Mutex::new(meta),
            desktop: Mutex::new(None),
            desktop_epoch: AtomicU64::new(0),
            restored: tokio::sync::watch::channel(()).0,
            sandbox: Arc::new(Mutex::new(sandbox)),
            activity_ms: AtomicU64::new(now_ms()),
            stopped_at_ms: AtomicU64::new(stopped_at_ms),
            operations: AtomicUsize::new(0),
            previews: AtomicUsize::new(0),
            last_state: std::sync::Mutex::new(State::Stopped),
            secrets: std::sync::Mutex::new(BTreeMap::new()),
            uploads: Semaphore::new(UPLOAD_SLOTS),
            deleted: AtomicBool::new(false),
            stop_intent: std::sync::Mutex::new(None),
            stopped_disk_bytes,
            memory: std::sync::atomic::AtomicU8::new(memory),
        })
    }

    pub(super) fn note_stopped_disk(&self, sandbox: &Sandbox) {
        self.stopped_disk_bytes
            .store(sandbox.disk_bytes().unwrap_or(0), Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn has_guest_reader(&self) -> bool {
        self.restored.receiver_count() != 0
    }

    // Subscribe before the read so even a restore that finishes before the
    // old agent reports EOF counts. Never wake a stopped sandbox for a retry.
    pub async fn guest_read<T>(&self, read: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
        let mut restored = self.restored.subscribe();
        let epoch = self.desktop_epoch.load(Ordering::SeqCst);
        let error = match read.await {
            Err(
                error @ ApiError::Sandbox(
                    kumoba::Error::NotRunning
                    | kumoba::Error::OutcomeUnknown(_)
                    | kumoba::Error::Io(_),
                ),
            ) => error,
            // A multi-step read can cross a stop between guest commands.
            Err(error)
                if (error.reason() == Some("not_started") || error.code() == "stale_state")
                    && self.desktop_epoch.load(Ordering::SeqCst) != epoch =>
            {
                error
            }
            other => return other,
        };
        let resumed = async {
            // Hibernation holds the lock through the worker exit. Release it
            // before waiting so another request can restore this sandbox.
            let hibernated = self.sandbox.lock().await.is_hibernated();
            restored.has_changed().unwrap_or(false)
                || (hibernated && restored.changed().await.is_ok())
        };
        if matches!(
            tokio::time::timeout(Duration::from_secs(5), resumed).await,
            Ok(true)
        ) {
            return Err(ApiError::Reasoned {
                status: 503,
                reason: "sandbox_restored",
                message: "the sandbox was restored during the read; retry the request".into(),
            });
        }
        Err(error)
    }

    pub async fn upload_slot(&self) -> SemaphorePermit<'_> {
        self.uploads
            .acquire()
            .await
            .expect("upload slots are never closed")
    }

    pub fn snapshot(&self) -> EntrySnapshot {
        let operations = self.operations.load(Ordering::SeqCst);
        EntrySnapshot {
            activity_ms: self.activity_ms.load(Ordering::SeqCst),
            stopped_at_ms: self.stopped_at_ms.load(Ordering::SeqCst),
            operations,
        }
    }

    pub(super) fn intent(&self) -> std::sync::MutexGuard<'_, Option<(StopReason, SystemTime)>> {
        self.stop_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn intend(&self, reason: Option<StopReason>) -> Option<(StopReason, SystemTime)> {
        std::mem::replace(
            &mut *self.intent(),
            reason.map(|reason| (reason, SystemTime::now())),
        )
    }

    pub(super) fn intend_unless_set(&self, reason: StopReason) {
        self.intent().get_or_insert((reason, SystemTime::now()));
    }

    pub(super) fn last_state(&self) -> State {
        *self.last_state.lock().expect("state lock")
    }

    pub fn touch(&self) {
        self.activity_ms.store(now_ms(), Ordering::SeqCst);
    }

    pub(super) fn begin(self: &Arc<Self>, preview: bool) -> OperationGuard {
        if preview {
            self.previews.fetch_add(1, Ordering::SeqCst);
        }
        self.operations.fetch_add(1, Ordering::SeqCst);
        self.touch();
        OperationGuard {
            entry: self.clone(),
            preview,
        }
    }

    pub(super) fn admit(&self, state: State) -> ApiResult<()> {
        if state != State::Running {
            return Err(ApiError::not_started(&self.meta().id));
        }
        self.touch();
        Ok(())
    }

    pub fn meta(&self) -> Meta {
        self.meta.lock().expect("meta lock").clone()
    }
}

pub(super) struct Stale {
    pub(super) since: u64,
    pub(super) stopped: u64,
    pub(super) id: String,
    pub(super) entry: Arc<Entry>,
}

pub(super) fn stopped_since(meta: &Meta) -> u64 {
    meta.stopped_at_ms.unwrap_or(meta.created_at_ms)
}

pub(super) fn settled_since(meta: &Meta) -> u64 {
    stopped_since(meta).max(meta.imported_at_ms.unwrap_or(0))
}

const PRESSURE_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Pressure {
    sized: u64,
    freed: u64,
    refused: Option<(std::time::Instant, Option<u64>)>,
}

impl Pressure {
    pub(super) fn reclaimable(&self, sizes: u64) -> u128 {
        if self.sized == 0 {
            return u128::from(sizes);
        }
        u128::from(sizes) * u128::from(self.freed) / u128::from(self.sized)
    }

    pub(super) fn freed(&mut self, size: u64, measured: Option<u64>) {
        self.sized = self.sized.saturating_add(size);
        self.freed = self
            .freed
            .saturating_add(measured.map_or(size, |bytes| bytes.min(size)));
    }

    pub(super) fn refused_at(&mut self, free: Option<u64>) {
        self.refused = Some((std::time::Instant::now(), free));
    }

    pub(super) fn backing_off(&self, free: Option<u64>) -> bool {
        self.refused.is_some_and(|(at, then)| {
            at.elapsed() < PRESSURE_BACKOFF && free.zip(then).is_none_or(|(now, then)| now <= then)
        })
    }
}

pub struct ServiceConfig {
    pub state_dir: PathBuf,
    pub images: BTreeMap<String, PathBuf>,
    pub view: PathBuf,
    pub max_running_source: crate::max_running::Source,
    pub labels: BTreeMap<String, String>,
    pub drain: Drain,
    pub warm_spare_bytes: u64,
    pub prune_stopped_on_disk_pressure_ms: Option<u64>,
}

#[derive(Clone, Default)]
pub struct DroppedRecords(Arc<std::sync::Mutex<HashMap<String, u64>>>);

impl DroppedRecords {
    pub fn add(&self, id: &str, count: u64) {
        let mut dropped = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *dropped.entry(id.to_string()).or_insert(0) += count;
    }

    pub(super) fn take_if(&self, id: &str, ready: impl Fn(u64) -> bool) -> Option<u64> {
        let mut dropped = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = *dropped.get(id)?;
        ready(count).then(|| dropped.remove(id)).flatten()
    }

    pub(super) fn take_all(&self) -> Vec<(String, u64)> {
        let mut dropped = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dropped.drain().collect()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrunedSandbox {
    pub id: String,
    pub created_at_ms: u64,
    pub stopped_at_ms: Option<u64>,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pruned {
    pub dry_run: bool,
    pub sandboxes: Vec<PrunedSandbox>,
    pub freed_bytes: u64,
}

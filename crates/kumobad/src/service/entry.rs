use super::reap_policy::{
    DeadlinePolicy, ReapState, compute_deadline_ms, decide_reap, hard_deadline_elapsed,
};
pub use super::reap_policy::{EntrySnapshot, ExpiryCause, ReapAction, idle_for};
use super::{ApiError, ApiResult, Drain, state_name};
use crate::{
    events::StopReason,
    model::{Meta, Summary},
};
use kumoba::{Sandbox, SecretId, State};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

pub const UPLOAD_SLOTS: usize = 8;

pub fn now_ms() -> u64 {
    crate::access_log::epoch_ms(SystemTime::now())
}

#[derive(Default)]
pub(super) struct ActiveCounters {
    pub(super) operations: AtomicUsize,
    pub(super) previews: AtomicUsize,
}

const STATE_STOPPED: u8 = 0;
const STATE_RUNNING: u8 = 1;
const STATE_DELETED: u8 = 2;

fn encode_state(state: State) -> u8 {
    match state {
        State::Stopped => STATE_STOPPED,
        State::Running => STATE_RUNNING,
        State::Deleted => STATE_DELETED,
    }
}

fn decode_state(raw: u8) -> State {
    match raw {
        STATE_RUNNING => State::Running,
        STATE_DELETED => State::Deleted,
        _ => State::Stopped,
    }
}

type OrderKey = (Reverse<u64>, String);

#[derive(Default)]
pub(super) struct Registry {
    entries: HashMap<String, Arc<Entry>>,
    created: BTreeSet<OrderKey>,
    labels: HashMap<(String, String), BTreeSet<OrderKey>>,
    secrets: HashMap<String, HashSet<String>>,
}

impl Registry {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn get(&self, id: &str) -> Option<&Arc<Entry>> {
        self.entries.get(id)
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &Arc<Entry>> {
        self.entries.values()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &Arc<Entry>)> {
        self.entries.iter()
    }

    fn remove_label_key(&mut self, label: &(String, String), key: &OrderKey) {
        let empty = if let Some(set) = self.labels.get_mut(label) {
            set.remove(key);
            set.is_empty()
        } else {
            false
        };
        if empty {
            self.labels.remove(label);
        }
    }

    pub(super) fn insert(&mut self, id: String, entry: Arc<Entry>) {
        if self.entries.contains_key(&id) {
            self.remove(&id);
        }
        let key = (Reverse(entry.created_at_ms), id.clone());
        self.created.insert(key.clone());
        {
            let meta = entry.meta.lock().expect("meta lock");
            for (k, v) in &meta.labels {
                self.labels
                    .entry((k.clone(), v.clone()))
                    .or_default()
                    .insert(key.clone());
            }
        }
        {
            let secrets = entry.secrets.lock().expect("secrets lock");
            for name in secrets.keys() {
                self.secrets
                    .entry(name.clone())
                    .or_default()
                    .insert(id.clone());
            }
        }
        self.entries.insert(id, entry);
    }

    pub(super) fn remove(&mut self, id: &str) -> Option<Arc<Entry>> {
        let entry = self.entries.remove(id)?;
        let key = (Reverse(entry.created_at_ms), id.to_string());
        self.created.remove(&key);
        let labels: Vec<(String, String)> = {
            let meta = entry.meta.lock().expect("meta lock");
            meta.labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        for pair in &labels {
            self.remove_label_key(pair, &key);
        }
        let secret_names: Vec<String> = {
            let secrets = entry.secrets.lock().expect("secrets lock");
            secrets.keys().cloned().collect()
        };
        if !secret_names.is_empty() {
            self.remove_secret_names(id, &secret_names);
        }
        Some(entry)
    }

    pub(super) fn update_labels(
        &mut self,
        id: &str,
        created_at_ms: u64,
        old: &BTreeMap<String, String>,
        new: &BTreeMap<String, String>,
    ) {
        if !self.entries.contains_key(id) {
            return;
        }
        let key = (Reverse(created_at_ms), id.to_string());
        for (k, v) in old {
            if new.get(k) != Some(v) {
                self.remove_label_key(&(k.clone(), v.clone()), &key);
            }
        }
        for (k, v) in new {
            if old.get(k) != Some(v) {
                self.labels
                    .entry((k.clone(), v.clone()))
                    .or_default()
                    .insert(key.clone());
            }
        }
    }

    pub(super) fn remove_secret_names<S: AsRef<str>>(&mut self, id: &str, names: &[S]) {
        for name in names {
            let name = name.as_ref();
            let empty = if let Some(ids) = self.secrets.get_mut(name) {
                ids.remove(id);
                ids.is_empty()
            } else {
                false
            };
            if empty {
                self.secrets.remove(name);
            }
        }
    }

    pub(super) fn replace_secrets(
        &mut self,
        id: &str,
        old: &BTreeMap<String, (SecretId, Vec<String>)>,
        new: &BTreeMap<String, (SecretId, Vec<String>)>,
    ) {
        for name in old.keys() {
            if !new.contains_key(name) {
                let empty = if let Some(ids) = self.secrets.get_mut(name) {
                    ids.remove(id);
                    ids.is_empty()
                } else {
                    false
                };
                if empty {
                    self.secrets.remove(name);
                }
            }
        }
        if !self.entries.contains_key(id) {
            return;
        }
        for name in new.keys() {
            if !old.contains_key(name) {
                self.secrets
                    .entry(name.clone())
                    .or_default()
                    .insert(id.to_string());
            }
        }
    }

    pub(super) fn entries_with_secrets(&self, names: &[String]) -> Vec<(String, Arc<Entry>)> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for name in names {
            if let Some(ids) = self.secrets.get(name) {
                for id in ids {
                    if seen.insert(id.as_str())
                        && let Some(entry) = self.entries.get(id)
                    {
                        result.push((id.clone(), entry.clone()));
                    }
                }
            }
        }
        result
    }

    pub(super) fn list_page(
        &self,
        filter: &[(String, String)],
        limit: usize,
    ) -> (Vec<Arc<Entry>>, bool) {
        if filter.is_empty() {
            let truncated = self.created.len() > limit;
            let entries = self
                .created
                .iter()
                .take(limit)
                .filter_map(|(_, id)| self.entries.get(id).cloned())
                .collect();
            return (entries, truncated);
        }
        let mut sets = Vec::with_capacity(filter.len());
        for pair in filter {
            let Some(set) = self.labels.get(pair) else {
                return (Vec::new(), false);
            };
            sets.push(set);
        }
        let smallest_idx = sets
            .iter()
            .enumerate()
            .min_by_key(|(_, set)| set.len())
            .map_or(0, |(idx, _)| idx);
        let smallest = sets[smallest_idx];
        let mut result = Vec::with_capacity(limit.min(smallest.len()));
        for key in smallest {
            let matches_all = sets
                .iter()
                .enumerate()
                .all(|(idx, set)| idx == smallest_idx || set.contains(key));
            if !matches_all {
                continue;
            }
            if result.len() >= limit {
                return (result, true);
            }
            if let Some(entry) = self.entries.get(&key.1) {
                result.push(entry.clone());
            }
        }
        (result, false)
    }

    #[cfg(test)]
    pub(super) fn assert_consistent(&self) {
        assert_eq!(
            self.created.len(),
            self.entries.len(),
            "created index length drifted from entries"
        );
        let mut expected_labels: HashMap<(String, String), BTreeSet<OrderKey>> = HashMap::new();
        let mut expected_secrets: HashMap<String, HashSet<String>> = HashMap::new();
        for (id, entry) in &self.entries {
            assert_eq!(id, &entry.id, "entry key mismatch");
            let key = (Reverse(entry.created_at_ms), id.clone());
            assert!(
                self.created.contains(&key),
                "missing entry {id} from created index"
            );
            {
                let meta = entry.meta.lock().expect("meta lock");
                assert_eq!(
                    entry.created_at_ms, meta.created_at_ms,
                    "created_at_ms drifted for {id}"
                );
                for (k, v) in &meta.labels {
                    expected_labels
                        .entry((k.clone(), v.clone()))
                        .or_default()
                        .insert(key.clone());
                }
            }
            {
                let secrets = entry.secrets.lock().expect("secrets lock");
                for name in secrets.keys() {
                    expected_secrets
                        .entry(name.clone())
                        .or_default()
                        .insert(id.clone());
                }
            }
        }
        for (Reverse(ts), id) in &self.created {
            let entry = self
                .entries
                .get(id)
                .unwrap_or_else(|| panic!("orphan {id} in created index"));
            assert_eq!(entry.created_at_ms, *ts, "created index timestamp mismatch");
        }
        assert_eq!(
            self.labels, expected_labels,
            "label secondary index drifted from entries"
        );
        assert_eq!(
            self.secrets, expected_secrets,
            "secret secondary index drifted from entries"
        );
    }
}

pub struct Entry {
    pub(super) id: String,
    pub(super) created_at_ms: u64,
    pub meta: std::sync::Mutex<Meta>,
    pub(super) meta_write: Mutex<()>,
    pub desktop: Mutex<Option<crate::desktop::Observation>>,
    pub desktop_epoch: AtomicU64,
    pub(super) restored: tokio::sync::watch::Sender<()>,
    pub sandbox: Arc<Mutex<Sandbox>>,
    pub(super) activity_ms: AtomicU64,
    pub(super) stopped_at_ms: AtomicU64,
    pub(super) expires_at_ms: AtomicU64,
    pub(super) lease_expires_at_ms: AtomicU64,
    pub(super) delete_on_expiry: AtomicBool,
    pub(super) operations: AtomicUsize,
    pub(super) previews: AtomicUsize,
    pub(super) active_counters: Arc<ActiveCounters>,
    pub(super) last_state: AtomicU8,
    pub(super) in_running: AtomicBool,
    pub(super) secrets: std::sync::Mutex<BTreeMap<String, (SecretId, Vec<String>)>>,
    pub(super) uploads: Semaphore,
    pub(super) deleted: AtomicBool,
    pub(super) stop_intent: std::sync::Mutex<Option<(StopReason, SystemTime)>>,
    pub(super) stopped_disk_bytes: AtomicU64,
    pub(super) memory: AtomicU8,
    pub(super) route_credentials: AtomicU8,
}

pub(super) const MEMORY_LIVE: u8 = 0;
pub(super) const MEMORY_PAUSED: u8 = 1;
pub(super) const MEMORY_HIBERNATED: u8 = 2;

const ROUTE_CREDS_NONE: u8 = 0;
const ROUTE_CREDS_LOADED: u8 = 1;
const ROUTE_CREDS_MISSING: u8 = 2;

fn encode_route_credentials(status: Option<kumoba::RouteCredentialsStatus>) -> u8 {
    match status {
        None => ROUTE_CREDS_NONE,
        Some(kumoba::RouteCredentialsStatus::Loaded) => ROUTE_CREDS_LOADED,
        Some(kumoba::RouteCredentialsStatus::Missing) => ROUTE_CREDS_MISSING,
    }
}

fn decode_route_credentials(raw: u8) -> Option<kumoba::RouteCredentialsStatus> {
    match raw {
        ROUTE_CREDS_LOADED => Some(kumoba::RouteCredentialsStatus::Loaded),
        ROUTE_CREDS_MISSING => Some(kumoba::RouteCredentialsStatus::Missing),
        _ => None,
    }
}

pub fn reap_action(
    state: State,
    meta: &Meta,
    snapshot: EntrySnapshot,
    now_ms: u64,
) -> Option<ReapAction> {
    let reap_state = match state {
        State::Running => ReapState::Running,
        State::Stopped => ReapState::Stopped,
        State::Deleted => ReapState::Deleted,
    };
    let policy = DeadlinePolicy {
        auto_stop_minutes: meta.auto_stop_minutes,
        auto_hibernate_minutes: meta.auto_hibernate_minutes,
        auto_delete_minutes: meta.auto_delete_minutes,
        expires_at_ms: meta.expires_at_ms,
        lease_expires_at_ms: meta.lease_expires_at_ms,
        delete_on_expiry: meta.delete_on_expiry,
    };
    decide_reap(reap_state, policy, snapshot, now_ms)
}

pub fn deadline_from_seconds(now_ms: u64, seconds: u64) -> u64 {
    compute_deadline_ms(now_ms, seconds)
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
            self.entry
                .active_counters
                .previews
                .fetch_sub(1, Ordering::SeqCst);
        }
        self.entry.operations.fetch_sub(1, Ordering::SeqCst);
        self.entry
            .active_counters
            .operations
            .fetch_sub(1, Ordering::SeqCst);
    }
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
    #[cfg(test)]
    pub(super) fn new(meta: Meta, sandbox: Sandbox, stopped_at_ms: u64) -> Arc<Self> {
        Self::with_counters(
            meta,
            sandbox,
            stopped_at_ms,
            Arc::new(ActiveCounters::default()),
        )
    }

    pub(super) fn with_counters(
        meta: Meta,
        sandbox: Sandbox,
        stopped_at_ms: u64,
        active_counters: Arc<ActiveCounters>,
    ) -> Arc<Self> {
        let stopped_disk_bytes = sandbox.disk_bytes().unwrap_or(0);
        Self::with_counters_and_disk(
            meta,
            sandbox,
            stopped_at_ms,
            stopped_disk_bytes,
            active_counters,
        )
    }

    pub(super) fn with_counters_and_disk(
        meta: Meta,
        sandbox: Sandbox,
        stopped_at_ms: u64,
        stopped_disk_bytes: u64,
        active_counters: Arc<ActiveCounters>,
    ) -> Arc<Self> {
        let memory = if sandbox.is_hibernated() {
            MEMORY_HIBERNATED
        } else {
            MEMORY_LIVE
        };
        let route_credentials = encode_route_credentials(sandbox.route_credentials_status());
        let stopped_disk_bytes = AtomicU64::new(stopped_disk_bytes);
        let id = meta.id.clone();
        let created_at_ms = meta.created_at_ms;
        let expires_at_ms = meta.expires_at_ms.unwrap_or(0);
        let lease_expires_at_ms = meta.lease_expires_at_ms.unwrap_or(0);
        let delete_on_expiry = meta.delete_on_expiry;
        Arc::new(Self {
            id,
            created_at_ms,
            meta: std::sync::Mutex::new(meta),
            meta_write: Mutex::new(()),
            desktop: Mutex::new(None),
            desktop_epoch: AtomicU64::new(0),
            restored: tokio::sync::watch::channel(()).0,
            sandbox: Arc::new(Mutex::new(sandbox)),
            activity_ms: AtomicU64::new(now_ms()),
            stopped_at_ms: AtomicU64::new(stopped_at_ms),
            expires_at_ms: AtomicU64::new(expires_at_ms),
            lease_expires_at_ms: AtomicU64::new(lease_expires_at_ms),
            delete_on_expiry: AtomicBool::new(delete_on_expiry),
            operations: AtomicUsize::new(0),
            previews: AtomicUsize::new(0),
            active_counters,
            last_state: AtomicU8::new(STATE_STOPPED),
            in_running: AtomicBool::new(false),
            secrets: std::sync::Mutex::new(BTreeMap::new()),
            uploads: Semaphore::new(UPLOAD_SLOTS),
            deleted: AtomicBool::new(false),
            stop_intent: std::sync::Mutex::new(None),
            stopped_disk_bytes,
            memory: AtomicU8::new(memory),
            route_credentials: AtomicU8::new(route_credentials),
        })
    }

    pub(super) fn route_credentials(&self) -> Option<kumoba::RouteCredentialsStatus> {
        decode_route_credentials(self.route_credentials.load(Ordering::SeqCst))
    }

    pub(super) fn set_route_credentials(&self, status: Option<kumoba::RouteCredentialsStatus>) {
        self.route_credentials
            .store(encode_route_credentials(status), Ordering::SeqCst);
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
        decode_state(self.last_state.load(Ordering::SeqCst))
    }

    pub(super) fn set_last_state(&self, state: State) {
        self.last_state.store(encode_state(state), Ordering::SeqCst);
    }

    pub fn touch(&self) {
        self.activity_ms.store(now_ms(), Ordering::SeqCst);
    }

    pub(super) fn begin(self: &Arc<Self>, preview: bool) -> OperationGuard {
        if preview {
            self.previews.fetch_add(1, Ordering::SeqCst);
            self.active_counters.previews.fetch_add(1, Ordering::SeqCst);
        }
        self.operations.fetch_add(1, Ordering::SeqCst);
        self.active_counters
            .operations
            .fetch_add(1, Ordering::SeqCst);
        self.touch();
        OperationGuard {
            entry: self.clone(),
            preview,
        }
    }

    pub(super) fn admit(&self, state: State) -> ApiResult<()> {
        if state != State::Running {
            return Err(ApiError::not_started(&self.id));
        }
        self.touch();
        Ok(())
    }

    pub fn meta(&self) -> Meta {
        self.meta.lock().expect("meta lock").clone()
    }

    pub(super) fn sync_deadlines(&self, meta: &Meta) {
        self.expires_at_ms
            .store(meta.expires_at_ms.unwrap_or(0), Ordering::SeqCst);
        self.lease_expires_at_ms
            .store(meta.lease_expires_at_ms.unwrap_or(0), Ordering::SeqCst);
        self.delete_on_expiry
            .store(meta.delete_on_expiry, Ordering::SeqCst);
    }

    pub(super) fn hard_deadline_due(&self, now_ms: u64) -> bool {
        if self.last_state() != State::Running && !self.delete_on_expiry.load(Ordering::SeqCst) {
            return false;
        }
        let exp = self.expires_at_ms.load(Ordering::SeqCst);
        let lease = self.lease_expires_at_ms.load(Ordering::SeqCst);
        hard_deadline_elapsed(
            (exp > 0).then_some(exp),
            (lease > 0).then_some(lease),
            now_ms,
        )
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
    pub proxy_policy: kumoba::ProxyPolicyHandle,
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

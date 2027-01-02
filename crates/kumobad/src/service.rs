mod entry;
mod error;
mod lifecycle;
mod live;
mod prune;
pub(crate) mod reap_policy;
mod secrets;
#[cfg(test)]
mod tests;
pub(crate) mod transfer;
#[cfg(test)]
mod ttl_tests;

pub use entry::{
    DroppedRecords, Entry, ExpiryCause, OperationGuard, Pruned, PrunedSandbox, ReapAction,
    ServiceConfig, deadline_from_seconds, now_ms, reap_action,
};
#[cfg(test)]
pub use entry::{EntrySnapshot, UPLOAD_SLOTS};
pub use error::{ApiError, ApiResult, Drain};

use entry::{
    ActiveCounters, MEMORY_HIBERNATED, MEMORY_LIVE, MEMORY_PAUSED, Pressure, Registry, Stale,
    idle_for, listed_idle, settled_since, stopped_since,
};
use error::DRAINING;
#[cfg(test)]
use live::screen_answers;

use crate::events::{DeleteReason, Event, EventKind, StopReason};
#[cfg(test)]
use crate::model::SecretSpec;
use crate::model::{
    CreateRequest, MAX_WAIT_MS, Meta, NetworkMode, Summary, UpdateRequest, Updated,
    check_label_keys, labels_match,
};
use crate::stderr::Level;
#[cfg(test)]
use kumoba::SecretId;
use kumoba::{
    HttpConnectPolicy, Network, Reservation, Runtime, Sandbox, SandboxConfig, SecretStore, State,
};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex, RwLock};

const RESTART_DELETE_GRACE_MS: u64 = 60 * 60 * 1000;
const SHUTDOWN_PARALLEL: usize = 16;
const RECONCILE_PARALLEL: usize = 32;
const SHUTDOWN_STOP: Duration = Duration::from_secs(15);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(60);

pub struct Service {
    pub runtime: Runtime,
    pub preview_key: crate::preview::PreviewKey,
    pub access_log: Arc<crate::access_log::AccessLog>,
    pub events: Arc<crate::events::EventLog>,
    dropped: DroppedRecords,
    store: SecretStore,
    config: ServiceConfig,
    public_url: std::sync::RwLock<Option<String>>,
    pairing: std::sync::OnceLock<Arc<crate::pairing::Pairing>>,
    pools: std::sync::OnceLock<Arc<crate::pools::PoolManager>>,
    entries: RwLock<Registry>,
    running_entries: std::sync::RwLock<HashMap<String, Arc<Entry>>>,
    active_counters: Arc<ActiveCounters>,
    shutting_down: AtomicBool,
    disk_unreadable: AtomicBool,
    last_maintenance_ms: AtomicU64,
    hard_reap_in_flight: std::sync::Mutex<std::collections::HashSet<String>>,
    host_id: String,
    digests: crate::host::ImageDigests,
    warmer: Arc<crate::warm::Warmer>,
    drain: tokio::sync::watch::Sender<Drain>,
    disk_pressure: Mutex<Pressure>,
    pub metrics: crate::metrics::Metrics,
    #[cfg(test)]
    pub copy_gate: RwLock<()>,
    #[cfg(test)]
    pub delete_gate: RwLock<()>,
    #[cfg(test)]
    pub delete_secrets_gate: RwLock<()>,
    #[cfg(test)]
    pub delete_secrets_parked: AtomicBool,
    #[cfg(test)]
    pub persist_faults: std::sync::Mutex<std::collections::VecDeque<Option<PersistFault>>>,
    #[cfg(test)]
    pub secret_writes: AtomicUsize,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistFault {
    Before,
    After,
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Running => "started",
        State::Stopped => "stopped",
        State::Deleted => "destroyed",
    }
}

pub fn network_policy(spec: &crate::model::NetworkSpec) -> ApiResult<Network> {
    Ok(match spec.mode {
        NetworkMode::Blocked => Network::Disabled,
        NetworkMode::Open => Network::HttpConnect(HttpConnectPolicy::public_web()),
        NetworkMode::Allowlist => Network::HttpConnect(HttpConnectPolicy::allowlist(&spec.hosts)?),
    })
}

impl Service {
    pub async fn open(
        runtime: Runtime,
        store: SecretStore,
        config: ServiceConfig,
        access: tokio::sync::mpsc::Receiver<(kumoba::SandboxId, kumoba::AccessRecord)>,
        exits: tokio::sync::mpsc::UnboundedReceiver<kumoba::SandboxId>,
        dropped: DroppedRecords,
    ) -> ApiResult<Arc<Self>> {
        std::fs::create_dir_all(config.state_dir.join("meta"))?;
        let preview_key =
            crate::preview::PreviewKey::load_or_create(&config.state_dir.join("preview.key"))?;
        let access_log = Arc::new(crate::access_log::AccessLog::open(
            config.state_dir.join("access"),
        )?);
        let events = Arc::new(crate::events::EventLog::open(
            config.state_dir.join("events"),
        )?);
        let host_id = crate::host::load_or_create_host_id(&config.state_dir)
            .map_err(|error| ApiError::Status(500, error))?;
        let digests = crate::host::ImageDigests::open(&config.state_dir);
        if let Err(error) = runtime.collect_bases() {
            crate::stderr::event(
                Level::Warn,
                "bases_cleanup_failed",
                serde_json::json!({"error": error.to_string()}),
            );
        }
        let warmer = crate::warm::Warmer::start(runtime.clone(), config.warm_spare_bytes);
        for path in config.images.values() {
            digests.digest(path);
            warmer.request(path);
        }
        if config.drain.is_on() {
            config.drain.log("startup");
        }
        let drain = tokio::sync::watch::Sender::new(config.drain);
        let service = Arc::new(Self {
            runtime,
            preview_key,
            access_log,
            events,
            dropped,
            store,
            config,
            public_url: std::sync::RwLock::new(None),
            pairing: std::sync::OnceLock::new(),
            pools: std::sync::OnceLock::new(),
            entries: RwLock::new(Registry::default()),
            running_entries: std::sync::RwLock::new(HashMap::new()),
            active_counters: Arc::new(ActiveCounters::default()),
            shutting_down: AtomicBool::new(false),
            disk_unreadable: AtomicBool::new(false),
            last_maintenance_ms: AtomicU64::new(0),
            hard_reap_in_flight: std::sync::Mutex::new(std::collections::HashSet::new()),
            host_id,
            digests,
            warmer,
            drain,
            disk_pressure: Mutex::new(Pressure::default()),
            metrics: crate::metrics::Metrics::default(),
            #[cfg(test)]
            copy_gate: RwLock::new(()),
            #[cfg(test)]
            delete_gate: RwLock::new(()),
            #[cfg(test)]
            delete_secrets_gate: RwLock::new(()),
            #[cfg(test)]
            delete_secrets_parked: AtomicBool::new(false),
            #[cfg(test)]
            persist_faults: std::sync::Mutex::default(),
            #[cfg(test)]
            secret_writes: AtomicUsize::new(0),
        });
        service.reconcile().await?;
        let _ = service.pools.set(crate::pools::PoolManager::open(
            service.config.state_dir.clone(),
            Arc::downgrade(&service),
        ));
        service.beat();
        service.spawn_watchers(access, exits);
        Ok(service)
    }

    fn spawn_watchers(
        self: &Arc<Self>,
        mut access: tokio::sync::mpsc::Receiver<(kumoba::SandboxId, kumoba::AccessRecord)>,
        mut exits: tokio::sync::mpsc::UnboundedReceiver<kumoba::SandboxId>,
    ) {
        let watcher = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(id) = exits.recv().await {
                let Some(service) = watcher.upgrade() else {
                    return;
                };
                tokio::spawn(async move { service.exited(&id.to_string()).await });
            }
        });
        let recorder = self.clone();
        tokio::spawn(async move {
            while let Some((id, record)) = access.recv().await {
                let id = id.to_string();
                let labels = recorder.labels_of(&id).await;
                let entry = crate::access_log::AccessEntry::new(id.clone(), labels.clone(), record);
                match recorder.access_log.append(&entry) {
                    Ok(crate::access_log::Appended::Written) => {}
                    Ok(crate::access_log::Appended::OverCap) => recorder.dropped.add(&id, 1),
                    Err(error) => log("access_log_failed", &id, Some(ApiError::Io(error))),
                }
                if let Some(count) = recorder.dropped.take_if(&id, |count| {
                    count >= crate::access_log::DROPPED_MARKER_INTERVAL
                }) {
                    recorder.write_dropped_marker(&id, labels, count);
                }
            }
        });
    }

    pub(super) fn new_entry(&self, meta: Meta, sandbox: Sandbox, stopped_at_ms: u64) -> Arc<Entry> {
        Entry::with_counters(meta, sandbox, stopped_at_ms, self.active_counters.clone())
    }

    pub(super) fn mark_running(&self, entry: &Arc<Entry>) {
        if entry.in_running.load(Ordering::Acquire) {
            return;
        }
        let mut running = self
            .running_entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !entry.in_running.load(Ordering::Relaxed) {
            running.insert(entry.id.clone(), entry.clone());
            entry.in_running.store(true, Ordering::Release);
        }
    }

    pub(super) fn unmark_running(&self, entry: &Entry) {
        if !entry.in_running.load(Ordering::Acquire) {
            return;
        }
        let mut running = self
            .running_entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entry.in_running.load(Ordering::Relaxed) {
            running.remove(&entry.id);
            entry.in_running.store(false, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(crate) async fn assert_indexes_consistent(&self) {
        let entries = self.entries.read().await;
        entries.assert_consistent();
        let running = self
            .running_entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, entry) in running.iter() {
            assert_eq!(id, &entry.id, "running_entries key mismatch");
            assert!(
                entries.get(id).is_some(),
                "running_entries contains orphan {id} missing from entries"
            );
            assert!(
                entry.in_running.load(Ordering::Acquire),
                "running_entries contains {id} with in_running=false"
            );
        }
        for (id, entry) in entries.iter() {
            let flagged = entry.in_running.load(Ordering::Acquire);
            assert_eq!(
                flagged,
                running.contains_key(id),
                "in_running flag drifted from running_entries for {id}"
            );
            if entry.last_state() == State::Running {
                assert!(
                    flagged,
                    "entry {id} has last_state=Running but is missing from running_entries"
                );
            }
        }
    }

    async fn exited(&self, id: &str) {
        let Ok(entry) = self.entry(id).await else {
            return;
        };
        let mut sandbox = entry.sandbox.lock().await;
        if let Err(error) = self.observe_async(&entry, &mut sandbox).await {
            log("exit_observe_failed", id, Some(error.into()));
        }
    }

    fn record(&self, event: Event) {
        self.metrics.record(&event);
        self.events.record(event, now_ms());
    }

    pub(super) async fn record_async(&self, event: Event) {
        self.metrics.record(&event);
        self.events.record_async(event, now_ms()).await;
    }

    fn update_observed_state(&self, entry: &Entry, sandbox: &Sandbox, state: State) {
        entry.set_last_state(state);
        if state != State::Running {
            self.unmark_running(entry);
        }
        let memory = if sandbox.is_paused() {
            MEMORY_PAUSED
        } else if sandbox.is_hibernated() {
            MEMORY_HIBERNATED
        } else {
            MEMORY_LIVE
        };
        entry.memory.store(memory, Ordering::SeqCst);
    }

    fn observe(&self, entry: &Entry, sandbox: &mut Sandbox) -> kumoba::Result<State> {
        let state = sandbox.state()?;
        if state != State::Running && entry.meta.lock().expect("meta lock").running() {
            let (at, reason) = take_stop_details(entry, sandbox);
            entry.stopped_at_ms.store(at, Ordering::SeqCst);
            entry.note_stopped_disk(sandbox);
            self.update_observed_state(entry, sandbox, state);
            self.record_stop(entry, at, reason);
        } else {
            self.update_observed_state(entry, sandbox, state);
        }
        Ok(state)
    }

    pub(super) async fn observe_async(
        &self,
        entry: &Entry,
        sandbox: &mut Sandbox,
    ) -> kumoba::Result<State> {
        let state = sandbox.state()?;
        if state != State::Running && entry.meta.lock().expect("meta lock").running() {
            let (at, reason) = take_stop_details(entry, sandbox);
            entry.stopped_at_ms.store(at, Ordering::SeqCst);
            entry.note_stopped_disk(sandbox);
            self.update_observed_state(entry, sandbox, state);
            self.record_stop_async(entry, at, reason).await;
        } else {
            self.update_observed_state(entry, sandbox, state);
        }
        Ok(state)
    }

    async fn halt(
        &self,
        entry: &Entry,
        sandbox: &mut Sandbox,
        reason: StopReason,
    ) -> kumoba::Result<State> {
        entry.intend(Some(reason));
        match sandbox.stop().await {
            Ok(_) => self.stopped_async(entry, sandbox, reason).await,
            Err(error) => {
                if matches!(self.observe_async(entry, sandbox).await, Ok(State::Running)) {
                    entry.intend(None);
                }
                Err(error)
            }
        }
    }

    async fn stopped_async(
        &self,
        entry: &Entry,
        sandbox: &mut Sandbox,
        reason: StopReason,
    ) -> kumoba::Result<State> {
        entry.intend(None);
        let at = sandbox
            .take_exit()
            .map_or_else(now_ms, |exit| crate::access_log::epoch_ms(exit.at));
        entry.stopped_at_ms.store(at, Ordering::SeqCst);
        entry.note_stopped_disk(sandbox);
        self.record_stop_async(entry, at, reason).await;
        self.observe_async(entry, sandbox).await
    }

    fn record_stop(&self, entry: &Entry, at_ms: u64, reason: StopReason) {
        entry.desktop_epoch.fetch_add(1, Ordering::SeqCst);
        self.close_run(&mut entry.meta.lock().expect("meta lock"), at_ms, reason);
    }

    async fn record_stop_async(&self, entry: &Entry, at_ms: u64, reason: StopReason) {
        entry.desktop_epoch.fetch_add(1, Ordering::SeqCst);
        let meta_write = entry.meta_write.lock().await;
        let updated = {
            let mut meta = entry.meta.lock().expect("meta lock");
            if meta.running() {
                meta.stopped_at_ms = Some(at_ms);
                Some(meta.clone())
            } else {
                None
            }
        };
        if let Some(meta) = updated {
            if let Err(error) = self.persist_async(&meta).await {
                log("meta_persist_failed", &meta.id, Some(error));
            }
            drop(meta_write);
            self.record_async(Event::stopped(&meta.id, meta.labels, at_ms, reason))
                .await;
        }
    }

    fn close_run(&self, meta: &mut Meta, at_ms: u64, reason: StopReason) {
        if !meta.running() {
            return;
        }
        meta.stopped_at_ms = Some(at_ms);
        if let Err(error) = self.persist(meta) {
            log("meta_persist_failed", &meta.id, Some(error));
        }
        self.record(Event::stopped(&meta.id, meta.labels.clone(), at_ms, reason));
    }

    async fn close_run_async(&self, meta: &mut Meta, at_ms: u64, reason: StopReason) {
        if !meta.running() {
            return;
        }
        meta.stopped_at_ms = Some(at_ms);
        if let Err(error) = self.persist_async(meta).await {
            log("meta_persist_failed", &meta.id, Some(error));
        }
        self.record_async(Event::stopped(&meta.id, meta.labels.clone(), at_ms, reason))
            .await;
    }

    async fn record_start_async(&self, entry: &Arc<Entry>) {
        entry.intend(None);
        entry.stopped_disk_bytes.store(0, Ordering::SeqCst);
        self.mark_running(entry);
        let (meta_snapshot, at_ms) = {
            let _meta_write = entry.meta_write.lock().await;
            let (meta_snapshot, at_ms) = {
                let mut meta = entry.meta.lock().expect("meta lock");
                let at_ms = now_ms();
                meta.started_at_ms = Some(at_ms);
                meta.stopped_at_ms = None;
                (meta.clone(), at_ms)
            };
            if let Err(error) = self.persist_async(&meta_snapshot).await {
                log("meta_persist_failed", &meta_snapshot.id, Some(error));
            }
            (meta_snapshot, at_ms)
        };
        let event = Event::new(
            EventKind::Started,
            &meta_snapshot.id,
            meta_snapshot.labels,
            at_ms,
        );
        self.record_async(event).await;
    }

    async fn record_deleted_async(&self, entry: &Entry, reason: Option<DeleteReason>) {
        if !entry.deleted.swap(true, Ordering::SeqCst) {
            self.record_removed_async(&entry.meta(), reason).await;
        }
    }

    async fn record_removed_async(&self, meta: &Meta, reason: Option<DeleteReason>) {
        self.record_async(Event::deleted(
            &meta.id,
            meta.labels.clone(),
            now_ms(),
            reason,
        ))
        .await;
    }

    #[cfg(test)]
    pub async fn events_page(
        &self,
        cursor: Option<crate::events::EventCursor>,
        limit: usize,
    ) -> ApiResult<crate::events::Page> {
        let events = self.events.clone();
        tokio::task::spawn_blocking(move || events.page(cursor, limit))
            .await
            .map_err(std::io::Error::other)?
            .map_err(ApiError::from)
    }

    pub async fn events_page_json(
        &self,
        cursor: Option<crate::events::EventCursor>,
        limit: usize,
    ) -> ApiResult<Vec<u8>> {
        let events = self.events.clone();
        tokio::task::spawn_blocking(move || events.page_json(cursor, limit))
            .await
            .map_err(std::io::Error::other)?
            .map_err(ApiError::from)
    }

    async fn labels_of(&self, id: &str) -> BTreeMap<String, String> {
        self.entries
            .read()
            .await
            .get(id)
            .map(|entry| entry.meta.lock().expect("meta lock").labels.clone())
            .unwrap_or_default()
    }

    fn write_dropped_marker(&self, id: &str, labels: BTreeMap<String, String>, count: u64) {
        let marker =
            crate::access_log::AccessEntry::dropped_marker(id.to_string(), labels, now_ms(), count);
        if let Err(error) = self.access_log.append(&marker) {
            log("access_log_failed", id, Some(ApiError::Io(error)));
        }
    }

    async fn flush_dropped_markers(&self) {
        for (id, count) in self.dropped.take_all() {
            let labels = self.labels_of(&id).await;
            self.write_dropped_marker(&id, labels, count);
        }
    }

    pub async fn access_entries_json(
        &self,
        since_ms: u64,
        until_ms: u64,
        limit: usize,
        cursor: Option<crate::access_log::Cursor>,
    ) -> ApiResult<Vec<u8>> {
        let access_log = self.access_log.clone();
        tokio::task::spawn_blocking(move || {
            access_log.query_json(since_ms, until_ms, limit, cursor)
        })
        .await
        .map_err(std::io::Error::other)?
        .map_err(ApiError::from)
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.config
            .state_dir
            .join("meta")
            .join(format!("{id}.json"))
    }

    fn persist_bytes(
        path: &std::path::Path,
        bytes: &[u8],
        #[cfg(test)] fault: Option<PersistFault>,
    ) -> ApiResult<()> {
        #[cfg(test)]
        if fault == Some(PersistFault::Before) {
            return Err(std::io::Error::other("injected failure before writing").into());
        }
        let dir = path.parent().expect("meta dir");
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        #[cfg(test)]
        if fault == Some(PersistFault::After) {
            return Err(std::io::Error::other("injected failure after writing").into());
        }
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn persist(&self, meta: &Meta) -> ApiResult<()> {
        #[cfg(test)]
        let fault = self.persist_faults.lock().unwrap().pop_front().flatten();
        let path = self.meta_path(&meta.id);
        let bytes = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
        Self::persist_bytes(
            &path,
            &bytes,
            #[cfg(test)]
            fault,
        )
    }

    pub(super) async fn persist_async(&self, meta: &Meta) -> ApiResult<()> {
        #[cfg(test)]
        let fault = self.persist_faults.lock().unwrap().pop_front().flatten();
        let path = self.meta_path(&meta.id);
        let bytes = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
        tokio::task::spawn_blocking(move || {
            Self::persist_bytes(
                &path,
                &bytes,
                #[cfg(test)]
                fault,
            )
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub(super) async fn save_meta_async(
        &self,
        id: &str,
        next: &Meta,
        previous: &Meta,
    ) -> ApiResult<()> {
        let first = self.persist_async(next).await;
        let result = match first {
            Ok(()) => Ok(()),
            Err(_) => self.persist_async(next).await,
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(self.restore_meta_async(id, previous, error).await),
        }
    }

    async fn restore_meta_async(&self, id: &str, previous: &Meta, error: ApiError) -> ApiError {
        match self.persist_async(previous).await {
            Ok(()) => error,
            Err(restore) => {
                let unknown = ApiError::Sandbox(kumoba::Error::OutcomeUnknown(format!(
                    "{error}; restoring the sandbox's saved settings failed too: {restore}"
                )));
                log_error("meta_restore_failed", id, unknown.to_string());
                unknown
            }
        }
    }

    async fn align_with_log_async(&self, meta: &mut Meta, kind: EventKind, at_ms: u64) {
        let recorded = match (meta.started_at_ms, meta.stopped_at_ms) {
            (Some(started), None) => started,
            (_, Some(stopped)) => stopped,
            (None, None) => 0,
        };
        if at_ms <= recorded {
            return;
        }
        match kind {
            EventKind::Started => {
                meta.started_at_ms = Some(at_ms);
                meta.stopped_at_ms = None;
            }
            EventKind::Stopped => meta.stopped_at_ms = Some(at_ms),
            _ => return,
        }
        if let Err(error) = self.persist_async(meta).await {
            log("meta_persist_failed", &meta.id, Some(error));
        }
    }

    fn heartbeat_path(&self) -> PathBuf {
        self.config.state_dir.join("heartbeat")
    }

    fn beat(&self) {
        let beat = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.heartbeat_path())
            .and_then(|file| file.set_modified(SystemTime::now()));
        if let Err(error) = beat {
            log("heartbeat_failed", "", Some(ApiError::Io(error)));
        }
    }

    pub(super) async fn beat_async(&self) {
        let path = self.heartbeat_path();
        let _ = tokio::task::spawn_blocking(move || {
            let beat = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(SystemTime::now()));
            if let Err(error) = beat {
                log("heartbeat_failed", "", Some(ApiError::Io(error)));
            }
        })
        .await;
    }

    async fn reconcile_load_all(&self, ids: Vec<kumoba::SandboxId>) -> ApiResult<Vec<Loaded>> {
        let slots = Arc::new(tokio::sync::Semaphore::new(RECONCILE_PARALLEL));
        let mut tasks = tokio::task::JoinSet::new();
        let meta_dir = Arc::new(self.config.state_dir.join("meta"));
        for id in ids {
            let runtime = self.runtime.clone();
            let meta_dir = meta_dir.clone();
            let slots = slots.clone();
            tasks.spawn(async move {
                let _permit = slots
                    .acquire_owned()
                    .await
                    .expect("reconcile semaphore is never closed");
                let handle = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || -> ApiResult<Loaded> {
                    let key = id.to_string();
                    let path = meta_dir.join(format!("{key}.json"));
                    match std::fs::read(path) {
                        Ok(bytes) => {
                            let meta = serde_json::from_slice::<Meta>(&bytes)
                                .map_err(std::io::Error::other)?;
                            let sandbox = handle.block_on(runtime.get(id))?;
                            let disk_bytes = sandbox.disk_bytes().unwrap_or(0);
                            Ok(Loaded::Sandbox(Box::new(LoadedSandbox {
                                key,
                                meta,
                                sandbox,
                                disk_bytes,
                            })))
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            let orphan = handle.block_on(runtime.get(id))?;
                            Ok(Loaded::Orphan(Box::new(orphan)))
                        }
                        Err(error) => Err(error.into()),
                    }
                })
                .await
                .map_err(std::io::Error::other)?
            });
        }
        let mut loaded = Vec::new();
        while let Some(result) = tasks.join_next().await {
            loaded.push(result.map_err(std::io::Error::other)??);
        }
        Ok(loaded)
    }

    async fn reconcile_sandbox(
        &self,
        item: LoadedSandbox,
        logged: &HashMap<String, (EventKind, u64)>,
        last_beat: Option<SystemTime>,
        restart_grace: u64,
    ) -> ApiResult<Option<(String, Arc<Entry>)>> {
        let LoadedSandbox {
            key,
            mut meta,
            mut sandbox,
            disk_bytes,
        } = item;
        if let Some(&(kind, at_ms)) = logged.get(&key) {
            self.align_with_log_async(&mut meta, kind, at_ms).await;
        }
        if meta.running() {
            let seen = [sandbox.worker_log_modified(), last_beat]
                .into_iter()
                .flatten()
                .map(crate::access_log::epoch_ms)
                .chain(meta.started_at_ms)
                .max();
            let died = seen.map_or_else(now_ms, |seen| seen.min(now_ms()));
            self.close_run_async(&mut meta, died, StopReason::Crash)
                .await;
        }
        if meta.ephemeral {
            sandbox.delete().await?;
            match std::fs::remove_file(self.meta_path(&key)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
            self.record_removed_async(&meta, None).await;
            log("run_deleted_after_restart", &key, None);
            return Ok(None);
        }
        if !sandbox.config().secrets.is_empty() {
            sandbox.update_secret_bindings(BTreeMap::new()).await?;
        }
        if !meta.egress_routes.is_empty() {
            match kumoba::RouteTable::from_persisted(&meta.egress_routes) {
                Ok(table) => {
                    if let Err(error) = sandbox.set_egress_routes(table) {
                        log("routes_reconcile_failed", &key, Some(error.into()));
                    }
                }
                Err(error) => {
                    log("routes_reconcile_failed", &key, Some(error.into()));
                }
            }
        }
        match network_policy(&meta.network) {
            Ok(policy) if policy != sandbox.config().network => {
                let from = network_mode(&sandbox.config().network);
                match sandbox.set_network(policy) {
                    Ok(revoked) => {
                        crate::stderr::event(
                            Level::Warn,
                            "network_reconciled",
                            serde_json::json!({
                                "sandboxId": key,
                                "from": from,
                                "to": meta.network.mode,
                            }),
                        );
                        let at_ms = now_ms();
                        meta.network_changed_at_ms = Some(at_ms);
                        if let Err(error) = self.persist_async(&meta).await {
                            log("meta_persist_failed", &key, Some(error));
                        }
                        self.record_async(Event::network_changed(
                            &key,
                            meta.labels.clone(),
                            at_ms,
                            (from, meta.network.mode),
                            revoked > 0,
                        ))
                        .await;
                    }
                    Err(error) => log_error("network_reconcile_failed", &key, error),
                }
            }
            Ok(_) => {}
            Err(error) => log_error("network_reconcile_failed", &key, error),
        }
        Ok(Some((
            key,
            Entry::with_counters_and_disk(
                meta,
                sandbox,
                restart_grace,
                disk_bytes,
                self.active_counters.clone(),
            ),
        )))
    }

    async fn reconcile(&self) -> ApiResult<()> {
        let ids = self.runtime.list().await?;
        let names: std::collections::HashSet<String> =
            ids.iter().map(ToString::to_string).collect();
        let events = self.events.clone();
        let heartbeat_path = self.heartbeat_path();
        let (logged, last_beat) = tokio::task::spawn_blocking(move || {
            let logged = events.last_runs(&names).unwrap_or_else(|error| {
                log("event_log_read_failed", "", Some(ApiError::Io(error)));
                HashMap::new()
            });
            let last_beat = std::fs::metadata(heartbeat_path)
                .and_then(|metadata| metadata.modified())
                .ok();
            (logged, last_beat)
        })
        .await
        .map_err(std::io::Error::other)?;

        let loaded = self.reconcile_load_all(ids).await?;
        let mut ready = Vec::with_capacity(loaded.len());
        let restart_grace = now_ms() + RESTART_DELETE_GRACE_MS;
        for item in loaded {
            match item {
                Loaded::Orphan(mut orphan) => orphan.delete().await?,
                Loaded::Sandbox(sandbox) => {
                    if let Some(entry) = self
                        .reconcile_sandbox(*sandbox, &logged, last_beat, restart_grace)
                        .await?
                    {
                        ready.push(entry);
                    }
                }
            }
        }
        let mut entries = self.entries.write().await;
        for (key, entry) in ready {
            entries.insert(key, entry);
        }
        Ok(())
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn set_pairing(&self, pairing: crate::pairing::Pairing) {
        let _ = self.pairing.set(Arc::new(pairing));
    }

    pub fn pairing(&self) -> Option<Arc<crate::pairing::Pairing>> {
        self.pairing.get().cloned()
    }

    pub fn pools(&self) -> &Arc<crate::pools::PoolManager> {
        self.pools
            .get()
            .expect("pools initialized in Service::open")
    }

    pub(crate) fn validate_pool_template(
        &self,
        probe: &CreateRequest,
    ) -> ApiResult<Vec<kumoba::EgressRouteMeta>> {
        let _ = self.sandbox_config(probe)?;
        let (_, persisted) = self.compile_egress_routes(&probe.egress_routes, None)?;
        Ok(persisted)
    }

    pub(crate) async fn is_warm_alive(&self, id: &str) -> bool {
        let Ok(entry) = self.entry(id).await else {
            return false;
        };
        let Ok(mut sandbox) = entry.sandbox.try_lock() else {
            return entry.last_state() == State::Running;
        };
        matches!(
            self.observe_async(&entry, &mut sandbox).await,
            Ok(State::Running)
        )
    }

    pub(crate) async fn activate_warm_sandbox(
        &self,
        id: &str,
        spec: &crate::pools::PoolSpec,
        claim: &crate::model::ClaimPoolRequest,
    ) -> ApiResult<Option<Summary>> {
        let Ok(entry) = self.entry(id).await else {
            return Ok(None);
        };
        {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe_async(&entry, &mut sandbox).await?;
            if state != State::Running {
                drop(sandbox);
                let _ = self.delete(id).await;
                return Ok(None);
            }
            if sandbox.needs_resume() {
                sandbox.resume().await?;
                self.observe_async(&entry, &mut sandbox).await?;
                self.record_memory_async(&entry, EventKind::Resumed).await;
            }
            let _meta_write = entry.meta_write.lock().await;
            let now = now_ms();
            let previous = entry.meta();
            let mut next = previous.clone();
            next.ephemeral = false;
            next.pool_owner = None;
            next.labels = spec.labels.clone();
            next.labels.extend(claim.labels.clone());
            next.auto_stop_minutes = claim.auto_stop_minutes.unwrap_or(spec.auto_stop_minutes);
            next.auto_hibernate_minutes = spec.auto_hibernate_minutes;
            next.auto_delete_minutes = claim.auto_delete_minutes.or(spec.auto_delete_minutes);
            next.max_lifetime_seconds = claim.max_lifetime_seconds.or(spec.max_lifetime_seconds);
            next.lease_seconds = claim.lease_seconds.or(spec.lease_seconds);
            next.delete_on_expiry = claim.delete_on_expiry.unwrap_or(spec.delete_on_expiry);
            next.expires_at_ms = next
                .max_lifetime_seconds
                .map(|seconds| deadline_from_seconds(now, seconds));
            next.lease_expires_at_ms = next
                .lease_seconds
                .map(|seconds| deadline_from_seconds(now, u64::from(seconds)));
            self.save_meta_async(id, &next, &previous).await?;
            let labels_changed = previous.labels != next.labels;
            if labels_changed {
                let mut entries = self.entries.write().await;
                *entry.meta.lock().expect("meta lock") = next.clone();
                entries.update_labels(id, entry.created_at_ms, &previous.labels, &next.labels);
            } else {
                *entry.meta.lock().expect("meta lock") = next.clone();
            }
            entry.sync_deadlines(&next);
            entry.touch();
        }
        Ok(Some(self.summary(&entry)?))
    }

    pub fn set_public_url(&self, url: Option<String>) {
        *self.public_url.write().expect("public url lock") =
            url.map(|url| url.trim_end_matches('/').to_string());
    }

    pub fn public_link(&self, path: &str) -> Option<String> {
        self.public_url
            .read()
            .expect("public url lock")
            .as_ref()
            .map(|base| format!("{base}{path}"))
    }

    pub fn state_dir(&self) -> &std::path::Path {
        &self.config.state_dir
    }

    pub fn max_running_source(&self) -> crate::max_running::Source {
        self.config.max_running_source
    }

    pub fn image_names(&self) -> Vec<String> {
        self.config.images.keys().cloned().collect()
    }

    pub fn info(&self) -> crate::host::Info {
        use crate::host::{ImageInfo, Limits, Shape};
        let capacity = self.runtime.capacity();
        crate::host::Info {
            host_id: self.host_id.clone(),
            hostname: crate::host::hostname(),
            version: env!("CARGO_PKG_VERSION"),
            guest_protocol_version: kumoba_protocol::VERSION,
            disk_mode: self.runtime.disk_mode(),
            images: self
                .config
                .images
                .iter()
                .map(|(name, path)| {
                    let base_ready = self.runtime.base_ready(path);
                    if base_ready == Some(false) {
                        self.warmer.request(path);
                    }
                    ImageInfo {
                        name: name.clone(),
                        kind: crate::host::ImageKind::of(path),
                        digest: self.digests.digest(path),
                        base_ready,
                    }
                })
                .collect(),
            platform: crate::host::platform(),
            limits: Limits {
                max_running: capacity.max_running,
                macos_max_running: cfg!(target_os = "macos").then_some(capacity.macos_max_running),
                defaults: Shape {
                    cpu: crate::model::DEFAULT_CPU,
                    memory_mib: crate::model::DEFAULT_MEMORY_MIB,
                },
                max: Shape {
                    cpu: *kumoba::SANDBOX_VCPUS.end(),
                    memory_mib: *kumoba::SANDBOX_MEMORY_MIB.end(),
                },
            },
            labels: self.config.labels.clone(),
            draining: self.drain().is_on(),
            drain_strict: self.drain().is_strict(),
            egress: {
                let policy = self.config.proxy_policy.current();
                crate::host::EgressInfo {
                    routes: !policy.is_empty(),
                    max_routes: kumoba::MAX_EGRESS_ROUTES,
                    max_patterns: kumoba::MAX_EGRESS_ROUTE_PATTERNS,
                    auth_schemes: vec!["basic"],
                    allowed_proxies: policy.info_entries(),
                }
            },
            disk: None,
        }
    }

    pub fn image_path(&self, name: &str) -> ApiResult<PathBuf> {
        self.config
            .images
            .get(name)
            .cloned()
            .ok_or_else(|| ApiError::unknown_image(name, &self.image_names()))
    }

    pub async fn entry(&self, id: &str) -> ApiResult<Arc<Entry>> {
        self.entries
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::sandbox_not_found(id))
    }

    fn try_observe(&self, entry: &Entry) -> kumoba::Result<Option<State>> {
        let Ok(mut sandbox) = entry.sandbox.try_lock() else {
            return Ok(None);
        };
        self.observe(entry, &mut sandbox).map(Some)
    }

    pub async fn tally(&self) -> crate::metrics::Tally {
        let total = self.entries.read().await.len();
        let running_candidates: Vec<Arc<Entry>> = self
            .running_entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let mut running = 0usize;
        let mut deleted = 0usize;
        for entry in running_candidates {
            let state = match self.try_observe(&entry) {
                Ok(Some(state)) => state,
                Ok(None) => entry.last_state(),
                Err(_) => continue,
            };
            match state {
                State::Running => running += 1,
                State::Stopped => {}
                State::Deleted => deleted += 1,
            }
        }
        crate::metrics::Tally {
            running,
            stopped: total.saturating_sub(running + deleted),
            operations: self.active_counters.operations.load(Ordering::SeqCst),
            previews: self.active_counters.previews.load(Ordering::SeqCst),
        }
    }

    pub fn summary(&self, entry: &Arc<Entry>) -> ApiResult<Summary> {
        let state = if entry.in_running.load(Ordering::SeqCst) {
            match self.try_observe(entry)? {
                Some(state) => state,
                None => entry.last_state(),
            }
        } else {
            entry.last_state()
        };
        let memory = entry.memory.load(Ordering::SeqCst);
        Ok(Summary {
            meta: entry.meta(),
            state: state_name(state),
            paused: state == State::Running && memory == MEMORY_PAUSED,
            hibernated: state == State::Stopped && memory == MEMORY_HIBERNATED,
            egress_route_credentials: entry.route_credentials(),
            last_activity_at_ms: entry.activity_ms.load(Ordering::SeqCst),
            active_operations: entry.operations.load(Ordering::SeqCst),
            open_previews: entry.previews.load(Ordering::SeqCst),
        })
    }

    pub(super) fn compile_egress_routes(
        &self,
        specs: &[crate::model::EgressRouteSpec],
        sandbox_id: Option<&str>,
    ) -> ApiResult<(kumoba::RouteTable, Vec<kumoba::EgressRouteMeta>)> {
        if specs.is_empty() {
            return Ok((kumoba::RouteTable::default(), Vec::new()));
        }
        let inputs: Vec<kumoba::EgressRouteInput> = specs
            .iter()
            .map(crate::model::EgressRouteSpec::to_input)
            .collect::<Result<_, _>>()
            .map_err(ApiError::bad_request)?;
        let (table, persisted) = kumoba::RouteTable::compile_input(&inputs)?;
        let policy = self.config.proxy_policy.current();
        if let Err(error) = table.validate_against(&policy) {
            let message = error.to_string();
            crate::stderr::event(
                Level::Warn,
                "routes_refused",
                serde_json::json!({
                    "sandboxId": sandbox_id,
                    "hostId": self.host_id,
                    "reason": message,
                }),
            );
            return Err(ApiError::Coded {
                status: 422,
                code: "proxy_not_allowed",
                message: format!("host {}: {message}", self.host_id),
            });
        }
        Ok((table, persisted))
    }

    pub(super) fn validate_persisted_routes(
        &self,
        metas: &[kumoba::EgressRouteMeta],
        sandbox_id: Option<&str>,
    ) -> ApiResult<kumoba::RouteTable> {
        if metas.is_empty() {
            return Ok(kumoba::RouteTable::default());
        }
        let table = kumoba::RouteTable::from_persisted(metas)?;
        let policy = self.config.proxy_policy.current();
        if let Err(error) = table.validate_against(&policy) {
            let message = error.to_string();
            crate::stderr::event(
                Level::Warn,
                "routes_refused",
                serde_json::json!({
                    "sandboxId": sandbox_id,
                    "hostId": self.host_id,
                    "reason": message,
                }),
            );
            return Err(ApiError::Coded {
                status: 422,
                code: "proxy_not_allowed",
                message: format!("host {}: {message}", self.host_id),
            });
        }
        Ok(table)
    }

    pub(super) fn log_routes_applied(sandbox_id: &str, table: &kumoba::RouteTable) {
        if table.is_empty() {
            crate::stderr::event(
                Level::Info,
                "routes_cleared",
                serde_json::json!({ "sandboxId": sandbox_id }),
            );
        } else {
            crate::stderr::event(
                Level::Info,
                "routes_applied",
                serde_json::json!({
                    "sandboxId": sandbox_id,
                    "routeCount": table.len(),
                    "proxyCount": table.proxy_count(),
                    "hasWildcard": table.has_wildcard(),
                }),
            );
        }
    }

    fn sandbox_config(&self, request: &CreateRequest) -> ApiResult<SandboxConfig> {
        check_label_keys(&request.labels).map_err(ApiError::bad_request)?;
        check_auto_hibernate(request.auto_hibernate_minutes)?;
        check_deadlines(request.max_lifetime_seconds, request.lease_seconds)?;
        let _ = self.compile_egress_routes(&request.egress_routes, None)?;
        let mut config = SandboxConfig::new(self.image_path(&request.image)?);
        config.vcpus = request.cpu;
        config.memory_mib = request.memory_mib;
        config.network = network_policy(&request.network)?;
        Ok(config)
    }

    pub async fn renew_leases(
        self: &Arc<Self>,
        request: crate::model::RenewLeasesRequest,
    ) -> ApiResult<crate::model::RenewLeasesResponse> {
        if request.ids.is_empty() || request.ids.len() > crate::model::MAX_RENEW_LEASES {
            return Err(ApiError::bad_request(format!(
                "ids must contain 1 to {} sandbox ids",
                crate::model::MAX_RENEW_LEASES
            )));
        }
        if request.lease_seconds == Some(0) {
            return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
        }
        let slots = Arc::new(tokio::sync::Semaphore::new(32));
        let mut tasks = tokio::task::JoinSet::new();
        let lease_seconds = request.lease_seconds;
        for (index, id) in request.ids.into_iter().enumerate() {
            let service = self.clone();
            let slots = slots.clone();
            tasks.spawn(async move {
                let _permit = slots
                    .acquire_owned()
                    .await
                    .expect("renew leases semaphore is never closed");
                let result = service.renew_one_lease(&id, lease_seconds).await;
                (index, id, result)
            });
        }
        let mut outcomes = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok(item) = joined {
                outcomes.push(item);
            }
        }
        outcomes.sort_by_key(|(index, _, _)| *index);
        let mut renewed = Vec::with_capacity(outcomes.len());
        let mut failed = Vec::new();
        for (_, id, outcome) in outcomes {
            match outcome {
                Ok(lease_expires_at_ms) => renewed.push(crate::model::RenewedLease {
                    id,
                    lease_expires_at_ms,
                }),
                Err(error) => failed.push(crate::model::LeaseFailure {
                    id,
                    status: error.status(),
                    error: error.code().to_string(),
                    message: error.to_string(),
                }),
            }
        }
        Ok(crate::model::RenewLeasesResponse { renewed, failed })
    }

    async fn renew_one_lease(&self, id: &str, override_seconds: Option<u32>) -> ApiResult<u64> {
        let entry = self.entry(id).await?;
        let _meta_write = entry.meta_write.lock().await;
        if entry.deleted.load(Ordering::SeqCst) || entry.last_state() == State::Deleted {
            return Err(ApiError::sandbox_not_found(id));
        }
        if self
            .hard_reap_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
        {
            return Err(ApiError::Reasoned {
                status: 409,
                reason: "sandbox_expired",
                message: format!("sandbox {id} is already being stopped for expiry"),
            });
        }
        let previous = entry.meta();
        let Some(seconds) = override_seconds.or(previous.lease_seconds) else {
            return Err(ApiError::bad_request(
                "sandbox has no leaseSeconds configured and none was provided",
            ));
        };
        let lease_expires_at_ms = deadline_from_seconds(now_ms(), u64::from(seconds));
        let mut next = previous.clone();
        next.lease_seconds = Some(seconds);
        next.lease_expires_at_ms = Some(lease_expires_at_ms);
        self.save_meta_async(id, &next, &previous).await?;
        *entry.meta.lock().expect("meta lock") = next.clone();
        entry.sync_deadlines(&next);
        Ok(lease_expires_at_ms)
    }

    pub async fn bulk_delete_by_label(
        self: &Arc<Self>,
        filter: &[(String, String)],
        dry_run: bool,
    ) -> ApiResult<crate::model::BulkDeleteResponse> {
        if filter.is_empty() {
            return Err(ApiError::bad_request(
                "at least one label filter is required for bulk delete",
            ));
        }
        let ids: Vec<String> = self
            .entries
            .read()
            .await
            .list_page(filter, usize::MAX)
            .0
            .into_iter()
            .filter(|entry| entry.meta.lock().expect("meta lock").pool_owner.is_none())
            .map(|entry| entry.id.clone())
            .collect();
        if dry_run {
            return Ok(crate::model::BulkDeleteResponse {
                deleted: ids,
                failed: Vec::new(),
                dry_run: true,
            });
        }
        let slots = Arc::new(tokio::sync::Semaphore::new(32));
        let mut tasks = tokio::task::JoinSet::new();
        for id in ids {
            let service = self.clone();
            let slots = slots.clone();
            tasks.spawn(async move {
                let _permit = slots
                    .acquire_owned()
                    .await
                    .expect("bulk delete semaphore is never closed");
                let result = service.delete(&id).await;
                (id, result)
            });
        }
        let mut deleted = Vec::new();
        let mut failed = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok((id, result)) = joined {
                match result {
                    Ok(()) => deleted.push(id),
                    Err(error) => failed.push(crate::model::BatchFailure {
                        index: None,
                        id: Some(id),
                        status: error.status(),
                        error: error.code().to_string(),
                        message: error.to_string(),
                        may_exist: false,
                    }),
                }
            }
        }
        deleted.sort();
        failed.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(crate::model::BulkDeleteResponse {
            deleted,
            failed,
            dry_run: false,
        })
    }

    pub fn drain(&self) -> Drain {
        *self.drain.borrow()
    }

    pub fn set_drain(&self, drain: Drain) {
        self.drain.send_replace(drain);
        drain.log("api");
    }

    pub(crate) fn admit_new(&self) -> ApiResult<()> {
        if self.drain().is_on() {
            return Err(ApiError::draining(DRAINING));
        }
        Ok(())
    }

    pub async fn reserve(&self, request: &CreateRequest) -> ApiResult<Reservation> {
        if request.wait_ms > MAX_WAIT_MS {
            return Err(ApiError::bad_request(format!(
                "waitMs is at most {MAX_WAIT_MS}"
            )));
        }
        self.admit_lifecycle()?;
        self.admit_new()?;
        let config = self.sandbox_config(request)?;
        let mut drain = self.drain.subscribe();
        tokio::select! {
            reserved = self
                .runtime
                .reserve(&config, Duration::from_millis(request.wait_ms)) => Ok(reserved?),
            _ = drain.wait_for(|drain| drain.is_on()) => Err(ApiError::draining(DRAINING)),
        }
    }

    pub(crate) fn admit_lifecycle(&self) -> ApiResult<()> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(ApiError::Status(503, "kumobad is shutting down".into()));
        }
        Ok(())
    }

    pub async fn list(
        &self,
        filter: &[(String, String)],
        idle_ms: Option<u64>,
        limit: usize,
    ) -> ApiResult<(Vec<Summary>, bool)> {
        if let Some(idle_ms) = idle_ms {
            let candidates: Vec<Arc<Entry>> = self
                .running_entries
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            let now = now_ms();
            let mut matched = Vec::new();
            for entry in candidates {
                if !filter.is_empty()
                    && !labels_match(&entry.meta.lock().expect("meta lock").labels, filter)
                {
                    continue;
                }
                let summary = self.summary(&entry)?;
                if !listed_idle(&summary, now, idle_ms) {
                    continue;
                }
                matched.push(summary);
            }
            return Ok(newest_first(matched, limit));
        }
        let (entries, truncated) = self.entries.read().await.list_page(filter, limit);
        let mut summaries = Vec::with_capacity(entries.len());
        for entry in entries {
            summaries.push(self.summary(&entry)?);
        }
        Ok((summaries, truncated))
    }

    pub async fn update(&self, id: &str, request: UpdateRequest) -> ApiResult<Updated> {
        if let Some(labels) = &request.labels {
            check_label_keys(labels).map_err(ApiError::bad_request)?;
        }
        if request.drop_unreachable_secrets && request.network.is_none() {
            return Err(ApiError::bad_request(
                "dropUnreachableSecrets needs network",
            ));
        }
        let entry = self.entry(id).await?;
        if let Some(minutes) = request.auto_hibernate_minutes {
            check_auto_hibernate(minutes)?;
        }
        check_deadlines(
            request.max_lifetime_seconds.flatten(),
            request.lease_seconds.flatten(),
        )?;
        let route_update = match &request.egress_routes {
            None => None,
            Some(None) => Some((kumoba::RouteTable::default(), Vec::new())),
            Some(Some(specs)) => Some(self.compile_egress_routes(specs, Some(id))?),
        };
        // The source revision check and deletion hold this same lock. A PATCH
        // queued behind deletion must never recreate the removed metadata.
        let mut sandbox = entry.sandbox.lock().await;
        if sandbox.state()? == State::Deleted {
            return Err(ApiError::sandbox_not_found(id));
        }
        let Some(network) = &request.network else {
            let _meta_write = entry.meta_write.lock().await;
            let previous = entry.meta();
            let mut next = previous.clone();
            apply_update(&mut next, &request, now_ms());
            if let Some((_, persisted)) = &route_update {
                next.egress_routes = persisted.clone();
            }
            self.save_meta_async(id, &next, &previous).await?;
            let mut revoked_routes = 0usize;
            if let Some((table, _)) = route_update {
                match sandbox.set_egress_routes(table.clone()) {
                    Ok(revoked) => {
                        revoked_routes = revoked;
                        entry.set_route_credentials(sandbox.route_credentials_status());
                        Self::log_routes_applied(id, &table);
                    }
                    Err(error) => {
                        return Err(self.restore_meta_async(id, &previous, error.into()).await);
                    }
                }
            }
            let labels_changed = request.labels.is_some() && previous.labels != next.labels;
            if labels_changed {
                let mut entries = self.entries.write().await;
                *entry.meta.lock().expect("meta lock") = next.clone();
                entries.update_labels(id, entry.created_at_ms, &previous.labels, &next.labels);
            } else {
                *entry.meta.lock().expect("meta lock") = next.clone();
            }
            entry.sync_deadlines(&next);
            let settled = (revoked_routes > 0).then(|| sandbox.network_settled());
            drop(sandbox);
            let summary = self.summary(&entry)?;
            if let Some(settled) = settled {
                settled.await;
            }
            return Ok(Updated {
                summary,
                dropped_secrets: None,
            });
        };
        let policy = network_policy(network)?;
        self.update_network(id, &entry, sandbox, &request, policy, route_update)
            .await
    }

    async fn update_network(
        &self,
        id: &str,
        entry: &Arc<Entry>,
        mut sandbox: tokio::sync::MutexGuard<'_, Sandbox>,
        request: &UpdateRequest,
        policy: Network,
        route_update: Option<(kumoba::RouteTable, Vec<kumoba::EgressRouteMeta>)>,
    ) -> ApiResult<Updated> {
        if !request.drop_unreachable_secrets
            && (matches!(policy, Network::HttpConnect(_))
                || self.observe_async(entry, &mut sandbox).await? != State::Running)
        {
            self.refuse_unreachable(entry, &policy)?;
        }
        let previous_mode = network_mode(&sandbox.config().network);
        let changed = policy != sandbox.config().network;
        let at_ms = now_ms();
        let _meta_write = entry.meta_write.lock().await;
        let previous = entry.meta();
        let mut next = previous.clone();
        apply_update(&mut next, request, at_ms);
        if let Some((_, persisted)) = &route_update {
            next.egress_routes = persisted.clone();
        }
        if changed {
            next.network_changed_at_ms = Some(at_ms);
        }
        self.save_meta_async(id, &next, &previous).await?;
        let switched = if request.drop_unreachable_secrets {
            self.drop_unreachable(id, entry, &mut sandbox, policy)
                .await
                .map(|(revoked, names)| (revoked, Some(names)))
        } else {
            sandbox
                .set_network(policy)
                .map(|revoked| (revoked, None))
                .map_err(ApiError::from)
        };
        let (dropped_secrets, mut revoked) = match switched {
            Ok((revoked, dropped)) => {
                if let Some((table, _)) = route_update {
                    match sandbox.set_egress_routes(table.clone()) {
                        Ok(route_revoked) => {
                            entry.set_route_credentials(sandbox.route_credentials_status());
                            Self::log_routes_applied(id, &table);
                            (dropped, revoked + route_revoked)
                        }
                        Err(error) => {
                            return Err(self.restore_meta_async(id, &previous, error.into()).await);
                        }
                    }
                } else {
                    (dropped, revoked)
                }
            }
            Err(error) => {
                if let ApiError::Sandbox(kumoba::Error::OutcomeUnknown(message)) = &error {
                    log_error("network_rollback_failed", id, message.clone());
                }
                return Err(self.restore_meta_async(id, &previous, error).await);
            }
        };
        let labels_changed = request.labels.is_some() && previous.labels != next.labels;
        if labels_changed {
            let mut entries = self.entries.write().await;
            *entry.meta.lock().expect("meta lock") = next.clone();
            entries.update_labels(id, entry.created_at_ms, &previous.labels, &next.labels);
        } else {
            *entry.meta.lock().expect("meta lock") = next.clone();
        }
        entry.sync_deadlines(&next);
        let _ = &mut revoked;
        if changed {
            self.record_async(Event::network_changed(
                id,
                next.labels.clone(),
                at_ms,
                (previous_mode, next.network.mode),
                revoked > 0,
            ))
            .await;
        }
        if let Some(names) = dropped_secrets.as_ref().filter(|names| !names.is_empty()) {
            self.record_async(Event {
                secrets: names.clone(),
                ..Event::new(EventKind::SecretsDropped, id, next.labels, now_ms())
            })
            .await;
            log("secrets_dropped", id, None);
        }
        let settled = sandbox.network_settled();
        drop(sandbox);
        let summary = self.summary(entry)?;
        settled.await;
        Ok(Updated {
            summary,
            dropped_secrets,
        })
    }
}

struct LoadedSandbox {
    key: String,
    meta: Meta,
    sandbox: Sandbox,
    disk_bytes: u64,
}

enum Loaded {
    Orphan(Box<Sandbox>),
    Sandbox(Box<LoadedSandbox>),
}

fn take_stop_details(entry: &Entry, sandbox: &mut Sandbox) -> (u64, StopReason) {
    let exit = sandbox.take_exit();
    let intended = entry.intend(None).and_then(|(reason, since)| {
        exit.as_ref()
            .is_none_or(|exit| exit.at >= since)
            .then_some(reason)
    });
    let reason = intended.unwrap_or_else(|| {
        if exit.as_ref().is_some_and(kumoba::VmExit::clean) {
            StopReason::GuestExit
        } else {
            StopReason::Crash
        }
    });
    let at = exit.map_or_else(now_ms, |exit| crate::access_log::epoch_ms(exit.at));
    (at, reason)
}

fn check_auto_hibernate(minutes: u32) -> ApiResult<()> {
    if minutes > 0 && !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(ApiError::bad_request(
            "autoHibernateMinutes needs an x86_64 Linux host",
        ));
    }
    Ok(())
}

fn check_deadlines(max_lifetime_seconds: Option<u64>, lease_seconds: Option<u32>) -> ApiResult<()> {
    if max_lifetime_seconds == Some(0) {
        return Err(ApiError::bad_request(
            "maxLifetimeSeconds must be at least 1",
        ));
    }
    if lease_seconds == Some(0) {
        return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
    }
    Ok(())
}

fn apply_update(meta: &mut Meta, request: &UpdateRequest, now_ms: u64) {
    if let Some(labels) = &request.labels {
        meta.labels.clone_from(labels);
    }
    if let Some(network) = &request.network {
        meta.network = network.clone();
    }
    if let Some(minutes) = request.auto_stop_minutes {
        meta.auto_stop_minutes = minutes;
    }
    if let Some(minutes) = request.auto_hibernate_minutes {
        meta.auto_hibernate_minutes = minutes;
    }
    if let Some(minutes) = request.auto_delete_minutes {
        meta.auto_delete_minutes = minutes;
    }
    if let Some(max_lifetime_seconds) = request.max_lifetime_seconds {
        meta.max_lifetime_seconds = max_lifetime_seconds;
        meta.expires_at_ms =
            max_lifetime_seconds.map(|seconds| deadline_from_seconds(now_ms, seconds));
    }
    if let Some(lease_seconds) = request.lease_seconds {
        meta.lease_seconds = lease_seconds;
        meta.lease_expires_at_ms =
            lease_seconds.map(|seconds| deadline_from_seconds(now_ms, u64::from(seconds)));
    }
    if let Some(delete_on_expiry) = request.delete_on_expiry {
        meta.delete_on_expiry = delete_on_expiry;
    }
}

fn network_mode(network: &Network) -> NetworkMode {
    match network {
        Network::HttpConnect(policy) if *policy == HttpConnectPolicy::public_web() => {
            NetworkMode::Open
        }
        Network::HttpConnect(_) => NetworkMode::Allowlist,
        _ => NetworkMode::Blocked,
    }
}

fn log_error(event: &str, id: &str, error: impl std::fmt::Display) {
    crate::stderr::event(
        Level::Error,
        event,
        serde_json::json!({"sandboxId": id, "error": error.to_string()}),
    );
}

pub(crate) fn log(event: &str, id: &str, error: Option<ApiError>) {
    crate::stderr::event(
        Level::Info,
        event,
        serde_json::json!({
            "sandboxId": id,
            "error": error.map(|error| error.to_string()),
        }),
    );
}

fn newest_first(mut matched: Vec<Summary>, limit: usize) -> (Vec<Summary>, bool) {
    matched.sort_by(|left, right| {
        right
            .meta
            .created_at_ms
            .cmp(&left.meta.created_at_ms)
            .then_with(|| left.meta.id.cmp(&right.meta.id))
    });
    let truncated = matched.len() > limit;
    matched.truncate(limit);
    (matched, truncated)
}

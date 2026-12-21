mod entry;
mod error;
mod lifecycle;
mod live;
mod prune;
mod secrets;
#[cfg(test)]
mod tests;

pub use entry::{
    DroppedRecords, Entry, OperationGuard, Pruned, PrunedSandbox, ReapAction, ServiceConfig,
    now_ms, reap_action,
};
#[cfg(test)]
pub use entry::{EntrySnapshot, UPLOAD_SLOTS};
pub use error::{ApiError, ApiResult, Drain};

use entry::{
    MEMORY_HIBERNATED, MEMORY_LIVE, MEMORY_PAUSED, Pressure, Stale, idle_for, listed_idle,
    settled_since, stopped_since,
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
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex, RwLock};

const RESTART_DELETE_GRACE_MS: u64 = 60 * 60 * 1000;
const SHUTDOWN_PARALLEL: usize = 16;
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
    entries: RwLock<HashMap<String, Arc<Entry>>>,
    shutting_down: AtomicBool,
    disk_unreadable: AtomicBool,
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
        mut access: tokio::sync::mpsc::Receiver<(kumoba::SandboxId, kumoba::AccessRecord)>,
        mut exits: tokio::sync::mpsc::UnboundedReceiver<kumoba::SandboxId>,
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
            entries: RwLock::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            disk_unreadable: AtomicBool::new(false),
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
        service.beat();
        let watcher = Arc::downgrade(&service);
        tokio::spawn(async move {
            while let Some(id) = exits.recv().await {
                let Some(service) = watcher.upgrade() else {
                    return;
                };
                tokio::spawn(async move { service.exited(&id.to_string()).await });
            }
        });
        let recorder = service.clone();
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
        Ok(service)
    }

    async fn exited(&self, id: &str) {
        let Ok(entry) = self.entry(id).await else {
            return;
        };
        let mut sandbox = entry.sandbox.lock().await;
        if let Err(error) = self.observe(&entry, &mut sandbox) {
            log("exit_observe_failed", id, Some(error.into()));
        }
    }

    fn record(&self, event: Event) {
        self.metrics.record(&event);
        self.events.record(event, now_ms());
    }

    fn observe(&self, entry: &Entry, sandbox: &mut Sandbox) -> kumoba::Result<State> {
        let state = sandbox.state()?;
        if state != State::Running && entry.meta.lock().expect("meta lock").running() {
            let exit = sandbox.take_exit();
            let intended = entry.intend(None).and_then(|(reason, since)| {
                exit.as_ref()
                    .is_none_or(|exit| exit.at >= since)
                    .then_some(reason)
            });
            let reason = intended.unwrap_or(if exit.as_ref().is_some_and(kumoba::VmExit::clean) {
                StopReason::GuestExit
            } else {
                StopReason::Crash
            });
            let at = exit.map_or_else(now_ms, |exit| crate::access_log::epoch_ms(exit.at));
            self.record_stop(entry, at, reason);
            entry.stopped_at_ms.store(at, Ordering::SeqCst);
            entry.note_stopped_disk(sandbox);
        }
        *entry.last_state.lock().expect("state lock") = state;
        let memory = if sandbox.is_paused() {
            MEMORY_PAUSED
        } else if sandbox.is_hibernated() {
            MEMORY_HIBERNATED
        } else {
            MEMORY_LIVE
        };
        entry.memory.store(memory, Ordering::SeqCst);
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
            Ok(_) => self.stopped(entry, sandbox, reason),
            Err(error) => {
                if matches!(self.observe(entry, sandbox), Ok(State::Running)) {
                    entry.intend(None);
                }
                Err(error)
            }
        }
    }

    fn stopped(
        &self,
        entry: &Entry,
        sandbox: &mut Sandbox,
        reason: StopReason,
    ) -> kumoba::Result<State> {
        entry.intend(None);
        let at = sandbox
            .take_exit()
            .map_or_else(now_ms, |exit| crate::access_log::epoch_ms(exit.at));
        self.record_stop(entry, at, reason);
        entry.stopped_at_ms.store(at, Ordering::SeqCst);
        entry.note_stopped_disk(sandbox);
        self.observe(entry, sandbox)
    }

    fn record_stop(&self, entry: &Entry, at_ms: u64, reason: StopReason) {
        entry.desktop_epoch.fetch_add(1, Ordering::SeqCst);
        self.close_run(&mut entry.meta.lock().expect("meta lock"), at_ms, reason);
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

    fn record_start(&self, entry: &Entry) {
        entry.intend(None);
        entry.stopped_disk_bytes.store(0, Ordering::SeqCst);
        let mut meta = entry.meta.lock().expect("meta lock");
        let at_ms = now_ms();
        meta.started_at_ms = Some(at_ms);
        meta.stopped_at_ms = None;
        if let Err(error) = self.persist(&meta) {
            log("meta_persist_failed", &meta.id, Some(error));
        }
        let event = Event::new(EventKind::Started, &meta.id, meta.labels.clone(), at_ms);
        drop(meta);
        self.record(event);
    }

    fn record_deleted(&self, entry: &Entry, reason: Option<DeleteReason>) {
        if !entry.deleted.swap(true, Ordering::SeqCst) {
            self.record_removed(&entry.meta(), reason);
        }
    }

    fn record_removed(&self, meta: &Meta, reason: Option<DeleteReason>) {
        self.record(Event::deleted(
            &meta.id,
            meta.labels.clone(),
            now_ms(),
            reason,
        ));
    }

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

    async fn labels_of(&self, id: &str) -> BTreeMap<String, String> {
        self.entries
            .read()
            .await
            .get(id)
            .map(|entry| entry.meta().labels)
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

    pub async fn access_entries(
        &self,
        since_ms: u64,
        until_ms: u64,
        limit: usize,
        cursor: Option<crate::access_log::Cursor>,
    ) -> ApiResult<crate::access_log::Page> {
        let access_log = self.access_log.clone();
        tokio::task::spawn_blocking(move || access_log.query(since_ms, until_ms, limit, cursor))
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

    fn persist(&self, meta: &Meta) -> ApiResult<()> {
        #[cfg(test)]
        let fault = self.persist_faults.lock().unwrap().pop_front().flatten();
        #[cfg(test)]
        if fault == Some(PersistFault::Before) {
            return Err(std::io::Error::other("injected failure before writing").into());
        }
        let path = self.meta_path(&meta.id);
        let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("meta dir"))?;
        serde_json::to_writer(&mut file, meta).map_err(std::io::Error::other)?;
        file.as_file().sync_all()?;
        file.persist(&path).map_err(|error| error.error)?;
        #[cfg(test)]
        if fault == Some(PersistFault::After) {
            return Err(std::io::Error::other("injected failure after writing").into());
        }
        std::fs::File::open(path.parent().expect("meta dir"))?.sync_all()?;
        Ok(())
    }

    fn save_meta(&self, id: &str, next: &Meta, previous: &Meta) -> ApiResult<()> {
        match self.persist(next).or_else(|_| self.persist(next)) {
            Ok(()) => Ok(()),
            Err(error) => Err(self.restore_meta(id, previous, error)),
        }
    }

    fn restore_meta(&self, id: &str, previous: &Meta, error: ApiError) -> ApiError {
        match self.persist(previous) {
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

    fn align_with_log(&self, meta: &mut Meta, kind: EventKind, at_ms: u64) {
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
        if let Err(error) = self.persist(meta) {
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

    async fn reconcile(&self) -> ApiResult<()> {
        let ids = self.runtime.list().await?;
        let names: std::collections::HashSet<String> =
            ids.iter().map(ToString::to_string).collect();
        let logged = self.events.last_runs(&names).unwrap_or_else(|error| {
            log("event_log_read_failed", "", Some(ApiError::Io(error)));
            HashMap::new()
        });
        let last_beat = std::fs::metadata(self.heartbeat_path())
            .and_then(|metadata| metadata.modified())
            .ok();
        let mut entries = self.entries.write().await;
        for id in ids {
            let key = id.to_string();
            let meta = match std::fs::read(self.meta_path(&key)) {
                Ok(bytes) => {
                    serde_json::from_slice::<Meta>(&bytes).map_err(std::io::Error::other)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let mut orphan = self.runtime.get(id).await?;
                    orphan.delete().await?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let mut meta = meta;
            let mut sandbox = self.runtime.get(id).await?;
            if let Some(&(kind, at_ms)) = logged.get(&key) {
                self.align_with_log(&mut meta, kind, at_ms);
            }
            if meta.running() {
                let seen = [sandbox.worker_log_modified(), last_beat]
                    .into_iter()
                    .flatten()
                    .map(crate::access_log::epoch_ms)
                    .chain(meta.started_at_ms)
                    .max();
                let died = seen.map_or_else(now_ms, |seen| seen.min(now_ms()));
                self.close_run(&mut meta, died, StopReason::Crash);
            }
            if meta.ephemeral {
                sandbox.delete().await?;
                match std::fs::remove_file(self.meta_path(&key)) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error.into());
                    }
                    _ => {}
                }
                self.record_removed(&meta, None);
                log("run_deleted_after_restart", &key, None);
                continue;
            }
            if !sandbox.config().secrets.is_empty() {
                sandbox.update_secret_bindings(BTreeMap::new()).await?;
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
                            if let Err(error) = self.persist(&meta) {
                                log("meta_persist_failed", &key, Some(error));
                            }
                            self.record(Event::network_changed(
                                &key,
                                meta.labels.clone(),
                                at_ms,
                                (from, meta.network.mode),
                                revoked > 0,
                            ));
                        }
                        Err(error) => log_error("network_reconcile_failed", &key, error),
                    }
                }
                Ok(_) => {}
                Err(error) => log_error("network_reconcile_failed", &key, error),
            }
            entries.insert(
                key,
                Entry::new(meta, sandbox, now_ms() + RESTART_DELETE_GRACE_MS),
            );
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
        let entries: Vec<Arc<Entry>> = self.entries.read().await.values().cloned().collect();
        let mut tally = crate::metrics::Tally::default();
        for entry in entries {
            let state = match self.try_observe(&entry) {
                Ok(Some(state)) => state,
                Ok(None) => entry.last_state(),
                Err(_) => continue,
            };
            match state {
                State::Running => tally.running += 1,
                State::Stopped => tally.stopped += 1,
                State::Deleted => continue,
            }
            tally.operations += entry.operations.load(Ordering::SeqCst);
            tally.previews += entry.previews.load(Ordering::SeqCst);
        }
        tally
    }

    pub fn summary(&self, entry: &Arc<Entry>) -> ApiResult<Summary> {
        let state = match self.try_observe(entry)? {
            Some(state) => state,
            None => entry.last_state(),
        };
        let memory = entry.memory.load(Ordering::SeqCst);
        Ok(Summary {
            meta: entry.meta(),
            state: state_name(state),
            paused: state == State::Running && memory == MEMORY_PAUSED,
            hibernated: state == State::Stopped && memory == MEMORY_HIBERNATED,
            last_activity_at_ms: entry.activity_ms.load(Ordering::SeqCst),
            active_operations: entry.operations.load(Ordering::SeqCst),
            open_previews: entry.previews.load(Ordering::SeqCst),
        })
    }

    fn sandbox_config(&self, request: &CreateRequest) -> ApiResult<SandboxConfig> {
        check_label_keys(&request.labels).map_err(ApiError::bad_request)?;
        check_auto_hibernate(request.auto_hibernate_minutes)?;
        let mut config = SandboxConfig::new(self.image_path(&request.image)?);
        config.vcpus = request.cpu;
        config.memory_mib = request.memory_mib;
        config.network = network_policy(&request.network)?;
        Ok(config)
    }

    pub fn drain(&self) -> Drain {
        *self.drain.borrow()
    }

    pub fn set_drain(&self, drain: Drain) {
        self.drain.send_replace(drain);
        drain.log("api");
    }

    fn admit_new(&self) -> ApiResult<()> {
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

    fn admit_lifecycle(&self) -> ApiResult<()> {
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
        let entries: Vec<Arc<Entry>> = self.entries.read().await.values().cloned().collect();
        let mut matched = Vec::new();
        for entry in entries {
            if !labels_match(&entry.meta().labels, filter) {
                continue;
            }
            let summary = self.summary(&entry)?;
            if idle_ms.is_some_and(|idle_ms| !listed_idle(&summary, now_ms(), idle_ms)) {
                continue;
            }
            matched.push(summary);
        }
        Ok(newest_first(matched, limit))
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
        let Some(network) = &request.network else {
            // Serialize timer changes with the reaper's final decision and checkpoint.
            let _sandbox = if request.auto_hibernate_minutes.is_some()
                || request.auto_stop_minutes.is_some()
                || request.auto_delete_minutes.is_some()
            {
                let mut sandbox = entry.sandbox.lock().await;
                if sandbox.state()? == State::Deleted {
                    return Err(ApiError::sandbox_not_found(id));
                }
                Some(sandbox)
            } else {
                None
            };
            let mut meta = entry.meta.lock().expect("meta lock");
            let mut next = meta.clone();
            apply_update(&mut next, &request);
            self.save_meta(id, &next, &meta)?;
            *meta = next;
            drop(meta);
            return Ok(Updated {
                summary: self.summary(&entry)?,
                dropped_secrets: None,
            });
        };
        let policy = network_policy(network)?;
        let mut sandbox = entry.sandbox.lock().await;
        if !request.drop_unreachable_secrets
            && (matches!(policy, Network::HttpConnect(_))
                || self.observe(&entry, &mut sandbox)? != State::Running)
        {
            self.refuse_unreachable(&entry, &policy)?;
        }
        let previous_mode = network_mode(&sandbox.config().network);
        let changed = policy != sandbox.config().network;
        let at_ms = now_ms();
        let (dropped_secrets, revoked, next) = {
            let mut meta = entry.meta.lock().expect("meta lock");
            let mut next = meta.clone();
            apply_update(&mut next, &request);
            if changed {
                next.network_changed_at_ms = Some(at_ms);
            }
            self.save_meta(id, &next, &meta)?;
            let switched = if request.drop_unreachable_secrets {
                self.drop_unreachable(id, &entry, &mut sandbox, policy)
                    .map(|(revoked, names)| (revoked, Some(names)))
            } else {
                sandbox
                    .set_network(policy)
                    .map(|revoked| (revoked, None))
                    .map_err(ApiError::from)
            };
            match switched {
                Ok((revoked, dropped)) => {
                    *meta = next.clone();
                    (dropped, revoked, next)
                }
                Err(error) => {
                    if let ApiError::Sandbox(kumoba::Error::OutcomeUnknown(message)) = &error {
                        log_error("network_rollback_failed", id, message.clone());
                    }
                    return Err(self.restore_meta(id, &meta, error));
                }
            }
        };
        if changed {
            self.record(Event::network_changed(
                id,
                next.labels.clone(),
                at_ms,
                (previous_mode, next.network.mode),
                revoked > 0,
            ));
        }
        if let Some(names) = dropped_secrets.as_ref().filter(|names| !names.is_empty()) {
            self.record(Event {
                secrets: names.clone(),
                ..Event::new(EventKind::SecretsDropped, id, next.labels, now_ms())
            });
            log("secrets_dropped", id, None);
        }
        let settled = sandbox.network_settled();
        drop(sandbox);
        let summary = self.summary(&entry)?;
        settled.await;
        Ok(Updated {
            summary,
            dropped_secrets,
        })
    }
}

fn check_auto_hibernate(minutes: u32) -> ApiResult<()> {
    if minutes > 0 && !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(ApiError::bad_request(
            "autoHibernateMinutes needs an x86_64 Linux host",
        ));
    }
    Ok(())
}

fn apply_update(meta: &mut Meta, request: &UpdateRequest) {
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

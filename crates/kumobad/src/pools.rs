use crate::{
    model::{
        ClaimPoolRequest, ClaimedSandbox, CreatePoolRequest, CreateRequest, EgressRouteSpec,
        MAX_POOL_WARM, MAX_WAIT_MS, NetworkSpec, PoolStatus, WarmState, check_label_keys,
        check_pool_name,
    },
    service::{ApiError, ApiResult, Service, log},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

const WARM_CONCURRENCY: usize = 8;
const HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(5);
const RETRY_BASE: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolSpec {
    pub name: String,
    pub image: String,
    pub cpu: u8,
    pub memory_mib: u32,
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_routes: Vec<EgressRouteSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_routes_meta: Vec<kumoba::EgressRouteMeta>,
    pub labels: BTreeMap<String, String>,
    pub auto_stop_minutes: u32,
    pub auto_hibernate_minutes: u32,
    pub auto_delete_minutes: Option<u32>,
    pub max_lifetime_seconds: Option<u64>,
    pub lease_seconds: Option<u32>,
    pub delete_on_expiry: bool,
    pub min_warm: usize,
    pub max_warm: usize,
    pub warm_state: WarmState,
}

impl PoolSpec {
    fn template_changed(&self, other: &Self) -> bool {
        self.image != other.image
            || self.cpu != other.cpu
            || self.memory_mib != other.memory_mib
            || self.network != other.network
            || self.warm_state != other.warm_state
            || self.egress_routes_meta != other.egress_routes_meta
    }

    fn warm_create_request(&self) -> CreateRequest {
        CreateRequest {
            image: self.image.clone(),
            labels: self.labels.clone(),
            cpu: self.cpu,
            memory_mib: self.memory_mib,
            auto_stop_minutes: 0,
            auto_hibernate_minutes: 0,
            auto_delete_minutes: None,
            max_lifetime_seconds: None,
            lease_seconds: None,
            delete_on_expiry: false,
            network: self.network.clone(),
            egress_routes: self.egress_routes.clone(),
            start: true,
            wait_ms: 0,
            placement: serde_json::Map::new(),
        }
    }

    fn cold_create_request(&self, claim: &ClaimPoolRequest, wait_ms: u64) -> CreateRequest {
        let mut labels = self.labels.clone();
        labels.extend(claim.labels.clone());
        CreateRequest {
            image: self.image.clone(),
            labels,
            cpu: self.cpu,
            memory_mib: self.memory_mib,
            auto_stop_minutes: claim.auto_stop_minutes.unwrap_or(self.auto_stop_minutes),
            auto_hibernate_minutes: self.auto_hibernate_minutes,
            auto_delete_minutes: claim.auto_delete_minutes.or(self.auto_delete_minutes),
            max_lifetime_seconds: claim.max_lifetime_seconds.or(self.max_lifetime_seconds),
            lease_seconds: claim.lease_seconds.or(self.lease_seconds),
            delete_on_expiry: claim.delete_on_expiry.unwrap_or(self.delete_on_expiry),
            network: self.network.clone(),
            egress_routes: self.egress_routes.clone(),
            start: true,
            wait_ms,
            placement: serde_json::Map::new(),
        }
    }
}

struct PoolState {
    spec: Mutex<PoolSpec>,
    generation: AtomicUsize,
    ready: Mutex<VecDeque<String>>,
    warming: AtomicUsize,
    deleted: AtomicBool,
    replenish_notify: Arc<Notify>,
    ready_notify: Arc<Notify>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PoolState {
    fn new(spec: PoolSpec) -> Arc<Self> {
        Arc::new(Self {
            spec: Mutex::new(spec),
            generation: AtomicUsize::new(0),
            ready: Mutex::new(VecDeque::new()),
            warming: AtomicUsize::new(0),
            deleted: AtomicBool::new(false),
            replenish_notify: Arc::new(Notify::new()),
            ready_notify: Arc::new(Notify::new()),
            task: Mutex::new(None),
        })
    }

    fn status(&self) -> PoolStatus {
        let spec = self
            .spec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let ready = self
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        PoolStatus {
            name: spec.name,
            image: spec.image,
            cpu: spec.cpu,
            memory_mib: spec.memory_mib,
            network: spec.network,
            egress_routes: spec.egress_routes_meta,
            labels: spec.labels,
            auto_stop_minutes: spec.auto_stop_minutes,
            auto_hibernate_minutes: spec.auto_hibernate_minutes,
            auto_delete_minutes: spec.auto_delete_minutes,
            max_lifetime_seconds: spec.max_lifetime_seconds,
            lease_seconds: spec.lease_seconds,
            delete_on_expiry: spec.delete_on_expiry,
            min_warm: spec.min_warm,
            max_warm: spec.max_warm,
            warm_state: spec.warm_state,
            ready,
            warming: self.warming.load(Ordering::SeqCst),
        }
    }

    fn pop_ready(&self) -> Option<String> {
        self.ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
    }

    fn drain_ready(&self) -> Vec<String> {
        self.ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolDeleted {
    pub deleted: bool,
    pub name: String,
    pub removed_warm: usize,
}

pub struct PoolManager {
    state_dir: PathBuf,
    service: Weak<Service>,
    pools: Mutex<BTreeMap<String, Arc<PoolState>>>,
    shutdown: AtomicBool,
}

impl PoolManager {
    pub fn open(state_dir: PathBuf, service: Weak<Service>) -> Arc<Self> {
        let manager = Arc::new(Self {
            state_dir,
            service,
            pools: Mutex::new(BTreeMap::new()),
            shutdown: AtomicBool::new(false),
        });
        let path = manager.file_path();
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(specs) = serde_json::from_slice::<Vec<PoolSpec>>(&bytes)
        {
            for spec in specs {
                let pool = PoolState::new(spec.clone());
                manager
                    .pools
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(spec.name, pool.clone());
                manager.spawn_replenisher(&pool);
            }
        }
        manager
    }

    fn file_path(&self) -> PathBuf {
        self.state_dir.join("pools.json")
    }

    fn persist_specs(&self) -> ApiResult<()> {
        let specs: Vec<PoolSpec> = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|pool| {
                pool.spec
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .collect();
        let bytes = serde_json::to_vec(&specs).map_err(std::io::Error::other)?;
        let path = self.file_path();
        let mut file = tempfile::NamedTempFile::new_in(&self.state_dir)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.as_file().sync_all()?;
        file.persist(&path).map_err(|error| error.error)?;
        Ok(())
    }

    pub fn list(&self) -> Vec<PoolStatus> {
        self.pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|pool| pool.status())
            .collect()
    }

    pub fn get(&self, name: &str) -> ApiResult<PoolStatus> {
        let pool = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
            .ok_or_else(|| pool_not_found(name))?;
        Ok(pool.status())
    }

    pub async fn upsert(self: &Arc<Self>, request: CreatePoolRequest) -> ApiResult<PoolStatus> {
        let service = self
            .service
            .upgrade()
            .ok_or_else(|| ApiError::Status(503, "kumobad is shutting down".into()))?;
        check_pool_name(&request.name).map_err(ApiError::bad_request)?;
        check_label_keys(&request.labels).map_err(ApiError::bad_request)?;
        if request.min_warm > MAX_POOL_WARM {
            return Err(ApiError::bad_request(format!(
                "minWarm is at most {MAX_POOL_WARM}"
            )));
        }
        let max_warm = request.max_warm.unwrap_or(request.min_warm);
        if max_warm < request.min_warm || max_warm > MAX_POOL_WARM {
            return Err(ApiError::bad_request(format!(
                "maxWarm must be between minWarm ({}) and {MAX_POOL_WARM}",
                request.min_warm
            )));
        }
        let probe = CreateRequest {
            image: request.image.clone(),
            labels: request.labels.clone(),
            cpu: request.cpu,
            memory_mib: request.memory_mib,
            auto_stop_minutes: request.auto_stop_minutes,
            auto_hibernate_minutes: request.auto_hibernate_minutes,
            auto_delete_minutes: request.auto_delete_minutes,
            max_lifetime_seconds: request.max_lifetime_seconds,
            lease_seconds: request.lease_seconds,
            delete_on_expiry: request.delete_on_expiry,
            network: request.network.clone(),
            egress_routes: request.egress_routes.clone(),
            start: false,
            wait_ms: 0,
            placement: serde_json::Map::new(),
        };
        let egress_routes_meta = service.validate_pool_template(&probe)?;
        let spec = PoolSpec {
            name: request.name.clone(),
            image: request.image,
            cpu: request.cpu,
            memory_mib: request.memory_mib,
            network: request.network,
            egress_routes: request.egress_routes,
            egress_routes_meta,
            labels: request.labels,
            auto_stop_minutes: request.auto_stop_minutes,
            auto_hibernate_minutes: request.auto_hibernate_minutes,
            auto_delete_minutes: request.auto_delete_minutes,
            max_lifetime_seconds: request.max_lifetime_seconds,
            lease_seconds: request.lease_seconds,
            delete_on_expiry: request.delete_on_expiry,
            min_warm: request.min_warm,
            max_warm,
            warm_state: request.warm_state,
        };

        let (pool, stale_ids, is_new) = {
            let mut pools = self
                .pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = pools.get(&spec.name).cloned() {
                let mut current = existing
                    .spec
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let changed = current.template_changed(&spec);
                *current = spec;
                drop(current);
                let stale = if changed {
                    existing.generation.fetch_add(1, Ordering::SeqCst);
                    existing.drain_ready()
                } else {
                    Vec::new()
                };
                (existing, stale, false)
            } else {
                let created = PoolState::new(spec.clone());
                pools.insert(spec.name, created.clone());
                (created, Vec::new(), true)
            }
        };
        self.persist_specs()?;
        if !stale_ids.is_empty() {
            delete_warm_ids(&service, stale_ids).await;
        }
        if is_new {
            self.spawn_replenisher(&pool);
        } else {
            pool.replenish_notify.notify_one();
        }
        Ok(pool.status())
    }

    pub async fn delete(self: &Arc<Self>, name: &str) -> ApiResult<PoolDeleted> {
        let pool = {
            let mut pools = self
                .pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pools.remove(name).ok_or_else(|| pool_not_found(name))?
        };
        pool.deleted.store(true, Ordering::SeqCst);
        pool.replenish_notify.notify_waiters();
        pool.ready_notify.notify_waiters();
        if let Some(handle) = pool
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
        let _ = self.persist_specs();
        let ids = pool.drain_ready();
        let removed_warm = ids.len();
        if let Some(service) = self.service.upgrade() {
            delete_warm_ids(&service, ids).await;
        }
        Ok(PoolDeleted {
            deleted: true,
            name: name.to_string(),
            removed_warm,
        })
    }

    pub async fn claim(
        self: &Arc<Self>,
        name: &str,
        request: ClaimPoolRequest,
    ) -> ApiResult<ClaimedSandbox> {
        let service = self
            .service
            .upgrade()
            .ok_or_else(|| ApiError::Status(503, "kumobad is shutting down".into()))?;
        check_label_keys(&request.labels).map_err(ApiError::bad_request)?;
        if request.max_lifetime_seconds == Some(0) {
            return Err(ApiError::bad_request(
                "maxLifetimeSeconds must be at least 1",
            ));
        }
        if request.lease_seconds == Some(0) {
            return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
        }
        if request.wait_ms > MAX_WAIT_MS {
            return Err(ApiError::bad_request(format!(
                "waitMs is at most {MAX_WAIT_MS}"
            )));
        }
        let pool = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
            .ok_or_else(|| pool_not_found(name))?;

        let deadline = Instant::now() + Duration::from_millis(request.wait_ms);
        loop {
            if pool.deleted.load(Ordering::SeqCst) {
                return Err(pool_not_found(name));
            }
            let spec = pool
                .spec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(id) = pool.pop_ready() {
                pool.replenish_notify.notify_one();
                if let Some(summary) = service.activate_warm_sandbox(&id, &spec, &request).await? {
                    return Ok(ClaimedSandbox {
                        summary,
                        pool: name.to_string(),
                        warm: true,
                    });
                }
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || (pool.warming.load(Ordering::SeqCst) == 0 && spec.min_warm == 0)
            {
                break;
            }
            pool.replenish_notify.notify_one();
            let _ = tokio::time::timeout(remaining, pool.ready_notify.notified()).await;
        }

        if !request.fallback_create {
            return Err(ApiError::Coded {
                status: 409,
                code: "pool_empty",
                message: format!("pool {name} has no ready warm sandboxes"),
            });
        }
        let spec = pool
            .spec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let remaining_ms = u64::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(0);
        let create = spec.cold_create_request(&request, remaining_ms);
        let reservation = service.reserve(&create).await?;
        let created = service.create(create, true).await?;
        let id = created.meta.id.clone();
        match service.start_reserved(&id, reservation).await {
            Ok(mut summary) => {
                if let Err(error) = service.keep(&id).await {
                    let _ = service.delete(&id).await;
                    return Err(error);
                }
                summary.meta.ephemeral = false;
                Ok(ClaimedSandbox {
                    summary,
                    pool: name.to_string(),
                    warm: false,
                })
            }
            Err(mut error) => {
                let _ = service.delete(&id).await;
                if let ApiError::Sandbox(kumoba::Error::BootFailed(failure)) = &mut error {
                    failure.forget_removed_log();
                }
                Err(error)
            }
        }
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let pools: Vec<Arc<PoolState>> = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for pool in pools {
            pool.replenish_notify.notify_waiters();
            pool.ready_notify.notify_waiters();
            if let Some(handle) = pool
                .task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                handle.abort();
            }
        }
    }

    fn spawn_replenisher(self: &Arc<Self>, pool: &Arc<PoolState>) {
        let manager = Arc::downgrade(self);
        let loop_pool = pool.clone();
        let handle = tokio::spawn(async move {
            replenish_loop(manager, loop_pool).await;
        });
        *pool
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }
}

fn pool_not_found(name: &str) -> ApiError {
    ApiError::Reasoned {
        status: 404,
        reason: "pool_not_found",
        message: format!("pool {name} not found"),
    }
}

async fn delete_warm_ids(service: &Arc<Service>, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let slots = Arc::new(tokio::sync::Semaphore::new(WARM_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for id in ids {
        let service = service.clone();
        let slots = slots.clone();
        tasks.spawn(async move {
            let _permit = slots
                .acquire_owned()
                .await
                .expect("pool delete semaphore is never closed");
            if let Err(error) = service.delete(&id).await {
                log("pool_warm_delete_failed", &id, Some(error));
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

struct WarmingGuard {
    pool: Arc<PoolState>,
}

impl Drop for WarmingGuard {
    fn drop(&mut self) {
        self.pool.warming.fetch_sub(1, Ordering::SeqCst);
        self.pool.replenish_notify.notify_one();
    }
}

async fn warm_one(manager: Weak<PoolManager>, pool: Arc<PoolState>, generation: usize) -> bool {
    let _guard = WarmingGuard { pool: pool.clone() };
    let Some(manager) = manager.upgrade() else {
        return false;
    };
    if manager.shutdown.load(Ordering::SeqCst) || pool.deleted.load(Ordering::SeqCst) {
        return false;
    }
    let Some(service) = manager.service.upgrade() else {
        return false;
    };
    if service.drain().is_on() {
        return false;
    }
    let spec = pool
        .spec
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let create = spec.warm_create_request();
    let Ok(reservation) = service.reserve(&create).await else {
        return false;
    };
    let created = match service.create(create, true).await {
        Ok(summary) => summary,
        Err(error) => {
            log("pool_warm_create_failed", &spec.name, Some(error));
            return false;
        }
    };
    let id = created.meta.id.clone();
    if let Err(error) = service.start_reserved(&id, reservation).await {
        log("pool_warm_start_failed", &id, Some(error));
        let _ = service.delete(&id).await;
        return false;
    }
    if spec.warm_state == WarmState::Paused
        && let Err(error) = service.pause(&id).await
    {
        log("pool_warm_pause_failed", &id, Some(error));
        let _ = service.delete(&id).await;
        return false;
    }
    if let Err(error) = service.keep(&id).await {
        log("pool_warm_keep_failed", &id, Some(error));
        let _ = service.delete(&id).await;
        return false;
    }
    let keep_it = {
        let mut ready = pool
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_warm = pool
            .spec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .max_warm;
        if pool.deleted.load(Ordering::SeqCst)
            || manager.shutdown.load(Ordering::SeqCst)
            || pool.generation.load(Ordering::SeqCst) != generation
            || ready.len() >= max_warm
        {
            false
        } else {
            ready.push_back(id.clone());
            true
        }
    };
    if keep_it {
        pool.ready_notify.notify_one();
        true
    } else {
        let _ = service.delete(&id).await;
        false
    }
}

async fn prune_dead_ready(service: &Service, pool: &PoolState) -> Vec<String> {
    let candidates: Vec<String> = pool
        .ready
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .cloned()
        .collect();
    let mut dead = Vec::new();
    for id in candidates {
        if !service.is_warm_alive(&id).await {
            dead.push(id);
        }
    }
    if !dead.is_empty() {
        let mut ready = pool
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ready.retain(|id| !dead.contains(id));
    }
    dead
}

async fn replenish_loop(manager: Weak<PoolManager>, pool: Arc<PoolState>) {
    let mut backoff = RETRY_BASE;
    loop {
        let Some(mgr) = manager.upgrade() else {
            return;
        };
        if mgr.shutdown.load(Ordering::SeqCst) || pool.deleted.load(Ordering::SeqCst) {
            return;
        }
        let Some(service) = mgr.service.upgrade() else {
            return;
        };

        let dead = prune_dead_ready(&service, &pool).await;
        for id in dead {
            let _ = service.delete(&id).await;
        }

        let (min_warm, max_warm) = {
            let spec = pool
                .spec
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (spec.min_warm, spec.max_warm)
        };
        let excess: Vec<String> = {
            let mut ready = pool
                .ready
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut excess = Vec::new();
            while ready.len() > max_warm {
                if let Some(id) = ready.pop_back() {
                    excess.push(id);
                }
            }
            excess
        };
        if !excess.is_empty() {
            delete_warm_ids(&service, excess).await;
        }

        let ready_len = pool
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let warming = pool.warming.load(Ordering::SeqCst);
        let deficit = min_warm.saturating_sub(ready_len + warming);
        let spawnable = deficit.min(WARM_CONCURRENCY.saturating_sub(warming));

        if spawnable > 0 && !service.drain().is_on() {
            let generation = pool.generation.load(Ordering::SeqCst);
            let mut handles = tokio::task::JoinSet::new();
            for _ in 0..spawnable {
                pool.warming.fetch_add(1, Ordering::SeqCst);
                handles.spawn(warm_one(manager.clone(), pool.clone(), generation));
            }
            let mut any_ok = false;
            while let Some(joined) = handles.join_next().await {
                if matches!(joined, Ok(true)) {
                    any_ok = true;
                }
            }
            if any_ok {
                backoff = RETRY_BASE;
                continue;
            }
            tokio::select! {
                () = pool.replenish_notify.notified() => {}
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(RETRY_MAX);
            continue;
        }

        tokio::select! {
            () = pool.replenish_notify.notified() => {}
            () = tokio::time::sleep(HEALTH_POLL_INTERVAL) => {}
        }
    }
}

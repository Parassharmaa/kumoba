use super::{Fleet, health::Host, health::State, place, route};
use crate::{
    http::{Body, json_response, read_json},
    model::{
        ClaimPoolRequest, CreatePoolRequest, MAX_POOL_WARM, MAX_WAIT_MS, check_label_keys,
        check_pool_name,
    },
    service::{ApiError, ApiResult},
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, Response, body::Incoming};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Debug, Clone)]
struct DesiredPool {
    revision: u64,
    deleted: bool,
    base_payload: Value,
    image: String,
    placement: BTreeMap<String, String>,
    memory_mib: u64,
    auto_hibernate: bool,
    min_warm: usize,
    max_warm: usize,
    required_routes: Vec<place::RequiredProxyRoute>,
    shares: BTreeMap<String, (usize, usize)>,
}

#[derive(Debug, Default)]
pub(super) struct DesiredPools {
    next_revision: u64,
    entries: BTreeMap<String, DesiredPool>,
}

impl DesiredPools {
    fn alloc_revision(&mut self, hosts: &[Arc<Host>]) -> u64 {
        let wall_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let max_host_rev = hosts
            .iter()
            .flat_map(|host| host.pools().into_values())
            .filter_map(|snap| snap.revision)
            .max()
            .unwrap_or(0);
        let floor = self.next_revision.max(wall_ms).max(max_host_rev);
        self.next_revision = floor.saturating_add(1);
        self.next_revision
    }
}

fn reachable_hosts(fleet: &Fleet) -> Vec<Arc<Host>> {
    fleet
        .registry
        .hosts()
        .iter()
        .filter(|host| {
            matches!(
                host.state(fleet.unhealthy_after),
                State::Active | State::Draining
            )
        })
        .cloned()
        .collect()
}

async fn call_host(
    host: &Host,
    after: u32,
    timeout: std::time::Duration,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> ApiResult<(u16, Value)> {
    let upstream = host.upstream(after)?;
    host.guard(after, upstream.json(method, path, body, timeout))
        .await
}

struct WatchedError {
    reached: bool,
    error: ApiError,
}

async fn call_host_watched(
    host: &Host,
    after: u32,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, Value), WatchedError> {
    let upstream = match host.upstream(after) {
        Ok(upstream) => upstream,
        Err(error) => {
            return Err(WatchedError {
                reached: false,
                error,
            });
        }
    };
    let payload = body.map(Value::to_string).unwrap_or_default();
    let request = match Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(payload)))
    {
        Ok(request) => request,
        Err(error) => {
            return Err(WatchedError {
                reached: false,
                error: ApiError::Status(500, error.to_string()),
            });
        }
    };
    let connected = AtomicBool::new(false);
    let response = match host
        .guard(after, async {
            Ok(upstream.send_watched(request, &connected).await)
        })
        .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(failure)) => {
            return Err(WatchedError {
                reached: failure.reached,
                error: failure.error,
            });
        }
        Err(error) => {
            return Err(WatchedError {
                reached: connected.load(Ordering::SeqCst),
                error,
            });
        }
    };
    let status = response.status().as_u16();
    let bytes = match host
        .guard(after, async {
            response
                .into_body()
                .collect()
                .await
                .map(http_body_util::Collected::to_bytes)
                .map_err(|error| {
                    super::upstream::unavailable(
                        &host.record.host_id,
                        &format!("its answer broke off: {error}"),
                    )
                })
        })
        .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(WatchedError {
                reached: true,
                error,
            });
        }
    };
    let value = serde_json::from_slice(&bytes).map_err(|_| WatchedError {
        reached: true,
        error: super::upstream::unavailable(
            &host.record.host_id,
            &format!("sent an unreadable reply (HTTP {status})"),
        ),
    })?;
    Ok((status, value))
}

fn may_exist_response(error: &ApiError) -> Response<Body> {
    json_response(
        503,
        json!({
            "error": "host_unavailable",
            "reason": "may_exist",
            "message": format!("{error}; the sandbox may exist on that host, so look for it there before trying again"),
            "mayExist": true,
        }),
    )
}

fn distribute_warm(pool_name: &str, candidates: &[Arc<Host>], total: usize) -> Vec<usize> {
    let mut shares = vec![0usize; candidates.len()];
    if candidates.is_empty() || total == 0 {
        return shares;
    }
    let mut remaining: Vec<i64> = candidates
        .iter()
        .map(|host| {
            let own_warm = host.pools().get(pool_name).map_or(0i64, |snap| {
                i64::try_from(snap.ready + snap.warming).unwrap_or(0)
            });
            host.free_slots().max(0).saturating_add(own_warm)
        })
        .collect();
    for _ in 0..total {
        let best = (0..candidates.len())
            .max_by(|&a, &b| {
                remaining[a]
                    .cmp(&remaining[b])
                    .then_with(|| shares[b].cmp(&shares[a]))
                    .then_with(|| {
                        candidates[b]
                            .record
                            .host_id
                            .cmp(&candidates[a].record.host_id)
                    })
            })
            .expect("candidates is non-empty");
        shares[best] += 1;
        remaining[best] -= 1;
    }
    shares
}

fn compute_shares(
    pool_name: &str,
    candidates: &[Arc<Host>],
    min_warm: usize,
    max_warm: usize,
) -> BTreeMap<String, (usize, usize)> {
    let min_shares = distribute_warm(pool_name, candidates, min_warm);
    let extra_shares = distribute_warm(pool_name, candidates, max_warm.saturating_sub(min_warm));
    candidates
        .iter()
        .enumerate()
        .map(|(idx, host)| {
            let h_min = min_shares[idx];
            let h_max = h_min + extra_shares[idx];
            (host.record.host_id.clone(), (h_min, h_max))
        })
        .collect()
}

fn aggregate_pool(entries: Vec<(String, Value)>) -> Value {
    let mut base = entries[0].1.clone();
    let mut min_warm = 0u64;
    let mut max_warm = 0u64;
    let mut ready = 0u64;
    let mut warming = 0u64;
    let mut hosts = Vec::with_capacity(entries.len());
    for (host_id, status) in entries {
        let h_min = status["minWarm"].as_u64().unwrap_or(0);
        let h_max = status["maxWarm"].as_u64().unwrap_or(0);
        let h_ready = status["ready"].as_u64().unwrap_or(0);
        let h_warming = status["warming"].as_u64().unwrap_or(0);
        min_warm += h_min;
        max_warm += h_max;
        ready += h_ready;
        warming += h_warming;
        hosts.push(json!({
            "hostId": host_id,
            "minWarm": h_min,
            "maxWarm": h_max,
            "ready": h_ready,
            "warming": h_warming,
        }));
    }
    base["minWarm"] = min_warm.into();
    base["maxWarm"] = max_warm.into();
    base["ready"] = ready.into();
    base["warming"] = warming.into();
    base["hosts"] = hosts.into();
    base
}

#[allow(clippy::too_many_lines)]
pub async fn create_pool(
    fleet: &Arc<Fleet>,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let body: CreatePoolRequest = read_json(request.into_body()).await?;
    check_pool_name(&body.name).map_err(ApiError::bad_request)?;
    check_label_keys(&body.labels).map_err(ApiError::bad_request)?;
    if body.min_warm > MAX_POOL_WARM {
        return Err(ApiError::bad_request(format!(
            "minWarm is at most {MAX_POOL_WARM}"
        )));
    }
    let max_warm = body.max_warm.unwrap_or(body.min_warm);
    if max_warm < body.min_warm || max_warm > MAX_POOL_WARM {
        return Err(ApiError::bad_request(format!(
            "maxWarm must be between minWarm ({}) and {MAX_POOL_WARM}",
            body.min_warm
        )));
    }
    let placement: BTreeMap<String, String> = if body.placement.is_empty() {
        BTreeMap::new()
    } else {
        serde_json::from_value(Value::Object(body.placement.clone())).map_err(|_| {
            ApiError::bad_request(
                "placement must be an object of string labels, such as {\"zone\": \"a\"}",
            )
        })?
    };
    let mut base_value =
        serde_json::to_value(&body).map_err(|e| ApiError::Status(500, e.to_string()))?;
    let required_routes = place::parse_required_proxy_routes(&base_value)?;
    let all_hosts = fleet.registry.hosts();
    let candidates = place::pool_eligible_hosts(
        &all_hosts,
        fleet.unhealthy_after,
        &body.image,
        &placement,
        u64::from(body.memory_mib),
        body.auto_hibernate_minutes > 0,
        &required_routes,
    )
    .map_err(place::Refusal::error)?;
    if candidates.is_empty() {
        return Err(ApiError::Status(
            503,
            "no active host in this fleet can host this pool".into(),
        ));
    }
    let shares = compute_shares(&body.name, &candidates, body.min_warm, max_warm);
    let (revision, previous_entry) = {
        let mut store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let revision = store.alloc_revision(&all_hosts);
        if let Some(obj) = base_value.as_object_mut() {
            obj.remove("placement");
            obj.insert("revision".into(), revision.into());
        }
        let previous = store.entries.get(&body.name).cloned();
        let should_insert = previous
            .as_ref()
            .is_none_or(|existing| existing.revision < revision);
        if should_insert {
            store.entries.insert(
                body.name.clone(),
                DesiredPool {
                    revision,
                    deleted: false,
                    base_payload: base_value.clone(),
                    image: body.image.clone(),
                    placement: placement.clone(),
                    memory_mib: u64::from(body.memory_mib),
                    auto_hibernate: body.auto_hibernate_minutes > 0,
                    min_warm: body.min_warm,
                    max_warm,
                    required_routes: required_routes.clone(),
                    shares: shares.clone(),
                },
            );
        }
        (revision, previous)
    };

    let candidate_ids: HashSet<String> = candidates
        .iter()
        .map(|h| h.record.host_id.clone())
        .collect();

    let mut tasks = tokio::task::JoinSet::new();
    for host in candidates.iter().cloned() {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let mut payload = base_value.clone();
        let (h_min, h_max) = shares.get(&host.record.host_id).copied().unwrap_or((0, 0));
        payload["minWarm"] = h_min.into();
        payload["maxWarm"] = h_max.into();
        let name = body.name.clone();
        tasks.spawn(async move {
            let result = call_host(
                &host,
                after,
                timeout,
                Method::POST,
                "/v1/pools",
                Some(&payload),
            )
            .await;
            if let Ok((200, ref status)) = result {
                host.note_pool_status(&name, status);
            }
            (host.record.host_id.clone(), result)
        });
    }

    // Remove the pool from reachable hosts that are no longer candidates
    // (for example, draining hosts or hosts whose labels/capacity no longer match).
    let delete_path = format!("/v1/pools/{}", body.name);
    let mut cleanup_tasks = tokio::task::JoinSet::new();
    for host in reachable_hosts(fleet) {
        if candidate_ids.contains(&host.record.host_id) {
            continue;
        }
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = delete_path.clone();
        let name = body.name.clone();
        cleanup_tasks.spawn(async move {
            let result = call_host(&host, after, timeout, Method::DELETE, &path, None).await;
            if matches!(result, Ok((200 | 404, _))) {
                host.remove_pool_status(&name);
            }
            (host.record.host_id.clone(), result)
        });
    }

    let mut entries = Vec::new();
    let mut failed_hosts = Vec::new();
    let mut last_error: Option<ApiError> = None;
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, result)) = joined else {
            continue;
        };
        match result {
            Ok((200, status)) => entries.push((host_id, status)),
            Ok((status, reply)) => {
                let message = reply["message"]
                    .as_str()
                    .unwrap_or("host refused pool creation")
                    .to_string();
                failed_hosts.push(json!({
                    "hostId": host_id,
                    "status": status,
                    "message": message,
                }));
                last_error = Some(ApiError::Status(status, message));
            }
            Err(error) => {
                failed_hosts.push(json!({
                    "hostId": host_id,
                    "status": error.status(),
                    "message": error.to_string(),
                }));
                last_error = Some(error);
            }
        }
    }
    while let Some(joined) = cleanup_tasks.join_next().await {
        let Ok((host_id, result)) = joined else {
            continue;
        };
        if let Err(error) = result {
            failed_hosts.push(json!({
                "hostId": host_id,
                "status": error.status(),
                "message": format!("failed to clear stale pool on non-candidate host: {error}"),
            }));
        }
    }

    if entries.is_empty() {
        // Roll back our desired entry if no newer upsert/delete superseded it.
        let mut store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if store
            .entries
            .get(&body.name)
            .is_some_and(|entry| entry.revision == revision)
        {
            match previous_entry {
                Some(prev) => {
                    store.entries.insert(body.name.clone(), prev);
                }
                None => {
                    store.entries.remove(&body.name);
                }
            }
        }
        return Err(last_error.unwrap_or_else(|| {
            ApiError::Status(503, "no host accepted the pool configuration".into())
        }));
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut reply = aggregate_pool(entries);
    if !failed_hosts.is_empty() {
        failed_hosts.sort_by(|a, b| a["hostId"].as_str().cmp(&b["hostId"].as_str()));
        reply["failedHosts"] = failed_hosts.into();
    }
    Ok(json_response(200, reply))
}

#[allow(clippy::too_many_lines)]
pub(super) async fn reconcile_pools(fleet: &Arc<Fleet>) {
    let desired: Vec<(String, DesiredPool)> = {
        let store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .entries
            .iter()
            .map(|(name, spec)| (name.clone(), spec.clone()))
            .collect()
    };
    if desired.is_empty() {
        return;
    }
    let all_hosts = fleet.registry.hosts();
    let reachable = reachable_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for (name, pool) in desired {
        if pool.deleted {
            for host in &reachable {
                if !host.pools().contains_key(&name) {
                    continue;
                }
                let fleet = fleet.clone();
                let host = host.clone();
                let name = name.clone();
                let rev = pool.revision;
                tasks.spawn(async move {
                    let still_deleted = fleet
                        .pools
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .entries
                        .get(&name)
                        .is_some_and(|cur| cur.deleted && cur.revision == rev);
                    if !still_deleted {
                        return;
                    }
                    let path = format!("/v1/pools/{name}");
                    if let Ok((200 | 404, _)) = call_host(
                        &host,
                        fleet.unhealthy_after,
                        fleet.read_timeout,
                        Method::DELETE,
                        &path,
                        None,
                    )
                    .await
                    {
                        host.remove_pool_status(&name);
                    }
                });
            }
            continue;
        }
        let candidates = match place::pool_eligible_hosts(
            &all_hosts,
            fleet.unhealthy_after,
            &pool.image,
            &pool.placement,
            pool.memory_mib,
            pool.auto_hibernate,
            &pool.required_routes,
        ) {
            Ok(candidates) => candidates,
            // Transiently unreachable fleet/image state must not delete pools.
            Err(place::Refusal::NoHost | place::Refusal::ImageUnavailable(_)) => continue,
            // All reachable hosts are explicitly ineligible (e.g., draining or mismatched labels).
            Err(_) => Vec::new(),
        };
        let candidate_ids: HashSet<String> = candidates
            .iter()
            .map(|h| h.record.host_id.clone())
            .collect();
        // Keep assigned warm shares sticky while the eligible host set is unchanged
        // so reconcile never oscillates warm VMs between hosts as free_slots shifts.
        let shares_match_candidates = pool.shares.len() == candidate_ids.len()
            && pool.shares.keys().all(|id| candidate_ids.contains(id));
        let active_shares = if shares_match_candidates {
            pool.shares.clone()
        } else {
            let recomputed = compute_shares(&name, &candidates, pool.min_warm, pool.max_warm);
            let mut store = fleet
                .pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = store.entries.get_mut(&name)
                && entry.revision == pool.revision
                && !entry.deleted
            {
                entry.shares.clone_from(&recomputed);
            }
            recomputed
        };

        for host in &candidates {
            let cached = host.pools().get(&name).cloned();
            let (h_min, h_max) = active_shares
                .get(&host.record.host_id)
                .copied()
                .unwrap_or((0, 0));
            let needs_push = cached.as_ref().is_none_or(|snap| {
                snap.revision != Some(pool.revision)
                    || snap.min_warm != h_min as u64
                    || snap.max_warm != h_max as u64
                    || snap.credentials_missing
            });
            if !needs_push {
                continue;
            }
            let fleet = fleet.clone();
            let host = host.clone();
            let name = name.clone();
            let rev = pool.revision;
            let mut payload = pool.base_payload.clone();
            payload["minWarm"] = h_min.into();
            payload["maxWarm"] = h_max.into();
            tasks.spawn(async move {
                let still_current = fleet
                    .pools
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entries
                    .get(&name)
                    .is_some_and(|cur| !cur.deleted && cur.revision == rev);
                if !still_current {
                    return;
                }
                if let Ok((200, status)) = call_host(
                    &host,
                    fleet.unhealthy_after,
                    fleet.read_timeout,
                    Method::POST,
                    "/v1/pools",
                    Some(&payload),
                )
                .await
                {
                    host.note_pool_status(&name, &status);
                }
            });
        }
        for host in &reachable {
            if candidate_ids.contains(&host.record.host_id) || !host.pools().contains_key(&name) {
                continue;
            }
            let fleet = fleet.clone();
            let host = host.clone();
            let name = name.clone();
            let rev = pool.revision;
            tasks.spawn(async move {
                let still_current = fleet
                    .pools
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entries
                    .get(&name)
                    .is_some_and(|cur| !cur.deleted && cur.revision == rev);
                if !still_current {
                    return;
                }
                let delete_path = format!("/v1/pools/{name}");
                if let Ok((200 | 404, _)) = call_host(
                    &host,
                    fleet.unhealthy_after,
                    fleet.read_timeout,
                    Method::DELETE,
                    &delete_path,
                    None,
                )
                .await
                {
                    host.remove_pool_status(&name);
                }
            });
        }
    }
    while tasks.join_next().await.is_some() {}
}

pub async fn list_pools(fleet: &Arc<Fleet>) -> ApiResult<Response<Body>> {
    let hosts = reachable_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        tasks.spawn(async move {
            let result = call_host(&host, after, timeout, Method::GET, "/v1/pools", None).await;
            (host.record.host_id.clone(), result)
        });
    }
    let desired_revisions: BTreeMap<String, (u64, bool)> = {
        let store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), (v.revision, v.deleted)))
            .collect()
    };
    let mut grouped: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, Ok((200, reply)))) = joined else {
            continue;
        };
        for pool in reply["pools"].as_array().cloned().unwrap_or_default() {
            if let Some(name) = pool["name"].as_str() {
                if let Some(&(rev, deleted)) = desired_revisions.get(name) {
                    if deleted {
                        continue;
                    }
                    if pool["revision"].as_u64() != Some(rev) {
                        continue;
                    }
                }
                grouped
                    .entry(name.to_string())
                    .or_default()
                    .push((host_id.clone(), pool));
            }
        }
    }
    let pools: Vec<Value> = grouped
        .into_values()
        .map(|mut entries| {
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            aggregate_pool(entries)
        })
        .collect();
    Ok(json_response(200, json!({"pools": pools})))
}

pub async fn get_pool(fleet: &Arc<Fleet>, name: &str) -> ApiResult<Response<Body>> {
    check_pool_name(name).map_err(ApiError::bad_request)?;
    let desired = {
        let store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .entries
            .get(name)
            .map(|entry| (entry.revision, entry.deleted))
    };
    if matches!(desired, Some((_, true))) {
        return Err(ApiError::Reasoned {
            status: 404,
            reason: "pool_not_found",
            message: format!("pool {name} not found"),
        });
    }
    let path = format!("/v1/pools/{name}");
    let hosts = reachable_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = path.clone();
        tasks.spawn(async move {
            let result = call_host(&host, after, timeout, Method::GET, &path, None).await;
            (host.record.host_id.clone(), result)
        });
    }
    let mut entries = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((host_id, Ok((200, status)))) = joined {
            if let Some((rev, false)) = desired
                && status["revision"].as_u64() != Some(rev)
            {
                continue;
            }
            entries.push((host_id, status));
        }
    }
    if entries.is_empty() {
        return Err(ApiError::Reasoned {
            status: 404,
            reason: "pool_not_found",
            message: format!("pool {name} not found"),
        });
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(json_response(200, aggregate_pool(entries)))
}

#[allow(clippy::too_many_lines)]
pub async fn delete_pool(fleet: &Arc<Fleet>, name: &str) -> ApiResult<Response<Body>> {
    check_pool_name(name).map_err(ApiError::bad_request)?;
    let path = format!("/v1/pools/{name}");
    let all_hosts = fleet.registry.hosts().to_vec();

    // Tombstone FIRST (even for untracked pools after a fleet restart) so any
    // concurrent reconcile never recreates the pool while host deletes run.
    let (delete_revision, was_tracked) = {
        let mut store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let revision = store.alloc_revision(&all_hosts);
        let existed = store.entries.get(name).is_some_and(|entry| !entry.deleted);
        store.entries.insert(
            name.to_string(),
            DesiredPool {
                revision,
                deleted: true,
                base_payload: Value::Null,
                image: String::new(),
                placement: BTreeMap::new(),
                memory_mib: 0,
                auto_hibernate: false,
                min_warm: 0,
                max_warm: 0,
                required_routes: Vec::new(),
                shares: BTreeMap::new(),
            },
        );
        (revision, existed)
    };

    let mut tasks = tokio::task::JoinSet::new();
    let mut unavailable_hosts = Vec::new();
    for host in all_hosts {
        if !matches!(
            host.state(fleet.unhealthy_after),
            State::Active | State::Draining
        ) {
            unavailable_hosts.push(host.record.host_id.clone());
            continue;
        }
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = path.clone();
        let pool_name = name.to_string();
        tasks.spawn(async move {
            let result = call_host(&host, after, timeout, Method::DELETE, &path, None).await;
            if matches!(result, Ok((200 | 404, _))) {
                host.remove_pool_status(&pool_name);
            }
            (host.record.host_id.clone(), result)
        });
    }
    let mut found = false;
    let mut removed_warm = 0u64;
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, result)) = joined else {
            continue;
        };
        match result {
            Ok((200, reply)) => {
                found = true;
                removed_warm += reply["removedWarm"].as_u64().unwrap_or(0);
            }
            Ok((404, _)) => {}
            _ => unavailable_hosts.push(host_id),
        }
    }
    unavailable_hosts.sort();
    unavailable_hosts.dedup();

    if !found && !was_tracked {
        if !unavailable_hosts.is_empty() {
            return Ok(json_response(
                503,
                json!({
                    "error": "host_unavailable",
                    "message": format!("could not confirm deletion of pool {name}: some hosts were unavailable"),
                    "unavailableHosts": unavailable_hosts,
                }),
            ));
        }
        // Confirmed absent on every host — remove our speculative tombstone if still current.
        let mut store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if store
            .entries
            .get(name)
            .is_some_and(|entry| entry.deleted && entry.revision == delete_revision)
        {
            store.entries.remove(name);
        }
        return Err(ApiError::Reasoned {
            status: 404,
            reason: "pool_not_found",
            message: format!("pool {name} not found"),
        });
    }
    let mut reply = json!({
        "deleted": true,
        "name": name,
        "removedWarm": removed_warm,
    });
    if !unavailable_hosts.is_empty() {
        reply["unavailableHosts"] = unavailable_hosts.into();
    }
    Ok(json_response(200, reply))
}

async fn cached_or_probed_active_pool_hosts(
    fleet: &Fleet,
    name: &str,
    expected_revision: Option<u64>,
) -> Vec<(Arc<Host>, u64, u64)> {
    let active_hosts: Vec<Arc<Host>> = fleet
        .registry
        .hosts()
        .iter()
        .filter(|host| host.state(fleet.unhealthy_after) == State::Active)
        .cloned()
        .collect();
    let mut cached = Vec::new();
    for host in &active_hosts {
        if let Some(snap) = host.pools().get(name) {
            if let Some(rev) = expected_revision
                && snap.revision != Some(rev)
            {
                continue;
            }
            cached.push((host.clone(), snap.ready, snap.warming));
        }
    }
    if !cached.is_empty() {
        return cached;
    }
    // Fallback probe if cache has not yet observed this pool (e.g., created directly on a host).
    let get_path = format!("/v1/pools/{name}");
    let mut tasks = tokio::task::JoinSet::new();
    for host in active_hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = get_path.clone();
        let pool_name = name.to_string();
        tasks.spawn(async move {
            let result = call_host(&host, after, timeout, Method::GET, &path, None).await;
            if let Ok((200, ref status)) = result {
                host.note_pool_status(&pool_name, status);
            }
            (host, result)
        });
    }
    let mut probed = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((host, Ok((200, status)))) = joined {
            if let Some(rev) = expected_revision
                && status["revision"].as_u64() != Some(rev)
            {
                continue;
            }
            let ready = status["ready"].as_u64().unwrap_or(0);
            let warming = status["warming"].as_u64().unwrap_or(0);
            probed.push((host, ready, warming));
        }
    }
    probed
}

async fn claim_fallback(
    fleet: &Fleet,
    pool_hosts: &[(Arc<Host>, u64, u64)],
    claim_path: &str,
    claim_value: &Value,
) -> ApiResult<Response<Body>> {
    let mut active_hosts: Vec<&Arc<Host>> = pool_hosts
        .iter()
        .map(|(h, _, _)| h)
        .filter(|h| h.state(fleet.unhealthy_after) == State::Active)
        .collect();
    active_hosts.sort_by(|a, b| {
        b.free_slots()
            .cmp(&a.free_slots())
            .then_with(|| a.record.host_id.cmp(&b.record.host_id))
    });
    let mut last_error: Option<ApiError> = None;
    for host in active_hosts {
        match call_host_watched(
            host,
            fleet.unhealthy_after,
            Method::POST,
            claim_path,
            Some(claim_value),
        )
        .await
        {
            Ok((200, mut reply)) => {
                host.note_placed();
                route::tag(&host.record.host_id, &mut reply, "id");
                return Ok(json_response(200, reply));
            }
            Ok((429, _)) => {
                last_error = Some(ApiError::Status(
                    429,
                    "every host in this fleet that could take the sandbox is at its running limit"
                        .into(),
                ));
            }
            Ok((status, reply)) => {
                last_error = Some(ApiError::Status(
                    status,
                    reply["message"]
                        .as_str()
                        .unwrap_or("claim failed")
                        .to_string(),
                ));
            }
            Err(failure) if failure.reached => {
                // Stop immediately so retries do not duplicate a sandbox already creating on this host.
                return Ok(may_exist_response(&failure.error));
            }
            Err(failure) => last_error = Some(failure.error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        ApiError::Status(
            503,
            "no active host in this fleet could claim from the pool".into(),
        )
    }))
}

#[allow(clippy::too_many_lines)]
pub async fn claim_pool(
    fleet: &Arc<Fleet>,
    request: Request<Incoming>,
    name: &str,
) -> ApiResult<Response<Body>> {
    check_pool_name(name).map_err(ApiError::bad_request)?;
    let body: ClaimPoolRequest = read_json(request.into_body()).await?;
    check_label_keys(&body.labels).map_err(ApiError::bad_request)?;
    if body.max_lifetime_seconds == Some(0) {
        return Err(ApiError::bad_request(
            "maxLifetimeSeconds must be at least 1",
        ));
    }
    if body.lease_seconds == Some(0) {
        return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
    }
    if body.wait_ms > MAX_WAIT_MS {
        return Err(ApiError::bad_request(format!(
            "waitMs is at most {MAX_WAIT_MS}"
        )));
    }

    let desired = {
        let store = fleet
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .entries
            .get(name)
            .map(|entry| (entry.revision, entry.deleted))
    };
    if matches!(desired, Some((_, true))) {
        return Err(ApiError::Reasoned {
            status: 404,
            reason: "pool_not_found",
            message: format!("pool {name} not found"),
        });
    }
    let expected_revision = desired.map(|(rev, _)| rev);

    let mut pool_hosts = cached_or_probed_active_pool_hosts(fleet, name, expected_revision).await;
    if pool_hosts.is_empty() {
        if expected_revision.is_some() {
            return Err(ApiError::Status(
                503,
                format!(
                    "no active host in this fleet currently holds the latest revision of pool {name}"
                ),
            ));
        }
        return Err(ApiError::Reasoned {
            status: 404,
            reason: "pool_not_found",
            message: format!("pool {name} not found"),
        });
    }

    let claim_path = format!("/v1/pools/{name}/claim");
    let claim_value =
        serde_json::to_value(&body).map_err(|e| ApiError::Status(500, e.to_string()))?;
    let mut warm_only = claim_value.clone();
    warm_only["fallbackCreate"] = false.into();
    warm_only["waitMs"] = 0.into();

    let mut ready_hosts: Vec<&(Arc<Host>, u64, u64)> = pool_hosts
        .iter()
        .filter(|(_, ready, _)| *ready > 0)
        .collect();
    ready_hosts.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.record.host_id.cmp(&b.0.record.host_id))
    });
    for (host, _, _) in ready_hosts {
        match call_host_watched(
            host,
            fleet.unhealthy_after,
            Method::POST,
            &claim_path,
            Some(&warm_only),
        )
        .await
        {
            Ok((200, mut reply)) => {
                host.note_pool_claimed(name);
                route::tag(&host.record.host_id, &mut reply, "id");
                return Ok(json_response(200, reply));
            }
            Err(failure) if failure.reached => {
                return Ok(may_exist_response(&failure.error));
            }
            _ => {}
        }
    }

    if !body.fallback_create {
        if body.wait_ms > 0 {
            pool_hosts.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| b.0.free_slots().cmp(&a.0.free_slots()))
            });
            let host = &pool_hosts[0].0;
            match call_host_watched(
                host,
                fleet.unhealthy_after,
                Method::POST,
                &claim_path,
                Some(&claim_value),
            )
            .await
            {
                Ok((200, mut reply)) => {
                    host.note_pool_claimed(name);
                    route::tag(&host.record.host_id, &mut reply, "id");
                    return Ok(json_response(200, reply));
                }
                Err(failure) if failure.reached => {
                    return Ok(may_exist_response(&failure.error));
                }
                _ => {}
            }
        }
        return Err(ApiError::Coded {
            status: 409,
            code: "pool_empty",
            message: format!("pool {name} has no ready warm sandboxes"),
        });
    }

    claim_fallback(fleet, &pool_hosts, &claim_path, &claim_value).await
}

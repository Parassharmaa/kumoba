use super::{Fleet, health::Host, health::State, place, route};
use crate::{
    http::{Body, json_response, read_json},
    model::{
        ClaimPoolRequest, CreatePoolRequest, MAX_POOL_WARM, MAX_WAIT_MS, check_label_keys,
        check_pool_name,
    },
    service::{ApiError, ApiResult},
};
use hyper::{Method, Request, Response, body::Incoming};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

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

fn distribute_warm(candidates: &[Arc<Host>], total: usize) -> Vec<usize> {
    let mut shares = vec![0usize; candidates.len()];
    if candidates.is_empty() || total == 0 {
        return shares;
    }
    let mut remaining: Vec<i64> = candidates
        .iter()
        .map(|host| host.free_slots().max(0))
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
    let candidates = place::candidates_with_routes(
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
    if let Some(obj) = base_value.as_object_mut() {
        obj.remove("placement");
    }

    let min_shares = distribute_warm(&candidates, body.min_warm);
    let extra_shares = distribute_warm(&candidates, max_warm.saturating_sub(body.min_warm));

    let mut tasks = tokio::task::JoinSet::new();
    for (idx, host) in candidates.iter().cloned().enumerate() {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let mut payload = base_value.clone();
        let h_min = min_shares[idx];
        let h_max = h_min + extra_shares[idx];
        payload["minWarm"] = h_min.into();
        payload["maxWarm"] = h_max.into();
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
            (host.record.host_id.clone(), result)
        });
    }

    let mut entries = Vec::new();
    let mut last_error: Option<ApiError> = None;
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, result)) = joined else {
            continue;
        };
        match result {
            Ok((200, status)) => entries.push((host_id, status)),
            Ok((status, reply)) => {
                last_error = Some(ApiError::Status(
                    status,
                    reply["message"]
                        .as_str()
                        .unwrap_or("host refused pool creation")
                        .to_string(),
                ));
            }
            Err(error) => last_error = Some(error),
        }
    }
    if entries.is_empty() {
        return Err(last_error.unwrap_or_else(|| {
            ApiError::Status(503, "no host accepted the pool configuration".into())
        }));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(json_response(200, aggregate_pool(entries)))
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
    let mut grouped: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, Ok((200, reply)))) = joined else {
            continue;
        };
        for pool in reply["pools"].as_array().cloned().unwrap_or_default() {
            if let Some(name) = pool["name"].as_str() {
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

pub async fn delete_pool(fleet: &Arc<Fleet>, name: &str) -> ApiResult<Response<Body>> {
    check_pool_name(name).map_err(ApiError::bad_request)?;
    let path = format!("/v1/pools/{name}");
    let hosts = reachable_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = path.clone();
        tasks.spawn(
            async move { call_host(&host, after, timeout, Method::DELETE, &path, None).await },
        );
    }
    let mut found = false;
    let mut removed_warm = 0u64;
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Ok((200, reply))) = joined {
            found = true;
            removed_warm += reply["removedWarm"].as_u64().unwrap_or(0);
        }
    }
    if !found {
        return Err(ApiError::Reasoned {
            status: 404,
            reason: "pool_not_found",
            message: format!("pool {name} not found"),
        });
    }
    Ok(json_response(
        200,
        json!({"deleted": true, "name": name, "removedWarm": removed_warm}),
    ))
}

async fn probe_pool_hosts(fleet: &Fleet, name: &str) -> Vec<(Arc<Host>, u64, u64)> {
    let get_path = format!("/v1/pools/{name}");
    let hosts = reachable_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = get_path.clone();
        tasks.spawn(async move {
            let result = call_host(&host, after, timeout, Method::GET, &path, None).await;
            (host, result)
        });
    }
    let mut pool_hosts: Vec<(Arc<Host>, u64, u64)> = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((host, Ok((200, status)))) = joined {
            let ready = status["ready"].as_u64().unwrap_or(0);
            let warming = status["warming"].as_u64().unwrap_or(0);
            pool_hosts.push((host, ready, warming));
        }
    }
    pool_hosts
}

async fn claim_fallback(
    fleet: &Fleet,
    pool_hosts: &[(Arc<Host>, u64, u64)],
    claim_path: &str,
    claim_value: &Value,
    wait_ms: u64,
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
    let timeout = fleet
        .read_timeout
        .max(std::time::Duration::from_millis(wait_ms + 30_000));
    let mut last_error: Option<ApiError> = None;
    for host in active_hosts {
        match call_host(
            host,
            fleet.unhealthy_after,
            timeout,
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
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        ApiError::Status(
            503,
            "no active host in this fleet could claim from the pool".into(),
        )
    }))
}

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
    let mut pool_hosts = probe_pool_hosts(fleet, name).await;
    if pool_hosts.is_empty() {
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
        if let Ok((200, mut reply)) = call_host(
            host,
            fleet.unhealthy_after,
            fleet.read_timeout,
            Method::POST,
            &claim_path,
            Some(&warm_only),
        )
        .await
        {
            route::tag(&host.record.host_id, &mut reply, "id");
            return Ok(json_response(200, reply));
        }
    }

    if !body.fallback_create {
        if body.wait_ms > 0 {
            pool_hosts.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| b.0.free_slots().cmp(&a.0.free_slots()))
            });
            let host = &pool_hosts[0].0;
            let timeout = fleet
                .read_timeout
                .max(std::time::Duration::from_millis(body.wait_ms + 5_000));
            if let Ok((200, mut reply)) = call_host(
                host,
                fleet.unhealthy_after,
                timeout,
                Method::POST,
                &claim_path,
                Some(&claim_value),
            )
            .await
            {
                route::tag(&host.record.host_id, &mut reply, "id");
                return Ok(json_response(200, reply));
            }
        }
        return Err(ApiError::Coded {
            status: 409,
            code: "pool_empty",
            message: format!("pool {name} has no ready warm sandboxes"),
        });
    }

    claim_fallback(fleet, &pool_hosts, &claim_path, &claim_value, body.wait_ms).await
}

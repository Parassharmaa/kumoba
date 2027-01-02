use super::{Fleet, health::Host, place, route};
use crate::{
    http::{Body, json_response, optional_param, query, read_json},
    model::{
        BatchAction, BatchCreateItem, BatchFailure, BatchRequest, DEFAULT_MEMORY_MIB, LeaseFailure,
        MAX_BATCH_SIZE, MAX_RENEW_LEASES, MAX_WAIT_MS, RenewLeasesRequest, RenewedLease,
        check_label_keys,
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

async fn send_json(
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

struct MutationError {
    reached: bool,
    error: ApiError,
}

async fn send_mutation_json(
    host: &Host,
    after: u32,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, Value), MutationError> {
    let upstream = match host.upstream(after) {
        Ok(upstream) => upstream,
        Err(error) => {
            return Err(MutationError {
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
            return Err(MutationError {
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
            return Err(MutationError {
                reached: failure.reached,
                error: failure.error,
            });
        }
        Err(error) => {
            return Err(MutationError {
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
            return Err(MutationError {
                reached: true,
                error,
            });
        }
    };
    let value = serde_json::from_slice(&bytes).map_err(|_| MutationError {
        reached: true,
        error: super::upstream::unavailable(
            &host.record.host_id,
            &format!("sent an unreadable reply (HTTP {status})"),
        ),
    })?;
    Ok((status, value))
}

fn outcome_unknown_failure(
    index: Option<usize>,
    id: Option<String>,
    host_id: &str,
    error: &ApiError,
) -> BatchFailure {
    BatchFailure {
        index,
        id,
        status: 503,
        error: "outcome_unknown".into(),
        message: format!(
            "{error}; the request reached host {host_id} so the sandbox operation may have completed"
        ),
        may_exist: true,
    }
}

pub async fn renew_leases(
    fleet: &Arc<Fleet>,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let body: RenewLeasesRequest = read_json(request.into_body()).await?;
    if body.ids.is_empty() || body.ids.len() > MAX_RENEW_LEASES {
        return Err(ApiError::bad_request(format!(
            "ids must contain 1 to {MAX_RENEW_LEASES} sandbox ids"
        )));
    }
    if body.lease_seconds == Some(0) {
        return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
    }

    let mut by_host: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut failed = Vec::new();
    for id in body.ids {
        let Some((host_id, local_id)) = route::split(&id) else {
            failed.push(LeaseFailure {
                id: id.clone(),
                status: 404,
                error: "not_found".into(),
                message: format!("sandbox {id} not found"),
            });
            continue;
        };
        if fleet.registry.host(host_id).is_none() {
            failed.push(LeaseFailure {
                id: id.clone(),
                status: 404,
                error: "not_found".into(),
                message: format!("sandbox {id} not found: no host {host_id} in this fleet"),
            });
            continue;
        }
        by_host
            .entry(host_id.to_string())
            .or_default()
            .push(local_id.to_string());
    }

    let mut tasks = tokio::task::JoinSet::new();
    for (host_id, local_ids) in by_host {
        let Some(host) = fleet.registry.host(&host_id) else {
            continue;
        };
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let lease_seconds = body.lease_seconds;
        tasks.spawn(async move {
            let mut payload = json!({"ids": local_ids});
            if let Some(seconds) = lease_seconds {
                payload["leaseSeconds"] = seconds.into();
            }
            let result = send_json(
                &host,
                after,
                timeout,
                Method::POST,
                "/v1/sandboxes/renew-leases",
                Some(&payload),
            )
            .await;
            (host_id, local_ids, result)
        });
    }

    let renewed = collect_renew_results(tasks, &mut failed).await;
    Ok(json_response(
        200,
        json!({"renewed": renewed, "failed": failed}),
    ))
}

type HostJsonReply = ApiResult<(u16, Value)>;
type HostMutationReply = Result<(u16, Value), MutationError>;
type RenewTask = (String, Vec<String>, HostJsonReply);
type ExistingTask = (String, Vec<(usize, String)>, HostMutationReply);

async fn collect_renew_results(
    mut tasks: tokio::task::JoinSet<RenewTask>,
    failed: &mut Vec<LeaseFailure>,
) -> Vec<RenewedLease> {
    let mut renewed: Vec<RenewedLease> = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, local_ids, result)) = joined else {
            continue;
        };
        match result {
            Ok((200, reply)) => {
                for item in reply["renewed"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(exp)) =
                        (item["id"].as_str(), item["leaseExpiresAtMs"].as_u64())
                    {
                        renewed.push(RenewedLease {
                            id: route::join(&host_id, id),
                            lease_expires_at_ms: exp,
                        });
                    }
                }
                for item in reply["failed"].as_array().into_iter().flatten() {
                    if let Some(id) = item["id"].as_str() {
                        failed.push(LeaseFailure {
                            id: route::join(&host_id, id),
                            status: u16::try_from(item["status"].as_u64().unwrap_or(500))
                                .unwrap_or(500),
                            error: item["error"].as_str().unwrap_or("internal").to_string(),
                            message: item["message"]
                                .as_str()
                                .unwrap_or("lease renewal failed")
                                .to_string(),
                        });
                    }
                }
            }
            Ok((status, reply)) => {
                let code = reply["error"].as_str().unwrap_or("unavailable").to_string();
                let message = reply["message"]
                    .as_str()
                    .unwrap_or("the host refused the lease renewal")
                    .to_string();
                for local_id in local_ids {
                    failed.push(LeaseFailure {
                        id: route::join(&host_id, &local_id),
                        status,
                        error: code.clone(),
                        message: message.clone(),
                    });
                }
            }
            Err(error) => {
                for local_id in local_ids {
                    failed.push(LeaseFailure {
                        id: route::join(&host_id, &local_id),
                        status: error.status(),
                        error: error.code().to_string(),
                        message: error.to_string(),
                    });
                }
            }
        }
    }
    renewed
}

pub async fn bulk_delete(
    fleet: &Arc<Fleet>,
    request: &Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let filter = crate::model::label_filter(
        params
            .iter()
            .filter(|(key, _)| key == "label")
            .map(|(_, value)| value.as_str()),
    )
    .map_err(ApiError::bad_request)?;
    if filter.is_empty() {
        return Err(ApiError::bad_request(
            "at least one label filter is required for bulk delete",
        ));
    }
    let dry_run = match optional_param(&params, "dryRun").as_deref() {
        None | Some("false" | "0") => false,
        Some("true" | "1") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "invalid dryRun {other:?}: expected true or false"
            )));
        }
    };
    let path = format!(
        "/v1/sandboxes?{}",
        request.uri().query().unwrap_or_default()
    );
    let hosts = fleet.registry.hosts().to_vec();
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let path = path.clone();
        tasks.spawn(async move {
            let result = send_mutation_json(&host, after, Method::DELETE, &path, None).await;
            (host.record.host_id.clone(), result)
        });
    }
    let mut deleted = Vec::new();
    let mut failed: Vec<BatchFailure> = Vec::new();
    let mut unavailable = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, result)) = joined else {
            continue;
        };
        match result {
            Ok((200, reply)) => {
                for id in reply["deleted"].as_array().into_iter().flatten() {
                    if let Some(id) = id.as_str() {
                        deleted.push(route::join(&host_id, id));
                    }
                }
                for item in reply["failed"].as_array().into_iter().flatten() {
                    let id = item["id"].as_str().map(|id| route::join(&host_id, id));
                    failed.push(BatchFailure {
                        index: None,
                        id,
                        status: u16::try_from(item["status"].as_u64().unwrap_or(500))
                            .unwrap_or(500),
                        error: item["error"].as_str().unwrap_or("internal").to_string(),
                        message: item["message"]
                            .as_str()
                            .unwrap_or("delete failed")
                            .to_string(),
                        may_exist: item["mayExist"].as_bool().unwrap_or(false),
                    });
                }
            }
            _ => unavailable.push(host_id),
        }
    }
    deleted.sort();
    failed.sort_by(|a, b| a.id.cmp(&b.id));
    unavailable.sort();
    let mut reply = json!({
        "deleted": deleted,
        "failed": failed,
        "dryRun": dry_run,
    });
    if !unavailable.is_empty() {
        reply["unavailableHosts"] = unavailable.into();
    }
    Ok(json_response(200, reply))
}

fn parse_placement_map(
    map: &serde_json::Map<String, Value>,
) -> ApiResult<BTreeMap<String, String>> {
    if map.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_value(Value::Object(map.clone())).map_err(|_| {
        ApiError::bad_request(
            "placement must be an object of string labels, such as {\"zone\": \"a\"}",
        )
    })
}

fn host_weight(host: &Host, image: &str, memory_mib: u64, start: bool) -> i64 {
    if !start {
        return 1;
    }
    let macos = host.image_kind(image).as_deref() == Some("macos");
    let requested = i64::try_from(memory_mib).unwrap_or(i64::MAX).max(1);
    if macos {
        host.free_slots().min(host.free_macos_slots()).max(0)
    } else {
        host.free_memory_mib()
            .map_or_else(
                || host.free_slots(),
                |memory| host.free_slots().min(memory.div_euclid(requested)),
            )
            .max(0)
    }
}

pub async fn batch(fleet: &Arc<Fleet>, request: Request<Incoming>) -> ApiResult<Response<Body>> {
    let body: BatchRequest = read_json(request.into_body()).await?;
    if body.action == BatchAction::Create {
        return batch_create(fleet, body).await;
    }
    batch_existing(fleet, body).await
}

fn validate_batch_create(body: &BatchRequest) -> ApiResult<usize> {
    if !body.ids.is_empty() {
        return Err(ApiError::bad_request(
            "ids cannot be used with action create",
        ));
    }
    if body.if_idle_for_ms.is_some() {
        return Err(ApiError::bad_request(
            "ifIdleForMs is only supported with stop or hibernate",
        ));
    }
    if body.wait_ms > 0 && !body.start {
        return Err(ApiError::bad_request("waitMs needs start"));
    }
    if body.wait_ms > MAX_WAIT_MS {
        return Err(ApiError::bad_request(format!(
            "waitMs is at most {MAX_WAIT_MS}"
        )));
    }
    let count = match (body.count, body.items.len()) {
        (Some(count), 0) => count,
        (None, 0) => {
            return Err(ApiError::bad_request(
                "batch create requires count (1 to 256) or non-empty items",
            ));
        }
        (None, len) => len,
        (Some(count), len) if count == len => count,
        (Some(count), len) => {
            return Err(ApiError::bad_request(format!(
                "count ({count}) must match items length ({len}) when both are provided"
            )));
        }
    };
    if count == 0 || count > MAX_BATCH_SIZE {
        return Err(ApiError::bad_request(format!(
            "count must be between 1 and {MAX_BATCH_SIZE}"
        )));
    }
    check_label_keys(&body.labels).map_err(ApiError::bad_request)?;
    if body.max_lifetime_seconds == Some(0) {
        return Err(ApiError::bad_request(
            "maxLifetimeSeconds must be at least 1",
        ));
    }
    if body.lease_seconds == Some(0) {
        return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
    }
    Ok(count)
}

struct PendingCreateItem {
    index: usize,
    item: BatchCreateItem,
    placement: BTreeMap<String, String>,
    excluded_hosts: HashSet<String>,
    last_failure: Option<BatchFailure>,
}

fn is_retryable_create_failure(status: u16, code: &str) -> bool {
    status == 429 || status == 507 || (status == 409 && code == "draining")
}

fn assign_pending_items(
    candidates: &[Arc<Host>],
    pending: Vec<PendingCreateItem>,
    image: &str,
    memory_mib: u64,
    start: bool,
) -> (BTreeMap<String, Vec<PendingCreateItem>>, Vec<BatchFailure>) {
    let mut remaining: BTreeMap<String, i64> = candidates
        .iter()
        .map(|host| {
            (
                host.record.host_id.clone(),
                host_weight(host, image, memory_mib, start),
            )
        })
        .collect();
    let mut assigned_count: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_host: BTreeMap<String, Vec<PendingCreateItem>> = BTreeMap::new();
    let mut failed: Vec<BatchFailure> = Vec::new();
    for entry in pending {
        let eligible: Vec<&Arc<Host>> = candidates
            .iter()
            .filter(|host| {
                !entry.excluded_hosts.contains(&host.record.host_id) && {
                    let labels = host.labels();
                    entry
                        .placement
                        .iter()
                        .all(|(k, v)| labels.get(k) == Some(v))
                }
            })
            .collect();
        if eligible.is_empty() {
            if let Some(failure) = entry.last_failure {
                failed.push(failure);
            } else {
                failed.push(BatchFailure {
                    index: Some(entry.index),
                    id: None,
                    status: 409,
                    error: "conflict".into(),
                    message: format!(
                        "no available host matches item placement {:?}",
                        entry.placement
                    ),
                    may_exist: false,
                });
            }
            continue;
        }
        let chosen = eligible
            .iter()
            .max_by(|left, right| {
                let left_id = &left.record.host_id;
                let right_id = &right.record.host_id;
                let left_rem = remaining.get(left_id).copied().unwrap_or(0);
                let right_rem = remaining.get(right_id).copied().unwrap_or(0);
                let left_used = assigned_count.get(left_id).copied().unwrap_or(0);
                let right_used = assigned_count.get(right_id).copied().unwrap_or(0);
                left_rem
                    .cmp(&right_rem)
                    .then_with(|| right_used.cmp(&left_used))
                    .then_with(|| right_id.cmp(left_id))
            })
            .expect("eligible is non-empty");
        let host_id = chosen.record.host_id.clone();
        if start && let Some(slot) = remaining.get_mut(&host_id) {
            *slot -= 1;
        }
        *assigned_count.entry(host_id.clone()).or_default() += 1;
        per_host.entry(host_id).or_default().push(entry);
    }
    (per_host, failed)
}

#[allow(clippy::too_many_lines)]
async fn batch_create(fleet: &Arc<Fleet>, body: BatchRequest) -> ApiResult<Response<Body>> {
    let count = validate_batch_create(&body)?;
    let image = body.image.clone().unwrap_or_else(|| "default".into());
    let memory_mib = u64::from(body.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB));
    let auto_hibernate = body.auto_hibernate_minutes.unwrap_or(0) > 0;
    let body_value =
        serde_json::to_value(&body).map_err(|e| ApiError::Status(500, e.to_string()))?;
    let required_routes = place::parse_required_proxy_routes(&body_value)?;
    let shared_placement = parse_placement_map(&body.placement)?;

    let all_hosts = fleet.registry.hosts();
    let candidates = place::candidates_with_routes(
        &all_hosts,
        fleet.unhealthy_after,
        &image,
        &shared_placement,
        memory_mib,
        auto_hibernate,
        &required_routes,
    )
    .map_err(place::Refusal::error)?;
    if candidates.is_empty() {
        return Err(ApiError::Status(
            429,
            "every host in this fleet that could take the sandbox is at its running limit".into(),
        ));
    }

    let mut items_iter = body.items.into_iter();
    let mut pending = Vec::with_capacity(count);
    for index in 0..count {
        let mut item = items_iter.next().unwrap_or_default();
        check_label_keys(&item.labels).map_err(ApiError::bad_request)?;
        if item.max_lifetime_seconds == Some(0) {
            return Err(ApiError::bad_request(
                "maxLifetimeSeconds must be at least 1",
            ));
        }
        if item.lease_seconds == Some(0) {
            return Err(ApiError::bad_request("leaseSeconds must be at least 1"));
        }
        let item_placement = parse_placement_map(&item.placement)?;
        item.placement.clear();
        pending.push(PendingCreateItem {
            index,
            item,
            placement: item_placement,
            excluded_hosts: HashSet::new(),
            last_failure: None,
        });
    }

    let mut base_payload = body_value;
    if let Some(obj) = base_payload.as_object_mut() {
        obj.remove("placement");
        obj.remove("count");
        obj.remove("items");
    }

    let mut succeeded_pairs: Vec<(usize, Value, Value)> = Vec::new();
    let mut failed: Vec<BatchFailure> = Vec::new();

    while !pending.is_empty() {
        let (per_host, unplaceable) =
            assign_pending_items(&candidates, pending, &image, memory_mib, body.start);
        failed.extend(unplaceable);
        if per_host.is_empty() {
            break;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for (host_id, entries) in per_host {
            let Some(host) = fleet.registry.host(&host_id) else {
                for entry in entries {
                    failed.push(BatchFailure {
                        index: Some(entry.index),
                        id: None,
                        status: 503,
                        error: "host_unavailable".into(),
                        message: format!("host {host_id} is no longer in this fleet"),
                        may_exist: false,
                    });
                }
                continue;
            };
            let after = fleet.unhealthy_after;
            let mut payload = base_payload.clone();
            let host_items: Vec<BatchCreateItem> =
                entries.iter().map(|entry| entry.item.clone()).collect();
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("count".into(), host_items.len().into());
                obj.insert(
                    "items".into(),
                    serde_json::to_value(&host_items).expect("batch items serialize"),
                );
            }
            let start = body.start;
            tasks.spawn(async move {
                let result = send_mutation_json(
                    &host,
                    after,
                    Method::POST,
                    "/v1/sandboxes/batch",
                    Some(&payload),
                )
                .await;
                if start && let Ok((200, ref reply)) = result {
                    let created = reply["succeeded"].as_array().map_or(0, Vec::len);
                    for _ in 0..created {
                        host.note_placed();
                    }
                }
                (host_id, entries, result)
            });
        }

        let mut next_pending = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            let Ok((host_id, entries, result)) = joined else {
                continue;
            };
            match result {
                Ok((200, reply)) => {
                    let mut entry_slots: Vec<Option<PendingCreateItem>> =
                        entries.into_iter().map(Some).collect();
                    for item in reply["succeeded"].as_array().cloned().unwrap_or_default() {
                        let local_idx = item["index"]
                            .as_u64()
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(0);
                        let orig_idx = entry_slots
                            .get_mut(local_idx)
                            .and_then(Option::take)
                            .map_or(local_idx, |entry| entry.index);
                        let mut out = item;
                        out["index"] = orig_idx.into();
                        route::tag(&host_id, &mut out, "id");
                        if let Some(sandbox) = out.get_mut("sandbox") {
                            route::tag(&host_id, sandbox, "id");
                            let summary = sandbox.clone();
                            succeeded_pairs.push((orig_idx, summary, out));
                        }
                    }
                    for item in reply["failed"].as_array().into_iter().flatten() {
                        let local_idx = item["index"]
                            .as_u64()
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(0);
                        let status =
                            u16::try_from(item["status"].as_u64().unwrap_or(500)).unwrap_or(500);
                        let code = item["error"].as_str().unwrap_or("internal").to_string();
                        let message = item["message"]
                            .as_str()
                            .unwrap_or("batch create failed")
                            .to_string();
                        if let Some(mut entry) =
                            entry_slots.get_mut(local_idx).and_then(Option::take)
                        {
                            let failure = BatchFailure {
                                index: Some(entry.index),
                                id: None,
                                status,
                                error: code.clone(),
                                message,
                                may_exist: item["mayExist"].as_bool().unwrap_or(false),
                            };
                            if is_retryable_create_failure(status, &code) {
                                entry.excluded_hosts.insert(host_id.clone());
                                entry.last_failure = Some(failure);
                                next_pending.push(entry);
                            } else {
                                failed.push(failure);
                            }
                        }
                    }
                }
                Ok((status, reply)) => {
                    let code = reply["error"].as_str().unwrap_or("unavailable").to_string();
                    let message = reply["message"]
                        .as_str()
                        .unwrap_or("host refused batch create")
                        .to_string();
                    for mut entry in entries {
                        let failure = BatchFailure {
                            index: Some(entry.index),
                            id: None,
                            status,
                            error: code.clone(),
                            message: message.clone(),
                            may_exist: false,
                        };
                        if is_retryable_create_failure(status, &code) {
                            entry.excluded_hosts.insert(host_id.clone());
                            entry.last_failure = Some(failure);
                            next_pending.push(entry);
                        } else {
                            failed.push(failure);
                        }
                    }
                }
                Err(error) => {
                    for mut entry in entries {
                        if error.reached {
                            failed.push(outcome_unknown_failure(
                                Some(entry.index),
                                None,
                                &host_id,
                                &error.error,
                            ));
                        } else {
                            entry.excluded_hosts.insert(host_id.clone());
                            entry.last_failure = Some(BatchFailure {
                                index: Some(entry.index),
                                id: None,
                                status: error.error.status(),
                                error: error.error.code().to_string(),
                                message: error.error.to_string(),
                                may_exist: false,
                            });
                            next_pending.push(entry);
                        }
                    }
                }
            }
        }
        pending = next_pending;
    }

    succeeded_pairs.sort_by_key(|(idx, _, _)| *idx);
    failed.sort_by_key(|item| item.index.unwrap_or(usize::MAX));
    let mut sandboxes = Vec::with_capacity(succeeded_pairs.len());
    let mut succeeded = Vec::with_capacity(succeeded_pairs.len());
    for (_, summary, entry) in succeeded_pairs {
        sandboxes.push(summary);
        succeeded.push(entry);
    }
    let mut reply = json!({
        "action": "create",
        "succeeded": succeeded,
        "failed": failed,
    });
    if !sandboxes.is_empty() {
        reply["sandboxes"] = sandboxes.into();
    }
    Ok(json_response(200, reply))
}

#[allow(clippy::too_many_lines)]
async fn collect_batch_existing_results(
    action: BatchAction,
    mut tasks: tokio::task::JoinSet<ExistingTask>,
    mut failed: Vec<BatchFailure>,
) -> Response<Body> {
    let mut succeeded_pairs: Vec<(usize, Option<Value>, Value)> = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, indices, result)) = joined else {
            continue;
        };
        match result {
            Ok((200, reply)) => {
                for item in reply["succeeded"].as_array().cloned().unwrap_or_default() {
                    let local_idx = item["index"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(0);
                    let orig_idx = indices.get(local_idx).map_or(local_idx, |(idx, _)| *idx);
                    let mut entry = item;
                    entry["index"] = orig_idx.into();
                    route::tag(&host_id, &mut entry, "id");
                    let summary = entry.get_mut("sandbox").map(|sandbox| {
                        route::tag(&host_id, sandbox, "id");
                        sandbox.clone()
                    });
                    succeeded_pairs.push((orig_idx, summary, entry));
                }
                for item in reply["failed"].as_array().into_iter().flatten() {
                    let local_idx = item["index"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(0);
                    let orig_idx = indices.get(local_idx).map_or(local_idx, |(idx, _)| *idx);
                    let id = item["id"].as_str().map(|id| route::join(&host_id, id));
                    failed.push(BatchFailure {
                        index: Some(orig_idx),
                        id,
                        status: u16::try_from(item["status"].as_u64().unwrap_or(500))
                            .unwrap_or(500),
                        error: item["error"].as_str().unwrap_or("internal").to_string(),
                        message: item["message"]
                            .as_str()
                            .unwrap_or("batch action failed")
                            .to_string(),
                        may_exist: item["mayExist"].as_bool().unwrap_or(false),
                    });
                }
            }
            Ok((status, reply)) => {
                let code = reply["error"].as_str().unwrap_or("unavailable").to_string();
                let message = reply["message"]
                    .as_str()
                    .unwrap_or("host refused batch action")
                    .to_string();
                for (orig_idx, local_id) in indices {
                    failed.push(BatchFailure {
                        index: Some(orig_idx),
                        id: Some(route::join(&host_id, &local_id)),
                        status,
                        error: code.clone(),
                        message: message.clone(),
                        may_exist: false,
                    });
                }
            }
            Err(error) => {
                for (orig_idx, local_id) in indices {
                    let tagged_id = Some(route::join(&host_id, &local_id));
                    if error.reached {
                        failed.push(outcome_unknown_failure(
                            Some(orig_idx),
                            tagged_id,
                            &host_id,
                            &error.error,
                        ));
                    } else {
                        failed.push(BatchFailure {
                            index: Some(orig_idx),
                            id: tagged_id,
                            status: error.error.status(),
                            error: error.error.code().to_string(),
                            message: error.error.to_string(),
                            may_exist: false,
                        });
                    }
                }
            }
        }
    }
    succeeded_pairs.sort_by_key(|(idx, _, _)| *idx);
    failed.sort_by_key(|item| item.index.unwrap_or(usize::MAX));
    let mut sandboxes = Vec::new();
    let mut succeeded = Vec::with_capacity(succeeded_pairs.len());
    for (_, summary, entry) in succeeded_pairs {
        if let Some(summary) = summary {
            sandboxes.push(summary);
        }
        succeeded.push(entry);
    }
    let mut reply = json!({
        "action": action,
        "succeeded": succeeded,
        "failed": failed,
    });
    if !sandboxes.is_empty() {
        reply["sandboxes"] = sandboxes.into();
    }
    json_response(200, reply)
}

async fn batch_existing(fleet: &Arc<Fleet>, body: BatchRequest) -> ApiResult<Response<Body>> {
    if body.count.is_some() || !body.items.is_empty() {
        return Err(ApiError::bad_request(
            "count and items are only used with action create",
        ));
    }
    if body.if_idle_for_ms.is_some()
        && !matches!(body.action, BatchAction::Stop | BatchAction::Hibernate)
    {
        return Err(ApiError::bad_request(
            "ifIdleForMs is only supported with stop or hibernate",
        ));
    }
    if body.ids.is_empty() || body.ids.len() > MAX_BATCH_SIZE {
        return Err(ApiError::bad_request(format!(
            "ids must contain 1 to {MAX_BATCH_SIZE} sandbox ids"
        )));
    }

    let mut per_host: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut failed: Vec<BatchFailure> = Vec::new();
    for (index, id) in body.ids.into_iter().enumerate() {
        let Some((host_id, local_id)) = route::split(&id) else {
            failed.push(BatchFailure {
                index: Some(index),
                id: Some(id.clone()),
                status: 404,
                error: "not_found".into(),
                message: format!("sandbox {id} not found"),
                may_exist: false,
            });
            continue;
        };
        if fleet.registry.host(host_id).is_none() {
            failed.push(BatchFailure {
                index: Some(index),
                id: Some(id.clone()),
                status: 404,
                error: "not_found".into(),
                message: format!("sandbox {id} not found: no host {host_id} in this fleet"),
                may_exist: false,
            });
            continue;
        }
        per_host
            .entry(host_id.to_string())
            .or_default()
            .push((index, local_id.to_string()));
    }

    let action = body.action;
    let idle_ms = body.if_idle_for_ms;
    let mut tasks = tokio::task::JoinSet::new();
    for (host_id, entries) in per_host {
        let Some(host) = fleet.registry.host(&host_id) else {
            continue;
        };
        let after = fleet.unhealthy_after;
        let local_ids: Vec<String> = entries.iter().map(|(_, id)| id.clone()).collect();
        tasks.spawn(async move {
            let mut payload = json!({
                "action": action,
                "ids": local_ids,
            });
            if let Some(ms) = idle_ms {
                payload["ifIdleForMs"] = ms.into();
            }
            let result = send_mutation_json(
                &host,
                after,
                Method::POST,
                "/v1/sandboxes/batch",
                Some(&payload),
            )
            .await;
            (host_id, entries, result)
        });
    }
    Ok(collect_batch_existing_results(action, tasks, failed).await)
}

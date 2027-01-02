use super::{
    Fleet,
    health::{Host, State},
    place, route, transfer, upstream,
};
use crate::{
    http::{
        Body, CHECKPOINT_ARCHIVE_TYPE, Listener, json_response, optional_param, query, read_json,
        transfer::TOKEN as TRANSFER_TOKEN,
    },
    service::{ApiError, ApiResult},
};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{
    Method, Request, Response,
    body::{Frame, Incoming},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const ARCHIVE_MAGIC: &[u8; 16] = b"kumoba-ckpt\0\x01\0\0\0";
const MAX_ARCHIVE_HEADER: usize = 256 * 1024;

fn checkpoint_not_found(id: &str) -> ApiError {
    ApiError::Reasoned {
        status: 404,
        reason: "checkpoint_not_found",
        message: format!("checkpoint {id} not found"),
    }
}

fn ambiguous_checkpoint_name(name: &str, ids: &[String]) -> ApiError {
    ApiError::Reasoned {
        status: 409,
        reason: "ambiguous_checkpoint_name",
        message: format!(
            "checkpoint name {name:?} matches multiple checkpoints across hosts ({}); specify a checkpoint ID",
            ids.join(", ")
        ),
    }
}

fn checkpoint_name_exists(name: &str, host_id: &str, existing_id: &str) -> ApiError {
    ApiError::Reasoned {
        status: 409,
        reason: "checkpoint_name_exists",
        message: format!(
            "checkpoint name {name:?} is already used by checkpoint {existing_id} on host {host_id}"
        ),
    }
}

fn healthy_hosts(fleet: &Fleet) -> Vec<Arc<Host>> {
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

fn hosts_carrying_id(fleet: &Fleet, uuid: &str) -> Vec<Arc<Host>> {
    healthy_hosts(fleet)
        .into_iter()
        .filter(|host| {
            host.checkpoints()
                .iter()
                .any(|ckpt| ckpt["id"].as_str() == Some(uuid))
        })
        .collect()
}

async fn check_name_unique(fleet: &Fleet, name: &str, allowed_id: Option<&str>) -> ApiResult<()> {
    for host in healthy_hosts(fleet) {
        for ckpt in host.checkpoints() {
            if ckpt["name"].as_str() == Some(name)
                && let Some(id) = ckpt["id"].as_str()
                && allowed_id != Some(id)
            {
                return Err(checkpoint_name_exists(name, &host.record.host_id, id));
            }
        }
    }
    let hosts = healthy_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = format!("/v1/checkpoints/{name}");
        tasks.spawn(async move {
            let Ok(up) = host.upstream(after) else {
                return None;
            };
            let Ok((200, value)) = host
                .guard(after, up.json(Method::GET, &path, None, timeout))
                .await
            else {
                return None;
            };
            Some((host.record.host_id.clone(), value))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Some((host_id, value))) = joined
            && let Some(id) = value["id"].as_str()
            && allowed_id != Some(id)
        {
            return Err(checkpoint_name_exists(name, &host_id, id));
        }
    }
    Ok(())
}

/// Resolves a checkpoint ID or name across the fleet to one canonical UUID and the hosts known to
/// carry it. Refuses ambiguous names that map to different UUIDs across hosts with 409.
async fn resolve_canonical(fleet: &Fleet, id_or_name: &str) -> ApiResult<(String, Vec<Arc<Host>>)> {
    if id_or_name.parse::<kumoba::CheckpointId>().is_ok() {
        let mut carrying = hosts_carrying_id(fleet, id_or_name);
        if carrying.is_empty() {
            carrying = healthy_hosts(fleet);
        }
        return Ok((id_or_name.to_string(), carrying));
    }

    let mut by_id: BTreeMap<String, Vec<Arc<Host>>> = BTreeMap::new();
    let hosts = healthy_hosts(fleet);
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        let path = format!("/v1/checkpoints/{id_or_name}");
        tasks.spawn(async move {
            let Ok(up) = host.upstream(after) else {
                return None;
            };
            let Ok((200, value)) = host
                .guard(after, up.json(Method::GET, &path, None, timeout))
                .await
            else {
                return None;
            };
            let id = value["id"].as_str()?.to_string();
            Some((id, host))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Some((id, host))) = joined {
            by_id.entry(id).or_default().push(host);
        }
    }
    // Also merge cached host info in case a name existed on a host whose live GET timed out.
    for host in healthy_hosts(fleet) {
        if let Some(ckpt) = host.checkpoint(id_or_name)
            && let Some(id) = ckpt["id"].as_str()
        {
            let entry = by_id.entry(id.to_string()).or_default();
            if !entry
                .iter()
                .any(|existing| existing.record.host_id == host.record.host_id)
            {
                entry.push(host);
            }
        }
    }
    if by_id.is_empty() {
        return Err(checkpoint_not_found(id_or_name));
    }
    if by_id.len() > 1 {
        let ids: Vec<String> = by_id.keys().cloned().collect();
        return Err(ambiguous_checkpoint_name(id_or_name, &ids));
    }
    let (canonical_id, mut carrying) = by_id.into_iter().next().unwrap();
    carrying.sort_by(|a, b| a.record.host_id.cmp(&b.record.host_id));
    Ok((canonical_id, carrying))
}

pub async fn create(fleet: &Arc<Fleet>, request: Request<Incoming>) -> ApiResult<Response<Body>> {
    let mut body: Value = read_json(request.into_body()).await?;
    let sandbox_ref = body["sandboxId"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("missing sandboxId"))?
        .to_string();
    if let Some(name) = body["name"].as_str() {
        kumoba::validate_checkpoint_name(name)?;
        check_name_unique(fleet, name, None).await?;
    }
    let (host_id, sandbox_id) =
        route::split(&sandbox_ref).ok_or_else(|| ApiError::sandbox_not_found(&sandbox_ref))?;
    let host = fleet
        .registry
        .host(host_id)
        .ok_or_else(|| ApiError::sandbox_not_found(&sandbox_ref))?;
    if let Some(object) = body.as_object_mut() {
        object.insert("sandboxId".into(), Value::String(sandbox_id.to_string()));
    }
    let upstream = host.upstream(fleet.unhealthy_after)?;
    let forwarded = Request::post("/v1/checkpoints")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .map_err(|error| ApiError::Status(500, error.to_string()))?;
    let connected = std::sync::atomic::AtomicBool::new(false);
    let after = fleet.unhealthy_after;
    let sent = host
        .guard(after, async {
            Ok(upstream.send_watched(forwarded, &connected).await)
        })
        .await;
    let reached = connected.load(std::sync::atomic::Ordering::SeqCst);
    let response = match sent {
        Ok(Ok(response)) => response,
        Ok(Err(failure)) if failure.reached => return Ok(route::outcome_unknown(&failure.error)),
        Ok(Err(failure)) => return Err(failure.error),
        Err(error) if reached => return Ok(route::outcome_unknown(&error)),
        Err(error) => return Err(error),
    };
    let ok = response.status().is_success();
    let rewritten = route::rewrite_json(&host, after, response, |value| {
        route::tag(host_id, value, "sourceSandboxId");
        value["hosts"] = json!([host_id]);
    })
    .await;
    if ok {
        host.poll().await;
    }
    match rewritten {
        Err(error) => Ok(route::outcome_unknown(&error)),
        other => other,
    }
}

pub async fn list(fleet: &Arc<Fleet>) -> ApiResult<Response<Body>> {
    let hosts = fleet.registry.hosts().to_vec();
    let mut tasks = tokio::task::JoinSet::new();
    for host in hosts {
        let after = fleet.unhealthy_after;
        let timeout = fleet.read_timeout;
        tasks.spawn(async move {
            let answer = async {
                let upstream = host.upstream(after)?;
                let (status, value) = host
                    .guard(
                        after,
                        upstream.json(Method::GET, "/v1/checkpoints", None, timeout),
                    )
                    .await?;
                if status == 200 {
                    Ok(value)
                } else {
                    Err(ApiError::Status(
                        status,
                        "failed to list checkpoints".into(),
                    ))
                }
            }
            .await;
            (host.record.host_id.clone(), answer)
        });
    }
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    let mut unavailable = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((host_id, answer)) = joined else {
            continue;
        };
        match answer {
            Ok(page) => {
                for mut item in page["checkpoints"].as_array().cloned().unwrap_or_default() {
                    let Some(id) = item["id"].as_str().map(str::to_string) else {
                        continue;
                    };
                    if let Some(existing) = merged.get_mut(&id) {
                        let refs = existing["activeRefs"].as_u64().unwrap_or(0)
                            + item["activeRefs"].as_u64().unwrap_or(0);
                        let mmaps = existing["activeMmaps"].as_u64().unwrap_or(0)
                            + item["activeMmaps"].as_u64().unwrap_or(0);
                        existing["activeRefs"] = refs.into();
                        existing["activeMmaps"] = mmaps.into();
                        if let Some(hosts_arr) = existing["hosts"].as_array_mut() {
                            hosts_arr.push(Value::String(host_id.clone()));
                        }
                    } else {
                        route::tag(&host_id, &mut item, "sourceSandboxId");
                        item["hosts"] = json!([host_id]);
                        merged.insert(id, item);
                    }
                }
            }
            Err(_) => unavailable.push(host_id),
        }
    }
    let mut checkpoints: Vec<Value> = merged
        .into_values()
        .map(|mut item| {
            if let Some(hosts_arr) = item["hosts"].as_array_mut() {
                hosts_arr.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                hosts_arr.dedup();
            }
            item
        })
        .collect();
    checkpoints.sort_by(|left, right| {
        right["createdAtMs"]
            .as_u64()
            .cmp(&left["createdAtMs"].as_u64())
            .then_with(|| left["id"].as_str().cmp(&right["id"].as_str()))
    });
    let mut reply = json!({"checkpoints": checkpoints});
    if !unavailable.is_empty() {
        unavailable.sort();
        reply["unavailableHosts"] = unavailable.into();
    }
    Ok(json_response(200, reply))
}

pub async fn get(fleet: &Arc<Fleet>, id: &str) -> ApiResult<Response<Body>> {
    let (canonical_id, candidates) = resolve_canonical(fleet, id).await?;
    let path = format!("/v1/checkpoints/{canonical_id}");
    let mut found: Option<Value> = None;
    let mut carrying = Vec::new();
    let mut total_refs = 0u64;
    let mut total_mmaps = 0u64;
    for host in candidates {
        let Ok(upstream) = host.upstream(fleet.unhealthy_after) else {
            continue;
        };
        let Ok((200, mut value)) = host
            .guard(
                fleet.unhealthy_after,
                upstream.json(Method::GET, &path, None, fleet.read_timeout),
            )
            .await
        else {
            continue;
        };
        total_refs += value["activeRefs"].as_u64().unwrap_or(0);
        total_mmaps += value["activeMmaps"].as_u64().unwrap_or(0);
        carrying.push(host.record.host_id.clone());
        if found.is_none() {
            route::tag(&host.record.host_id, &mut value, "sourceSandboxId");
            found = Some(value);
        }
    }
    let Some(mut item) = found else {
        return Err(checkpoint_not_found(id));
    };
    carrying.sort();
    carrying.dedup();
    item["activeRefs"] = total_refs.into();
    item["activeMmaps"] = total_mmaps.into();
    item["hosts"] = json!(carrying);
    Ok(json_response(200, item))
}

#[allow(clippy::too_many_lines)]
pub async fn delete(
    fleet: &Arc<Fleet>,
    request: &Request<Incoming>,
    id: &str,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let named_host = optional_param(&params, "host");
    let (upstream_id, targets): (String, Vec<Arc<Host>>) = if let Some(host_id) = named_host {
        let host = fleet
            .registry
            .host(&host_id)
            .ok_or_else(|| ApiError::bad_request(format!("no host {host_id} in this fleet")))?;
        (id.to_string(), vec![host])
    } else {
        resolve_canonical(fleet, id).await?
    };

    let path = format!("/v1/checkpoints/{upstream_id}");
    let mut deleted_hosts = Vec::new();
    let mut in_use_hosts = Vec::new();
    let mut failed_hosts = Vec::new();
    let mut seen_hosts = BTreeSet::new();

    for host in targets {
        if !seen_hosts.insert(host.record.host_id.clone()) {
            continue;
        }
        let upstream = match host.upstream(fleet.unhealthy_after) {
            Ok(upstream) => upstream,
            Err(error) => {
                failed_hosts.push(json!({
                    "hostId": host.record.host_id,
                    "status": error.status(),
                    "message": error.to_string(),
                }));
                continue;
            }
        };
        let reply = host
            .guard(
                fleet.unhealthy_after,
                upstream.json(Method::DELETE, &path, None, fleet.read_timeout),
            )
            .await;
        match reply {
            Ok((200, _)) => {
                deleted_hosts.push(host.record.host_id.clone());
                host.poll().await;
            }
            Ok((404, _)) => {}
            Ok((409, value)) => {
                in_use_hosts.push(json!({
                    "hostId": host.record.host_id,
                    "message": value["message"].as_str().unwrap_or("checkpoint is in use"),
                }));
            }
            Ok((status, value)) => {
                failed_hosts.push(json!({
                    "hostId": host.record.host_id,
                    "status": status,
                    "message": value["message"].as_str().unwrap_or("failed to delete checkpoint"),
                }));
            }
            Err(error) => {
                failed_hosts.push(json!({
                    "hostId": host.record.host_id,
                    "status": error.status(),
                    "message": error.to_string(),
                }));
            }
        }
    }

    deleted_hosts.sort();
    if !in_use_hosts.is_empty() {
        return Ok(json_response(
            409,
            json!({
                "error": "conflict",
                "reason": "checkpoint_in_use",
                "message": "checkpoint is in use on one or more hosts",
                "id": upstream_id,
                "deletedHosts": deleted_hosts,
                "inUseHosts": in_use_hosts,
                "failedHosts": failed_hosts,
            }),
        ));
    }
    if !failed_hosts.is_empty() {
        let status = if deleted_hosts.is_empty() { 503 } else { 502 };
        return Ok(json_response(
            status,
            json!({
                "error": "host_unavailable",
                "message": "failed to delete checkpoint on one or more hosts",
                "id": upstream_id,
                "deletedHosts": deleted_hosts,
                "failedHosts": failed_hosts,
            }),
        ));
    }
    if deleted_hosts.is_empty() {
        return Err(checkpoint_not_found(id));
    }
    Ok(json_response(
        200,
        json!({
            "deleted": true,
            "id": upstream_id,
            "deletedHosts": deleted_hosts,
        }),
    ))
}

pub async fn export(
    fleet: &Arc<Fleet>,
    request: &Request<Incoming>,
    id: &str,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let (upstream_id, host) = if let Some(host_id) = optional_param(&params, "host") {
        let host = fleet
            .registry
            .host(&host_id)
            .ok_or_else(|| ApiError::bad_request(format!("no host {host_id} in this fleet")))?;
        (id.to_string(), host)
    } else {
        let (canonical_id, carrying) = resolve_canonical(fleet, id).await?;
        let mut chosen = None;
        for candidate in carrying {
            let Ok(up) = candidate.upstream(fleet.unhealthy_after) else {
                continue;
            };
            if matches!(
                up.json(
                    Method::GET,
                    &format!("/v1/checkpoints/{canonical_id}"),
                    None,
                    fleet.read_timeout
                )
                .await,
                Ok((200, _))
            ) {
                chosen = Some(candidate);
                break;
            }
        }
        let host = chosen.ok_or_else(|| checkpoint_not_found(id))?;
        (canonical_id, host)
    };
    let upstream = host.upstream(fleet.unhealthy_after)?;
    let forwarded = Request::get(format!("/v1/checkpoints/{upstream_id}/export"))
        .body(http_body_util::Empty::<Bytes>::new())
        .map_err(|error| ApiError::Status(500, error.to_string()))?;
    let response = host
        .guard(fleet.unhealthy_after, upstream.send(forwarded))
        .await?;
    Ok(upstream::respond(response))
}

async fn peek_archive_header(
    body: &mut Incoming,
) -> ApiResult<(Bytes, Option<String>, Option<String>)> {
    let mut prefix = BytesMut::new();
    let header_len = loop {
        if prefix.len() >= ARCHIVE_MAGIC.len() + 4 {
            if &prefix[..ARCHIVE_MAGIC.len()] != ARCHIVE_MAGIC {
                return Err(ApiError::bad_request("invalid checkpoint archive header"));
            }
            let len = u32::from_be_bytes([
                prefix[ARCHIVE_MAGIC.len()],
                prefix[ARCHIVE_MAGIC.len() + 1],
                prefix[ARCHIVE_MAGIC.len() + 2],
                prefix[ARCHIVE_MAGIC.len() + 3],
            ]) as usize;
            if len > MAX_ARCHIVE_HEADER {
                return Err(ApiError::bad_request("checkpoint header too large"));
            }
            break len;
        }
        let Some(frame) = body
            .frame()
            .await
            .transpose()
            .map_err(|e| ApiError::Status(400, e.to_string()))?
        else {
            return Err(ApiError::bad_request("truncated checkpoint archive header"));
        };
        if let Ok(data) = frame.into_data() {
            prefix.extend_from_slice(&data);
        }
    };
    let total_header = ARCHIVE_MAGIC.len() + 4 + header_len;
    while prefix.len() < total_header {
        let Some(frame) = body
            .frame()
            .await
            .transpose()
            .map_err(|e| ApiError::Status(400, e.to_string()))?
        else {
            return Err(ApiError::bad_request("truncated checkpoint archive header"));
        };
        if let Ok(data) = frame.into_data() {
            prefix.extend_from_slice(&data);
        }
    }
    let header_json: Value = serde_json::from_slice(&prefix[ARCHIVE_MAGIC.len() + 4..total_header])
        .map_err(|_| ApiError::bad_request("invalid checkpoint archive header"))?;
    let id = header_json["manifest"]["id"].as_str().map(str::to_string);
    let name = header_json["manifest"]["name"].as_str().map(str::to_string);
    Ok((prefix.freeze(), id, name))
}

#[allow(clippy::too_many_lines)]
pub async fn import(
    fleet: &Arc<Fleet>,
    request: Request<Incoming>,
    listener: Listener,
) -> ApiResult<Response<Body>> {
    if listener != Listener::SecureApi {
        return Ok(crate::http::refuse_upload(
            request.into_body(),
            ApiError::Status(
                403,
                "checkpoint import requires a Unix socket or mutual TLS with a transfer token"
                    .into(),
            ),
        )
        .await);
    }
    if let Err(error) = crate::http::transfer::authorize_transfer(&request, &fleet.tokens) {
        return Ok(crate::http::refuse_upload(request.into_body(), error).await);
    }
    let params = query(&request);
    let content_length = request
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .cloned();
    let needed = content_length
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let host = match place::select_import_host(fleet, &params, needed) {
        Ok(host) => host,
        Err(error) => return Ok(crate::http::refuse_upload(request.into_body(), error).await),
    };
    let transfer_header = match transfer::transfer_token_header(&host) {
        Ok(header) => header,
        Err(error) => return Ok(crate::http::refuse_upload(request.into_body(), error).await),
    };
    let mut incoming = request.into_body();
    let (prefix, ckpt_id, ckpt_name) = match peek_archive_header(&mut incoming).await {
        Ok(parsed) => parsed,
        Err(error) => return Ok(crate::http::refuse_upload(incoming, error).await),
    };
    if let Some(name) = ckpt_name.as_deref() {
        if let Err(error) = kumoba::validate_checkpoint_name(name) {
            return Ok(crate::http::refuse_upload(incoming, ApiError::from(error)).await);
        }
        if let Err(error) = check_name_unique(fleet, name, ckpt_id.as_deref()).await {
            return Ok(crate::http::refuse_upload(incoming, error).await);
        }
    }

    let upstream = host.upstream(fleet.unhealthy_after)?;
    let (tx, rx) = mpsc::channel::<std::io::Result<Frame<Bytes>>>(4);
    let pump = tokio::spawn(async move {
        if tx.send(Ok(Frame::data(prefix))).await.is_err() {
            return;
        }
        while let Some(frame) = incoming.frame().await {
            match frame {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                        && tx.send(Ok(Frame::data(data))).await.is_err()
                    {
                        return;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(std::io::Error::other(error))).await;
                    return;
                }
            }
        }
    });
    let mut builder = Request::post("/v1/checkpoints/import")
        .header("content-type", CHECKPOINT_ARCHIVE_TYPE)
        .header(TRANSFER_TOKEN, transfer_header);
    if let Some(len) = content_length {
        builder = builder.header(hyper::header::CONTENT_LENGTH, len);
    }
    let forwarded = builder
        .body(BodyExt::boxed(StreamBody::new(ReceiverStream::new(rx))))
        .map_err(|error| ApiError::Status(500, error.to_string()))?;

    let connected = std::sync::atomic::AtomicBool::new(false);
    let after = fleet.unhealthy_after;
    let sent = host
        .guard(after, async {
            Ok(upstream.send_watched(forwarded, &connected).await)
        })
        .await;
    let reached = connected.load(std::sync::atomic::Ordering::SeqCst);
    let response = match sent {
        Ok(Ok(response)) => response,
        Ok(Err(failure)) if failure.reached => {
            pump.abort();
            return Ok(route::outcome_unknown(&failure.error));
        }
        Ok(Err(failure)) => {
            pump.abort();
            return Err(failure.error);
        }
        Err(error) if reached => {
            pump.abort();
            return Ok(route::outcome_unknown(&error));
        }
        Err(error) => {
            pump.abort();
            return Err(error);
        }
    };
    let ok = response.status().is_success();
    let host_id = host.record.host_id.clone();
    let rewritten = route::rewrite_json(&host, after, response, |value| {
        value["hosts"] = json!([host_id]);
    })
    .await;
    if ok {
        host.poll().await;
    }
    match rewritten {
        Err(error) => Ok(route::outcome_unknown(&error)),
        other => other,
    }
}

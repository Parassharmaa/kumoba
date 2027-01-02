use super::{
    Fleet,
    health::{Host, State},
    place, route, upstream,
};
use crate::{
    http::{Body, CHECKPOINT_ARCHIVE_TYPE, json_response, optional_param, query, read_json},
    service::{ApiError, ApiResult},
};
use bytes::Bytes;
use http_body_util::Full;
use hyper::{Method, Request, Response, body::Incoming};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

fn checkpoint_not_found(id: &str) -> ApiError {
    ApiError::Reasoned {
        status: 404,
        reason: "checkpoint_not_found",
        message: format!("checkpoint {id} not found"),
    }
}

pub async fn create(fleet: &Arc<Fleet>, request: Request<Incoming>) -> ApiResult<Response<Body>> {
    let mut body: Value = read_json(request.into_body()).await?;
    let sandbox_ref = body["sandboxId"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("missing sandboxId"))?
        .to_string();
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

fn hosts_carrying(fleet: &Fleet, id: &str) -> Vec<Arc<Host>> {
    fleet
        .registry
        .hosts()
        .iter()
        .filter(|host| {
            matches!(
                host.state(fleet.unhealthy_after),
                State::Active | State::Draining
            ) && host.checkpoint(id).is_some()
        })
        .cloned()
        .collect()
}

pub async fn get(fleet: &Arc<Fleet>, id: &str) -> ApiResult<Response<Body>> {
    let mut candidates = hosts_carrying(fleet, id);
    if candidates.is_empty() {
        candidates = fleet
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
            .collect();
    }
    let path = format!("/v1/checkpoints/{id}");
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

pub async fn delete(
    fleet: &Arc<Fleet>,
    request: &Request<Incoming>,
    id: &str,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let named_host = optional_param(&params, "host");
    let targets: Vec<Arc<Host>> = if let Some(host_id) = named_host {
        let host = fleet
            .registry
            .host(&host_id)
            .ok_or_else(|| ApiError::bad_request(format!("no host {host_id} in this fleet")))?;
        vec![host]
    } else {
        let carrying = hosts_carrying(fleet, id);
        if carrying.is_empty() {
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
        } else {
            carrying
        }
    };
    let path = format!("/v1/checkpoints/{id}");
    let mut deleted_any = false;
    for host in targets {
        let upstream = host.upstream(fleet.unhealthy_after)?;
        let (status, value) = host
            .guard(
                fleet.unhealthy_after,
                upstream.json(Method::DELETE, &path, None, fleet.read_timeout),
            )
            .await?;
        match status {
            200 => {
                deleted_any = true;
                host.poll().await;
            }
            404 => {}
            409 => {
                return Err(ApiError::Reasoned {
                    status: 409,
                    reason: "checkpoint_in_use",
                    message: value["message"]
                        .as_str()
                        .unwrap_or("checkpoint is in use")
                        .to_string(),
                });
            }
            _ => {
                return Err(ApiError::Status(
                    status,
                    value["message"]
                        .as_str()
                        .unwrap_or("failed to delete checkpoint")
                        .to_string(),
                ));
            }
        }
    }
    if !deleted_any {
        return Err(checkpoint_not_found(id));
    }
    Ok(json_response(200, json!({"deleted": true})))
}

pub async fn export(
    fleet: &Arc<Fleet>,
    request: &Request<Incoming>,
    id: &str,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let host = if let Some(host_id) = optional_param(&params, "host") {
        fleet
            .registry
            .host(&host_id)
            .ok_or_else(|| ApiError::bad_request(format!("no host {host_id} in this fleet")))?
    } else {
        let mut carrying = hosts_carrying(fleet, id);
        if carrying.is_empty() {
            for candidate in fleet.registry.hosts().iter() {
                if !matches!(
                    candidate.state(fleet.unhealthy_after),
                    State::Active | State::Draining
                ) {
                    continue;
                }
                let Ok(up) = candidate.upstream(fleet.unhealthy_after) else {
                    continue;
                };
                if matches!(
                    up.json(
                        Method::GET,
                        &format!("/v1/checkpoints/{id}"),
                        None,
                        fleet.read_timeout
                    )
                    .await,
                    Ok((200, _))
                ) {
                    carrying.push(candidate.clone());
                    break;
                }
            }
        }
        carrying
            .into_iter()
            .next()
            .ok_or_else(|| checkpoint_not_found(id))?
    };
    let upstream = host.upstream(fleet.unhealthy_after)?;
    let forwarded = Request::get(format!("/v1/checkpoints/{id}/export"))
        .body(http_body_util::Empty::<Bytes>::new())
        .map_err(|error| ApiError::Status(500, error.to_string()))?;
    let response = host
        .guard(fleet.unhealthy_after, upstream.send(forwarded))
        .await?;
    Ok(upstream::respond(response))
}

pub async fn import(fleet: &Arc<Fleet>, request: Request<Incoming>) -> ApiResult<Response<Body>> {
    let params = query(&request);
    let needed = request
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let host = match place::select_import_host(fleet, &params, needed) {
        Ok(host) => host,
        Err(error) => return Ok(crate::http::refuse_upload(request.into_body(), error).await),
    };
    let upstream = host.upstream(fleet.unhealthy_after)?;
    let forwarded = Request::post("/v1/checkpoints/import")
        .header("content-type", CHECKPOINT_ARCHIVE_TYPE)
        .body(request.into_body())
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

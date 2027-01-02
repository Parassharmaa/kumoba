//! Copy once, then restore. No automatic retry after dispatch to the receiver:
//! a lost response can mean a complete, running child.
use super::{Fleet, Registry, State, health::Host, place, route, upstream};
use crate::{
    http::{
        self, Body,
        transfer::{PREFIX, REVISION, TOKEN, TYPE, credentials},
    },
    model::ForkRequest,
    service::{
        ApiError, ApiResult,
        transfer::{Commit, Probe, SendRequest},
    },
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, Response, body::Incoming};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const DEADLINE: Duration = Duration::from_mins(30);

pub(super) fn transfer_token_header(host: &Host) -> ApiResult<hyper::header::HeaderValue> {
    let record = &host.record;
    let id = &record.host_id;
    if !crate::host::valid_host_id(id)
        || !(record.url.starts_with("unix://") || record.url.starts_with("https://"))
    {
        return Err(ApiError::Status(
            403,
            format!("host {id} requires a Unix socket or mutual TLS for memory transfers"),
        ));
    }
    let dir = std::env::var_os("KUMOBA_FLEET_TRANSFER_DIR").ok_or_else(|| {
        ApiError::Status(
            403,
            "set KUMOBA_FLEET_TRANSFER_DIR to enable memory transfers".into(),
        )
    })?;
    let token = credentials(std::path::Path::new(&dir).join(id))?;
    let mut header = hyper::header::HeaderValue::from_bytes(&token.current())
        .map_err(|_| ApiError::Status(403, "invalid transfer token".into()))?;
    header.set_sensitive(true);
    Ok(header)
}

fn private(host: &Host, operation: &str) -> ApiResult<hyper::http::request::Builder> {
    let header = transfer_token_header(host)?;
    Ok(Request::post(format!("{PREFIX}{operation}")).header(TOKEN, header))
}

fn bad_reply() -> ApiError {
    ApiError::Status(502, "incomplete memory transfer response".into())
}

async fn reply(response: Response<Incoming>) -> ApiResult<Value> {
    let status = response.status().as_u16();
    let bytes = Limited::new(response.into_body(), 8 << 20)
        .collect()
        .await
        .map_err(|_| bad_reply())?
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| bad_reply())?;
    if status != 200 {
        return Err(ApiError::Status(
            status,
            body["message"]
                .as_str()
                .unwrap_or("memory transfer refused")
                .to_string(),
        ));
    }
    Ok(body)
}

async fn post(
    host: &Host,
    after: u32,
    operation: &str,
    body: Value,
) -> ApiResult<Response<Incoming>> {
    let request = private(host, operation)?
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    host.upstream(after)?.send(request).await
}

async fn probe(host: &Host, after: u32, image: &str) -> ApiResult<Probe> {
    let response = tokio::time::timeout(upstream::READ_TIMEOUT, async {
        reply(post(host, after, "probe", json!(image)).await?).await
    })
    .await
    .map_err(|_| bad_reply())??;
    let probe: Probe = serde_json::from_value(response).map_err(|_| bad_reply())?;
    if probe.host != host.record.host_id {
        return Err(bad_reply());
    }
    Ok(probe)
}

pub async fn fork(
    fleet: &Fleet,
    id: &str,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let (host_id, sandbox) = route::split(id).ok_or_else(|| ApiError::sandbox_not_found(id))?;
    let source = fleet
        .registry
        .host(host_id)
        .ok_or_else(|| ApiError::sandbox_not_found(id))?;
    let mut fork: ForkRequest = http::read_json(request.into_body()).await?;
    if !(1..=16).contains(&fork.count) {
        return Err(ApiError::bad_request("a fork makes 1 to 16 sandboxes"));
    }
    let after = fleet.unhealthy_after;
    let target = fork.host.take();
    let path = format!("/v1/sandboxes/{sandbox}");
    if target.as_deref().is_none_or(|name| name == host_id) {
        let request = Request::post(format!("{path}/fork"))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&fork).unwrap())))
            .map_err(|_| ApiError::bad_request("invalid path"))?;
        let upstream = source.upstream(after)?;
        let connected = std::sync::atomic::AtomicBool::new(false);
        let result = source
            .guard(after, async {
                let response = upstream.send_watched(request, &connected).await?;
                route::rewrite_json(&source, after, response, |value| {
                    for child in value["sandboxes"].as_array_mut().into_iter().flatten() {
                        route::tag(host_id, child, "id");
                        route::tag(host_id, child, "forkedFrom");
                    }
                })
                .await
            })
            .await;
        return match result {
            Err(e) if connected.load(std::sync::atomic::Ordering::SeqCst) => {
                Ok(route::outcome_unknown(&e))
            }
            other => other,
        };
    }
    let (status, summary) = source
        .upstream(after)?
        .json(hyper::Method::GET, &path, None, upstream::READ_TIMEOUT)
        .await?;
    if status != 200 {
        return Ok(http::json_response(status, summary));
    }
    if summary["state"] != "started" {
        return Err(ApiError::not_started(id));
    }
    let plan = Plan {
        registry: &fleet.registry,
        after,
        source: &source,
        sandbox,
        summary: &summary,
        fork: Some(fork),
    };
    let target = target.as_deref().filter(|name| *name != "auto");
    let result = plan.run(target, &mut BTreeMap::new()).await?;
    Ok(http::json_response(200, result))
}

pub(super) struct Plan<'a> {
    pub registry: &'a Registry,
    pub after: u32,
    pub source: &'a Host,
    pub sandbox: &'a str,
    pub summary: &'a Value,
    pub fork: Option<ForkRequest>,
}

impl Plan<'_> {
    pub(super) fn check(&self, host: &Host) -> ApiResult<()> {
        match host.state(self.after) {
            State::Active => {}
            State::Draining => return Err(ApiError::draining("draining")),
            State::Unhealthy | State::Refused => {
                return Err(ApiError::Status(
                    503,
                    "unavailable or incompatible daemon version".into(),
                ));
            }
        }
        if host.platform() != self.source.platform() {
            return Err(ApiError::Status(
                409,
                "architecture or protocol mismatch".into(),
            ));
        }
        let memory = self.summary["memoryMib"].as_i64().ok_or_else(bad_reply)?;
        if let Some(budget) = host.memory_budget_mib()
            && budget < memory
        {
            return Err(ApiError::Sandbox(kumoba::Error::ExceedsHostMemory {
                memory_mib: memory.unsigned_abs(),
                budget_mib: budget.unsigned_abs(),
            }));
        }
        if let Some(request) = &self.fork {
            let count = i64::from(request.count);
            if host.free_slots() < count
                || host
                    .free_memory_mib()
                    .is_some_and(|free| free < memory.saturating_mul(count))
            {
                return Err(ApiError::Status(
                    429,
                    "insufficient running slots or memory".into(),
                ));
            }
        }
        Ok(())
    }

    fn sorted_candidates(&self, target: Option<&str>) -> ApiResult<Vec<Arc<Host>>> {
        let source_id = &self.source.record.host_id;
        let mut candidates: Vec<_> = self
            .registry
            .hosts()
            .iter()
            .filter(|host| {
                host.record.host_id != *source_id
                    && target.is_none_or(|id| host.record.host_id == id)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Err(ApiError::bad_request(format!(
                "no other fleet host matches {}",
                target.unwrap_or("auto")
            )));
        }
        candidates.sort_by_key(|host| {
            (
                std::cmp::Reverse(host.free_slots()),
                std::cmp::Reverse(host.free_disk_bytes()),
            )
        });
        Ok(candidates)
    }

    pub async fn run(
        &self,
        target: Option<&str>,
        assigned: &mut BTreeMap<String, u64>,
    ) -> ApiResult<Value> {
        let image = self.summary["image"].as_str().ok_or_else(bad_reply)?;
        let candidates = self.sorted_candidates(target)?;
        let source = probe(self.source, self.after, image).await?;
        let mut reasons = Vec::new();
        let mut status = 409;
        for host in candidates {
            let to = &host.record.host_id;
            let eligible = async {
                self.check(&host)?;
                let candidate = probe(&host, self.after, image).await?;
                source
                    .profile
                    .check(&candidate.profile)
                    .map_err(|e| ApiError::Status(409, e.to_string()))?;
                Ok::<_, ApiError>(candidate)
            }
            .await;
            let candidate = match eligible {
                Ok(candidate) => candidate,
                Err(error) => {
                    if status == 409 || error.status() == 429 {
                        status = error.status();
                    }
                    reasons.push(format!("{to}: {error}"));
                    continue;
                }
            };
            let request = SendRequest {
                id: self.sandbox.into(),
                target: to.clone(),
                base: candidate.base,
                fork: self.fork.clone(),
                marker: self.summary["stoppedAtMs"].as_u64(),
            };
            let outgoing = tokio::time::timeout(
                DEADLINE,
                post(self.source, self.after, "send", json!(request)),
            )
            .await
            .map_err(|_| ApiError::Status(504, "source checkpoint timed out".into()))??;
            if outgoing.status() != 200 {
                return reply(outgoing).await;
            }
            let field = |name: &str| {
                outgoing
                    .headers()
                    .get(name)
                    .and_then(|h| h.to_str().ok())
                    .ok_or_else(bad_reply)
            };
            if field("content-type")? != TYPE {
                return Err(bad_reply());
            }
            let revision = field(REVISION)?.to_string();
            let length = field("content-length")?
                .parse::<u64>()
                .map_err(|_| bad_reply())?;
            if !place::room_for(&host, assigned, length) {
                status = 507;
                reasons.push(format!("{to}: insufficient space for {length} bytes"));
                continue;
            }
            let result = tokio::time::timeout(DEADLINE, self.deliver(&host, outgoing, revision))
                .await
                .map_err(|_| unknown(to, "transfer timed out"))??;
            *assigned.entry(to.clone()).or_default() += length;
            return Ok(result);
        }
        let message = format!("no compatible memory destination: {}", reasons.join("; "));
        Err(if status == 422 {
            ApiError::Coded {
                status,
                code: "exceeds_host_memory",
                message,
            }
        } else {
            ApiError::Status(status, message)
        })
    }

    async fn confirm_and_commit(
        &self,
        host: &Host,
        child: &Value,
        revision: String,
        from: &str,
    ) -> ApiResult<Value> {
        let to = &host.record.host_id;
        let receipt = format!("memory:{from}@{revision}");
        if child["state"] != "stopped"
            || child["hibernated"] != true
            || child["movedFrom"] != receipt
        {
            return Err(unknown(to, "missing hibernated copy"));
        }
        // A public import can choose movedFrom. Require a fresh private
        // receipt and confirm that the named copy still exists unchanged.
        let id = child["id"]
            .as_str()
            .and_then(route::split)
            .ok_or_else(bad_reply)?
            .1;
        let (status, mut current) = host
            .upstream(self.after)?
            .json(
                hyper::Method::GET,
                &format!("/v1/sandboxes/{id}"),
                None,
                upstream::READ_TIMEOUT,
            )
            .await?;
        route::tag(to, &mut current, "id");
        if status != 200
            || current["hibernated"] != true
            || current["state"] != "stopped"
            || super::meta_revision(&current)
                .ok()
                .is_none_or(|rev| Some(rev) != super::meta_revision(child).ok())
        {
            return Err(unknown(to, "the hibernated copy changed before commit"));
        }
        let commit = Commit {
            id: self.sandbox.into(),
            revision,
        };
        let deleted =
            async { reply(post(self.source, self.after, "commit", json!(commit)).await?).await }
                .await;
        let message = match deleted {
            Ok(answer) if answer["deleted"] == true => {
                return Ok(json!({"from":from,"to":child["id"]}));
            }
            Ok(_) => "unknown deletion outcome".into(),
            Err(e) => e.to_string(),
        };
        Err(ApiError::Status(
            409,
            format!(
                "copy {} is hibernated; check source {from} before retrying: {message}",
                child["id"]
            ),
        ))
    }

    async fn deliver(
        &self,
        host: &Arc<Host>,
        outgoing: Response<Incoming>,
        revision: String,
    ) -> ApiResult<Value> {
        let to = &host.record.host_id;
        let from = route::join(&self.source.record.host_id, self.sandbox);
        let request = private(host, "receive")?
            .header("content-type", TYPE)
            .header(
                "content-length",
                outgoing.headers()["content-length"].clone(),
            )
            .body(outgoing.into_body())
            .unwrap();
        let response = host
            .upstream(self.after)?
            .send_tracked(request)
            .await
            .map_err(|e| {
                if e.reached {
                    unknown(to, &e.error.to_string())
                } else {
                    e.error
                }
            })?;
        let mut body = reply(response).await.map_err(|e| {
            if e.status() == 502 {
                unknown(to, &e.to_string())
            } else {
                e
            }
        })?;
        let expected = self.fork.as_ref().map_or(1, |f| usize::from(f.count));
        let children = body["sandboxes"]
            .as_array_mut()
            .filter(|list| list.len() == expected)
            .ok_or_else(|| unknown(to, "incomplete acknowledgment"))?;
        for child in children.iter_mut() {
            if child["id"]
                .as_str()
                .is_none_or(|id| id.parse::<kumoba::SandboxId>().is_err())
            {
                return Err(unknown(to, "invalid sandbox id"));
            }
            route::tag(to, child, "id");
            if self.fork.is_some() {
                if child["state"] != "started" || child["forkedFrom"] != from {
                    return Err(unknown(to, "child did not restore"));
                }
                host.note_placed();
            }
        }
        if self.fork.is_some() {
            return Ok(body);
        }
        self.confirm_and_commit(host, &children[0], revision, &from)
            .await
    }
}

fn unknown(to: &str, why: &str) -> ApiError {
    ApiError::Reasoned {
        status: 503,
        reason: "outcome_unknown",
        message: format!("{why}; check host {to} for a copy before repeating the operation"),
    }
}

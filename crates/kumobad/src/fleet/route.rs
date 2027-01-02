use super::{Fleet, upstream};
use crate::{
    catalog::Operation,
    http::{Body, Listener, closing, error_response, json_response, known_params, query},
    service::{ApiError, ApiResult},
};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, StreamBody};
use hyper::{Request, Response, body::Frame, body::Incoming};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

pub fn split(id: &str) -> Option<(&str, &str)> {
    id.split_once('.')
        .filter(|(host, sandbox)| !host.is_empty() && !sandbox.is_empty())
}

pub fn join(host_id: &str, sandbox_id: &str) -> String {
    format!("{host_id}.{sandbox_id}")
}

pub fn tag(host_id: &str, value: &mut Value, field: &str) {
    if let Some(id) = value[field].as_str() {
        value[field] = join(host_id, id).into();
    }
}

pub fn fleet_only(what: &str) -> ApiError {
    ApiError::bad_request(format!("this is a kumobad fleet: {what}"))
}

impl crate::listen::Handler for Fleet {
    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        listener: Listener,
    ) -> Response<Body> {
        let path = request.uri().path();
        if listener == Listener::Browser && is_fleet_wildcard_request(&self, &request) {
            if let Some(result) = super::preview::forward_wildcard(&self, request).await {
                let response = result.unwrap_or_else(error_response);
                return if response.status() == 403 {
                    closing(response)
                } else {
                    response
                };
            }
            return closing(json_response(
                404,
                json!({"error": "not_found", "message": "this listener serves previews only"}),
            ));
        }
        if listener == Listener::Browser
            && request
                .headers()
                .contains_key(crate::preview_policy::PREVIEW_TOKEN_HEADER)
            && !path.starts_with("/v1/preview/")
        {
            if let Some(result) = super::preview::forward_header_preview(&self, request).await {
                let response = result.unwrap_or_else(error_response);
                return if response.status() == 403 {
                    closing(response)
                } else {
                    response
                };
            }
            return closing(json_response(
                404,
                json!({"error": "not_found", "message": "this listener serves previews only"}),
            ));
        }
        if path == "/healthz" {
            return closing(json_response(200, json!({"ok": true})));
        }
        if path.starts_with("/v1/preview/") {
            return super::preview::forward(&self, request, listener == Listener::Browser)
                .await
                .unwrap_or_else(error_response);
        }
        if listener == Listener::Browser {
            if let Some(result) = super::preview::forward_header_preview(&self, request).await {
                let response = result.unwrap_or_else(error_response);
                return if response.status() == 403 {
                    closing(response)
                } else {
                    response
                };
            }
            return closing(json_response(
                404,
                json!({"error": "not_found", "message": "this listener serves previews only"}),
            ));
        }
        if crate::preview_policy::parse_port_proxy_route(path).is_some() {
            return handle_port_proxy(&self, request)
                .await
                .unwrap_or_else(error_response);
        }
        if !crate::http::authorized(&request, &self.tokens) {
            return closing(json_response(401, crate::http::unauthorized_body()));
        }
        if path == "/metrics" && request.method() == hyper::Method::GET {
            return super::merge::metrics(&self).await;
        }
        route(&self, request, listener)
            .await
            .unwrap_or_else(error_response)
    }
}

fn is_fleet_wildcard_request(fleet: &Fleet, request: &Request<Incoming>) -> bool {
    fleet.preview_wildcard_domain().is_some_and(|domain| {
        request
            .headers()
            .get(hyper::header::HOST)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|host| {
                crate::preview_policy::parse_fleet_wildcard_host(host, &domain).is_some()
            })
    })
}

async fn handle_port_proxy(
    fleet: &Arc<Fleet>,
    mut request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let path = request.uri().path().to_string();
    let route = crate::preview_policy::parse_port_proxy_route(&path)
        .ok_or_else(|| ApiError::Status(404, "route not found".into()))?;
    let id = route.sandbox_id.to_string();

    let use_preview_token = request
        .headers()
        .contains_key(crate::preview_policy::PREVIEW_TOKEN_HEADER);
    if use_preview_token {
        let valid = request
            .headers()
            .get(crate::preview_policy::PREVIEW_TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !valid {
            return Ok(closing(error_response(ApiError::Status(
                403,
                "preview token header is invalid".into(),
            ))));
        }
        // Strip the fleet's own bearer token if a caller accidentally sent both credentials.
        strip_fleet_auth_and_bootstrap_cookies(request.headers_mut(), &fleet.tokens);
    } else if !crate::http::authorized(&request, &fleet.tokens) {
        return Ok(closing(json_response(
            401,
            crate::http::unauthorized_body(),
        )));
    } else {
        // Strip bootstrap cookies and prevent leaking the fleet's bearer token via forwarded auth.
        strip_fleet_forwarded_auth_and_bootstrap_cookies(request.headers_mut(), &fleet.tokens);
    }

    preserve_forwarded_host_and_proto(request.headers_mut(), fleet.preview_is_https());

    let (host_id, sandbox_id) = split(&id).ok_or_else(|| ApiError::sandbox_not_found(&id))?;
    let host_id = host_id.to_string();
    let rewritten_path = path.replacen(
        &format!("/v1/sandboxes/{id}"),
        &format!("/v1/sandboxes/{sandbox_id}"),
        1,
    );
    let target = match request.uri().query() {
        Some(query) => format!("{rewritten_path}?{query}"),
        None => rewritten_path,
    };
    *request.uri_mut() = target
        .parse()
        .map_err(|_| ApiError::bad_request("invalid path"))?;

    forward_host_port_proxy(fleet, &host_id, request, !use_preview_token).await
}

pub(super) fn strip_fleet_auth_and_bootstrap_cookies(
    headers: &mut hyper::HeaderMap,
    tokens: &crate::tokens::Tokens,
) {
    let strip_auth = headers
        .get_all(hyper::header::AUTHORIZATION)
        .iter()
        .any(|val| crate::http::port_proxy::is_daemon_auth_header(val, tokens));
    if strip_auth {
        let kept: Vec<hyper::header::HeaderValue> = headers
            .get_all(hyper::header::AUTHORIZATION)
            .iter()
            .filter(|val| !crate::http::port_proxy::is_daemon_auth_header(val, tokens))
            .cloned()
            .collect();
        headers.remove(hyper::header::AUTHORIZATION);
        for val in kept {
            headers.append(hyper::header::AUTHORIZATION, val);
        }
    }
    strip_bootstrap_cookies_from_headers(headers);
}

fn strip_fleet_forwarded_auth_and_bootstrap_cookies(
    headers: &mut hyper::HeaderMap,
    tokens: &crate::tokens::Tokens,
) {
    let fwd = hyper::header::HeaderName::from_static("x-kumoba-forwarded-authorization");
    let strip_fwd = headers
        .get_all(&fwd)
        .iter()
        .any(|val| crate::http::port_proxy::is_daemon_auth_header(val, tokens));
    if strip_fwd {
        headers.remove(&fwd);
    }
    strip_bootstrap_cookies_from_headers(headers);
}

pub(super) fn strip_bootstrap_cookies_from_headers(headers: &mut hyper::HeaderMap) {
    if !headers.contains_key(hyper::header::COOKIE) {
        return;
    }
    let filtered: Vec<hyper::header::HeaderValue> = headers
        .get_all(hyper::header::COOKIE)
        .iter()
        .filter_map(|v| crate::preview_policy::strip_bootstrap_cookie_bytes(v.as_bytes()))
        .filter_map(|bytes| hyper::header::HeaderValue::from_bytes(&bytes).ok())
        .collect();
    headers.remove(hyper::header::COOKIE);
    for val in filtered {
        headers.append(hyper::header::COOKIE, val);
    }
}

pub(super) fn preserve_forwarded_host_and_proto(headers: &mut hyper::HeaderMap, is_https: bool) {
    let x_fwd_host = hyper::header::HeaderName::from_static("x-forwarded-host");
    let x_fwd_proto = hyper::header::HeaderName::from_static("x-forwarded-proto");
    if !headers.contains_key(&x_fwd_host)
        && let Some(orig_host) = headers.get(hyper::header::HOST).cloned()
    {
        headers.insert(x_fwd_host, orig_host);
    }
    if !headers.contains_key(&x_fwd_proto) {
        headers.insert(
            x_fwd_proto,
            hyper::header::HeaderValue::from_static(if is_https { "https" } else { "http" }),
        );
    }
}

pub(super) async fn forward_host_port_proxy(
    fleet: &Arc<Fleet>,
    host_id: &str,
    mut request: Request<Incoming>,
    inject_bearer: bool,
) -> ApiResult<Response<Body>> {
    let host = fleet
        .registry
        .host(host_id)
        .ok_or_else(|| ApiError::Reasoned {
            status: 404,
            reason: "sandbox_not_found",
            message: format!("no host {host_id} in this fleet"),
        })?;
    let upstream = host.upstream(fleet.unhealthy_after)?;
    request
        .headers_mut()
        .remove(hyper::header::TRANSFER_ENCODING);
    let after = fleet.unhealthy_after;
    let safe = request.method() == hyper::Method::GET;
    let client =
        crate::preview_policy::is_websocket_upgrade_request(request.method(), request.headers())
            .then(|| hyper::upgrade::on(&mut request));
    let connected = std::sync::atomic::AtomicBool::new(false);
    let sent = host
        .guard(after, async {
            Ok(if inject_bearer {
                upstream.send_watched(request, &connected).await
            } else {
                upstream.send_without_bearer(request, &connected).await
            })
        })
        .await;
    let reached = connected.load(std::sync::atomic::Ordering::SeqCst);
    let response = match sent {
        Ok(Ok(response)) => response,
        Ok(Err(failure)) if failure.reached && !safe => return Ok(outcome_unknown(&failure.error)),
        Ok(Err(failure)) => return Err(failure.error),
        Err(error) if reached && !safe => return Ok(outcome_unknown(&error)),
        Err(error) => return Err(error),
    };
    if let Some(client) = client {
        return Ok(upstream::splice(response, client));
    }
    Ok(upstream::respond(response))
}

async fn route(
    fleet: &Arc<Fleet>,
    request: Request<Incoming>,
    listener: Listener,
) -> ApiResult<Response<Body>> {
    if request.uri().path() == "/v1/fleet/hosts" {
        if request.method() != hyper::Method::GET {
            return Err(ApiError::Status(404, "route not found".into()));
        }
        return Ok(json_response(200, json!({"hosts": fleet.describe_hosts()})));
    }
    let Some(resolved) = crate::catalog::resolve(request.method(), request.uri().path()) else {
        return Err(ApiError::Status(404, "route not found".into()));
    };
    known_params(&query(&request), resolved.query)?;
    let id = resolved.id.unwrap_or_default();
    match resolved.operation {
        Operation::Commands => Ok(json_response(200, crate::catalog::catalog())),
        Operation::Dashboard => Err(fleet_only("open a dashboard directly on one host")),
        Operation::Info => Err(fleet_only("read each host's info from GET /v1/fleet/hosts")),
        Operation::Drain | Operation::Undrain => Err(fleet_only(
            "drain one host with `kumobad fleet drain <host>`",
        )),
        Operation::PruneStopped => super::merge::prune(fleet, &request).await,
        Operation::Images => Ok(super::merge::images(fleet)),
        Operation::Capacity => Ok(super::merge::capacity(fleet).await),
        Operation::List => super::merge::list(fleet, &request).await,
        Operation::AccessLog => super::merge::access_log(fleet, &request).await,
        Operation::Events => super::merge::events(fleet, &request).await,
        Operation::DeleteSecrets => super::merge::delete_secrets(fleet, request).await,
        Operation::Create => super::place::create(fleet, request, false).await,
        Operation::Run => super::place::create(fleet, request, true).await,
        Operation::Fork => super::transfer::fork(fleet, &id, request).await,
        Operation::Import => super::place::import(fleet, request).await,
        Operation::CreateCheckpoint => super::checkpoints::create(fleet, request).await,
        Operation::ListCheckpoints => super::checkpoints::list(fleet).await,
        Operation::GetCheckpoint => super::checkpoints::get(fleet, &id).await,
        Operation::DeleteCheckpoint => super::checkpoints::delete(fleet, &request, &id).await,
        Operation::ExportCheckpoint => super::checkpoints::export(fleet, &request, &id).await,
        Operation::ImportCheckpoint => super::checkpoints::import(fleet, request, listener).await,
        Operation::PortProxy => Err(ApiError::Status(404, "route not found".into())),
        operation @ (Operation::Get
        | Operation::Update
        | Operation::Delete
        | Operation::Start
        | Operation::Stop
        | Operation::Pause
        | Operation::Resume
        | Operation::Hibernate
        | Operation::Reset
        | Operation::SetSecrets
        | Operation::Expose
        | Operation::Desktop
        | Operation::Exec
        | Operation::Shell
        | Operation::Export
        | Operation::ReadFile
        | Operation::WriteFile
        | Operation::ListFiles
        | Operation::Screenshot
        | Operation::Action
        | Operation::Actions
        | Operation::Click
        | Operation::Hover
        | Operation::Drag
        | Operation::Scroll
        | Operation::Type
        | Operation::Key
        | Operation::BrowserTabs
        | Operation::BrowserOpen
        | Operation::BrowserActivate
        | Operation::BrowserClose
        | Operation::BrowserNavigate
        | Operation::BrowserSnapshot
        | Operation::BrowserClick
        | Operation::BrowserType
        | Operation::UiTree) => forward(fleet, request, operation, &id).await,
    }
}

async fn forward(
    fleet: &Arc<Fleet>,
    request: Request<Incoming>,
    operation: Operation,
    id: &str,
) -> ApiResult<Response<Body>> {
    let (host_id, sandbox_id) = split(id).ok_or_else(|| ApiError::sandbox_not_found(id))?;
    let host = fleet
        .registry
        .host(host_id)
        .ok_or_else(|| ApiError::Reasoned {
            status: 404,
            reason: "sandbox_not_found",
            message: format!("sandbox {id} not found: no host {host_id} in this fleet"),
        })?;
    let upstream = host.upstream(fleet.unhealthy_after)?;
    let mut request = request;
    let path = request.uri().path().replacen(
        &format!("/v1/sandboxes/{id}"),
        &format!("/v1/sandboxes/{sandbox_id}"),
        1,
    );
    let target = match request.uri().query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    *request.uri_mut() = target
        .parse()
        .map_err(|_| ApiError::bad_request("invalid path"))?;
    request
        .headers_mut()
        .remove(hyper::header::TRANSFER_ENCODING);
    let after = fleet.unhealthy_after;
    let safe = request.method() == hyper::Method::GET;
    let client = (operation == Operation::Shell).then(|| hyper::upgrade::on(&mut request));
    let connected = std::sync::atomic::AtomicBool::new(false);
    let sent = host
        .guard(after, async {
            Ok(upstream.send_watched(request, &connected).await)
        })
        .await;
    let reached = connected.load(std::sync::atomic::Ordering::SeqCst);
    let response = match sent {
        Ok(Ok(response)) => response,
        Ok(Err(failure)) if failure.reached && !safe => return Ok(outcome_unknown(&failure.error)),
        Ok(Err(failure)) => return Err(failure.error),
        Err(error) if reached && !safe => return Ok(outcome_unknown(&error)),
        Err(error) => return Err(error),
    };
    if let Some(client) = client {
        return Ok(upstream::splice(response, client));
    }
    let rewritten = match operation {
        Operation::Get
        | Operation::Update
        | Operation::Start
        | Operation::Stop
        | Operation::Pause
        | Operation::Resume
        | Operation::Hibernate
        | Operation::Reset => {
            rewrite_json(&host, after, response, |value| tag(host_id, value, "id")).await
        }
        Operation::Expose | Operation::Desktop => {
            rewrite_json(&host, after, response, |value| fleet.relink(host_id, value)).await
        }
        _ => return Ok(upstream::respond(response)),
    };
    match rewritten {
        Err(error) if !safe => Ok(outcome_unknown(&error)),
        other => other,
    }
}

pub(super) fn outcome_unknown(error: &ApiError) -> Response<Body> {
    json_response(
        503,
        json!({
            "error": "host_unavailable",
            "reason": "outcome_unknown",
            "message": format!("{error}; the call may have taken effect on that host, so check before repeating it"),
        }),
    )
}

pub async fn rewrite_json(
    host: &super::health::Host,
    unhealthy_after: u32,
    response: Response<Incoming>,
    change: impl FnOnce(&mut Value),
) -> ApiResult<Response<Body>> {
    if !response.status().is_success() {
        return Ok(upstream::respond(response));
    }
    let status = response.status().as_u16();
    let bytes = host.collect(unhealthy_after, response.into_body()).await?;
    let mut value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::Status(502, "the host sent an unreadable reply".into()))?;
    change(&mut value);
    Ok(json_response(status, value))
}

fn tag_line(host_id: &str, line: Bytes) -> Bytes {
    if line.len() > 1024 || !line.windows(16).any(|w| w == br#""type":"sandbox""#) {
        return line;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&line) else {
        return line;
    };
    if value["type"] != "sandbox" {
        return line;
    }
    tag(host_id, &mut value, "id");
    let mut text = value.to_string();
    text.push('\n');
    Bytes::from(text)
}

pub fn tag_events(host_id: &str, response: Response<Incoming>) -> Response<Body> {
    if !response.status().is_success() {
        return upstream::respond(response);
    }
    let (parts, mut body) = response.into_parts();
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let host_id = host_id.to_string();
    tokio::spawn(async move {
        let mut pending = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let data = match frame {
                Ok(frame) => match frame.into_data() {
                    Ok(data) => data,
                    Err(_) => continue,
                },
                Err(error) => {
                    let _ = sender.send(Err(std::io::Error::other(error))).await;
                    return;
                }
            };
            pending.extend_from_slice(&data);
            while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                let line = pending.split_to(end + 1).freeze();
                if sender.send(Ok(tag_line(&host_id, line))).await.is_err() {
                    return;
                }
            }
        }
        if !pending.is_empty() {
            let _ = sender.send(Ok(tag_line(&host_id, pending.freeze()))).await;
        }
    });
    let stream = ReceiverStream::new(receiver).map(|item| item.map(Frame::data));
    Response::from_parts(parts, BodyExt::boxed(StreamBody::new(stream)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_carry_their_host_before_the_first_dot() {
        assert_eq!(split("a1b2.6a0b-uuid"), Some(("a1b2", "6a0b-uuid")));
        assert_eq!(split("6a0b-uuid"), None);
        assert_eq!(split(".x"), None);
        assert_eq!(split("x."), None);
        assert_eq!(join("a1b2", "6a0b"), "a1b2.6a0b");
    }

    #[test]
    fn only_the_sandbox_event_of_a_run_is_tagged() {
        let tagged = tag_line(
            "h1",
            Bytes::from_static(b"{\"id\":\"s1\",\"type\":\"sandbox\"}\n"),
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&tagged).unwrap(),
            json!({"id": "h1.s1", "type": "sandbox"})
        );
        assert!(tagged.ends_with(b"\n"));
        let output =
            Bytes::from_static(b"{\"data\":\"InR5cGUiOiJzYW5kYm94Ig==\",\"type\":\"stdout\"}\n");
        assert_eq!(tag_line("h1", output.clone()), output);
        let mimic = Bytes::from_static(
            b"{\"data\":\"\\\"type\\\":\\\"sandbox\\\"\",\"type\":\"stdout\"}\n",
        );
        assert_eq!(tag_line("h1", mimic.clone()), mimic);
        let mut long = br#"{"type":"sandbox","id":""#.to_vec();
        long.extend(std::iter::repeat_n(b'a', 2048));
        long.extend_from_slice(b"\"}\n");
        let long = Bytes::from(long);
        assert_eq!(
            tag_line("h1", long.clone()),
            long,
            "only a sandbox event of kumobad's size, an id, is parsed"
        );
        let event = format!("{}\n", json!({"type": "sandbox", "id": uuid_like()}));
        assert!(event.len() < 1024);
        assert!(tag_line("h1", Bytes::from(event)).starts_with(br#"{"id":"h1."#));
    }

    fn uuid_like() -> String {
        "6a0b2c4d-1e2f-4a5b-8c9d-0e1f2a3b4c5d".into()
    }
}

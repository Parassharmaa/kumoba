mod checkpoints;
mod dashboard;
mod desktop;
mod exec;
mod files;
mod pair;
pub(crate) mod port_proxy;
mod preview;
#[cfg(test)]
mod tests;
pub(crate) mod transfer;

pub(crate) use checkpoints::CHECKPOINT_ARCHIVE_TYPE;
pub(crate) use desktop::DESKTOP_HELPER;
pub(crate) use files::refuse_upload;
pub use files::{ARCHIVE_TYPE, STOP_MARKER};
pub(crate) use preview::preview_head;

#[cfg(test)]
use desktop::{
    DesktopLink, STREAM_VIEW, VNC_VIEW, desktop_link, desktop_view, forwarded_target,
    grants_watching, helper_tokens, offers_watch, requested_size, watch_may_ask, with_view_token,
};
#[cfg(test)]
use exec::deliver;
#[cfg(test)]
use files::sized_stream_response;
#[cfg(test)]
use preview::{
    PREVIEW_REQUEST_LIMIT, declared_length, forward_request, preview_location, read_head,
    relay_response,
};

use crate::{
    catalog::Operation,
    model::{
        CreateRequest, DeleteSecretsRequest, ExecRequest, RunRequest, SecretsRequest, UpdateRequest,
    },
    service::{ApiError, ApiResult, Service},
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::BoxBody};
use hyper::{
    Request, Response,
    body::{Frame, Incoming},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

pub type Body = BoxBody<Bytes, std::io::Error>;
const JSON_LIMIT: usize = 1024 * 1024;

pub(crate) fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

pub(crate) fn json_bytes_response(status: u16, bytes: impl Into<Bytes>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(full(bytes))
        .expect("static response headers")
}

pub(crate) fn json_typed_response<T: serde::Serialize>(status: u16, value: &T) -> Response<Body> {
    json_bytes_response(
        status,
        serde_json::to_vec(value).expect("response serializes"),
    )
}

#[allow(clippy::needless_pass_by_value)] // ergonomic builder for newly-constructed json!() values
pub(crate) fn json_response(status: u16, value: Value) -> Response<Body> {
    json_bytes_response(status, value.to_string())
}

const CAPACITY_RETRY_SECONDS: &str = "5";

pub(crate) fn unauthorized_body() -> Value {
    json!({"error": "unauthorized", "message": "the bearer token is missing or does not match this daemon's token"})
}

#[allow(clippy::needless_pass_by_value)] // passed as function pointer to Result::unwrap_or_else
pub(crate) fn error_response(error: ApiError) -> Response<Body> {
    let mut body = json!({"error": error.code(), "message": error.to_string()});
    if let Some(reason) = error.reason() {
        body["reason"] = reason.into();
    }
    let mut response = json_response(error.status(), body);
    if error.status() == 429 {
        response.headers_mut().insert(
            hyper::header::RETRY_AFTER,
            hyper::header::HeaderValue::from_static(CAPACITY_RETRY_SECONDS),
        );
    }
    response
}

fn error_event(error: &ApiError) -> Value {
    let mut event = json!({"type": "error", "error": error.code(), "message": error.to_string()});
    if let Some(reason) = error.reason() {
        event["reason"] = reason.into();
    }
    event
}

fn stream_response(content_type: &str, receiver: mpsc::Receiver<Bytes>) -> Response<Body> {
    let stream =
        ReceiverStream::new(receiver).map(|bytes| Ok::<_, std::io::Error>(Frame::data(bytes)));
    Response::builder()
        .status(200)
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .body(BodyExt::boxed(StreamBody::new(stream)))
        .expect("static response headers")
}

pub(crate) async fn read_json<T: DeserializeOwned>(body: Incoming) -> ApiResult<T> {
    read_json_within(body, JSON_LIMIT, Duration::from_secs(30)).await
}

async fn read_json_within<T: DeserializeOwned>(
    body: Incoming,
    limit: usize,
    timeout: Duration,
) -> ApiResult<T> {
    let bytes = tokio::time::timeout(timeout, Limited::new(body, limit).collect())
        .await
        .map_err(|_| ApiError::Status(408, "request body timed out".into()))?
        .map_err(|_| ApiError::Status(413, "request body too large".into()))?
        .to_bytes();
    let bytes = if bytes.is_empty() {
        Bytes::from_static(b"{}")
    } else {
        bytes
    };
    serde_json::from_slice(&bytes).map_err(|error| ApiError::bad_request(body_error(&error)))
}

fn body_error(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let at = format!(" at line {} column {}", error.line(), error.column());
    if !matches!(error.classify(), Category::Data) {
        return format!("the request body is not valid JSON{at}");
    }
    let text = error.to_string();
    let text = text.strip_suffix(&at).unwrap_or(&text);
    let expected = text
        .rsplit_once(", expected ")
        .map(|(_, expected)| format!(", expected {expected}"))
        .unwrap_or_default();
    for prefix in ["invalid type: ", "invalid value: "] {
        if let Some(rest) = text.strip_prefix(prefix) {
            let kind = rest
                .split(['`', '"', ','])
                .next()
                .unwrap_or_default()
                .trim();
            return format!("{prefix}{kind}{expected}{at}");
        }
    }
    if text.starts_with("unknown variant ") {
        return format!("unknown variant{expected}{at}");
    }
    format!("{text}{at}")
}

pub(crate) fn query(request: &Request<Incoming>) -> Vec<(String, String)> {
    request
        .uri()
        .query()
        .map(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn required_param(params: &[(String, String)], name: &str) -> ApiResult<String> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .ok_or_else(|| ApiError::bad_request(format!("missing {name}")))
}

pub(crate) fn prune_params(params: &[(String, String)]) -> ApiResult<(u64, bool)> {
    let older_than_ms = required_param(params, "olderThanMs")?
        .parse::<u64>()
        .map_err(|_| {
            ApiError::bad_request("invalid olderThanMs: expected a whole number of milliseconds")
        })?;
    let dry_run = match optional_param(params, "dryRun").as_deref() {
        None | Some("false" | "0") => false,
        Some("true" | "1") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "invalid dryRun {other:?}: expected true or false"
            )));
        }
    };
    Ok((older_than_ms, dry_run))
}

pub(crate) fn known_params(
    params: &[(String, String)],
    allowed: &[crate::catalog::Param],
) -> ApiResult<()> {
    let Some((unknown, _)) = params
        .iter()
        .find(|(key, _)| !allowed.iter().any(|param| param.name == key))
    else {
        return Ok(());
    };
    let names: Vec<&str> = allowed.iter().map(|param| param.name).collect();
    Err(ApiError::bad_request(if names.is_empty() {
        format!("unknown query parameter {unknown}: this route takes none")
    } else {
        format!(
            "unknown query parameter {unknown}: this route takes {}",
            names.join(", ")
        )
    }))
}

pub(crate) fn optional_param(params: &[(String, String)], name: &str) -> Option<String> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

fn millis_param(params: &[(String, String)], name: &str) -> ApiResult<Option<u64>> {
    optional_param(params, name)
        .map(|value| {
            value.parse::<u64>().map_err(|_| {
                ApiError::bad_request(format!(
                    "invalid {name} {value:?}: expected a whole number of milliseconds"
                ))
            })
        })
        .transpose()
}

pub fn authorized(request: &Request<Incoming>, tokens: &crate::tokens::Tokens) -> bool {
    request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| tokens.accepts(presented.as_bytes()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Listener {
    SecureApi,
    Api,
    Browser,
    Pairing(Option<std::net::IpAddr>),
}

pub(crate) fn closing(mut response: Response<Body>) -> Response<Body> {
    response.headers_mut().insert(
        hyper::header::CONNECTION,
        hyper::header::HeaderValue::from_static("close"),
    );
    response
}

pub struct Api {
    pub service: Arc<Service>,
    pub tokens: Arc<crate::tokens::Tokens>,
}

impl crate::listen::Handler for Api {
    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        listener: Listener,
    ) -> Response<Body> {
        handle(request, self.service.clone(), self.tokens.clone(), listener)
            .await
            .unwrap_or_else(|never| match never {})
    }
}

#[allow(clippy::too_many_lines)]
pub async fn handle(
    request: Request<Incoming>,
    service: Arc<Service>,
    tokens: Arc<crate::tokens::Tokens>,
    listener: Listener,
) -> Result<Response<Body>, Infallible> {
    let pairing = request.method() == hyper::Method::POST && request.uri().path() == "/v1/pair";
    if matches!(listener, Listener::Pairing(_)) && !pairing {
        return Ok(closing(json_response(
            403,
            json!({"error": "forbidden", "message": "this connection has no client certificate, so it may only call POST /v1/pair"}),
        )));
    }
    if pairing && listener != Listener::Browser {
        let peer = match listener {
            Listener::Pairing(peer) => peer,
            Listener::Api | Listener::SecureApi | Listener::Browser => None,
        };
        return Ok(closing(pair::pair(request, service, tokens, peer).await));
    }
    if listener == Listener::Browser && port_proxy::is_wildcard_browser_request(&request, &service)
    {
        return Ok(port_proxy::handle_browser_preview(request, service, &tokens)
            .await
            .unwrap_or_else(|| {
                closing(json_response(
                    404,
                    json!({"error": "not_found", "message": "this listener serves previews only"}),
                ))
            }));
    }
    if listener == Listener::Browser
        && request
            .headers()
            .contains_key(crate::preview_policy::PREVIEW_TOKEN_HEADER)
        && !request.uri().path().starts_with("/v1/preview/")
        && !request.uri().path().starts_with("/v1/dashboard/")
    {
        return Ok(port_proxy::handle_browser_preview(request, service, &tokens)
            .await
            .unwrap_or_else(|| {
                closing(json_response(
                    404,
                    json!({"error": "not_found", "message": "this listener serves previews only"}),
                ))
            }));
    }
    if request.uri().path() == "/healthz" {
        return Ok(closing(json_bytes_response(
            200,
            Bytes::from_static(b"{\"ok\":true}"),
        )));
    }
    if request.uri().path().starts_with("/v1/preview/") {
        let response = preview::preview(request, service, listener == Listener::Browser)
            .await
            .unwrap_or_else(error_response);
        return Ok(if response.status() == 403 {
            closing(response)
        } else {
            response
        });
    }
    if listener == Listener::Browser
        && let Some(path) = request.uri().path().strip_prefix("/v1/dashboard/")
    {
        return Ok(closing(
            dashboard::serve(&service, request.method(), path)
                .await
                .unwrap_or_else(error_response),
        ));
    }
    if listener == Listener::Browser {
        if let Some(response) = port_proxy::handle_browser_preview(request, service, &tokens).await
        {
            return Ok(response);
        }
        return Ok(closing(json_response(
            404,
            json!({"error": "not_found", "message": "this listener serves previews only"}),
        )));
    }
    if crate::preview_policy::parse_port_proxy_route(request.uri().path()).is_some() {
        return Ok(port_proxy::handle_api_port_proxy(request, service, &tokens).await);
    }
    if !authorized(&request, &tokens) {
        return Ok(closing(json_response(401, unauthorized_body())));
    }
    if request.uri().path() == "/v1/preview-verify" {
        return Ok(port_proxy::handle_preview_verify(request, service)
            .await
            .unwrap_or_else(error_response));
    }
    if listener == Listener::SecureApi && request.uri().path().starts_with(transfer::PREFIX) {
        return Ok(transfer::handle(service, request, &tokens)
            .await
            .unwrap_or_else(|error| closing(error_response(error))));
    }
    if request.uri().path() == "/metrics" && request.method() == hyper::Method::GET {
        return Ok(crate::metrics::response(
            crate::metrics::host(&service).await,
        ));
    }
    let response = Box::pin(route(request, service.clone(), listener, &tokens))
        .await
        .unwrap_or_else(error_response);
    if response.status() == 429 {
        service.metrics.refused();
    }
    Ok(response)
}

async fn detached<T, F>(
    service: Arc<Service>,
    operation: impl FnOnce(Arc<Service>) -> F,
) -> ApiResult<T>
where
    T: Send + 'static,
    F: Future<Output = ApiResult<T>> + Send + 'static,
{
    tokio::spawn(operation(service))
        .await
        .map_err(|error| ApiError::Io(std::io::Error::other(error)))?
}

async fn route(
    request: Request<Incoming>,
    service: Arc<Service>,
    listener: Listener,
    tokens: &crate::tokens::Tokens,
) -> ApiResult<Response<Body>> {
    let Some(resolved) = crate::catalog::resolve(request.method(), request.uri().path()) else {
        return Err(ApiError::Status(404, "route not found".into()));
    };
    known_params(&query(&request), resolved.query)?;
    if matches!(
        resolved.operation,
        Operation::ReadFile | Operation::ListFiles | Operation::Screenshot | Operation::UiTree
    ) {
        let entry = service
            .entry(resolved.id.as_deref().expect("sandbox read"))
            .await?;
        return entry
            .guest_read(dispatch(request, service, resolved, listener, tokens))
            .await;
    }
    dispatch(request, service, resolved, listener, tokens).await
}

async fn handle_prune_stopped(
    request: &Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let (older_than_ms, dry_run) = prune_params(&params)?;
    if let Some(host) = optional_param(&params, "host")
        && host != service.host_id()
    {
        return Err(ApiError::bad_request(format!(
            "this is host {}, not {host}",
            service.host_id()
        )));
    }
    let pruned = tokio::spawn(async move { service.prune_stopped(older_than_ms, dry_run).await })
        .await
        .map_err(|error| ApiError::Status(500, format!("the prune failed: {error}")))??;
    Ok(json_typed_response(200, &pruned))
}

async fn handle_access_log(
    request: &Request<Incoming>,
    service: &Service,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let now = crate::service::now_ms();
    let number = |name: &str, default: u64| -> ApiResult<u64> {
        optional_param(&params, name).map_or(Ok(default), |value| {
            value
                .parse()
                .map_err(|_| ApiError::Status(400, format!("invalid {name}")))
        })
    };
    let since_ms = number("sinceMs", now.saturating_sub(2 * 3_600_000))?;
    let until_ms = number("untilMs", now)?;
    let limit = usize::try_from(number("limit", 10_000)?).unwrap_or(usize::MAX);
    let cursor = optional_param(&params, "cursor")
        .map(|value| crate::access_log::Cursor::parse(&value).ok_or_else(ApiError::invalid_cursor))
        .transpose()?;
    let bytes = service
        .access_entries_json(since_ms, until_ms, limit, cursor)
        .await?;
    Ok(json_bytes_response(200, bytes))
}

async fn handle_events(
    request: &Request<Incoming>,
    service: &Service,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let limit = optional_param(&params, "limit")
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| ApiError::bad_request("invalid limit"))
        })
        .transpose()?
        .unwrap_or(crate::events::DEFAULT_PAGE);
    let cursor = optional_param(&params, "cursor")
        .map(|value| crate::events::EventCursor::parse(&value).ok_or_else(ApiError::invalid_cursor))
        .transpose()?;
    let bytes = service.events_page_json(cursor, limit).await?;
    Ok(json_bytes_response(200, bytes))
}

async fn handle_create(
    request: Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    let body: CreateRequest = read_json(request.into_body()).await?;
    if body.start {
        return exec::launch(service, body, false, |_, summary| async move {
            Ok(json_typed_response(200, &summary))
        })
        .await;
    }
    if body.wait_ms > 0 {
        return Err(ApiError::bad_request("waitMs needs start"));
    }
    let (reply, response) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if let Err(Ok(summary)) = reply.send(service.create(body, false).await) {
            exec::discard(&service, &summary.meta.id, false).await;
        }
    });
    let summary = response
        .await
        .map_err(|error| ApiError::Io(std::io::Error::other(error)))??;
    Ok(json_typed_response(200, &summary))
}

#[derive(serde::Serialize)]
struct ListResponse {
    sandboxes: Vec<crate::model::Summary>,
    truncated: bool,
}

#[derive(serde::Serialize)]
struct ForkResponse {
    sandboxes: Vec<crate::model::Summary>,
}

async fn handle_list(request: &Request<Incoming>, service: &Service) -> ApiResult<Response<Body>> {
    let params = query(request);
    let limit = optional_param(&params, "limit")
        .map(|value| {
            value.parse::<usize>().map_err(|_| {
                ApiError::bad_request(format!(
                    "invalid limit {value:?}: expected a whole number of 0 or more"
                ))
            })
        })
        .transpose()?
        .unwrap_or(1000);
    let filter = crate::model::label_filter(
        params
            .iter()
            .filter(|(key, _)| key == "label")
            .map(|(_, value)| value.as_str()),
    )
    .map_err(ApiError::bad_request)?;
    let idle = match optional_param(&params, "idle").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "invalid idle {other:?}: expected true or false"
            )));
        }
    };
    let idle_for_ms = millis_param(&params, "idleForMs")?;
    if idle_for_ms.is_some() && !idle {
        return Err(ApiError::bad_request("idleForMs needs idle=true"));
    }
    let idle_ms = idle.then(|| idle_for_ms.unwrap_or(0));
    let (sandboxes, truncated) = service.list(&filter, idle_ms, limit).await?;
    Ok(json_typed_response(
        200,
        &ListResponse {
            sandboxes,
            truncated,
        },
    ))
}

async fn handle_delete(
    request: &Request<Incoming>,
    service: Arc<Service>,
    id: String,
) -> ApiResult<Response<Body>> {
    let params = query(request);
    let revision = optional_param(&params, "ifRevision");
    let unchanged = optional_param(&params, "ifStoppedAtMs")
        .map(|value| {
            value.parse::<u64>().map_err(|_| {
                ApiError::bad_request("invalid ifStoppedAtMs: expected a whole number")
            })
        })
        .transpose()?;
    if revision.is_some() && unchanged.is_none() {
        return Err(ApiError::bad_request("ifRevision requires ifStoppedAtMs"));
    }
    detached(service, move |service| async move {
        match unchanged {
            Some(stopped_at_ms) => {
                service
                    .delete_unchanged(&id, stopped_at_ms, revision.as_deref())
                    .await
            }
            None => service.delete(&id).await,
        }
    })
    .await?;
    Ok(json_bytes_response(
        200,
        Bytes::from_static(b"{\"deleted\":true}"),
    ))
}

async fn handle_expose(
    request: Request<Incoming>,
    service: &Service,
    id: String,
) -> ApiResult<Response<Body>> {
    let body: crate::model::PreviewRequest = read_json(request.into_body()).await?;
    service.entry(&id).await?.touch();
    let exp_ms = crate::service::now_ms() + u64::from(body.ttl_seconds.clamp(1, 3600)) * 1000;
    let token = service.preview_key.sign(&crate::preview::PreviewClaims {
        sandbox_id: id.clone(),
        port: body.port,
        exp_ms,
        host_view: false,
        view: false,
        access: crate::preview::Access::Control,
    });
    let path = format!("/v1/preview/{token}/");
    let proxy_path = format!("/v1/sandboxes/{id}/ports/{}/proxy/", body.port);
    let mut payload = json!({
        "url": service.public_link(&path),
        "path": path,
        "token": token,
        "proxyPath": proxy_path,
        "expiresAtMs": exp_ms,
    });
    if let Some(domain) = service.preview_wildcard_domain() {
        let label = format!("{}-{id}", body.port);
        if crate::preview_policy::parse_port_sandbox_label(label.as_bytes()).is_some() {
            let origin = crate::preview_policy::wildcard_origin(
                service.public_url().as_deref(),
                &domain,
                &label,
            );
            payload["wildcardUrl"] = json!(format!("{origin}/"));
            payload["bootstrapUrl"] = json!(format!(
                "{origin}{}?token={token}",
                crate::preview_policy::BOOTSTRAP_PATH
            ));
        }
    }
    Ok(json_response(200, payload))
}

async fn dispatch_daemon(
    request: Request<Incoming>,
    service: Arc<Service>,
    operation: Operation,
    listener: Listener,
    tokens: &crate::tokens::Tokens,
) -> ApiResult<Response<Body>> {
    match operation {
        Operation::Commands => Ok(json_bytes_response(200, crate::catalog::catalog_bytes())),
        Operation::Images => Ok(json_response(200, json!({"images": service.image_names()}))),
        Operation::Capacity => {
            let mut value = capacity(
                service.runtime.capacity(),
                service.max_running_source(),
                service.drain(),
            );
            if let Some(disk) = service.disk().await {
                value["disk"] = json!(disk);
            }
            Ok(json_response(200, value))
        }
        Operation::PruneStopped => handle_prune_stopped(&request, service).await,
        Operation::Drain => {
            let strict = match optional_param(&query(&request), "strict").as_deref() {
                None | Some("false" | "0") => false,
                Some("true" | "1") => true,
                Some(other) => {
                    return Err(ApiError::bad_request(format!(
                        "invalid strict {other:?}: expected true or false"
                    )));
                }
            };
            service.set_drain(crate::service::Drain::On { strict });
            Ok(json_response(
                200,
                json!({"draining": true, "strict": strict}),
            ))
        }
        Operation::Undrain => {
            service.set_drain(crate::service::Drain::Off);
            Ok(json_response(200, json!({"draining": false})))
        }
        Operation::Info => {
            let mut info = service.info();
            info.disk = service.disk().await;
            Ok(json_typed_response(200, &info))
        }
        Operation::AccessLog => handle_access_log(&request, &service).await,
        Operation::Events => handle_events(&request, &service).await,
        Operation::Create => handle_create(request, service).await,
        Operation::List => handle_list(&request, &service).await,
        Operation::DeleteSecrets => {
            let body: DeleteSecretsRequest = read_json(request.into_body()).await?;
            let deleted = service.delete_secrets(&body.names).await?;
            Ok(json_response(200, json!({"deletedNames": deleted})))
        }
        Operation::Dashboard => Ok(dashboard::mint(
            &service,
            &read_json(request.into_body()).await?,
        )),
        Operation::Run => {
            let body: RunRequest = read_json(request.into_body()).await?;
            exec::run(service, body).await
        }
        Operation::CreateCheckpoint => checkpoints::create(request, service).await,
        Operation::ListCheckpoints => Ok(checkpoints::list(&service)),
        Operation::ImportCheckpoint => {
            let params = query(&request);
            checkpoints::validate_checkpoint_host_param(
                &service,
                optional_param(&params, "host").as_deref(),
            )?;
            checkpoints::import(request, service, listener, tokens).await
        }
        Operation::Import => {
            let moved_from = optional_param(&query(&request), "movedFrom");
            let (reader, draining) = files::body_reader(request.into_body());
            match service.import(reader, moved_from).await {
                Ok(summary) => Ok(json_typed_response(200, &summary)),
                Err(error) => {
                    let _ = tokio::time::timeout(files::UPLOAD_IDLE, draining).await;
                    Ok(closing(error_response(error)))
                }
            }
        }
        _ => unreachable!("non-daemon operation routed to dispatch_daemon"),
    }
}

async fn dispatch_lifecycle(
    request: Request<Incoming>,
    service: Arc<Service>,
    operation: Operation,
    id: String,
) -> ApiResult<Response<Body>> {
    match operation {
        Operation::Get => {
            let entry = service.entry(&id).await?;
            Ok(json_typed_response(200, &service.summary(&entry)?))
        }
        Operation::Update => {
            let body: UpdateRequest = read_json(request.into_body()).await?;
            Ok(json_typed_response(200, &service.update(&id, body).await?))
        }
        Operation::Delete => handle_delete(&request, service, id).await,
        Operation::Start => {
            let summary = detached(
                service,
                move |service| async move { service.start(&id).await },
            )
            .await?;
            Ok(json_typed_response(200, &summary))
        }
        Operation::Stop => {
            let idle_ms = millis_param(&query(&request), "ifIdleForMs")?;
            let summary = detached(service, move |service| async move {
                match idle_ms {
                    Some(idle_ms) => service.stop_if_idle(&id, idle_ms).await,
                    None => service.stop(&id).await,
                }
            })
            .await?;
            Ok(json_typed_response(200, &summary))
        }
        Operation::Pause => {
            let summary = detached(
                service,
                move |service| async move { service.pause(&id).await },
            )
            .await?;
            Ok(json_typed_response(200, &summary))
        }
        Operation::Resume => {
            let summary = detached(
                service,
                move |service| async move { service.resume(&id).await },
            )
            .await?;
            Ok(json_typed_response(200, &summary))
        }
        Operation::Hibernate => {
            let idle_ms = millis_param(&query(&request), "ifIdleForMs")?;
            let summary = detached(service, move |service| async move {
                service.hibernate(&id, idle_ms).await
            })
            .await?;
            Ok(json_typed_response(200, &summary))
        }
        Operation::Fork => {
            let body: crate::model::ForkRequest = read_json(request.into_body()).await?;
            if body.host.is_some() {
                return Err(ApiError::bad_request("fork host requires a fleet"));
            }
            let sandboxes = detached(service, move |service| async move {
                service.fork(&id, body).await
            })
            .await?;
            Ok(json_typed_response(200, &ForkResponse { sandboxes }))
        }
        Operation::Reset => checkpoints::reset(request, service, id).await,
        Operation::GetCheckpoint => checkpoints::get(&service, &id),
        Operation::DeleteCheckpoint => {
            let params = query(&request);
            checkpoints::validate_checkpoint_host_param(
                &service,
                optional_param(&params, "host").as_deref(),
            )?;
            checkpoints::delete(service, id).await
        }
        Operation::ExportCheckpoint => {
            let params = query(&request);
            checkpoints::validate_checkpoint_host_param(
                &service,
                optional_param(&params, "host").as_deref(),
            )?;
            checkpoints::export(service, &id).await
        }
        _ => unreachable!("non-lifecycle operation routed to dispatch_lifecycle"),
    }
}

async fn dispatch_sandbox(
    mut request: Request<Incoming>,
    service: Arc<Service>,
    resolved: crate::catalog::Resolved,
    id: String,
) -> ApiResult<Response<Body>> {
    match resolved.operation {
        Operation::SetSecrets => {
            let body: SecretsRequest = read_json(request.into_body()).await?;
            let mounted = service.put_secrets(&id, body.secrets).await?;
            Ok(json_response(200, json!({"mountedEnvVars": mounted})))
        }
        Operation::Expose => handle_expose(request, &service, id).await,
        Operation::PortProxy => Err(ApiError::Status(404, "route not found".into())),
        operation @ (Operation::BrowserTabs
        | Operation::BrowserOpen
        | Operation::BrowserActivate
        | Operation::BrowserClose
        | Operation::BrowserNavigate
        | Operation::BrowserSnapshot
        | Operation::BrowserClick
        | Operation::BrowserType) => {
            crate::browser::handle(&service, &id, operation, resolved.tab_id, request).await
        }
        Operation::Desktop => {
            let body: crate::model::DesktopRequest = read_json(request.into_body()).await?;
            desktop::desktop(&service, id, body).await
        }
        operation @ (Operation::Screenshot
        | Operation::Action
        | Operation::Actions
        | Operation::Click
        | Operation::Hover
        | Operation::Drag
        | Operation::Scroll
        | Operation::Type
        | Operation::Key
        | Operation::UiTree) => crate::desktop::handle(&service, operation, &id, request).await,
        Operation::Exec => {
            let body: ExecRequest = read_json(request.into_body()).await?;
            exec::exec(service, &id, body, false).await
        }
        Operation::Shell => {
            let upgrading = request
                .headers()
                .get(hyper::header::UPGRADE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.eq_ignore_ascii_case(crate::terminal::PROTOCOL));
            if !upgrading {
                return Err(ApiError::Status(
                    426,
                    "shell is interactive: use the kumoba CLI 0.3 or later, or upgrade the connection to kumoba-shell.v1".into(),
                ));
            }
            let upgrade = hyper::upgrade::on(&mut request);
            let body: crate::model::ShellRequest = read_json(request.into_body()).await?;
            exec::shell(service, id, body, upgrade).await
        }
        Operation::ReadFile => {
            let params = query(&request);
            let user = optional_param(&params, "user");
            files::download(service, &id, &required_param(&params, "path")?, user).await
        }
        Operation::WriteFile => {
            let params = query(&request);
            let path = required_param(&params, "path")?;
            let user = optional_param(&params, "user");
            files::upload(service, &id, &path, user.as_deref(), request.into_body()).await
        }
        Operation::Export => files::export(service, &id).await,
        Operation::ListFiles => {
            let params = query(&request);
            let (_operation, agent, _) = service.running_agent(&id, None, false).await?;
            let user = optional_param(&params, "user");
            let entries = agent
                .list(&required_param(&params, "path")?, user.as_deref())
                .await?;
            Ok(json_response(200, json!({"entries": entries})))
        }
        _ => unreachable!("non-sandbox operation routed to dispatch_sandbox"),
    }
}

async fn dispatch(
    request: Request<Incoming>,
    service: Arc<Service>,
    resolved: crate::catalog::Resolved,
    listener: Listener,
    tokens: &crate::tokens::Tokens,
) -> ApiResult<Response<Body>> {
    match resolved.operation {
        Operation::Commands
        | Operation::Images
        | Operation::Capacity
        | Operation::PruneStopped
        | Operation::Drain
        | Operation::Undrain
        | Operation::Info
        | Operation::AccessLog
        | Operation::Events
        | Operation::Create
        | Operation::List
        | Operation::DeleteSecrets
        | Operation::Dashboard
        | Operation::Run
        | Operation::Import
        | Operation::CreateCheckpoint
        | Operation::ListCheckpoints
        | Operation::ImportCheckpoint => {
            Box::pin(dispatch_daemon(
                request,
                service,
                resolved.operation,
                listener,
                tokens,
            ))
            .await
        }
        Operation::Get
        | Operation::Update
        | Operation::Delete
        | Operation::Start
        | Operation::Stop
        | Operation::Pause
        | Operation::Resume
        | Operation::Hibernate
        | Operation::Fork
        | Operation::Reset
        | Operation::GetCheckpoint
        | Operation::DeleteCheckpoint
        | Operation::ExportCheckpoint => {
            let id = resolved.id.unwrap_or_default();
            Box::pin(dispatch_lifecycle(request, service, resolved.operation, id)).await
        }
        _ => {
            let id = resolved.id.clone().unwrap_or_default();
            Box::pin(dispatch_sandbox(request, service, resolved, id)).await
        }
    }
}

fn capacity(
    capacity: kumoba::Capacity,
    source: crate::max_running::Source,
    drain: crate::service::Drain,
) -> Value {
    let mut value = json!({
        "running": capacity.running,
        "maxRunning": capacity.max_running,
        "maxRunningSource": source,
        "memoryMibInUse": capacity.memory_mib_in_use,
        "draining": drain.is_on(),
        "drainStrict": drain.is_strict(),
    });
    if let Some(budget) = capacity.memory_mib_budget {
        value["memoryMibBudget"] = budget.into();
    }
    if cfg!(target_os = "macos") {
        value["macosRunning"] = capacity.macos_running.into();
        value["macosMaxRunning"] = capacity.macos_max_running.into();
    }
    value
}

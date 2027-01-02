use super::{Body, closing, full, json_response};
use crate::{
    preview_policy::{
        self, AuthMode, BOOTSTRAP_PATH, BOOTSTRAP_QUERY_TOKEN, PREVIEW_TOKEN_HEADER,
        RequestHeaderDecision,
    },
    service::{ApiError, ApiResult, Service},
};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri, Version,
    body::{Frame, Incoming},
    header::{HeaderName, HeaderValue},
};
use serde_json::json;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

const PROXY_RESUME_TIMEOUT: Duration = Duration::from_secs(30);
const PROXY_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct UploadBody<B> {
    inner: B,
    max_bytes: Option<u64>,
    remaining: u64,
    exceeded: Arc<AtomicBool>,
    progress: tokio::sync::watch::Sender<tokio::time::Instant>,
    client_waiting: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    done: Arc<tokio::sync::Notify>,
}

impl<B: hyper::body::Body> UploadBody<B> {
    fn new(
        inner: B,
        max_bytes: u64,
        exceeded: Arc<AtomicBool>,
        progress: tokio::sync::watch::Sender<tokio::time::Instant>,
        client_waiting: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
        done: Arc<tokio::sync::Notify>,
    ) -> Self {
        if inner.is_end_stream() {
            finished.store(true, Ordering::Release);
            done.notify_waiters();
        }
        Self {
            inner,
            max_bytes: (max_bytes > 0).then_some(max_bytes),
            remaining: max_bytes,
            exceeded,
            progress,
            client_waiting,
            finished,
            done,
        }
    }

    fn mark_done(&self) {
        self.client_waiting.store(false, Ordering::Release);
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.done.notify_waiters();
        }
    }
}

impl<B> hyper::body::Body for UploadBody<B>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Pending => {
                this.client_waiting.store(true, Ordering::Release);
                Poll::Pending
            }
            Poll::Ready(None) => {
                this.mark_done();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(error))) => {
                this.mark_done();
                Poll::Ready(Some(Err(error.into())))
            }
            Poll::Ready(Some(Ok(frame))) => {
                this.client_waiting.store(false, Ordering::Release);
                let _ = this.progress.send(tokio::time::Instant::now());
                if this.max_bytes.is_some()
                    && let Some(data) = frame.data_ref()
                {
                    let len = data.len() as u64;
                    if len > this.remaining {
                        this.exceeded.store(true, Ordering::Release);
                        this.mark_done();
                        return Poll::Ready(Some(Err(Box::new(std::io::Error::other(
                            "proxy request body too large",
                        )))));
                    }
                    this.remaining -= len;
                }
                if this.inner.is_end_stream() {
                    this.mark_done();
                }
                Poll::Ready(Some(Ok(frame)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

struct GuardedBody<G> {
    inner: Incoming,
    idle_timeout: Duration,
    idle: Pin<Box<tokio::time::Sleep>>,
    _keep: G,
}

impl<G> GuardedBody<G> {
    fn new(inner: Incoming, keep: G, idle_timeout: Duration) -> Self {
        Self {
            inner,
            idle_timeout,
            idle: Box::pin(tokio::time::sleep(idle_timeout)),
            _keep: keep,
        }
    }
}

impl<G: Unpin> hyper::body::Body for GuardedBody<G> {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                this.idle
                    .as_mut()
                    .reset(tokio::time::Instant::now() + this.idle_timeout);
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(std::io::Error::other(error)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => match this.idle.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Some(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "guest proxy went quiet",
                )))),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

fn declared_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
}

pub(crate) fn is_daemon_auth_header(value: &HeaderValue, tokens: &crate::tokens::Tokens) -> bool {
    let Ok(text) = value.to_str() else {
        return false;
    };
    let trimmed = text.trim();
    if tokens.accepts(trimmed.as_bytes()) {
        return true;
    }
    if let Some((scheme, rest)) = trimmed.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
    {
        return tokens.accepts(rest.trim().as_bytes());
    }
    false
}

fn build_guest_headers(
    incoming: &HeaderMap,
    auth: AuthMode,
    upgrading: bool,
    port: u16,
    is_https: bool,
    tokens: &crate::tokens::Tokens,
) -> ApiResult<HeaderMap> {
    let conn_tokens = preview_policy::connection_header_tokens(incoming);
    let mut out = HeaderMap::with_capacity(incoming.len() + 3);
    let mut forwarded_auth: Option<HeaderValue> = None;
    let mut original_host: Option<HeaderValue> = None;
    let mut has_forwarded_host = false;
    let mut has_forwarded_proto = false;

    for (name, value) in incoming {
        let lower = name.as_str();
        if name == hyper::header::HOST {
            original_host = Some(value.clone());
        } else if lower.eq_ignore_ascii_case("x-forwarded-host") {
            has_forwarded_host = true;
        } else if lower.eq_ignore_ascii_case("x-forwarded-proto") {
            has_forwarded_proto = true;
        }

        let in_conn = conn_tokens.iter().any(|token| token == lower);
        let is_daemon_credential =
            name == hyper::header::AUTHORIZATION && is_daemon_auth_header(value, tokens);
        match preview_policy::decide_request_header(
            lower.as_bytes(),
            auth,
            upgrading,
            in_conn,
            is_daemon_credential,
        ) {
            RequestHeaderDecision::Strip => {}
            RequestHeaderDecision::PromoteToAuthorization => {
                if !is_daemon_auth_header(value, tokens) {
                    forwarded_auth = Some(value.clone());
                }
            }
            RequestHeaderDecision::Forward => {
                if name == hyper::header::COOKIE {
                    if let Some(filtered) =
                        preview_policy::strip_bootstrap_cookie_bytes(value.as_bytes())
                        && let Ok(header_val) = HeaderValue::from_bytes(&filtered)
                    {
                        out.append(hyper::header::COOKIE, header_val);
                    }
                } else {
                    out.append(name.clone(), value.clone());
                }
            }
        }
    }

    if let Some(auth_value) = forwarded_auth {
        out.insert(hyper::header::AUTHORIZATION, auth_value);
    }

    let host_val = HeaderValue::from_str(&format!("127.0.0.1:{port}"))
        .map_err(|error| ApiError::Status(500, error.to_string()))?;
    out.insert(hyper::header::HOST, host_val);
    out.insert(
        hyper::header::CONNECTION,
        HeaderValue::from_static(if upgrading { "Upgrade" } else { "close" }),
    );
    if !has_forwarded_host && let Some(orig_host) = original_host {
        out.insert(HeaderName::from_static("x-forwarded-host"), orig_host);
    }
    if !has_forwarded_proto {
        out.insert(
            HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static(if is_https { "https" } else { "http" }),
        );
    }

    Ok(out)
}

fn filter_response_headers(incoming: &HeaderMap, is_101: bool, is_wildcard: bool) -> HeaderMap {
    let conn_tokens = preview_policy::connection_header_tokens(incoming);
    let mut out = HeaderMap::with_capacity(incoming.len() + 2);
    for (name, value) in incoming {
        let lower = name.as_str();
        let in_conn = conn_tokens.iter().any(|token| token == lower);
        if preview_policy::should_forward_response_header(lower.as_bytes(), is_101, in_conn) {
            if is_wildcard && name == hyper::header::SET_COOKIE {
                if let Some(sanitized) =
                    preview_policy::sanitize_guest_set_cookie_bytes(value.as_bytes())
                    && let Ok(header_val) = HeaderValue::from_bytes(&sanitized)
                {
                    out.append(hyper::header::SET_COOKIE, header_val);
                }
            } else {
                out.append(name.clone(), value.clone());
            }
        }
    }
    if !is_101 {
        out.insert(
            hyper::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        out.insert(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        );
    }
    out
}

pub(super) struct RelayOptions<'a> {
    pub guest_path: &'a str,
    pub port: u16,
    pub auth: AuthMode,
    pub max_body_bytes: u64,
    pub head_timeout: Option<Duration>,
    pub idle_timeout: Duration,
    pub is_https: bool,
    pub is_wildcard: bool,
    pub tokens: &'a crate::tokens::Tokens,
}

#[allow(clippy::too_many_lines)]
pub(super) async fn relay_port_request<B, C, F, G>(
    mut request: Request<B>,
    connect: C,
    opts: RelayOptions<'_>,
    keep: G,
) -> ApiResult<Response<Body>>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<BoxError>,
    C: FnOnce() -> F,
    F: Future<Output = ApiResult<tokio::net::UnixStream>>,
    G: Send + Sync + Unpin + 'static,
{
    let upgrading =
        preview_policy::is_websocket_upgrade_request(request.method(), request.headers());
    if !upgrading
        && opts.max_body_bytes > 0
        && let Some(declared) = declared_content_length(request.headers())
        && declared > opts.max_body_bytes
    {
        return Err(ApiError::Status(413, "proxy request body too large".into()));
    }

    let client_upgrade = upgrading.then(|| hyper::upgrade::on(&mut request));
    let target = match request.uri().query() {
        Some(query) => format!("{}?{query}", opts.guest_path),
        None => opts.guest_path.to_string(),
    };
    let target_uri: Uri = target
        .parse()
        .map_err(|_| ApiError::bad_request("invalid proxy path"))?;
    let guest_headers = build_guest_headers(
        request.headers(),
        opts.auth,
        upgrading,
        opts.port,
        opts.is_https,
        opts.tokens,
    )?;
    let (parts, incoming_body) = request.into_parts();

    let body_too_large = Arc::new(AtomicBool::new(false));
    let client_waiting = Arc::new(AtomicBool::new(false));
    let body_finished = Arc::new(AtomicBool::new(upgrading));
    let body_done = Arc::new(tokio::sync::Notify::new());
    let (progress_tx, mut progress_rx) = tokio::sync::watch::channel(tokio::time::Instant::now());
    let guest_body: http_body_util::combinators::UnsyncBoxBody<Bytes, BoxError> = if upgrading {
        body_done.notify_waiters();
        Empty::<Bytes>::new()
            .map_err(|never| -> BoxError { match never {} })
            .boxed_unsync()
    } else {
        UploadBody::new(
            incoming_body,
            opts.max_body_bytes,
            body_too_large.clone(),
            progress_tx,
            client_waiting.clone(),
            body_finished.clone(),
            body_done.clone(),
        )
        .boxed_unsync()
    };

    let mut guest_req = Request::new(guest_body);
    *guest_req.method_mut() = parts.method;
    *guest_req.uri_mut() = target_uri;
    *guest_req.version_mut() = Version::HTTP_11;
    *guest_req.headers_mut() = guest_headers;

    let tunnel = connect().await?;
    let (mut sender, conn_handle) = crate::dial::handshake_abortable(tunnel)
        .await
        .map_err(|error| ApiError::Status(502, format!("guest proxy handshake failed: {error}")))?;
    let mut conn_guard = AbortOnDrop(Some(conn_handle));

    let send_fut = sender.send_request(guest_req);
    let watchdog = async {
        if !body_finished.load(Ordering::Acquire) {
            let mut last_progress = *progress_rx.borrow_and_update();
            loop {
                if body_finished.load(Ordering::Acquire) {
                    break;
                }
                let deadline = last_progress + opts.idle_timeout;
                tokio::select! {
                    () = body_done.notified() => {
                        if body_finished.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    changed = progress_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        last_progress = *progress_rx.borrow_and_update();
                    }
                    () = tokio::time::sleep_until(deadline) => {
                        if client_waiting.load(Ordering::Acquire) {
                            return (408u16, "proxy request upload timed out waiting for client");
                        }
                        return (504u16, "proxy upload stalled without progress");
                    }
                }
            }
        }
        match opts.head_timeout {
            Some(timeout) => {
                tokio::time::sleep(timeout).await;
                (504u16, "guest proxy did not respond in time")
            }
            None => std::future::pending::<(u16, &'static str)>().await,
        }
    };

    let mut guest_response = tokio::select! {
        result = send_fut => match result {
            Ok(response) => response,
            Err(error) => {
                if body_too_large.load(Ordering::Acquire) {
                    return Err(ApiError::Status(413, "proxy request body too large".into()));
                }
                return Err(ApiError::Status(
                    502,
                    format!("guest proxy failed: {error}"),
                ));
            }
        },
        (status, message) = watchdog => {
            // `conn_guard` aborts the guest connection task on drop, releasing the socket and
            // `keep` (`OperationGuard`) immediately.
            return Err(ApiError::Status(status, message.into()));
        }
    };
    let status = guest_response.status();
    let is_101 = status == StatusCode::SWITCHING_PROTOCOLS;
    if is_101 && client_upgrade.is_none() {
        return Err(ApiError::Status(
            502,
            "guest returned unexpected 101 Switching Protocols".into(),
        ));
    }
    let out_headers = filter_response_headers(guest_response.headers(), is_101, opts.is_wildcard);

    if is_101 {
        conn_guard.disarm();
        let guest_upgrade = hyper::upgrade::on(&mut guest_response);
        if let Some(client_upgrade) = client_upgrade {
            tokio::spawn(async move {
                let _keep = keep;
                let Ok(client) = client_upgrade.await else {
                    return;
                };
                let Ok(guest) = guest_upgrade.await else {
                    return;
                };
                let mut client = hyper_util::rt::TokioIo::new(client);
                let mut guest = hyper_util::rt::TokioIo::new(guest);
                let _ = tokio::io::copy_bidirectional(&mut client, &mut guest).await;
            });
        }
        let mut response = Response::new(full(Bytes::new()));
        *response.status_mut() = status;
        *response.headers_mut() = out_headers;
        return Ok(response);
    }

    // Keep `conn_guard` attached to the response body so that if the guest sent
    // response headers early and stopped reading a large upload, completing or
    // dropping/timing-out the response aborts the guest connection task instead
    // of leaking the socket and listener permit.
    let mut response = Response::new(
        GuardedBody::new(
            guest_response.into_body(),
            (keep, conn_guard),
            opts.idle_timeout,
        )
        .boxed(),
    );
    *response.status_mut() = status;
    *response.headers_mut() = out_headers;
    Ok(response)
}

fn verify_token_for_target(
    service: &Service,
    token: &str,
    sandbox_id: &str,
    port: u16,
) -> ApiResult<crate::preview::PreviewClaims> {
    let now = crate::service::now_ms();
    let claims = service
        .preview_key
        .verify(token, now)
        .ok_or_else(|| ApiError::Status(403, "preview token is invalid or expired".into()))?;
    if !preview_policy::claims_authorize_target(
        claims.sandbox_id.as_bytes(),
        claims.port,
        claims.exp_ms,
        claims.access == crate::preview::Access::Control,
        claims.host_view,
        sandbox_id.as_bytes(),
        port,
        now,
    ) {
        return Err(ApiError::Status(
            403,
            "preview token does not authorize this sandbox and port".into(),
        ));
    }
    Ok(claims)
}

fn preview_token_header(headers: &HeaderMap) -> Option<Result<&str, ApiError>> {
    headers.get(PREVIEW_TOKEN_HEADER).map(|value| {
        value
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| ApiError::Status(403, "preview token header is invalid".into()))
    })
}

/// Handle `ALL /v1/sandboxes/{id}/ports/{port}/proxy` and `.../proxy/{*path}` on the API listener.
pub(super) async fn handle_api_port_proxy(
    request: Request<Incoming>,
    service: Arc<Service>,
    tokens: &crate::tokens::Tokens,
) -> Response<Body> {
    let path = request.uri().path().to_string();
    let Some(route) = preview_policy::parse_port_proxy_route(&path) else {
        return super::error_response(ApiError::Status(404, "route not found".into()));
    };
    let sandbox_id = route.sandbox_id.to_string();
    let guest_path = route.guest_path;
    let port_raw = route.port_raw.to_string();

    let (auth, port) = if let Some(token_result) = preview_token_header(request.headers()) {
        let token = match token_result {
            Ok(token) => token.to_string(),
            Err(error) => return closing(super::error_response(error)),
        };
        let Some(port) = preview_policy::parse_port_str(&port_raw) else {
            return closing(super::error_response(ApiError::Status(
                403,
                "preview token does not authorize this sandbox and port".into(),
            )));
        };
        if let Err(error) = verify_token_for_target(&service, &token, &sandbox_id, port) {
            return closing(super::error_response(error));
        }
        (AuthMode::PreviewToken, port)
    } else {
        if !super::authorized(&request, tokens) {
            return closing(json_response(401, super::unauthorized_body()));
        }
        let Some(port) = preview_policy::parse_port_str(&port_raw) else {
            return super::error_response(ApiError::bad_request(format!(
                "invalid port {port_raw:?}: expected a port from 1 to 65535"
            )));
        };
        (AuthMode::BearerToken, port)
    };

    let result = proxy_to_sandbox(
        request,
        service,
        &sandbox_id,
        port,
        &guest_path,
        auth,
        false,
        tokens,
    )
    .await;
    result.unwrap_or_else(super::error_response)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifyPreviewTokenRequest {
    token: String,
    sandbox_id: String,
    port: u16,
}

/// Handle authenticated `POST /v1/preview-verify` (used by `kumobad fleet` to cryptographically
/// verify preview token signatures on the owning host before issuing wildcard bootstrap cookies).
pub(super) async fn handle_preview_verify(
    request: Request<Incoming>,
    service: Arc<Service>,
) -> ApiResult<Response<Body>> {
    if request.method() != Method::POST {
        return Err(ApiError::Status(404, "route not found".into()));
    }
    let body: VerifyPreviewTokenRequest = super::read_json(request.into_body()).await?;
    let claims = verify_token_for_target(&service, &body.token, &body.sandbox_id, body.port)?;
    Ok(json_response(200, json!({ "expMs": claims.exp_ms })))
}

#[allow(clippy::too_many_arguments)]
async fn proxy_to_sandbox(
    request: Request<Incoming>,
    service: Arc<Service>,
    sandbox_id: &str,
    port: u16,
    guest_path: &str,
    auth: AuthMode,
    is_wildcard: bool,
    tokens: &crate::tokens::Tokens,
) -> ApiResult<Response<Body>> {
    let (operation, agent) = service
        .preview_agent(sandbox_id, PROXY_RESUME_TIMEOUT)
        .await?;
    let max_body_bytes = service.proxy_max_body_bytes();
    let head_timeout = service.proxy_head_timeout();
    let idle_timeout = PROXY_IDLE_TIMEOUT;
    let is_https = service.preview_is_https();
    relay_port_request(
        request,
        || async { Ok(agent.connect(port).await?) },
        RelayOptions {
            guest_path,
            port,
            auth,
            max_body_bytes,
            head_timeout,
            idle_timeout,
            is_https,
            is_wildcard,
            tokens,
        },
        operation,
    )
    .await
}

fn bootstrap_redirect_response(
    cookie: &str,
    location: &str,
    status: StatusCode,
) -> ApiResult<Response<Body>> {
    Response::builder()
        .status(status)
        .header(hyper::header::LOCATION, location)
        .header(hyper::header::SET_COOKIE, cookie)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .body(full(Bytes::new()))
        .map_err(|error| ApiError::Status(500, error.to_string()))
}

fn bootstrap_ok_response(cookie: &str) -> ApiResult<Response<Body>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .header(hyper::header::SET_COOKIE, cookie)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .body(full(Bytes::from_static(b"{\"ok\":true}")))
        .map_err(|error| ApiError::Status(500, error.to_string()))
}

fn strip_query_token(path: &str, query: &str) -> String {
    let kept: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key != BOOTSTRAP_QUERY_TOKEN)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        return path.to_string();
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &kept {
        serializer.append_pair(key, value);
    }
    format!("{path}?{}", serializer.finish())
}

fn handle_wildcard_bootstrap(
    request: &Request<Incoming>,
    service: &Service,
    sandbox_id: &str,
    port: u16,
) -> ApiResult<Response<Body>> {
    let params = super::query(request);
    let token = match preview_token_header(request.headers()) {
        Some(result) => result?.to_string(),
        None => super::optional_param(&params, "token")
            .ok_or_else(|| ApiError::Status(403, "preview token is required".into()))?,
    };
    let claims = verify_token_for_target(service, &token, sandbox_id, port)?;
    let max_age = claims.exp_ms.saturating_sub(crate::service::now_ms()) / 1000;
    let cookie =
        preview_policy::format_bootstrap_cookie(&token, max_age, service.preview_is_https())
            .ok_or_else(|| ApiError::Status(403, "preview token format is invalid".into()))?;
    let next = super::optional_param(&params, "next");
    if request.method() == Method::POST && next.is_none() {
        return bootstrap_ok_response(&cookie);
    }
    let location = preview_policy::safe_relative_redirect(next.as_deref());
    let status = if request.method() == Method::POST {
        StatusCode::SEE_OTHER
    } else {
        StatusCode::FOUND
    };
    bootstrap_redirect_response(&cookie, &location, status)
}

/// Returns true when the incoming request's `Host` header matches this daemon's configured
/// wildcard preview domain (`<port>-<sandboxId>.<wildcard_domain>`).
pub(super) fn is_wildcard_browser_request(request: &Request<Incoming>, service: &Service) -> bool {
    service.preview_wildcard_domain().is_some_and(|domain| {
        request
            .headers()
            .get(hyper::header::HOST)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|host| preview_policy::parse_wildcard_host(host, &domain).is_some())
    })
}

#[allow(clippy::too_many_lines)]
async fn handle_wildcard_browser_preview(
    request: Request<Incoming>,
    service: Arc<Service>,
    target: &preview_policy::WildcardTarget,
    host_header: &str,
    tokens: &crate::tokens::Tokens,
) -> Response<Body> {
    if request.uri().path() == BOOTSTRAP_PATH
        && matches!(*request.method(), Method::GET | Method::POST)
    {
        return handle_wildcard_bootstrap(&request, &service, &target.sandbox_id, target.port)
            .unwrap_or_else(|error| closing(super::error_response(error)));
    }

    // One-shot query token handoff (`GET /some/path?_kumoba_token=<tok>` -> Set-Cookie + 302).
    if request.method() == Method::GET
        && let Some(query) = request.uri().query()
        && let Some(token) = url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == BOOTSTRAP_QUERY_TOKEN)
            .map(|(_, value)| value.into_owned())
    {
        let outcome: ApiResult<Response<Body>> = (|| {
            let claims =
                verify_token_for_target(&service, &token, &target.sandbox_id, target.port)?;
            let max_age = claims.exp_ms.saturating_sub(crate::service::now_ms()) / 1000;
            let cookie = preview_policy::format_bootstrap_cookie(
                &token,
                max_age,
                service.preview_is_https(),
            )
            .ok_or_else(|| ApiError::Status(403, "preview token format is invalid".into()))?;
            let stripped = strip_query_token(request.uri().path(), query);
            let clean_location = preview_policy::safe_relative_redirect(Some(&stripped));
            bootstrap_redirect_response(&cookie, &clean_location, StatusCode::FOUND)
        })();
        return outcome.unwrap_or_else(|error| closing(super::error_response(error)));
    }

    // Header-authenticated request on wildcard host (`X-Kumoba-Preview-Token`), or cookie auth.
    let auth = if let Some(token_result) = preview_token_header(request.headers()) {
        let token = match token_result {
            Ok(token) => token.to_string(),
            Err(error) => return closing(super::error_response(error)),
        };
        if let Err(error) =
            verify_token_for_target(&service, &token, &target.sandbox_id, target.port)
        {
            return closing(super::error_response(error));
        }
        AuthMode::PreviewToken
    } else {
        let candidates = preview_policy::extract_bootstrap_cookies(request.headers());
        if candidates.is_empty() {
            return closing(json_response(
                403,
                json!({
                    "error": "forbidden",
                    "message": "preview token header or bootstrap cookie is required"
                }),
            ));
        }
        let mut last_err = ApiError::Status(403, "preview token is invalid or expired".into());
        let mut verified = false;
        for cookie_token in &candidates {
            match verify_token_for_target(&service, cookie_token, &target.sandbox_id, target.port) {
                Ok(_) => {
                    verified = true;
                    break;
                }
                Err(error) => last_err = error,
            }
        }
        if !verified {
            return closing(super::error_response(last_err));
        }
        let needs_origin_check =
            preview_policy::is_websocket_upgrade_request(request.method(), request.headers())
                || !request.method().is_safe();
        if needs_origin_check
            && !preview_policy::cookie_request_origin_allowed(
                request.headers(),
                host_header,
                service.preview_is_https(),
            )
        {
            return closing(super::error_response(ApiError::Status(
                403,
                "cross-origin cookie request on preview origin is forbidden".into(),
            )));
        }
        AuthMode::BootstrapCookie
    };

    let guest_path = request.uri().path().to_string();
    proxy_to_sandbox(
        request,
        service,
        &target.sandbox_id,
        target.port,
        &guest_path,
        auth,
        true,
        tokens,
    )
    .await
    .unwrap_or_else(super::error_response)
}

/// Handle wildcard subdomain requests and `X-Kumoba-Preview-Token` header-authenticated requests
/// on the browser preview listener (`Listener::Browser`).
pub(super) async fn handle_browser_preview(
    request: Request<Incoming>,
    service: Arc<Service>,
    tokens: &crate::tokens::Tokens,
) -> Option<Response<Body>> {
    // 1. Wildcard subdomain host routing (`<port>-<sandboxId>.<wildcard_domain>`).
    if let Some(domain) = service.preview_wildcard_domain()
        && let Some(host) = request
            .headers()
            .get(hyper::header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
        && let Some(target) = preview_policy::parse_wildcard_host(&host, &domain)
    {
        return Some(
            handle_wildcard_browser_preview(request, service, &target, &host, tokens).await,
        );
    }

    // 2. Direct header-authenticated root preview on the browser listener (`X-Kumoba-Preview-Token`).
    if let Some(token_result) = preview_token_header(request.headers()) {
        let token = match token_result {
            Ok(token) => token.to_string(),
            Err(error) => return Some(closing(super::error_response(error))),
        };
        let now = crate::service::now_ms();
        let Some(claims) = service.preview_key.verify(&token, now) else {
            return Some(closing(super::error_response(ApiError::Status(
                403,
                "preview token is invalid or expired".into(),
            ))));
        };
        if claims.port == 0
            || !preview_policy::claims_authorize_target(
                claims.sandbox_id.as_bytes(),
                claims.port,
                claims.exp_ms,
                claims.access == crate::preview::Access::Control,
                claims.host_view,
                claims.sandbox_id.as_bytes(),
                claims.port,
                now,
            )
        {
            return Some(closing(super::error_response(ApiError::Status(
                403,
                "preview token does not authorize port proxying".into(),
            ))));
        }
        let guest_path = request.uri().path().to_string();
        let response = proxy_to_sandbox(
            request,
            service,
            &claims.sandbox_id,
            claims.port,
            &guest_path,
            AuthMode::PreviewToken,
            false,
            tokens,
        )
        .await
        .unwrap_or_else(super::error_response);
        return Some(response);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http::{Api, Listener},
        preview_policy::FORWARDED_AUTHORIZATION_HEADER,
        testing::Daemon,
        tokens::Tokens,
    };
    use http_body_util::{Full, StreamBody};
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{UnixListener, UnixStream},
    };

    const TEST_TOKEN: &str = "test-daemon-token-0123456789abcdef0123456789";

    #[allow(clippy::too_many_lines, clippy::needless_pass_by_value)]
    fn spawn_guest_http_and_ws_server(
        sock_path: std::path::PathBuf,
    ) -> tokio::task::JoinHandle<()> {
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(|mut req: Request<Incoming>| async move {
                        if req.headers().contains_key(hyper::header::UPGRADE) {
                            let upgrade = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                let Ok(upgraded) = upgrade.await else {
                                    return;
                                };
                                let mut io = TokioIo::new(upgraded);
                                let mut buf = [0u8; 64];
                                while let Ok(n) = io.read(&mut buf).await {
                                    if n == 0 {
                                        break;
                                    }
                                    if io.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::SWITCHING_PROTOCOLS)
                                    .header(hyper::header::CONNECTION, "Upgrade")
                                    .header(hyper::header::UPGRADE, "websocket")
                                    .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                                    .header("x-ws-guest", "ok")
                                    .body(Full::new(Bytes::new()))
                                    .unwrap(),
                            );
                        }

                        if req.uri().path() == "/upload-size" {
                            let mut total: usize = 0;
                            let mut body = req.into_body();
                            while let Some(frame) = body.frame().await {
                                if let Ok(frame) = frame
                                    && let Ok(data) = frame.into_data()
                                {
                                    total += data.len();
                                }
                            }
                            return Ok(Response::builder()
                                .status(StatusCode::CREATED)
                                .header(hyper::header::CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(
                                    json!({"receivedBytes": total}).to_string(),
                                )))
                                .unwrap());
                        }

                        let method = req.method().as_str().to_string();
                        let uri = req.uri().to_string();
                        let version = format!("{:?}", req.version());
                        let mut headers_map = serde_json::Map::new();
                        for (name, value) in req.headers() {
                            headers_map.insert(
                                name.as_str().to_string(),
                                json!(
                                    std::str::from_utf8(value.as_bytes()).unwrap_or("<non-utf8>")
                                ),
                            );
                        }
                        let body_bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(http_body_util::Collected::to_bytes)
                            .unwrap_or_default();

                        let payload = json!({
                            "method": method,
                            "uri": uri,
                            "version": version,
                            "headers": headers_map,
                            "body": String::from_utf8_lossy(&body_bytes),
                        });
                        let status = if uri.starts_with("/status/418") {
                            StatusCode::IM_A_TEAPOT
                        } else {
                            StatusCode::OK
                        };
                        let mut resp = Response::builder()
                            .status(status)
                            .header(hyper::header::CONTENT_TYPE, "application/vnd.test+json")
                            .header(hyper::header::ETAG, "\"etag-99\"")
                            .header("x-guest-custom", "yes")
                            .header("keep-alive", "timeout=5")
                            .header("x-hop-secret", "strip-me")
                            .header(hyper::header::CONNECTION, "x-hop-secret, keep-alive")
                            .body(Full::new(Bytes::from(payload.to_string())))
                            .unwrap();
                        resp.headers_mut().append(
                            hyper::header::SET_COOKIE,
                            HeaderValue::from_static("app_sid=111; Path=/; HttpOnly"),
                        );
                        resp.headers_mut().append(
                            hyper::header::SET_COOKIE,
                            HeaderValue::from_static("prefs=dark; Path=/"),
                        );
                        Ok(resp)
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        })
    }

    async fn connect_listener<B>(
        service: Arc<Service>,
        listener: Listener,
    ) -> (
        hyper::client::conn::http1::SendRequest<B>,
        tokio::task::JoinHandle<hyper::Result<()>>,
    )
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<BoxError>,
    {
        let (server, client) = UnixStream::pair().unwrap();
        crate::listen::serve(
            server,
            Arc::new(Api {
                service,
                tokens: Arc::new(Tokens::fixed(TEST_TOKEN.as_bytes())),
            }),
            listener,
            crate::listen::Limits::default(),
        );
        let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client))
            .await
            .unwrap();
        let driver = tokio::spawn(conn.with_upgrades());
        (sender, driver)
    }

    async fn create_blocked_started_sandbox(
        daemon: &Daemon,
        service: &Arc<Service>,
    ) -> (String, std::path::PathBuf) {
        let req: crate::model::CreateRequest = serde_json::from_value(json!({
            "image": "default",
            "network": { "mode": "blocked" }
        }))
        .unwrap();
        let summary = service.create(req, false).await.unwrap();
        service.start(&summary.meta.id).await.unwrap();
        let boot_dir = daemon.last_boot();
        (summary.meta.id, boot_dir)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn api_port_proxy_supports_bearer_and_preview_token_auth_with_blocked_network() {
        let daemon = Daemon::with_guest();
        let service = daemon.service(daemon.runtime().await).await;
        service.set_public_url(Some("https://preview.example.com".into()));
        service.set_preview_wildcard_domain(Some("preview.example.com".into()));

        let (id, boot_dir) = create_blocked_started_sandbox(&daemon, &service).await;
        let _guest = spawn_guest_http_and_ws_server(boot_dir.join("port-9001.sock"));

        // 1. Bearer auth without X-Kumoba-Forwarded-Authorization: daemon Authorization is stripped,
        //    all app headers & multiple Set-Cookie headers round-trip, hop-by-hop stripped.
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/sandboxes/{id}/ports/9001/proxy/api/items?a=1&b=2"
            ))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(hyper::header::COOKIE, "sess=abc; theme=light")
            .header(hyper::header::ORIGIN, "https://client.example")
            .header(hyper::header::RANGE, "bytes=0-99")
            .header(hyper::header::IF_NONE_MATCH, "\"old-etag\"")
            .header("x-csrf-token", "csrf-xyz")
            .header("x-custom-rpc", "eval-7")
            .header("x-drop-via-conn", "must-strip")
            .header(hyper::header::CONNECTION, "x-drop-via-conn, keep-alive")
            .header("keep-alive", "timeout=10")
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from_static(b"{\"hello\":true}")))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(hyper::header::CONTENT_TYPE).unwrap(),
            "application/vnd.test+json"
        );
        assert_eq!(
            resp.headers().get(hyper::header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert!(
            resp.headers()
                .get(hyper::header::CONTENT_DISPOSITION)
                .is_none()
        );
        assert_eq!(
            resp.headers().get(hyper::header::ETAG).unwrap(),
            "\"etag-99\""
        );
        assert_eq!(resp.headers().get("x-guest-custom").unwrap(), "yes");
        assert!(resp.headers().get("keep-alive").is_none());
        assert!(resp.headers().get("x-hop-secret").is_none());
        let set_cookies: Vec<&str> = resp
            .headers()
            .get_all(hyper::header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            set_cookies,
            vec!["app_sid=111; Path=/; HttpOnly", "prefs=dark; Path=/"]
        );

        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["method"], "POST");
        assert_eq!(body["uri"], "/api/items?a=1&b=2");
        assert_eq!(body["version"], "HTTP/1.1");
        assert_eq!(body["body"], "{\"hello\":true}");
        assert!(
            body["headers"].get("authorization").is_none(),
            "daemon bearer token must never leak to guest: {body}"
        );
        assert!(body["headers"].get("x-drop-via-conn").is_none());
        assert!(body["headers"].get("keep-alive").is_none());
        assert_eq!(body["headers"]["cookie"], "sess=abc; theme=light");
        assert_eq!(body["headers"]["origin"], "https://client.example");
        assert_eq!(body["headers"]["range"], "bytes=0-99");
        assert_eq!(body["headers"]["if-none-match"], "\"old-etag\"");
        assert_eq!(body["headers"]["x-csrf-token"], "csrf-xyz");
        assert_eq!(body["headers"]["x-custom-rpc"], "eval-7");
        assert_eq!(body["headers"]["host"], "127.0.0.1:9001");

        // 2. Bearer auth WITH X-Kumoba-Forwarded-Authorization promotes it to guest Authorization
        //    and strips X-Kumoba-Forwarded-Authorization. Also verify custom guest status 418.
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/status/418"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(FORWARDED_AUTHORIZATION_HEADER, "Bearer guest-app-jwt")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::IM_A_TEAPOT);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["headers"]["authorization"], "Bearer guest-app-jwt");
        assert!(
            body["headers"]
                .get(FORWARDED_AUTHORIZATION_HEADER)
                .is_none()
        );

        // 3. Mint preview token via POST /v1/sandboxes/{id}/preview and verify response fields
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let expose_req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/sandboxes/{id}/preview"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from_static(
                b"{\"port\":9001,\"ttlSeconds\":600}",
            )))
            .unwrap();
        let expose_resp = api.send_request(expose_req).await.unwrap();
        assert_eq!(expose_resp.status(), StatusCode::OK);
        let exposed: serde_json::Value =
            serde_json::from_slice(&expose_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let token = exposed["token"].as_str().unwrap().to_string();
        assert_eq!(
            exposed["proxyPath"],
            format!("/v1/sandboxes/{id}/ports/9001/proxy/")
        );
        assert_eq!(
            exposed["wildcardUrl"],
            format!("https://9001-{id}.preview.example.com/")
        );
        assert_eq!(
            exposed["bootstrapUrl"],
            format!("https://9001-{id}.preview.example.com/_kumoba/auth?token={token}")
        );

        // 4. X-Kumoba-Preview-Token auth on /v1/sandboxes/{id}/ports/9001/proxy (root path):
        //    no bearer token needed, guest Authorization passes untouched, X-Kumoba-Preview-Token stripped!
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy"))
            .header(PREVIEW_TOKEN_HEADER, &token)
            .header(hyper::header::AUTHORIZATION, "Token guest-native-secret")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["uri"], "/");
        assert_eq!(
            body["headers"]["authorization"],
            "Token guest-native-secret"
        );
        assert!(body["headers"].get(PREVIEW_TOKEN_HEADER).is_none());

        // 5. Wrong port, wrong sandbox, forged token, and watch token all rejected with 403
        for (bad_path, bad_token) in [
            (
                format!("/v1/sandboxes/{id}/ports/5005/proxy"),
                token.clone(),
            ),
            (
                "/v1/sandboxes/other-sandbox/ports/9001/proxy".to_string(),
                token.clone(),
            ),
            (
                format!("/v1/sandboxes/{id}/ports/9001/proxy"),
                "forged.signature".to_string(),
            ),
            (
                format!("/v1/sandboxes/{id}/ports/9001/proxy"),
                service.preview_key.sign(&crate::preview::PreviewClaims {
                    sandbox_id: id.clone(),
                    port: 9001,
                    exp_ms: crate::service::now_ms() + 60_000,
                    host_view: false,
                    view: true,
                    access: crate::preview::Access::Watch,
                }),
            ),
        ] {
            let (mut api, _driver) =
                connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
            let req = Request::builder()
                .method(Method::GET)
                .uri(&bad_path)
                .header(PREVIEW_TOKEN_HEADER, &bad_token)
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = api.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "path={bad_path}");
        }

        // 6. Missing auth returns 401
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        assert_eq!(
            api.send_request(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn port_proxy_streams_bodies_above_10mib_and_enforces_configurable_cap() {
        let daemon = Daemon::with_guest();
        let service = daemon.service(daemon.runtime().await).await;
        let (id, boot_dir) = create_blocked_started_sandbox(&daemon, &service).await;
        let _guest = spawn_guest_http_and_ws_server(boot_dir.join("port-9001.sock"));

        // Stream a 12 MiB body (above the legacy 10 MiB preview limit!) across 192 x 64 KiB chunks.
        let chunk_size = 64 * 1024;
        let num_chunks = 192usize; // 12 MiB
        let total = chunk_size * num_chunks;
        let stream =
            tokio_stream::iter((0..num_chunks).map(move |_| {
                Ok::<_, Infallible>(Frame::data(Bytes::from(vec![b'a'; chunk_size])))
            }));
        let (mut api, _driver) = connect_listener(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/upload-size"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(StreamBody::new(stream))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["receivedBytes"], total);

        // Now verify configurable KUMOBAD_PROXY_MAX_BODY_BYTES cap returns 413 on declared & streamed overflow
        let small_daemon = Daemon::with_guest();
        let small_runtime = small_daemon.runtime().await;
        let small_service = small_daemon
            .open_service_configured(small_runtime, kumoba::SecretStore::new(), |cfg| {
                cfg.proxy_max_body_bytes = 1024;
            })
            .await;
        let (small_id, small_boot) =
            create_blocked_started_sandbox(&small_daemon, &small_service).await;
        let _small_guest = spawn_guest_http_and_ws_server(small_boot.join("port-9001.sock"));

        // Declared Content-Length > 1024 -> 413
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(small_service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/sandboxes/{small_id}/ports/9001/proxy/upload-size"
            ))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(Full::new(Bytes::from(vec![b'x'; 2048])))
            .unwrap();
        assert_eq!(
            api.send_request(req).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        // Streamed chunked body > 1024 -> 413
        let over_stream = tokio_stream::iter([
            Ok::<_, Infallible>(Frame::data(Bytes::from(vec![b'x'; 600]))),
            Ok::<_, Infallible>(Frame::data(Bytes::from(vec![b'y'; 600]))),
        ]);
        let (mut api, _driver) = connect_listener(small_service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/sandboxes/{small_id}/ports/9001/proxy/upload-size"
            ))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(StreamBody::new(over_stream))
            .unwrap();
        assert_eq!(
            api.send_request(req).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn port_proxy_and_wildcard_preview_support_websocket_upgrades() {
        let daemon = Daemon::with_guest();
        let service = daemon.service(daemon.runtime().await).await;
        service.set_public_url(Some("https://preview.example.com".into()));
        service.set_preview_wildcard_domain(Some("preview.example.com".into()));
        let (id, boot_dir) = create_blocked_started_sandbox(&daemon, &service).await;
        let _guest = spawn_guest_http_and_ws_server(boot_dir.join("port-9001.sock"));

        let token = service.preview_key.sign(&crate::preview::PreviewClaims {
            sandbox_id: id.clone(),
            port: 9001,
            exp_ms: crate::service::now_ms() + 60_000,
            host_view: false,
            view: false,
            access: crate::preview::Access::Control,
        });

        // 1. WebSocket upgrade on API port proxy with X-Kumoba-Preview-Token
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/ws"))
            .header(PREVIEW_TOKEN_HEADER, &token)
            .header(hyper::header::CONNECTION, "Upgrade")
            .header(hyper::header::UPGRADE, "websocket")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(resp.headers().get("x-ws-guest").unwrap(), "ok");
        let mut upgraded = TokioIo::new(hyper::upgrade::on(resp).await.unwrap());
        upgraded.write_all(b"ws-hello").await.unwrap();
        let mut echoed = [0u8; 8];
        upgraded.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ws-hello");

        // 2. WebSocket upgrade on wildcard preview host with bootstrap cookie + matching Origin
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri("/ws")
            .header(
                hyper::header::HOST,
                format!("9001-{id}.preview.example.com"),
            )
            .header(
                hyper::header::ORIGIN,
                format!("https://9001-{id}.preview.example.com"),
            )
            .header(
                hyper::header::COOKIE,
                format!("__Host-kumoba_preview={token}; sid=42"),
            )
            .header(hyper::header::CONNECTION, "Upgrade")
            .header(hyper::header::UPGRADE, "websocket")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut upgraded = TokioIo::new(hyper::upgrade::on(resp).await.unwrap());
        upgraded.write_all(b"wild-ws!").await.unwrap();
        let mut echoed = [0u8; 8];
        upgraded.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"wild-ws!");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn browser_preview_supports_header_auth_wildcard_bootstrap_cookie_and_isolation() {
        let daemon = Daemon::with_guest();
        let service = daemon.service(daemon.runtime().await).await;
        service.set_public_url(Some("https://preview.example.com".into()));
        service.set_preview_wildcard_domain(Some("preview.example.com".into()));
        service.set_preview_tls(true);

        let (id_a, boot_a) = create_blocked_started_sandbox(&daemon, &service).await;
        let (id_b, boot_b) = create_blocked_started_sandbox(&daemon, &service).await;
        let _guest_a = spawn_guest_http_and_ws_server(boot_a.join("port-9001.sock"));
        let _guest_b = spawn_guest_http_and_ws_server(boot_b.join("port-9001.sock"));

        let token_a = service.preview_key.sign(&crate::preview::PreviewClaims {
            sandbox_id: id_a.clone(),
            port: 9001,
            exp_ms: crate::service::now_ms() + 600_000,
            host_view: false,
            view: false,
            access: crate::preview::Access::Control,
        });

        // 1. Direct X-Kumoba-Preview-Token header on preview listener root paths (no token in URL!)
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/me?expand=1")
            .header(hyper::header::HOST, "127.0.0.1:7789")
            .header(PREVIEW_TOKEN_HEADER, &token_a)
            .header(hyper::header::AUTHORIZATION, "Bearer spa-jwt")
            .header(hyper::header::COOKIE, "app_sess=direct")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["uri"], "/api/me?expand=1");
        assert_eq!(body["headers"]["authorization"], "Bearer spa-jwt");
        assert_eq!(body["headers"]["cookie"], "app_sess=direct");
        assert!(body["headers"].get(PREVIEW_TOKEN_HEADER).is_none());

        // 2. Wildcard bootstrap endpoint (`GET /_kumoba/auth?token=...&next=/app`) sets host-only
        //    HttpOnly; SameSite=Lax; Secure cookie (NO Domain=!) and redirects cleanly stripping token!
        let host_a = format!("9001-{id_a}.preview.example.com");
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/_kumoba/auth?token={token_a}&next=/app/home"))
            .header(hyper::header::HOST, &host_a)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(
            resp.headers().get(hyper::header::LOCATION).unwrap(),
            "/app/home"
        );
        assert_eq!(
            resp.headers().get("referrer-policy").unwrap(),
            "no-referrer"
        );
        let set_cookie = resp
            .headers()
            .get(hyper::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.starts_with(&format!("__Host-kumoba_preview={token_a};")));
        assert!(set_cookie.contains("Path=/"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert!(set_cookie.contains("Secure"));
        assert!(
            !set_cookie.to_ascii_lowercase().contains("domain="),
            "bootstrap cookie must be strictly host-only: {set_cookie}"
        );

        // 3. Query handoff (`GET /workspace?_kumoba_token=...&tab=2`) strips only _kumoba_token
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/workspace?_kumoba_token={token_a}&tab=2"))
            .header(hyper::header::HOST, &host_a)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(
            resp.headers().get(hyper::header::LOCATION).unwrap(),
            "/workspace?tab=2"
        );

        // 4. Root-relative SPA request with bootstrap cookie + app cookie strips ONLY kumoba_preview
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri("/assets/main.js")
            .header(hyper::header::HOST, &host_a)
            .header(
                hyper::header::COOKIE,
                format!("kumoba_preview={token_a}; app_sess=keep-me"),
            )
            .header("x-csrf-token", "spa-csrf")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["uri"], "/assets/main.js");
        assert_eq!(body["headers"]["cookie"], "app_sess=keep-me");
        assert_eq!(body["headers"]["x-csrf-token"], "spa-csrf");

        // 5. Cross-sandbox & cross-port isolation: sandbox A's cookie or token is rejected on sandbox B and on port 5005!
        let host_b = format!("9001-{id_b}.preview.example.com");
        let host_wrong_port = format!("5005-{id_a}.preview.example.com");
        for target_host in [&host_b, &host_wrong_port] {
            let (mut browser, _driver) =
                connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
            let req = Request::builder()
                .method(Method::GET)
                .uri("/")
                .header(hyper::header::HOST, target_host)
                .header(hyper::header::COOKIE, format!("kumoba_preview={token_a}"))
                .body(Full::new(Bytes::new()))
                .unwrap();
            assert_eq!(
                browser.send_request(req).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "cookie must not work on {target_host}"
            );

            let (mut browser, _driver) =
                connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
            let req = Request::builder()
                .method(Method::GET)
                .uri("/")
                .header(hyper::header::HOST, target_host)
                .header(PREVIEW_TOKEN_HEADER, &token_a)
                .body(Full::new(Bytes::new()))
                .unwrap();
            assert_eq!(
                browser.send_request(req).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "header token must not work on {target_host}"
            );
        }

        // 6. Spoofed wildcard hosts (apex, look-alike, extra subdomain label) do NOT match wildcard routing -> 404
        for spoofed in [
            "preview.example.com",
            &format!("9001-{id_a}preview.example.com"),
            &format!("9001-{id_a}.evil.preview.example.com"),
        ] {
            let (mut browser, _driver) =
                connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
            let req = Request::builder()
                .method(Method::GET)
                .uri("/")
                .header(hyper::header::HOST, spoofed)
                .header(hyper::header::COOKIE, format!("kumoba_preview={token_a}"))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = browser.send_request(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "spoofed host {spoofed} should not match"
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn port_proxy_security_and_edge_case_regressions() {
        let daemon = Daemon::with_guest();
        let runtime = daemon.runtime().await;
        let service = daemon
            .open_service_configured(runtime, kumoba::SecretStore::new(), |cfg| {
                cfg.proxy_head_timeout_seconds = 1;
            })
            .await;
        service.set_public_url(Some("https://preview.example.com".into()));
        service.set_preview_wildcard_domain(Some("preview.example.com".into()));
        service.set_preview_tls(true);

        let (id, boot_dir) = create_blocked_started_sandbox(&daemon, &service).await;
        let sock_path = boot_dir.join("port-9001.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let _guest = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(|req: Request<Incoming>| async move {
                        let uri = req.uri().to_string();
                        if uri == "/unsolicited-101" {
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::SWITCHING_PROTOCOLS)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap(),
                            );
                        }
                        if uri == "/slow-head" {
                            tokio::time::sleep(Duration::from_millis(1500)).await;
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Full::new(Bytes::from_static(b"late")))
                                .unwrap());
                        }
                        let mut headers_map = serde_json::Map::new();
                        for (name, value) in req.headers() {
                            headers_map.insert(
                                name.as_str().to_string(),
                                json!(
                                    std::str::from_utf8(value.as_bytes()).unwrap_or("<non-utf8>")
                                ),
                            );
                        }
                        let body_bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(http_body_util::Collected::to_bytes)
                            .unwrap_or_default();
                        let payload = json!({
                            "uri": uri,
                            "headers": headers_map,
                            "body": String::from_utf8_lossy(&body_bytes),
                        });
                        let mut resp = Response::builder()
                            .status(StatusCode::OK)
                            .header(hyper::header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(payload.to_string())))
                            .unwrap();
                        resp.headers_mut().append(
                            hyper::header::SET_COOKIE,
                            HeaderValue::from_static(
                                "kumoba_preview=evil; Domain=preview.example.com; Path=/",
                            ),
                        );
                        resp.headers_mut().append(
                            hyper::header::SET_COOKIE,
                            HeaderValue::from_static(
                                "app_cookie=ok; Domain=preview.example.com; Path=/",
                            ),
                        );
                        Ok(resp)
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let token = service.preview_key.sign(&crate::preview::PreviewClaims {
            sandbox_id: id.clone(),
            port: 9001,
            exp_ms: crate::service::now_ms() + 600_000,
            host_view: false,
            view: false,
            access: crate::preview::Access::Control,
        });
        let wild_host = format!("9001-{id}.preview.example.com");

        // 1. Dual-credential request (both daemon Authorization + X-Kumoba-Preview-Token) MUST strip daemon token AND bootstrap cookie!
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/dual"))
            .header(PREVIEW_TOKEN_HEADER, &token)
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(
                hyper::header::COOKIE,
                format!("__Host-kumoba_preview={token}; app=1"),
            )
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(body["headers"].get("authorization").is_none());
        assert_eq!(body["headers"]["cookie"], "app=1");

        // 2. Open redirect via //evil.example and /\evil.example with ?_kumoba_token= is blocked
        for bad_path in ["//evil.example/x", "/\\evil.example/x"] {
            let (mut browser, _driver) =
                connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
            let req = Request::builder()
                .method(Method::GET)
                .uri(format!("{bad_path}?_kumoba_token={token}"))
                .header(hyper::header::HOST, &wild_host)
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = browser.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FOUND);
            assert_eq!(resp.headers().get(hyper::header::LOCATION).unwrap(), "/");
        }

        // 3. Slow upload exceeding proxy_head_timeout_seconds (1s) succeeds while progressing,
        //    whereas guest stalling >1s after upload finishes returns 504
        let slow_stream = tokio_stream::StreamExt::then(
            tokio_stream::iter([Bytes::from_static(b"part1-"), Bytes::from_static(b"part2")]),
            |chunk| async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                Ok::<_, Infallible>(Frame::data(chunk))
            },
        );
        let (mut api, _driver) = connect_listener(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/slow-upload"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(StreamBody::new(slow_stream))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["body"], "part1-part2");

        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/slow-head"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        assert_eq!(
            api.send_request(req).await.unwrap().status(),
            StatusCode::GATEWAY_TIMEOUT
        );

        // 4. POST with Upgrade: h2c forwards its body intact (not discarded!)
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/h2c-post"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(hyper::header::UPGRADE, "h2c")
            .header(hyper::header::CONNECTION, "Upgrade, HTTP2-Settings")
            .body(Full::new(Bytes::from_static(b"hello")))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["body"], "hello");
        assert!(body["headers"].get("upgrade").is_none());

        // 5. Unsolicited 101 from guest -> 502
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!(
                "/v1/sandboxes/{id}/ports/9001/proxy/unsolicited-101"
            ))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        assert_eq!(
            api.send_request(req).await.unwrap().status(),
            StatusCode::BAD_GATEWAY
        );

        // 6. Double-slash API path returns 404 instead of panicking
        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("//v1/sandboxes/{id}/ports/9001/proxy"))
            .header(hyper::header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        assert_eq!(
            api.send_request(req).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        // 7. /healthz on wildcard host requires auth and routes to guest, NOT kumobad's /healthz
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let unauth_health = Request::builder()
            .method(Method::GET)
            .uri("/healthz")
            .header(hyper::header::HOST, &wild_host)
            .body(Full::new(Bytes::new()))
            .unwrap();
        assert_eq!(
            browser.send_request(unauth_health).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // 8. Wildcard cookie tossing defense: tossed junk cookie before valid __Host- cookie still works,
        //    guest Set-Cookie strips Domain= and drops kumoba_preview, and cross-origin WS cookie upgrade returns 403!
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri("/healthz")
            .header(hyper::header::HOST, &wild_host)
            .header(
                hyper::header::COOKIE,
                format!("kumoba_preview=junk; __Host-kumoba_preview={token}"),
            )
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cookies: Vec<&str> = resp
            .headers()
            .get_all(hyper::header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, vec!["app_cookie=ok; Path=/"]);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["uri"], "/healthz");

        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let cross_origin_ws = Request::builder()
            .method(Method::GET)
            .uri("/ws")
            .header(hyper::header::HOST, &wild_host)
            .header(
                hyper::header::ORIGIN,
                "https://9001-sibling.preview.example.com",
            )
            .header(
                hyper::header::COOKIE,
                format!("__Host-kumoba_preview={token}"),
            )
            .header(hyper::header::CONNECTION, "Upgrade")
            .header(hyper::header::UPGRADE, "websocket")
            .body(Full::new(Bytes::new()))
            .unwrap();
        assert_eq!(
            browser
                .send_request(cross_origin_ws)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        // 9. Non-ASCII sibling cookie must NOT lock out wildcard cookie auth, and must NOT be
        //    dropped in header-auth mode (nor drop non-ASCII guest Set-Cookie headers).
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let non_ascii_cookie = HeaderValue::from_bytes(
            format!("sess=abc; name=caf\u{00e9}; __Host-kumoba_preview={token}").as_bytes(),
        )
        .unwrap();
        let req = Request::builder()
            .method(Method::GET)
            .uri("/non-ascii")
            .header(hyper::header::HOST, &wild_host)
            .header(hyper::header::COOKIE, non_ascii_cookie.clone())
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = browser.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            body["headers"]["cookie"].as_str(),
            Some("sess=abc; name=caf\u{00e9}")
        );

        let (mut api, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Api).await;
        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/v1/sandboxes/{id}/ports/9001/proxy/non-ascii"))
            .header(PREVIEW_TOKEN_HEADER, &token)
            .header(hyper::header::COOKIE, non_ascii_cookie)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = api.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            body["headers"]["cookie"].as_str(),
            Some("sess=abc; name=caf\u{00e9}")
        );

        // 10. Same-origin form POST with `Origin: null` + `Sec-Fetch-Site: same-origin` is allowed,
        //     while `Origin: null` + `Sec-Fetch-Site: same-site` (sibling subdomain) is rejected.
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let same_origin_null = Request::builder()
            .method(Method::POST)
            .uri("/form-post")
            .header(hyper::header::HOST, &wild_host)
            .header(hyper::header::ORIGIN, "null")
            .header("sec-fetch-site", "same-origin")
            .header(
                hyper::header::COOKIE,
                format!("__Host-kumoba_preview={token}"),
            )
            .body(Full::new(Bytes::from_static(b"a=1")))
            .unwrap();
        assert_eq!(
            browser
                .send_request(same_origin_null)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let (mut browser, _driver) =
            connect_listener::<Full<Bytes>>(service.clone(), Listener::Browser).await;
        let same_site_null = Request::builder()
            .method(Method::POST)
            .uri("/form-post")
            .header(hyper::header::HOST, &wild_host)
            .header(hyper::header::ORIGIN, "null")
            .header("sec-fetch-site", "same-site")
            .header(
                hyper::header::COOKIE,
                format!("__Host-kumoba_preview={token}"),
            )
            .body(Full::new(Bytes::from_static(b"a=1")))
            .unwrap();
        assert_eq!(
            browser.send_request(same_site_null).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn stalled_large_upload_to_non_reading_guest_times_out_and_releases_operation() {
        let daemon = Daemon::with_guest();
        let runtime = daemon.runtime().await;
        let service = daemon.service(runtime).await;
        let created = service
            .create(
                serde_json::from_value(json!({"image":"default","start":false})).unwrap(),
                false,
            )
            .await
            .unwrap();
        let id = created.meta.id.clone();
        service.start(&id).await.unwrap();

        // Use a UnixStream pair where the guest end accepts and NEVER reads a single byte, while
        // the client sends an 8 MiB body that overflows OS socket buffers.
        let (client_end, _never_reading_guest) = UnixStream::pair().unwrap();
        let entry = service.entry(&id).await.unwrap();
        let (op, _agent) = service
            .preview_agent(&id, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(entry.snapshot().operations, 1);

        let big_chunk = Bytes::from(vec![b'x'; 256 * 1024]);
        let chunks: Vec<Result<Frame<Bytes>, std::io::Error>> = (0..32)
            .map(|_| Ok(Frame::data(big_chunk.clone())))
            .collect();
        let body = StreamBody::new(tokio_stream::iter(chunks));
        let req = Request::builder()
            .method(Method::POST)
            .uri("/upload")
            .header(hyper::header::CONTENT_LENGTH, 8 * 1024 * 1024)
            .body(body)
            .unwrap();

        let tokens = Tokens::fixed(TEST_TOKEN.as_bytes());
        let started = std::time::Instant::now();
        let result = relay_port_request(
            req,
            || async move { Ok(client_end) },
            RelayOptions {
                guest_path: "/upload",
                port: 9001,
                auth: AuthMode::BearerToken,
                max_body_bytes: 0,
                head_timeout: Some(Duration::from_millis(400)),
                idle_timeout: Duration::from_millis(400),
                is_https: false,
                is_wildcard: false,
                tokens: &tokens,
            },
            op,
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "stalled 8 MiB upload must time out promptly, took {elapsed:?}"
        );
        let err = result.unwrap_err();
        assert_eq!(err.status(), 504);
        assert_eq!(
            entry.snapshot().operations,
            0,
            "OperationGuard must be released immediately after stalled upload timeout"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn early_response_from_non_reading_guest_aborts_connection_and_releases_operation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let daemon = Daemon::with_guest();
        let runtime = daemon.runtime().await;
        let service = daemon.service(runtime).await;
        let created = service
            .create(
                serde_json::from_value(json!({"image":"default","start":false})).unwrap(),
                false,
            )
            .await
            .unwrap();
        let id = created.meta.id.clone();
        service.start(&id).await.unwrap();
        let entry = service.entry(&id).await.unwrap();
        let tokens = Tokens::fixed(TEST_TOKEN.as_bytes());

        // Case 1: Guest sends a complete 200 OK early without reading an 8 MiB upload.
        let (client_end, mut guest_end) = UnixStream::pair().unwrap();
        let guest_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let _ = guest_end.read(&mut buf).await;
            guest_end
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            // Wait until the proxy aborts the connection and closes our socket.
            let mut drain = [0u8; 4096];
            let closed = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match guest_end.read(&mut drain).await {
                        Ok(0) | Err(_) => break true,
                        Ok(_) => {}
                    }
                }
            })
            .await;
            closed.unwrap_or(false)
        });
        let (op, _agent) = service
            .preview_agent(&id, Duration::from_secs(5))
            .await
            .unwrap();
        let big_chunk = Bytes::from(vec![b'y'; 256 * 1024]);
        let chunks: Vec<Result<Frame<Bytes>, std::io::Error>> = (0..32)
            .map(|_| Ok(Frame::data(big_chunk.clone())))
            .collect();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/early")
            .header(hyper::header::CONTENT_LENGTH, 8 * 1024 * 1024)
            .body(StreamBody::new(tokio_stream::iter(chunks)))
            .unwrap();
        let response = relay_port_request(
            req,
            || async move { Ok(client_end) },
            RelayOptions {
                guest_path: "/early",
                port: 9001,
                auth: AuthMode::BearerToken,
                max_body_bytes: 0,
                head_timeout: Some(Duration::from_secs(2)),
                idle_timeout: Duration::from_millis(400),
                is_https: false,
                is_wildcard: false,
                tokens: &tokens,
            },
            op,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body_bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body_bytes[..], b"ok");
        assert_eq!(entry.snapshot().operations, 0);
        assert!(
            guest_task.await.unwrap(),
            "guest socket must close once complete response drops conn_guard"
        );

        // Case 2: Guest sends open chunked 200 OK and goes silent while not reading upload;
        // idle_timeout fires on GuardedBody and aborts the guest connection.
        let (client_end2, mut guest_end2) = UnixStream::pair().unwrap();
        let guest_task2 = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let _ = guest_end2.read(&mut buf).await;
            guest_end2
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            let mut drain = [0u8; 4096];
            let closed = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match guest_end2.read(&mut drain).await {
                        Ok(0) | Err(_) => break true,
                        Ok(_) => {}
                    }
                }
            })
            .await;
            closed.unwrap_or(false)
        });
        let (op2, _agent2) = service
            .preview_agent(&id, Duration::from_secs(5))
            .await
            .unwrap();
        let chunks2: Vec<Result<Frame<Bytes>, std::io::Error>> = (0..32)
            .map(|_| Ok(Frame::data(big_chunk.clone())))
            .collect();
        let req2 = Request::builder()
            .method(Method::POST)
            .uri("/early-chunked")
            .header(hyper::header::CONTENT_LENGTH, 8 * 1024 * 1024)
            .body(StreamBody::new(tokio_stream::iter(chunks2)))
            .unwrap();
        let response2 = relay_port_request(
            req2,
            || async move { Ok(client_end2) },
            RelayOptions {
                guest_path: "/early-chunked",
                port: 9001,
                auth: AuthMode::BearerToken,
                max_body_bytes: 0,
                head_timeout: Some(Duration::from_secs(2)),
                idle_timeout: Duration::from_millis(300),
                is_https: false,
                is_wildcard: false,
                tokens: &tokens,
            },
            op2,
        )
        .await
        .unwrap();
        assert_eq!(response2.status(), StatusCode::OK);
        let collected = response2.into_body().collect().await;
        assert!(
            collected.is_err(),
            "silent chunked response must time out at idle_timeout"
        );
        assert_eq!(entry.snapshot().operations, 0);
        assert!(
            guest_task2.await.unwrap(),
            "guest socket must close after idle timeout drops GuardedBody"
        );

        // Case 3: Client stalling its own upload returns 408 Request Timeout.
        let (client_end3, _guest_end3) = UnixStream::pair().unwrap();
        let (op3, _agent3) = service
            .preview_agent(&id, Duration::from_secs(5))
            .await
            .unwrap();
        let (_tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(1);
        let stalled_client = StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(rx));
        let req3 = Request::builder()
            .method(Method::POST)
            .uri("/client-stall")
            .header(hyper::header::CONTENT_LENGTH, 1024)
            .body(stalled_client)
            .unwrap();
        let err3 = relay_port_request(
            req3,
            || async move { Ok(client_end3) },
            RelayOptions {
                guest_path: "/client-stall",
                port: 9001,
                auth: AuthMode::BearerToken,
                max_body_bytes: 0,
                head_timeout: Some(Duration::from_secs(2)),
                idle_timeout: Duration::from_millis(250),
                is_https: false,
                is_wildcard: false,
                tokens: &tokens,
            },
            op3,
        )
        .await
        .unwrap_err();
        assert_eq!(err3.status(), 408);
        assert_eq!(entry.snapshot().operations, 0);
    }
}

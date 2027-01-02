use crate::{http, stderr::Level, tls::Tls};
use hyper::{Request, Response, Version, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream, UnixListener},
    sync::{OwnedSemaphorePermit, Semaphore},
};
use vstd::prelude::*;

pub struct Settings {
    pub prefix: &'static str,
    pub name: &'static str,
    pub socket: &'static str,
    pub listen: &'static str,
    pub preview_listen: &'static str,
    pub host_files: bool,
}

pub const KUMOBAD: Settings = Settings {
    prefix: "KUMOBAD",
    name: "kumobad",
    socket: "kumobad.sock",
    listen: "127.0.0.1:7788",
    preview_listen: "127.0.0.1:7789",
    host_files: true,
};

#[derive(Debug, PartialEq, Eq)]
pub struct Network {
    pub socket: Option<PathBuf>,
    pub listen: Option<String>,
    pub listen_is_default: bool,
    pub preview_listen: Option<String>,
    pub preview_url: Option<String>,
    pub tls: Option<crate::tls::TlsFiles>,
}

fn listen_address(
    settings: &Settings,
    address: &str,
    variable: &str,
    tls: bool,
) -> Result<String, String> {
    let Settings { prefix, name, .. } = settings;
    let parsed: std::net::SocketAddr = address
        .parse()
        .map_err(|_| format!("invalid {variable} {address}"))?;
    if !tls && !parsed.ip().is_loopback() {
        return Err(format!(
            "{variable} {address} is not a loopback address, so {name} serves it only over TLS: set {prefix}_TLS_CERT and {prefix}_TLS_KEY, or listen on 127.0.0.1"
        ));
    }
    Ok(address.to_string())
}

pub fn network(
    settings: &Settings,
    lookup: impl Fn(&str) -> Option<OsString>,
    home: &Path,
) -> Result<Network, String> {
    let Settings { prefix, name, .. } = settings;
    let variable = |suffix: &str| format!("{prefix}_{suffix}");
    let text = |suffix: &str| lookup(&variable(suffix)).and_then(|value| value.into_string().ok());
    let path = |suffix: &str| lookup(&variable(suffix)).map(PathBuf::from);
    let tls = crate::tls::files(
        prefix,
        path("TLS_CERT"),
        path("TLS_KEY"),
        path("TLS_CLIENT_CA"),
    )?;
    let host_files = crate::host_tls::HostFiles::in_home(home);
    let host = match tls {
        None if settings.host_files && host_files.configured() => Some(host_files.config()?),
        _ => None,
    };
    let tls = tls.or_else(|| host.as_ref().map(|_| host_files.tls_files()));
    let listen = text("LISTEN")
        .or_else(|| {
            host.as_ref()
                .map(|_| crate::host_tls::DEFAULT_HOST_LISTEN.to_string())
        })
        .map(|address| listen_address(settings, &address, &variable("LISTEN"), tls.is_some()))
        .transpose()?;
    let explicit_socket = path("SOCKET");
    let listen_is_default = listen.is_none() && explicit_socket.is_none();
    let socket = explicit_socket
        .or_else(|| (listen.is_none() || host.is_some()).then(|| home.join(settings.socket)));
    let listen = if listen_is_default {
        Some(settings.listen.to_string())
    } else {
        listen
    };
    let preview_listen = text("PREVIEW_LISTEN")
        .or_else(|| {
            host.as_ref()
                .map(|_| crate::host_tls::DEFAULT_HOST_PREVIEW_LISTEN.to_string())
        })
        .map(|address| {
            listen_address(
                settings,
                &address,
                &variable("PREVIEW_LISTEN"),
                tls.is_some(),
            )
        })
        .transpose()?;
    let preview_url = text("PREVIEW_URL").or_else(|| {
        host.as_ref()
            .zip(preview_listen.as_ref())
            .map(|(host, listen)| crate::host_tls::https_url(&host.address, listen))
    });
    if let Some(address) = &preview_listen
        && preview_url.is_none()
        && address
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|parsed| parsed.ip().is_unspecified())
    {
        return Err(format!(
            "{prefix}_PREVIEW_LISTEN {address} listens on every address, so {name} can't tell browsers which one to open: set {prefix}_PREVIEW_URL to the URL they reach it at"
        ));
    }
    let preview_listen =
        preview_listen.or_else(|| listen_is_default.then(|| settings.preview_listen.to_string()));
    Ok(Network {
        socket,
        listen,
        listen_is_default,
        preview_listen,
        preview_url,
        tls,
    })
}

verus! {

pub const MIN_CONNECTIONS: usize = 8;
pub const MAX_AUTO_CONNECTIONS: usize = 32_768;
pub const MAX_CONNECTIONS_OVERRIDE: usize = 65_536;

#[allow(clippy::manual_clamp)]
pub fn connection_limit(open_files: u64, override_limit: Option<usize>) -> (r: usize)
    ensures
        match override_limit {
            None => {
                &&& MIN_CONNECTIONS <= r <= MAX_AUTO_CONNECTIONS
                &&& (open_files / 8 < MIN_CONNECTIONS as u64 ==> r == MIN_CONNECTIONS)
                &&& (open_files / 8 > MAX_AUTO_CONNECTIONS as u64 ==> r == MAX_AUTO_CONNECTIONS)
                &&& (MIN_CONNECTIONS as u64 <= open_files / 8 <= MAX_AUTO_CONNECTIONS as u64
                    ==> r as u64 == open_files / 8)
                &&& (open_files >= (MIN_CONNECTIONS as u64) * 8 ==> (r as u64) * 8 <= open_files)
            }
            Some(explicit) => {
                &&& 1 <= r <= MAX_CONNECTIONS_OVERRIDE
                &&& (1 <= explicit <= MAX_CONNECTIONS_OVERRIDE ==> r == explicit)
            }
        },
{
    if let Some(explicit) = override_limit {
        if explicit < 1 {
            1
        } else if explicit > MAX_CONNECTIONS_OVERRIDE {
            MAX_CONNECTIONS_OVERRIDE
        } else {
            explicit
        }
    } else {
        let eighth = open_files / 8;
        if eighth < MIN_CONNECTIONS as u64 {
            MIN_CONNECTIONS
        } else if eighth > MAX_AUTO_CONNECTIONS as u64 {
            MAX_AUTO_CONNECTIONS
        } else {
            eighth as usize
        }
    }
}

} // verus!

pub fn max_connections_override(
    settings: &Settings,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<usize>, String> {
    let variable = format!("{}_MAX_CONNECTIONS", settings.prefix);
    let Some(raw) = lookup(&variable) else {
        return Ok(None);
    };
    let text = raw
        .into_string()
        .map_err(|_| format!("{variable} is not valid UTF-8"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed
        .parse::<usize>()
        .ok()
        .filter(|value| (1..=MAX_CONNECTIONS_OVERRIDE).contains(value))
        .ok_or_else(|| {
            format!(
                "{variable} must be a whole number from 1 to {MAX_CONNECTIONS_OVERRIDE}, not {trimmed:?}"
            )
        })?;
    Ok(Some(parsed))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub connections: usize,
    pub max_in_flight: usize,
    pub header_timeout: Duration,
    pub handshake_timeout: Duration,
}

impl Limits {
    pub fn for_open_files(open_files: u64) -> Self {
        Self::resolve(open_files, None)
    }

    pub fn resolve(open_files: u64, override_limit: Option<usize>) -> Self {
        let connections = connection_limit(open_files, override_limit);
        if let Some(explicit) = override_limit
            && u64::try_from(explicit).unwrap_or(u64::MAX) > open_files
        {
            crate::stderr::event(
                Level::Warn,
                "max_connections_exceeds_nofile",
                serde_json::json!({
                    "maxConnections": explicit,
                    "openFilesLimit": open_files,
                }),
            );
        }
        Self {
            connections,
            max_in_flight: connections.clamp(256, MAX_CONNECTIONS_OVERRIDE),
            header_timeout: Duration::from_secs(30),
            handshake_timeout: Duration::from_secs(10),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::for_open_files(1024)
    }
}

fn open_files() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid writable `libc::rlimit` local.
    (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0).then_some(limit)
}

pub fn raise_open_file_limit() -> u64 {
    let Some(limit) = open_files() else {
        return 1024;
    };
    let ceiling = if limit.rlim_max == libc::RLIM_INFINITY {
        1 << 20
    } else {
        limit.rlim_max.min(1 << 20)
    };
    for target in [ceiling, 1 << 16, 10_240] {
        if target <= limit.rlim_cur || target > ceiling {
            continue;
        }
        let raised = libc::rlimit {
            rlim_cur: target,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: `raised` is a valid initialized `libc::rlimit` local.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) } == 0 {
            return target;
        }
    }
    if limit.rlim_cur == libc::RLIM_INFINITY {
        u64::MAX
    } else {
        limit.rlim_cur
    }
}

const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(10);

pub struct RefusalLog {
    interval: Duration,
    state: Mutex<(Option<Instant>, u64)>,
}

impl RefusalLog {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            state: Mutex::new((None, 0)),
        }
    }

    pub fn admit(&self, now: Instant) -> Option<u64> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.0 {
            Some(last) if now.saturating_duration_since(last) < self.interval => {
                state.1 += 1;
                None
            }
            _ => {
                let suppressed = state.1;
                *state = (Some(now), 0);
                Some(suppressed)
            }
        }
    }
}

const ACCEPT_RETRY: Duration = Duration::from_millis(50);

pub struct Permitted<S> {
    stream: S,
    _permit: OwnedSemaphorePermit,
}

impl<S> Permitted<S> {
    pub fn new(stream: S, permit: OwnedSemaphorePermit) -> Self {
        Self {
            stream,
            _permit: permit,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Permitted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Permitted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, buffer)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(context, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

pub trait Handler: Send + Sync + 'static {
    fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        listener: http::Listener,
    ) -> impl Future<Output = Response<http::Body>> + Send;
}

pub const HTTP2_MAX_CONCURRENT_STREAMS: u32 = 256;

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

struct ActivityStream<S> {
    inner: S,
    io_progress: Arc<std::sync::atomic::AtomicU64>,
    saw_h2: Arc<std::sync::atomic::AtomicBool>,
    preface_matched: usize,
    preface_done: bool,
}

impl<S> ActivityStream<S> {
    fn new(
        inner: S,
        io_progress: Arc<std::sync::atomic::AtomicU64>,
        saw_h2: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            inner,
            io_progress,
            saw_h2,
            preface_matched: 0,
            preface_done: false,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ActivityStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            let filled = buf.filled();
            if filled.len() > before {
                self.io_progress
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if !self.preface_done {
                    for &byte in &filled[before..] {
                        if byte == H2_PREFACE[self.preface_matched] {
                            self.preface_matched += 1;
                            if self.preface_matched == H2_PREFACE.len() {
                                self.saw_h2.store(true, std::sync::atomic::Ordering::SeqCst);
                                self.preface_done = true;
                                break;
                            }
                        } else {
                            self.preface_done = true;
                            break;
                        }
                    }
                }
            }
        }
        res
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ActivityStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &res
            && *n > 0
        {
            self.io_progress
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        res
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &res
            && *n > 0
        {
            self.io_progress
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        res
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct ConnActivityGuard {
    active_on_conn: Arc<std::sync::atomic::AtomicUsize>,
    idle_notify: Arc<tokio::sync::Notify>,
}

impl ConnActivityGuard {
    fn enter(
        active_on_conn: Arc<std::sync::atomic::AtomicUsize>,
        idle_notify: Arc<tokio::sync::Notify>,
    ) -> Self {
        active_on_conn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        idle_notify.notify_one();
        Self {
            active_on_conn,
            idle_notify,
        }
    }
}

impl Drop for ConnActivityGuard {
    fn drop(&mut self) {
        if self
            .active_on_conn
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.idle_notify.notify_one();
        }
    }
}

struct InFlightRequestGuard {
    _permit: Option<OwnedSemaphorePermit>,
    _conn_activity: Option<ConnActivityGuard>,
}

fn is_healthz(request: &Request<Incoming>) -> bool {
    request.method() == hyper::Method::GET && request.uri().path() == "/healthz"
}

struct GuardedBody {
    inner: http::Body,
    _guard: InFlightRequestGuard,
}

impl hyper::body::Body for GuardedBody {
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
pub fn serve<S, H: Handler>(stream: S, handler: Arc<H>, listener: http::Listener, limits: Limits)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let in_flight = Arc::new(Semaphore::new(limits.max_in_flight.max(1)));
    serve_with_in_flight(stream, handler, listener, limits, in_flight);
}

#[allow(clippy::too_many_lines)]
fn serve_with_in_flight<S, H: Handler>(
    stream: S,
    handler: Arc<H>,
    listener: http::Listener,
    limits: Limits,
    in_flight: Arc<Semaphore>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        // Preview listener serves untrusted browsers over HTTP/1.1 only so
        // unauthenticated peers cannot hold open idle HTTP/2 connections.
        if listener == http::Listener::Browser {
            let handler = service_fn(move |request: Request<Incoming>| {
                let handler = handler.clone();
                let in_flight = in_flight.clone();
                async move {
                    let permit = if is_healthz(&request) {
                        None
                    } else {
                        Some(
                            in_flight
                                .acquire_owned()
                                .await
                                .expect("in-flight semaphore is never closed"),
                        )
                    };
                    let guard = InFlightRequestGuard {
                        _permit: permit,
                        _conn_activity: None,
                    };
                    let response = handler.handle(request, listener).await;
                    let response = response.map(|inner| GuardedBody {
                        inner,
                        _guard: guard,
                    });
                    Ok::<_, std::convert::Infallible>(response)
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.header_timeout)
                .serve_connection(TokioIo::new(stream), handler)
                .with_upgrades()
                .await;
            return;
        }

        let active_on_conn = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let idle_notify = Arc::new(tokio::sync::Notify::new());
        let io_progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let saw_h2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let active_for_service = active_on_conn.clone();
        let notify_for_service = idle_notify.clone();
        let saw_h2_for_service = saw_h2.clone();
        let handler = service_fn(move |request: Request<Incoming>| {
            let handler = handler.clone();
            let in_flight = in_flight.clone();
            let active_on_conn = active_for_service.clone();
            let idle_notify = notify_for_service.clone();
            let is_h2 = request.version() == Version::HTTP_2;
            if is_h2 {
                saw_h2_for_service.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            async move {
                // Guard active_on_conn before awaiting the semaphore so cancellation
                // while waiting for a permit never leaks the per-connection counter.
                let conn_activity = ConnActivityGuard::enter(active_on_conn, idle_notify);
                let permit = if is_healthz(&request) {
                    None
                } else {
                    Some(
                        in_flight
                            .acquire_owned()
                            .await
                            .expect("in-flight semaphore is never closed"),
                    )
                };
                let guard = InFlightRequestGuard {
                    _permit: permit,
                    _conn_activity: Some(conn_activity),
                };
                let mut response = handler.handle(request, listener).await;
                if is_h2 {
                    response.headers_mut().remove(hyper::header::CONNECTION);
                }
                let response = response.map(|inner| GuardedBody {
                    inner,
                    _guard: guard,
                });
                Ok::<_, std::convert::Infallible>(response)
            }
        });
        let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(limits.header_timeout);
        builder
            .http2()
            .timer(TokioTimer::new())
            .max_concurrent_streams(Some(HTTP2_MAX_CONCURRENT_STREAMS))
            .keep_alive_interval(Some(Duration::from_secs(15)))
            .keep_alive_timeout(limits.header_timeout);
        let tracked = ActivityStream::new(stream, io_progress.clone(), saw_h2.clone());
        let conn = builder.serve_connection_with_upgrades(TokioIo::new(tracked), handler);
        tokio::pin!(conn);
        let idle_timeout = limits.header_timeout;
        let idle_watchdog = async {
            loop {
                if saw_h2.load(std::sync::atomic::Ordering::SeqCst)
                    && active_on_conn.load(std::sync::atomic::Ordering::SeqCst) == 0
                {
                    let progress_before = io_progress.load(std::sync::atomic::Ordering::Relaxed);
                    tokio::select! {
                        () = tokio::time::sleep(idle_timeout) => {
                            let progress_after = io_progress.load(std::sync::atomic::Ordering::Relaxed);
                            if saw_h2.load(std::sync::atomic::Ordering::SeqCst)
                                && active_on_conn.load(std::sync::atomic::Ordering::SeqCst) == 0
                                && progress_after == progress_before
                            {
                                break;
                            }
                        }
                        () = idle_notify.notified() => {}
                    }
                } else {
                    tokio::select! {
                        () = idle_notify.notified() => {}
                        () = tokio::time::sleep(idle_timeout) => {}
                    }
                }
            }
        };
        tokio::select! {
            _ = &mut conn => {}
            () = idle_watchdog => {
                // Gracefully emit an HTTP/2 GOAWAY frame and allow buffered writes to flush.
                conn.as_mut().graceful_shutdown();
                let grace = idle_timeout.min(Duration::from_secs(5));
                let _ = tokio::time::timeout(grace, &mut conn).await;
            }
        }
    });
}

const KEEPALIVE: socket2::TcpKeepalive = socket2::TcpKeepalive::new()
    .with_time(Duration::from_secs(60))
    .with_interval(Duration::from_secs(15))
    .with_retries(4);

pub fn keep_alive(stream: &TcpStream) -> std::io::Result<()> {
    socket2::SockRef::from(stream).set_tcp_keepalive(&KEEPALIVE)
}

fn accept<H: Handler>(
    stream: TcpStream,
    tcp: &Tcp,
    handler: Arc<H>,
    limits: Limits,
    permit: OwnedSemaphorePermit,
    in_flight: Arc<Semaphore>,
    refusals: Arc<RefusalLog>,
) {
    let listener = tcp.kind;
    let peer = stream.peer_addr().ok();
    let _ = keep_alive(&stream);
    let _ = stream.set_nodelay(true);
    let stream = Permitted::new(stream, permit);
    let Some(tls) = &tcp.tls else {
        serve_with_in_flight(stream, handler, listener, limits, in_flight);
        return;
    };
    let acceptors = tls.acceptors();
    let pairing = acceptors.pairing && listener == http::Listener::Api;
    let acceptor = match listener {
        http::Listener::Api | http::Listener::SecureApi | http::Listener::Pairing(_) => {
            acceptors.api
        }
        http::Listener::Browser => acceptors.preview,
    };
    tokio::spawn(async move {
        let error =
            match tokio::time::timeout(limits.handshake_timeout, acceptor.accept(stream)).await {
                Ok(Ok(stream)) => {
                    let listener = if pairing && !presented_certificate(&stream) {
                        http::Listener::Pairing(peer.map(|peer| peer.ip()))
                    } else if listener == http::Listener::Api && presented_certificate(&stream) {
                        http::Listener::SecureApi
                    } else {
                        listener
                    };
                    return serve_with_in_flight(stream, handler, listener, limits, in_flight);
                }
                Ok(Err(error)) => error.to_string(),
                Err(_) => "the TLS handshake timed out".to_string(),
            };
        if let Some(suppressed) = refusals.admit(Instant::now()) {
            crate::stderr::event(
                Level::Warn,
                "tls_refused",
                serde_json::json!({"peer": peer, "error": error, "suppressed": suppressed}),
            );
        }
    });
}

fn presented_certificate<S>(stream: &tokio_rustls::server::TlsStream<S>) -> bool {
    stream
        .get_ref()
        .1
        .peer_certificates()
        .is_some_and(|certificates| !certificates.is_empty())
}

async fn admit(
    permits: &Arc<Semaphore>,
    full: &RefusalLog,
    on_full: impl FnOnce(u64),
) -> OwnedSemaphorePermit {
    if let Ok(permit) = permits.clone().try_acquire_owned() {
        return permit;
    }
    if let Some(suppressed) = full.admit(Instant::now()) {
        on_full(suppressed);
    }
    permits
        .clone()
        .acquire_owned()
        .await
        .expect("the connection semaphore is never closed")
}

fn log_full(listener: &'static str, limit: usize) -> impl FnOnce(u64) {
    move |suppressed| {
        crate::stderr::event(
            Level::Warn,
            "connections_full",
            serde_json::json!({"listener": listener, "limit": limit, "suppressed": suppressed}),
        );
    }
}

struct Tcp {
    listener: TcpListener,
    tls: Option<Arc<Tls>>,
    kind: http::Listener,
}

pub struct Listening {
    unix: Option<UnixListener>,
    api: Option<Tcp>,
    preview: Option<Tcp>,
    pub socket: Option<PathBuf>,
    pub listen: Option<String>,
    pub preview_listen: Option<String>,
    pub preview_url: Option<String>,
    pub tls: Option<&'static str>,
    pub pairing: bool,
}

pub struct Serving(Vec<tokio::task::JoinHandle<()>>);

impl Serving {
    pub fn stop(self) {
        for task in self.0 {
            task.abort();
        }
    }
}

async fn bind_tcp(
    address: &str,
    skippable: bool,
    skipped_event: &str,
) -> Result<Option<TcpListener>, String> {
    match TcpListener::bind(address).await {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if skippable => {
            crate::stderr::event(
                Level::Warn,
                skipped_event,
                serde_json::json!({"listen": address, "error": error.to_string()}),
            );
            Ok(None)
        }
        Err(error) => Err(format!("cannot listen on {address}: {error}")),
    }
}

pub struct Prepared {
    network: Network,
    tls: Option<Arc<Tls>>,
}

pub fn prepare(network: Network) -> Result<Prepared, String> {
    let tls = network
        .tls
        .clone()
        .map(Tls::open)
        .transpose()?
        .map(Arc::new);
    Ok(Prepared { network, tls })
}

impl Prepared {
    pub fn tls(&self) -> Option<Arc<Tls>> {
        self.tls.clone()
    }

    pub async fn bind(self) -> Result<Listening, String> {
        bind(self.network, self.tls).await
    }
}

async fn bind(network: Network, tls: Option<Arc<Tls>>) -> Result<Listening, String> {
    let unix = match &network.socket {
        Some(path) => {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path)
                .map_err(|error| format!("cannot listen on {}: {error}", path.display()))?;
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .map_err(|error| error.to_string())?;
            Some(listener)
        }
        None => None,
    };
    let api = match &network.listen {
        Some(address) => bind_tcp(address, network.listen_is_default, "listen_skipped")
            .await?
            .map(|listener| Tcp {
                listener,
                tls: tls.clone(),
                kind: http::Listener::Api,
            }),
        None => None,
    };
    let preview = match &network.preview_listen {
        Some(address) => bind_tcp(address, network.listen_is_default, "preview_listen_skipped")
            .await?
            .map(|listener| Tcp {
                listener,
                tls: tls.clone(),
                kind: http::Listener::Browser,
            }),
        None => None,
    };
    let preview_listen = preview
        .as_ref()
        .and_then(|_| network.preview_listen.clone());
    let scheme = if tls.is_some() { "https" } else { "http" };
    Ok(Listening {
        listen: api.as_ref().and_then(|_| network.listen.clone()),
        preview_url: network.preview_url.clone().or_else(|| {
            preview_listen
                .as_ref()
                .map(|address| format!("{scheme}://{address}"))
        }),
        preview_listen,
        pairing: tls.as_ref().is_some_and(|tls| tls.acceptors().pairing),
        tls: tls.map(|tls| {
            if tls.acceptors().mutual {
                "mutual"
            } else {
                "server"
            }
        }),
        socket: network.socket,
        unix,
        api,
        preview,
    })
}

impl Listening {
    #[cfg(test)]
    pub fn addresses(&self) -> [Option<std::net::SocketAddr>; 2] {
        [&self.api, &self.preview]
            .map(|tcp| tcp.as_ref().and_then(|tcp| tcp.listener.local_addr().ok()))
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn serve<H: Handler>(self, handler: Arc<H>, limits: Limits) -> Serving {
        let mut tasks = Vec::new();
        // Give each listener (Unix socket, API TCP, Preview TCP) its own in-flight
        // semaphore so untrusted preview traffic cannot starve API or local-socket calls.
        if let Some(listener) = self.unix {
            let handler = handler.clone();
            let in_flight = Arc::new(Semaphore::new(limits.max_in_flight.max(1)));
            let permits = Arc::new(Semaphore::new(limits.connections));
            let full = RefusalLog::new(REFUSAL_LOG_INTERVAL);
            tasks.push(tokio::spawn(async move {
                loop {
                    let permit =
                        admit(&permits, &full, log_full("socket", limits.connections)).await;
                    match listener.accept().await {
                        Ok((stream, _)) => serve_with_in_flight(
                            Permitted::new(stream, permit),
                            handler.clone(),
                            http::Listener::SecureApi,
                            limits,
                            in_flight.clone(),
                        ),
                        Err(_) => tokio::time::sleep(ACCEPT_RETRY).await,
                    }
                }
            }));
        }
        let refusals = Arc::new(RefusalLog::new(REFUSAL_LOG_INTERVAL));
        for tcp in [self.api, self.preview].into_iter().flatten() {
            let (handler, refusals) = (handler.clone(), refusals.clone());
            let in_flight = Arc::new(Semaphore::new(limits.max_in_flight.max(1)));
            let permits = Arc::new(Semaphore::new(limits.connections));
            let full = RefusalLog::new(REFUSAL_LOG_INTERVAL);
            let name = match tcp.kind {
                http::Listener::Api | http::Listener::SecureApi | http::Listener::Pairing(_) => {
                    "api"
                }
                http::Listener::Browser => "preview",
            };
            tasks.push(tokio::spawn(async move {
                loop {
                    let permit = admit(&permits, &full, log_full(name, limits.connections)).await;
                    match tcp.listener.accept().await {
                        Ok((stream, _)) => {
                            accept(
                                stream,
                                &tcp,
                                handler.clone(),
                                limits,
                                permit,
                                in_flight.clone(),
                                refusals.clone(),
                            );
                        }
                        Err(_) => tokio::time::sleep(ACCEPT_RETRY).await,
                    }
                }
            }));
        }
        Serving(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Permitted, RefusalLog, admit, bind_tcp, keep_alive, log_full, open_files,
        raise_open_file_limit,
    };

    #[tokio::test]
    async fn a_skipped_or_full_listener_is_a_warning() {
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = taken.local_addr().unwrap().to_string();
        assert!(
            bind_tcp(&address, true, "levels_skipped")
                .await
                .unwrap()
                .is_none()
        );
        let skipped = crate::stderr::recorded::matching(|line| line["listen"] == address.as_str());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["event"], "levels_skipped");
        assert_eq!(skipped[0]["level"], "warn");
        assert!(skipped[0]["error"].is_string());

        log_full("levels-listener", 7)(3);
        let full = crate::stderr::recorded::matching(|line| line["listener"] == "levels-listener");
        assert_eq!(full.len(), 1);
        assert_eq!(
            full[0],
            serde_json::json!({"type": "kumobad", "level": "warn", "event": "connections_full", "listener": "levels-listener", "limit": 7, "suppressed": 3})
        );
    }
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Semaphore,
    };

    #[tokio::test]
    async fn a_full_listener_says_so_once_per_interval_and_takes_the_next_free_slot() {
        let permits = Arc::new(Semaphore::new(1));
        let full = RefusalLog::new(Duration::from_secs(10));
        let noted = std::sync::Mutex::new(Vec::new());
        let note = |suppressed| noted.lock().unwrap().push(suppressed);
        let held = admit(&permits, &full, note).await;
        assert!(noted.lock().unwrap().is_empty(), "a free slot is not full");
        let waiting =
            tokio::time::timeout(Duration::from_millis(100), admit(&permits, &full, note));
        assert!(waiting.await.is_err(), "admitted past the cap");
        let waiting =
            tokio::time::timeout(Duration::from_millis(100), admit(&permits, &full, note));
        assert!(waiting.await.is_err(), "admitted past the cap");
        assert_eq!(*noted.lock().unwrap(), vec![0]);
        drop(held);
        let next = tokio::time::timeout(Duration::from_secs(1), admit(&permits, &full, note));
        assert!(next.await.is_ok());
    }

    #[tokio::test]
    async fn accepted_tcp_connections_probe_a_silent_peer_after_a_minute() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let socket = socket2::SockRef::from(&accepted);
        assert!(!socket.keepalive().unwrap());
        keep_alive(&accepted).unwrap();
        assert!(socket.keepalive().unwrap());
        assert_eq!(
            socket.tcp_keepalive_time().unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(
            socket.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(15)
        );
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), 4);
    }

    #[tokio::test]
    async fn an_upgraded_connection_keeps_its_slot_until_it_closes() {
        use hyper_util::rt::TokioIo;
        let permits = Arc::new(Semaphore::new(1));
        let (server, mut client) = tokio::net::UnixStream::pair().unwrap();
        let stream = Permitted::new(server, permits.clone().acquire_owned().await.unwrap());
        let (upgraded_tx, upgraded_rx) = tokio::sync::oneshot::channel();
        let upgraded_tx = Arc::new(std::sync::Mutex::new(Some(upgraded_tx)));
        let service = hyper::service::service_fn(move |request: hyper::Request<_>| {
            let upgraded_tx = upgraded_tx.clone();
            async move {
                tokio::spawn(async move {
                    let upgraded = hyper::upgrade::on(request).await.unwrap();
                    let sender = upgraded_tx.lock().unwrap().take().unwrap();
                    let _ = sender.send(upgraded);
                });
                hyper::Response::builder()
                    .status(101)
                    .header("connection", "upgrade")
                    .header("upgrade", "test")
                    .body(http_body_util::Empty::<bytes::Bytes>::new())
            }
        });
        let connection = tokio::spawn(
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades(),
        );
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: k\r\nconnection: upgrade\r\nupgrade: test\r\n\r\n")
            .await
            .unwrap();
        let mut head = [0u8; 12];
        client.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"HTTP/1.1 101");
        let upgraded = upgraded_rx.await.unwrap();
        connection.await.unwrap().unwrap();
        assert_eq!(
            permits.available_permits(),
            0,
            "the slot was freed while the upgraded stream was still open"
        );
        drop(upgraded);
        assert_eq!(permits.available_permits(), 1);
    }

    #[test]
    fn raising_the_open_file_limit_never_lowers_it() {
        let before = open_files().unwrap().rlim_cur;
        let raised = raise_open_file_limit();
        assert!(raised >= before, "{before} became {raised}");
        let now = open_files().unwrap().rlim_cur;
        assert!(
            now == raised || now == libc::RLIM_INFINITY,
            "{now} is not {raised}"
        );
    }

    #[test]
    fn refused_handshakes_are_logged_at_most_once_per_interval_with_a_count() {
        let log = RefusalLog::new(Duration::from_secs(10));
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(log.admit(at(0)), Some(0));
        assert_eq!((1..=114).filter_map(|_| log.admit(at(1))).count(), 0);
        assert_eq!(log.admit(at(9)), None);
        assert_eq!(log.admit(at(10)), Some(115));
        assert_eq!(log.admit(at(30)), Some(0));
    }

    #[tokio::test]
    async fn healthz_bypasses_in_flight_saturation_and_http1_slow_response_completes() {
        use super::{Handler, Limits, serve_with_in_flight};
        use crate::http;
        use hyper::{Request, Response, body::Incoming};

        struct SlowHandler {
            release: Arc<tokio::sync::Notify>,
        }
        impl Handler for SlowHandler {
            async fn handle(
                self: Arc<Self>,
                request: Request<Incoming>,
                _listener: http::Listener,
            ) -> Response<http::Body> {
                if request.uri().path() == "/healthz" {
                    return http::json_response(200, serde_json::json!({"ok": true}));
                }
                if request.uri().path() == "/slow" {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    return http::json_response(200, serde_json::json!({"slow": true}));
                }
                self.release.notified().await;
                http::json_response(200, serde_json::json!({"blocked": true}))
            }
        }

        let release = Arc::new(tokio::sync::Notify::new());
        let handler = Arc::new(SlowHandler {
            release: release.clone(),
        });
        let limits = Limits {
            connections: 8,
            max_in_flight: 1,
            header_timeout: Duration::from_millis(120),
            handshake_timeout: Duration::from_secs(1),
        };
        let in_flight = Arc::new(Semaphore::new(1));

        // 1. Hold the only in_flight permit with a blocked request on conn 1.
        let (s1, mut c1) = tokio::net::UnixStream::pair().unwrap();
        serve_with_in_flight(
            s1,
            handler.clone(),
            http::Listener::Api,
            limits,
            in_flight.clone(),
        );
        c1.write_all(b"GET /block HTTP/1.1\r\nhost: k\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(in_flight.available_permits(), 0);

        // 2. /healthz on conn 2 must still answer 200 immediately without waiting.
        let (s2, mut c2) = tokio::net::UnixStream::pair().unwrap();
        serve_with_in_flight(
            s2,
            handler.clone(),
            http::Listener::Api,
            limits,
            in_flight.clone(),
        );
        c2.write_all(b"GET /healthz HTTP/1.1\r\nhost: k\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), c2.read_to_end(&mut resp))
            .await
            .expect("/healthz must not stall behind saturated in_flight")
            .unwrap();
        assert!(String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200"));
        release.notify_waiters();
        let mut blocked_resp = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(1), c1.read(&mut blocked_resp)).await;

        // 3. HTTP/1.1 slow response longer than header_timeout must NOT be cut off by H2 watchdog.
        let (s3, mut c3) = tokio::net::UnixStream::pair().unwrap();
        serve_with_in_flight(s3, handler, http::Listener::Api, limits, in_flight);
        c3.write_all(b"GET /slow HTTP/1.1\r\nhost: k\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut slow_resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), c3.read_to_end(&mut slow_resp))
            .await
            .expect("HTTP/1.1 slow response must complete")
            .unwrap();
        let text = String::from_utf8_lossy(&slow_resp);
        assert!(
            text.contains("HTTP/1.1 200") && text.contains("\"slow\":true"),
            "{text}"
        );
    }
}

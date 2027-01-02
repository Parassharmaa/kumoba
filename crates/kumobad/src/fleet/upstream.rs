use super::hosts::Credentials;
use crate::{http::Body, service::ApiError};
use bytes::{Buf, Bytes};
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response, StatusCode, Version, body::Incoming, client::conn::http1::SendRequest,
};
use rustls::{
    DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_rustls::TlsConnector;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IDLE_CONNECTIONS: usize = 16;
// Stay safely below kumobad's 30s server header_read_timeout.
const IDLE_CONNECTION_TTL: Duration = Duration::from_secs(20);

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type PooledBody = UnsyncBoxBody<Bytes, BoxError>;
type PooledSender = SendRequest<PooledBody>;

struct IdleConnection {
    sender: PooledSender,
    returned_at: Instant,
}

#[derive(Default)]
struct Pool {
    idle: Mutex<VecDeque<IdleConnection>>,
}

impl Pool {
    fn pop(&self) -> Option<PooledSender> {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        while idle.front().is_some_and(|entry| {
            now.saturating_duration_since(entry.returned_at) >= IDLE_CONNECTION_TTL
        }) {
            idle.pop_front();
        }
        while let Some(entry) = idle.pop_back() {
            if !entry.sender.is_closed() {
                return Some(entry.sender);
            }
        }
        None
    }

    async fn checkout(&self) -> Option<PooledSender> {
        while let Some(mut sender) = self.pop() {
            if sender.is_ready() || sender.ready().await.is_ok() {
                return Some(sender);
            }
        }
        None
    }

    fn put(&self, sender: PooledSender) {
        if sender.is_closed() {
            return;
        }
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        while idle.front().is_some_and(|entry| {
            now.saturating_duration_since(entry.returned_at) >= IDLE_CONNECTION_TTL
        }) {
            idle.pop_front();
        }
        while idle.len() >= MAX_IDLE_CONNECTIONS {
            idle.pop_front();
        }
        idle.push_back(IdleConnection {
            sender,
            returned_at: now,
        });
    }

    fn release(pool: Arc<Self>, mut sender: PooledSender) {
        if sender.is_closed() {
            return;
        }
        if sender.is_ready() {
            pool.put(sender);
            return;
        }
        tokio::spawn(async move {
            if sender.ready().await.is_ok() {
                pool.put(sender);
            }
        });
    }
}

fn box_body<B>(body: B) -> PooledBody
where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    body.map_frame(|frame| frame.map_data(|mut data| data.copy_to_bytes(data.remaining())))
        .map_err(Into::into)
        .boxed_unsync()
}

fn empty_body() -> PooledBody {
    http_body_util::Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn has_connection_token(headers: &hyper::HeaderMap, token: &str) -> bool {
    headers
        .get_all(hyper::header::CONNECTION)
        .iter()
        .any(|value| {
            value.to_str().is_ok_and(|text| {
                text.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(token))
            })
        })
}

fn is_request_keep_alive(headers: &hyper::HeaderMap) -> bool {
    !headers.contains_key(hyper::header::UPGRADE)
        && !has_connection_token(headers, "close")
        && !has_connection_token(headers, "upgrade")
}

fn is_response_keep_alive(
    status: StatusCode,
    version: Version,
    headers: &hyper::HeaderMap,
) -> bool {
    version == Version::HTTP_11
        && status != StatusCode::SWITCHING_PROTOCOLS
        && !status.is_server_error()
        && !has_connection_token(headers, "close")
        && !has_connection_token(headers, "upgrade")
}

fn is_stale_connection_error(error: &hyper::Error) -> bool {
    if crate::dial::refused_by_tls(error) {
        return false;
    }
    if error.is_closed() || error.is_incomplete_message() || error.is_canceled() {
        return true;
    }
    std::error::Error::source(error)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionAborted
            )
        })
}

pub struct Failure {
    pub reached: bool,
    pub error: ApiError,
}

impl From<Failure> for ApiError {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

#[derive(Debug)]
struct Pinned {
    fingerprint: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        use sha2::Digest;
        if sha2::Sha256::digest(end_entity.as_ref()).as_slice() == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the host's certificate does not match the pinned fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn parse_fingerprint(text: &str) -> Result<[u8; 32], String> {
    let hex = text
        .strip_prefix("sha256:")
        .unwrap_or(text)
        .replace(':', "");
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|index| {
            hex.get(index..index + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect::<Option<_>>()
        .ok_or_else(|| format!("{text:?} is not a sha256 fingerprint"))?;
    bytes
        .try_into()
        .map_err(|_| format!("{text:?} is not a sha256 fingerprint"))
}

#[derive(Clone)]
enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
    Tls {
        address: String,
        name: ServerName<'static>,
        connector: TlsConnector,
    },
}

#[derive(Clone)]
pub struct Target {
    endpoint: Endpoint,
    authority: String,
    pool: Arc<Pool>,
}

fn verifier(credentials: &Credentials) -> Result<Arc<dyn ServerCertVerifier>, String> {
    if let Some(fingerprint) = &credentials.fingerprint {
        return Ok(Arc::new(Pinned {
            fingerprint: parse_fingerprint(fingerprint)?,
            provider: crate::dial::provider(),
        }));
    }
    let roots = match &credentials.ca_pem {
        Some(pem) => {
            let mut roots = RootCertStore::empty();
            for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
                roots
                    .add(certificate.map_err(|error| format!("invalid host CA: {error}"))?)
                    .map_err(|error| format!("invalid host CA: {error}"))?;
            }
            roots
        }
        None => RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    };
    crate::dial::roots_verifier(roots)
}

fn identity(credentials: &Credentials) -> Result<Option<crate::dial::ClientIdentity>, String> {
    match (&credentials.cert_pem, &credentials.key_pem) {
        (Some(cert), Some(key)) => {
            let chain = CertificateDer::pem_slice_iter(cert.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| format!("invalid client certificate: {error}"))?;
            let key = PrivateKeyDer::from_pem_slice(key.as_bytes())
                .map_err(|error| format!("invalid client key: {error}"))?;
            Ok(Some((chain, key)))
        }
        (None, None) => Ok(None),
        _ => Err("a client certificate needs both its certificate and its key".into()),
    }
}

impl Target {
    pub fn new(url: &str, credentials: &Credentials, client_cert: bool) -> Result<Self, String> {
        if let Some(path) = url.strip_prefix("unix://") {
            return Ok(Self {
                endpoint: Endpoint::Unix(PathBuf::from(path)),
                authority: "kumobad".into(),
                pool: Arc::new(Pool::default()),
            });
        }
        let parsed = url::Url::parse(url).map_err(|_| format!("{url} is not a URL"))?;
        let host = parsed
            .host()
            .ok_or_else(|| format!("{url} names no host"))?;
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| format!("{url} names no port"))?;
        let address = format!("{host}:{port}");
        let endpoint = match parsed.scheme() {
            "http" => {
                let loopback = match &host {
                    url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
                    url::Host::Ipv4(ip) => ip.is_loopback(),
                    url::Host::Ipv6(ip) => ip.is_loopback(),
                };
                if !loopback {
                    return Err(format!(
                        "{url} would send the host token unencrypted to another machine: use https://"
                    ));
                }
                Endpoint::Tcp(address.clone())
            }
            "https" => Endpoint::Tls {
                name: crate::dial::server_name(&host)
                    .ok_or_else(|| format!("{url} names no valid TLS server name"))?,
                connector: crate::dial::connector(
                    verifier(credentials)?,
                    if client_cert {
                        identity(credentials)?
                    } else {
                        None
                    },
                )?,
                address: address.clone(),
            },
            other => return Err(format!("{url}: unsupported scheme {other}")),
        };
        Ok(Self {
            endpoint,
            authority: address,
            pool: Arc::new(Pool::default()),
        })
    }

    pub async fn connect<B>(&self) -> Result<SendRequest<B>, String>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let connect = async {
            match &self.endpoint {
                Endpoint::Unix(path) => {
                    let stream = tokio::net::UnixStream::connect(path)
                        .await
                        .map_err(|error| error.to_string())?;
                    crate::dial::handshake(stream)
                        .await
                        .map_err(|e| e.to_string())
                }
                Endpoint::Tcp(address) => {
                    let stream = tokio::net::TcpStream::connect(address)
                        .await
                        .map_err(|error| error.to_string())?;
                    let _ = stream.set_nodelay(true);
                    let _ = crate::listen::keep_alive(&stream);
                    crate::dial::handshake(stream)
                        .await
                        .map_err(|e| e.to_string())
                }
                Endpoint::Tls {
                    address,
                    name,
                    connector,
                } => {
                    let stream = tokio::net::TcpStream::connect(address)
                        .await
                        .map_err(|error| error.to_string())?;
                    let _ = stream.set_nodelay(true);
                    let _ = crate::listen::keep_alive(&stream);
                    let stream = connector
                        .connect(name.clone(), stream)
                        .await
                        .map_err(|error| format!("TLS: {error}"))?;
                    crate::dial::handshake(stream)
                        .await
                        .map_err(|e| e.to_string())
                }
            }
        };
        tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| "connecting timed out".to_string())?
    }

    pub fn authority(&self) -> &str {
        &self.authority
    }
}

pub struct Upstream {
    pub host_id: String,
    pub api: Target,
    pub preview: Option<Target>,
    token: String,
}

pub fn unavailable(host_id: &str, why: &str) -> ApiError {
    ApiError::Coded {
        status: 503,
        code: "host_unavailable",
        message: format!("host {host_id} is unavailable: {why}"),
    }
}

pub fn respond(response: Response<Incoming>) -> Response<Body> {
    response.map(|body| body.map_err(std::io::Error::other).boxed())
}

pub fn splice(
    mut response: Response<Incoming>,
    client: hyper::upgrade::OnUpgrade,
) -> Response<Body> {
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return respond(response);
    }
    let host = hyper::upgrade::on(&mut response);
    tokio::spawn(async move {
        let Ok(client) = client.await else {
            return;
        };
        let Ok(host) = host.await else {
            return;
        };
        let mut client = hyper_util::rt::TokioIo::new(client);
        let mut host = hyper_util::rt::TokioIo::new(host);
        let _ = tokio::io::copy_bidirectional(&mut client, &mut host).await;
    });
    let (parts, _) = response.into_parts();
    Response::from_parts(
        parts,
        http_body_util::Empty::new()
            .map_err(|never| match never {})
            .boxed(),
    )
}

impl Upstream {
    pub fn new(
        host_id: &str,
        url: &str,
        preview_url: Option<&str>,
        credentials: &Credentials,
    ) -> Result<Self, String> {
        Ok(Self {
            host_id: host_id.to_string(),
            api: Target::new(url, credentials, true)?,
            preview: preview_url
                .map(|url| Target::new(url, credentials, false))
                .transpose()?,
            token: credentials.token.clone(),
        })
    }

    fn map_send_error(&self, unsent: bool, error: &hyper::Error) -> Failure {
        if unsent || crate::dial::refused_by_tls(error) {
            return Failure {
                reached: false,
                error: unavailable(
                    &self.host_id,
                    &format!("the request did not reach the host: {error}"),
                ),
            };
        }
        Failure {
            reached: true,
            error: unavailable(
                &self.host_id,
                &format!("the request was sent but no answer came: {error}"),
            ),
        }
    }

    async fn send_raw<B>(
        &self,
        mut request: Request<B>,
        connected: &AtomicBool,
        inject_bearer: bool,
    ) -> Result<(Response<Incoming>, PooledSender, bool), Failure>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let unreached = |error: ApiError| Failure {
            reached: false,
            error,
        };
        let header = |value: &str| {
            hyper::header::HeaderValue::from_str(value)
                .map_err(|error| unreached(ApiError::Status(500, error.to_string())))
        };
        let host = header(self.api.authority())?;
        let headers = request.headers_mut();
        headers.insert(hyper::header::HOST, host);
        if inject_bearer {
            let authorization = header(&format!("Bearer {}", self.token))?;
            headers.insert(hyper::header::AUTHORIZATION, authorization);
        }

        let req_keep_alive = is_request_keep_alive(request.headers());
        let retry_head = (request.method() == hyper::Method::GET
            && request.body().size_hint().exact() == Some(0))
        .then(|| {
            (
                request.method().clone(),
                request.uri().clone(),
                request.version(),
                request.headers().clone(),
            )
        });
        let can_reuse_idle = req_keep_alive && request.method().is_safe();
        let request = request.map(box_body);

        // RFC 9112 §9.8: only reuse idle pooled connections for safe methods
        // that can be retried cleanly if the server asynchronously closed the
        // socket, so non-idempotent calls (e.g. POST /v1/sandboxes) never
        // falsely report `reached = true` (`mayExist` / `outcome_unknown`) on
        // a dead or idle-closed peer.
        let pooled = if can_reuse_idle {
            self.api.pool.checkout().await
        } else {
            None
        };
        let (mut sender, reused) = match pooled {
            Some(sender) => (sender, true),
            None => (
                Box::pin(self.api.connect::<PooledBody>())
                    .await
                    .map_err(|why| unreached(unavailable(&self.host_id, &why)))?,
                false,
            ),
        };
        connected.store(true, Ordering::SeqCst);
        let response = match sender.try_send_request(request).await {
            Ok(response) => response,
            Err(mut failed) if reused => {
                let unsent = failed.take_message();
                let error = failed.into_error();
                let stale_get = unsent.is_none() && is_stale_connection_error(&error);
                let retry_request = if let Some(original) = unsent {
                    Some(original)
                } else if stale_get {
                    retry_head.map(|(method, uri, version, headers)| {
                        let mut retry = Request::new(empty_body());
                        *retry.method_mut() = method;
                        *retry.uri_mut() = uri;
                        *retry.version_mut() = version;
                        *retry.headers_mut() = headers;
                        retry
                    })
                } else {
                    None
                };
                if let Some(retry_request) = retry_request {
                    connected.store(false, Ordering::SeqCst);
                    sender = Box::pin(self.api.connect::<PooledBody>())
                        .await
                        .map_err(|why| unreached(unavailable(&self.host_id, &why)))?;
                    connected.store(true, Ordering::SeqCst);
                    sender
                        .try_send_request(retry_request)
                        .await
                        .map_err(|mut failed| {
                            let unsent = failed.take_message().is_some();
                            self.map_send_error(unsent, &failed.into_error())
                        })?
                } else {
                    return Err(self.map_send_error(false, &error));
                }
            }
            Err(mut failed) => {
                let unsent = failed.take_message().is_some();
                return Err(self.map_send_error(unsent, &failed.into_error()));
            }
        };
        let keep_alive = req_keep_alive
            && is_response_keep_alive(response.status(), response.version(), response.headers());
        Ok((response, sender, keep_alive))
    }

    pub async fn send<B>(&self, request: Request<B>) -> Result<Response<Incoming>, ApiError>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.send_tracked(request).await.map_err(ApiError::from)
    }

    pub async fn send_tracked<B>(&self, request: Request<B>) -> Result<Response<Incoming>, Failure>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.send_watched(request, &AtomicBool::new(false)).await
    }

    pub async fn send_watched<B>(
        &self,
        request: Request<B>,
        connected: &AtomicBool,
    ) -> Result<Response<Incoming>, Failure>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (response, sender, keep_alive) = self.send_raw(request, connected, true).await?;
        if keep_alive {
            Pool::release(self.api.pool.clone(), sender);
        }
        Ok(response)
    }

    /// Forward a request to the host API without injecting the fleet's bearer token.
    /// Used when the client authenticates with a host-signed `X-Kumoba-Preview-Token`
    /// so the host verifies the preview token and receives the client's `Authorization` untouched.
    pub async fn send_without_bearer<B>(
        &self,
        request: Request<B>,
        connected: &AtomicBool,
    ) -> Result<Response<Incoming>, Failure>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (response, sender, keep_alive) = self.send_raw(request, connected, false).await?;
        if keep_alive {
            Pool::release(self.api.pool.clone(), sender);
        }
        Ok(response)
    }

    pub async fn json(
        &self,
        method: hyper::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<(u16, Value), ApiError> {
        tokio::time::timeout(timeout, self.json_now(method, path, body))
            .await
            .map_err(|_| {
                unavailable(
                    &self.host_id,
                    &format!("{path} did not answer within {} s", timeout.as_secs_f32()),
                )
            })?
    }

    async fn json_now(
        &self,
        method: hyper::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), ApiError> {
        let payload = body.map(Value::to_string).unwrap_or_default();
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(payload)))
            .map_err(|error| ApiError::Status(500, error.to_string()))?;
        let (response, mut sender, keep_alive) = self
            .send_raw(request, &AtomicBool::new(false), true)
            .await
            .map_err(ApiError::from)?;
        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|error| unavailable(&self.host_id, &error.to_string()))?
            .to_bytes();
        if keep_alive && !sender.is_closed() && (sender.is_ready() || sender.ready().await.is_ok())
        {
            self.api.pool.put(sender);
        }
        let value = serde_json::from_slice(&bytes).map_err(|_| {
            unavailable(
                &self.host_id,
                &format!("sent an unreadable reply (HTTP {status})"),
            )
        })?;
        Ok((status, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_take_hex_with_or_without_colons() {
        let bytes = [0xabu8; 32];
        let hex = "ab".repeat(32);
        assert_eq!(parse_fingerprint(&hex).unwrap(), bytes);
        assert_eq!(parse_fingerprint(&format!("sha256:{hex}")).unwrap(), bytes);
        let colons: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(parse_fingerprint(&colons.join(":")).unwrap(), bytes);
        assert!(parse_fingerprint("abc").is_err());
        assert!(parse_fingerprint(&hex[..62]).is_err());
    }

    #[test]
    fn plain_http_is_only_for_this_machine() {
        let credentials = Credentials::default();
        assert!(Target::new("http://127.0.0.1:7788", &credentials, true).is_ok());
        assert!(Target::new("unix:///run/kumobad.sock", &credentials, true).is_ok());
        let error = Target::new("http://10.0.0.5:7788", &credentials, true)
            .err()
            .unwrap();
        assert!(error.contains("unencrypted"), "{error}");
    }

    #[tokio::test]
    async fn host_poll_reuses_one_mtls_connection_across_health_checks() {
        use crate::fleet::{
            health::{Host, State},
            hosts::{NewHost, Store},
        };
        use std::sync::atomic::AtomicUsize;

        let authority = crate::tls::testing::Authority::new("pool test CA");
        let server_leaf = authority.server();
        let client_leaf = authority.client();
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(authority.pem().as_bytes()).unwrap())
            .unwrap();
        let provider = crate::dial::provider();
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(server_leaf.pem.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(server_leaf.key_pem.as_bytes()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handshakes = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let handshakes_srv = handshakes.clone();
        let requests_srv = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = stream.set_nodelay(true);
                let acceptor = acceptor.clone();
                let handshakes = handshakes_srv.clone();
                let requests = requests_srv.clone();
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    handshakes.fetch_add(1, Ordering::SeqCst);
                    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                        let requests = requests.clone();
                        async move {
                            requests.fetch_add(1, Ordering::SeqCst);
                            let body = match req.uri().path() {
                                "/healthz" => r#"{"ok":true}"#.to_string(),
                                "/v1/capacity" => r#"{"maxRunning":4,"running":0}"#.to_string(),
                                "/v1/info" => format!(
                                    r#"{{"hostId":"h1","version":"{}","platform":{{"os":"linux","arch":"x86_64","hypervisorAvailable":true}},"guestProtocolVersion":1,"images":[],"labels":{{}},"draining":false}}"#,
                                    crate::fleet::health::VERSION
                                ),
                                _ => "{}".to_string(),
                            };
                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(200)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("hosts.json"), &dir.path().join("fleet.key")).unwrap();
        let record = store
            .add(NewHost {
                host_id: "h1".into(),
                url: format!("https://127.0.0.1:{port}"),
                preview_url: None,
                labels: std::collections::BTreeMap::new(),
                credentials: Credentials {
                    token: "tok".into(),
                    ca_pem: Some(authority.pem()),
                    cert_pem: Some(client_leaf.pem),
                    key_pem: Some(client_leaf.key_pem),
                    ..Credentials::default()
                },
            })
            .unwrap();
        let host = Host::new(record, &store);
        host.poll().await;
        host.poll().await;
        assert_eq!(host.state(3), State::Active);
        assert_eq!(requests.load(Ordering::SeqCst), 6);
        assert_eq!(handshakes.load(Ordering::SeqCst), 1);
        server.abort();
    }

    async fn read_http_head(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        String::from_utf8(head).unwrap()
    }

    #[tokio::test]
    async fn dropped_idle_keepalive_recovers_cleanly_and_never_duplicates_post() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let post_count = Arc::new(AtomicUsize::new(0));
        let post_count_srv = post_count.clone();
        let (drop_idle_1_tx, drop_idle_1_rx) = tokio::sync::oneshot::channel::<()>();
        let (drop_idle_2_tx, drop_idle_2_rx) = tokio::sync::oneshot::channel::<()>();
        let (dropped_idle_2_tx, dropped_idle_2_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // Conn 1: serve GET #1, then drop socket while idle (forces race on GET #2).
            let (mut s1, _) = listener.accept().await.unwrap();
            assert!(read_http_head(&mut s1).await.starts_with("GET /first "));
            s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"step\": 1}")
                .await
                .unwrap();
            drop_idle_1_rx.await.unwrap();
            drop(s1);

            // Conn 2: serve retried GET #2, then drop socket while idle before POST #1.
            let (mut s2, _) = listener.accept().await.unwrap();
            assert!(read_http_head(&mut s2).await.starts_with("GET /second "));
            s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"step\": 2}")
                .await
                .unwrap();
            drop_idle_2_rx.await.unwrap();
            drop(s2);
            let _ = dropped_idle_2_tx.send(());

            // Conn 3: serve POST /once on a fresh connection (never reuses idle s2).
            let (mut s3, _) = listener.accept().await.unwrap();
            assert!(read_http_head(&mut s3).await.starts_with("POST /once "));
            post_count_srv.fetch_add(1, Ordering::SeqCst);
            s3.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"step\": 3}")
                .await
                .unwrap();

            // Conn 4: accept POST /drop on a fresh connection and drop after reading.
            let (mut s4, _) = listener.accept().await.unwrap();
            assert!(read_http_head(&mut s4).await.starts_with("POST /drop "));
            post_count_srv.fetch_add(1, Ordering::SeqCst);
            drop(s4);
        });

        let upstream = Upstream::new(
            "drop-test",
            &format!("http://127.0.0.1:{port}"),
            None,
            &Credentials {
                token: "tok".into(),
                ..Credentials::default()
            },
        )
        .unwrap();

        let (st, val) = upstream
            .json(hyper::Method::GET, "/first", None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!((st, val["step"].as_i64()), (200, Some(1)));

        drop_idle_1_tx.send(()).unwrap();
        let (st, val) = upstream
            .json(hyper::Method::GET, "/second", None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!((st, val["step"].as_i64()), (200, Some(2)));

        // Even with zero delay after the idle socket drops, POST dials fresh and succeeds once.
        drop_idle_2_tx.send(()).unwrap();
        dropped_idle_2_rx.await.unwrap();
        let (st, val) = upstream
            .json(hyper::Method::POST, "/once", None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!((st, val["step"].as_i64()), (200, Some(3)));
        assert_eq!(post_count.load(Ordering::SeqCst), 1);

        let req = Request::post("/drop")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let failure = upstream.send_tracked(req).await.err().unwrap();
        assert!(
            failure.reached,
            "POST that reached server must report reached=true"
        );
        assert_eq!(post_count.load(Ordering::SeqCst), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn post_after_stopped_host_never_reports_reached_on_stale_pool_socket() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            assert!(read_http_head(&mut s1).await.starts_with("GET /health "));
            s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            // Keep the idle connection open until stop_tx fires, then drop both
            // the idle socket and the listener simultaneously (no delay).
            let _ = stop_rx.await;
            drop(s1);
            drop(listener);
        });

        let upstream = Upstream::new(
            "stop-test",
            &format!("http://127.0.0.1:{port}"),
            None,
            &Credentials {
                token: "tok".into(),
                ..Credentials::default()
            },
        )
        .unwrap();

        let (st, _) = upstream
            .json(hyper::Method::GET, "/health", None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(st, 200);

        let _ = stop_tx.send(());
        server.await.unwrap();

        // Immediately issue a non-idempotent POST with zero sleep: must dial fresh,
        // get connection refused, and report reached=false (never mayExist).
        let req = Request::post("/v1/sandboxes")
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap();
        let failure = upstream.send_tracked(req).await.err().unwrap();
        assert!(
            !failure.reached,
            "POST to a stopped host must not report reached=true via a stale idle socket"
        );
    }

    #[tokio::test]
    async fn connection_close_responses_are_not_reused() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            assert!(read_http_head(&mut s1).await.starts_with("GET /close "));
            s1.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 11\r\n\r\n{\"step\": 4}",
            )
            .await
            .unwrap();
            let (mut s2, _) = listener.accept().await.unwrap();
            assert!(
                read_http_head(&mut s2)
                    .await
                    .starts_with("GET /after-close ")
            );
            s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"step\": 5}")
                .await
                .unwrap();
            drop(s1);
            drop(s2);
        });

        let upstream = Upstream::new(
            "close-test",
            &format!("http://127.0.0.1:{port}"),
            None,
            &Credentials {
                token: "tok".into(),
                ..Credentials::default()
            },
        )
        .unwrap();

        let (st, val) = upstream
            .json(hyper::Method::GET, "/close", None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!((st, val["step"].as_i64()), (200, Some(4)));
        let (st, val) = upstream
            .json(
                hyper::Method::GET,
                "/after-close",
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!((st, val["step"].as_i64()), (200, Some(5)));
        server.await.unwrap();
    }
}

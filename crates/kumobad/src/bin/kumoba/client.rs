use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, StatusCode, Version, body::Incoming};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_rustls::TlsConnector;

pub struct Failure {
    pub exit: i32,
    pub status: Option<u16>,
    pub code: String,
    pub reason: Option<String>,
    pub message: String,
    pub retry_after: Option<u64>,
    pub suggestion: Option<String>,
}

impl Failure {
    pub fn new(exit: i32, code: &str, message: impl Into<String>) -> Self {
        Self {
            exit,
            status: None,
            code: code.into(),
            reason: None,
            message: message.into(),
            retry_after: None,
            suggestion: None,
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(2, "usage", message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(2, "config_invalid", message)
    }

    pub fn no_token(message: impl Into<String>) -> Self {
        Self {
            reason: Some("no_token".into()),
            ..Self::new(3, "config_invalid", message)
        }
    }

    pub fn unreachable(message: impl Into<String>) -> Self {
        Self::new(3, "unreachable", message)
    }

    pub fn failed(code: &str, message: impl Into<String>) -> Self {
        Self::new(1, code, message)
    }

    pub fn suggest(mut self, suggestion: Option<String>) -> Self {
        self.suggestion = suggestion;
        self
    }

    pub fn rejected(status: u16, retry_after: Option<u64>, body: &[u8]) -> Self {
        let value = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
        let code = text("error");
        let message = text("message").or_else(|| code.clone()).unwrap_or_else(|| {
            match String::from_utf8_lossy(body).trim() {
                "" => format!("kumobad responded {status}"),
                other => other.to_string(),
            }
        });
        Self {
            exit: 1,
            status: Some(status),
            code: code.unwrap_or_else(|| "daemon_error".into()),
            reason: text("reason").or_else(|| {
                (value.get("mayExist") == Some(&serde_json::Value::Bool(true)))
                    .then(|| "may_exist".to_string())
            }),
            message,
            retry_after,
            suggestion: None,
        }
    }

    pub fn exit_code(&self) -> i32 {
        self.exit
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Debug for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} [{}] {}", self.exit, self.code, self.message)
    }
}

pub fn retry_after(headers: &hyper::HeaderMap) -> Option<u64> {
    headers
        .get(hyper::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
    Tls {
        address: String,
        name: ServerName<'static>,
        connector: TlsConnector,
    },
}

pub type RequestBody = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;
type Sender = hyper::client::conn::http1::SendRequest<RequestBody>;

fn full(bytes: Bytes) -> RequestBody {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn streamed(reader: impl tokio::io::AsyncRead + Send + 'static) -> RequestBody {
    use tokio_stream::StreamExt;
    let stream = tokio_util::io::ReaderStream::with_capacity(reader, 1 << 20)
        .map(|chunk| chunk.map(hyper::body::Frame::data));
    http_body_util::StreamBody::new(stream).boxed_unsync()
}

fn request_body(payload: crate::args::Payload) -> Result<(RequestBody, Option<u64>), Failure> {
    Ok(match payload {
        crate::args::Payload::Bytes(bytes) => {
            let length = bytes.len() as u64;
            (full(Bytes::from(bytes)), Some(length))
        }
        crate::args::Payload::File(path) => {
            let file = std::fs::File::open(&path).map_err(|error| {
                Failure::usage(format!("cannot read {}: {error}", path.display()))
            })?;
            let length = file
                .metadata()
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|metadata| metadata.len());
            (streamed(tokio::fs::File::from_std(file)), length)
        }
        crate::args::Payload::Stdin => (streamed(tokio::io::stdin()), None),
    })
}

const MAX_IDLE_CONNECTIONS: usize = 16;
// Stay safely below kumobad's 30s server header_read_timeout.
const IDLE_CONNECTION_TTL: Duration = Duration::from_secs(20);

struct IdleConnection {
    host: String,
    sender: Sender,
    returned_at: Instant,
}

#[derive(Default)]
struct Pool {
    idle: Mutex<VecDeque<IdleConnection>>,
}

impl Pool {
    fn pop(&self) -> Option<(String, Sender)> {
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
                return Some((entry.host, entry.sender));
            }
        }
        None
    }

    async fn checkout(&self) -> Option<(String, Sender)> {
        while let Some((host, mut sender)) = self.pop() {
            if sender.is_ready() || sender.ready().await.is_ok() {
                return Some((host, sender));
            }
        }
        None
    }

    fn put(&self, host: String, sender: Sender) {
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
            host,
            sender,
            returned_at: now,
        });
    }

    fn release(pool: Arc<Self>, host: String, mut sender: Sender) {
        if sender.is_closed() {
            return;
        }
        if sender.is_ready() {
            pool.put(host, sender);
            return;
        }
        tokio::spawn(async move {
            if sender.ready().await.is_ok() {
                pool.put(host, sender);
            }
        });
    }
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

fn is_response_keep_alive(
    status: StatusCode,
    version: Version,
    headers: &hyper::HeaderMap,
) -> bool {
    version == Version::HTTP_11
        && status != StatusCode::SWITCHING_PROTOCOLS
        && status.is_success()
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

pub struct Connection {
    endpoint: Endpoint,
    pool: Arc<Pool>,
    token: String,
    transfer_token: Option<String>,
    transfer_token_file: Option<PathBuf>,
    pub display: String,
    pub token_source: String,
    pub home: PathBuf,
}

fn home(
    lookup: &impl Fn(&str) -> Option<std::ffi::OsString>,
    user_home: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, Failure> {
    if let Some(home) = lookup("KUMOBA_HOME") {
        return Ok(PathBuf::from(home));
    }
    lookup("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(user_home)
        .map(|home| home.join(".kumoba"))
        .ok_or_else(|| Failure::config("cannot find the home directory: set KUMOBA_HOME"))
}

pub fn shown_url(url: &str) -> String {
    if url.starts_with("unix://") {
        return url.to_string();
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return "...".into();
    };
    let named = scheme.starts_with(|first: char| first.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|each| each.is_ascii_alphanumeric() || "+.-".contains(each));
    if !named {
        return "...".into();
    }
    let hidden = format!("{}://...", scheme.to_ascii_lowercase());
    let Ok(parsed) = url::Url::parse(url) else {
        return hidden;
    };
    let userless = parsed.username().is_empty() && parsed.password().is_none();
    match parsed.host_str() {
        Some(host) if !(host.is_empty() || userless && rest.contains('@')) => match parsed.port() {
            Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
            None => format!("{}://{host}", parsed.scheme()),
        },
        _ => hidden,
    }
}

impl Connection {
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
        user_home: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<Self, Failure> {
        let home = home(&lookup, user_home)?;
        let text = |name: &str| lookup(name).and_then(|value| value.into_string().ok());
        let url = text("KUMOBA_URL")
            .unwrap_or_else(|| format!("unix://{}", home.join("kumobad.sock").display()));
        let endpoint = endpoint(&url, &lookup)?;
        let named_file = lookup("KUMOBA_TOKEN_FILE").map(PathBuf::from);
        let token_file = named_file.clone().unwrap_or_else(|| home.join("token"));
        let (token, token_source) = match text("KUMOBA_TOKEN") {
            Some(token) if !token.is_empty() => (token, "KUMOBA_TOKEN".to_string()),
            _ => {
                let token = std::fs::read_to_string(&token_file)
                    .ok()
                    .map(|token| token.trim().to_string())
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        Failure::no_token(format!(
                            "No kumobad token at {}: start kumobad once so it writes one, or set KUMOBA_TOKEN or KUMOBA_TOKEN_FILE",
                            token_file.display()
                        ))
                    })?;
                let source = match named_file {
                    Some(file) => format!("KUMOBA_TOKEN_FILE ({})", file.display()),
                    None => token_file.display().to_string(),
                };
                (token, source)
            }
        };
        let transfer_token = text("KUMOBA_TRANSFER_TOKEN").filter(|token| !token.trim().is_empty());
        let transfer_token_file = if transfer_token.is_some() {
            None
        } else {
            lookup("KUMOBA_TRANSFER_TOKEN_FILE")
                .or_else(|| lookup("KUMOBAD_TRANSFER_TOKEN_FILE"))
                .map(PathBuf::from)
        };
        Ok(Self {
            display: shown_url(&url),
            endpoint,
            pool: Arc::new(Pool::default()),
            token,
            transfer_token,
            transfer_token_file,
            token_source,
            home,
        })
    }

    fn closed(&self, method: &str, error: &hyper::Error) -> Failure {
        if !crate::dial::refused_by_tls(error) {
            return maybe_ran(
                method,
                Failure::failed(
                    "protocol",
                    format!(
                        "kumobad at {} closed the connection after it received the request",
                        self.display
                    ),
                ),
            );
        }
        let mut reason = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            let _ = std::fmt::Write::write_fmt(&mut reason, format_args!(": {cause}"));
            source = cause.source();
        }
        Failure::unreachable(format!(
            "kumobad at {} closed the TLS connection: {reason}{}",
            self.display,
            tls_hint(error)
        ))
    }

    async fn connect(&self) -> Result<(String, Sender), Failure> {
        let unreachable = |error: std::io::Error| {
            Failure::unreachable(format!("Cannot reach kumobad at {}: {error}", self.display))
        };
        match &self.endpoint {
            Endpoint::Unix(path) => {
                let stream = tokio::net::UnixStream::connect(path)
                    .await
                    .map_err(unreachable)?;
                Ok(("kumobad".to_string(), handshake(stream).await?))
            }
            Endpoint::Tcp(address) => {
                let stream = tokio::net::TcpStream::connect(address)
                    .await
                    .map_err(unreachable)?;
                let _ = stream.set_nodelay(true);
                Ok((address.clone(), handshake(stream).await?))
            }
            Endpoint::Tls {
                address,
                name,
                connector,
            } => {
                let stream = tokio::net::TcpStream::connect(address)
                    .await
                    .map_err(unreachable)?;
                let _ = stream.set_nodelay(true);
                let stream = connector
                    .connect(name.clone(), stream)
                    .await
                    .map_err(|error| {
                        Failure::unreachable(format!(
                            "TLS with kumobad at {} failed: {error}{}",
                            self.display,
                            tls_hint(&error)
                        ))
                    })?;
                Ok((address.clone(), handshake(stream).await?))
            }
        }
    }

    pub async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<(&'static str, crate::args::Payload)>,
    ) -> Result<Response<Incoming>, Failure> {
        let read = method == "GET" && body.is_none();
        match self.send_once(method, path, body).await {
            Err(error)
                if read
                    && error.status == Some(503)
                    && error.reason.as_deref() == Some("sandbox_restored")
                    && error.retry_after.is_none() =>
            {
                self.send_once(method, path, None).await
            }
            other => other,
        }
    }

    fn build_empty_request(
        &self,
        method: &str,
        path: &str,
        host: &str,
    ) -> Result<Request<RequestBody>, Failure> {
        Request::builder()
            .method(method)
            .uri(path)
            .header("host", host)
            .header("authorization", format!("Bearer {}", self.token))
            .body(full(Bytes::new()))
            .map_err(|error| Failure::usage(error.to_string()))
    }

    async fn send_once(
        &self,
        method: &str,
        path: &str,
        body: Option<(&'static str, crate::args::Payload)>,
    ) -> Result<Response<Incoming>, Failure> {
        let empty_get = method == "GET" && body.is_none();
        let transfer_token = if method == "POST" && path.starts_with("/v1/checkpoints/import") {
            if let Some(token) = &self.transfer_token {
                Some(token.trim().to_string())
            } else if let Some(path) = &self.transfer_token_file {
                let raw = std::fs::read_to_string(path).map_err(|error| {
                    Failure::config(format!(
                        "cannot read transfer token file {}: {error}",
                        path.display()
                    ))
                })?;
                let trimmed = raw.trim().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            } else {
                None
            }
        } else {
            None
        };
        let (mut host, mut sender, reused) =
            if empty_get && let Some((host, sender)) = self.pool.checkout().await {
                (host, sender, true)
            } else {
                let (host, sender) = self.connect().await?;
                (host, sender, false)
            };
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", &host)
            .header("authorization", format!("Bearer {}", self.token));
        if let Some(transfer_token) = transfer_token {
            request = request.header("kumoba-transfer-token", transfer_token);
        }
        let payload = match body {
            Some((content_type, payload)) => {
                request = request.header("content-type", content_type);
                let (payload, length) = request_body(payload)?;
                if let Some(length) = length {
                    request = request.header("content-length", length);
                }
                payload
            }
            None => full(Bytes::new()),
        };
        let request = request
            .body(payload)
            .map_err(|error| Failure::usage(error.to_string()))?;
        let response = match sender.try_send_request(request).await {
            Ok(response) => response,
            Err(mut failed) if reused => {
                let unsent = failed.take_message();
                let error = failed.into_error();
                let stale_get = empty_get && unsent.is_none() && is_stale_connection_error(&error);
                let retry_request = if let Some(original) = unsent {
                    Some(original)
                } else if stale_get {
                    Some(self.build_empty_request(method, path, &host)?)
                } else {
                    None
                };
                if let Some(retry_request) = retry_request {
                    let (fresh_host, fresh_sender) = self.connect().await?;
                    host = fresh_host;
                    sender = fresh_sender;
                    sender
                        .try_send_request(retry_request)
                        .await
                        .map_err(|failed| self.closed(method, &failed.into_error()))?
                } else {
                    return Err(self.closed(method, &error));
                }
            }
            Err(failed) => return Err(self.closed(method, &failed.into_error())),
        };
        if response.status().is_success() {
            if is_response_keep_alive(response.status(), response.version(), response.headers()) {
                Pool::release(self.pool.clone(), host, sender);
            }
            return Ok(response);
        }
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers());
        let bytes = read_all(response, usize::MAX)
            .await
            .map_err(|failure| maybe_ran(method, failure))?;
        Err(Failure::rejected(status, retry_after, &bytes))
    }
}

fn rustls_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(found) = error.downcast_ref::<rustls::Error>().or_else(|| {
            error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        }) {
            return Some(found);
        }
        cause = error.source();
    }
    None
}

fn tls_hint(error: &(dyn std::error::Error + 'static)) -> &'static str {
    use rustls::{AlertDescription as Alert, CertificateError, Error};
    match rustls_error(error) {
        Some(Error::AlertReceived(
            Alert::CertificateRequired
            | Alert::UnknownCA
            | Alert::BadCertificate
            | Alert::UnsupportedCertificate
            | Alert::CertificateRevoked
            | Alert::CertificateExpired
            | Alert::CertificateUnknown,
        )) => {
            ". kumobad refused the client certificate: set KUMOBA_CERT_FILE and KUMOBA_KEY_FILE to one its KUMOBAD_TLS_CLIENT_CA signed"
        }
        Some(Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
            ". For a certificate from a private CA, set KUMOBA_CA_FILE"
        }
        _ => "",
    }
}

fn read_pem<T>(
    lookup: &impl Fn(&str) -> Option<std::ffi::OsString>,
    variable: &str,
    read: impl FnOnce(&PathBuf) -> Result<T, rustls::pki_types::pem::Error>,
) -> Result<Option<T>, Failure> {
    let Some(path) = lookup(variable).map(PathBuf::from) else {
        return Ok(None);
    };
    read(&path).map(Some).map_err(|error| {
        use rustls::pki_types::pem::Error;
        let why = match error {
            Error::Base64Decode(_) => "bad base64 in a PEM block".into(),
            Error::MissingSectionEnd { .. } => "a PEM block has no END line".into(),
            Error::IllegalSectionStart { .. } => "a PEM block has a malformed BEGIN line".into(),
            other => other.to_string(),
        };
        Failure::config(format!("cannot read {variable} {}: {why}", path.display()))
    })
}

fn certificates(
    path: &PathBuf,
) -> Result<Vec<CertificateDer<'static>>, rustls::pki_types::pem::Error> {
    CertificateDer::pem_file_iter(path)?.collect()
}

const TLS_FILES: [&str; 3] = ["KUMOBA_CA_FILE", "KUMOBA_CERT_FILE", "KUMOBA_KEY_FILE"];

fn endpoint(
    url: &str,
    lookup: &impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Endpoint, Failure> {
    let shown = shown_url(url);
    let unknown = || {
        Failure::config(format!(
            "KUMOBA_URL must be unix:///path/to/kumobad.sock, http://127.0.0.1:port or https://host:port, got {shown}"
        ))
    };
    let parsed = match url.strip_prefix("unix://") {
        Some(_) => None,
        None => Some(url::Url::parse(url).map_err(|_| unknown())?),
    };
    if let Some(parsed) = parsed.as_ref().filter(|parsed| parsed.scheme() == "https") {
        return tls_endpoint(url, parsed, lookup);
    }
    if let Some(variable) = TLS_FILES.into_iter().find(|name| lookup(name).is_some()) {
        return Err(Failure::config(format!(
            "{variable} is set, but it applies only to an https:// KUMOBA_URL, and KUMOBA_URL is {shown}: use https:// or unset {variable}"
        )));
    }
    let Some(parsed) = parsed else {
        return Ok(Endpoint::Unix(PathBuf::from(&url["unix://".len()..])));
    };
    if parsed.scheme() != "http" {
        return Err(unknown());
    }
    let host = parsed.host().ok_or_else(unknown)?;
    let loopback = match &host {
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    if !loopback {
        return Err(Failure::config(format!(
            "KUMOBA_URL {shown} would send the token unencrypted to another machine: use https://host:port (kumobad serves it with KUMOBAD_TLS_CERT and KUMOBAD_TLS_KEY), or http:// only to 127.0.0.1 or localhost"
        )));
    }
    Ok(Endpoint::Tcp(format!(
        "{host}:{}",
        parsed.port_or_known_default().unwrap_or(80)
    )))
}

fn tls_endpoint(
    url: &str,
    parsed: &url::Url,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Endpoint, Failure> {
    let shown = shown_url(url);
    let invalid = || {
        Failure::config(format!(
            "KUMOBA_URL {shown} is not a valid https://host:port URL"
        ))
    };
    let host = parsed.host().ok_or_else(invalid)?;
    let name = crate::dial::server_name(&host).ok_or_else(invalid)?;
    let address = format!("{host}:{}", parsed.port_or_known_default().unwrap_or(443));
    let roots = match read_pem(&lookup, "KUMOBA_CA_FILE", certificates)? {
        Some(certificates) => {
            let mut roots = RootCertStore::empty();
            let (added, _) = roots.add_parsable_certificates(certificates);
            if added == 0 {
                return Err(Failure::config("KUMOBA_CA_FILE holds no PEM certificate"));
            }
            roots
        }
        None => RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    };
    let cert = read_pem(&lookup, "KUMOBA_CERT_FILE", certificates)?;
    let key = read_pem(&lookup, "KUMOBA_KEY_FILE", |path| {
        PrivateKeyDer::from_pem_file(path)
    })?;
    let identity = match (cert, key) {
        (Some(cert), Some(_)) if cert.is_empty() => {
            return Err(Failure::config(format!(
                "cannot read KUMOBA_CERT_FILE {}: no items found",
                lookup("KUMOBA_CERT_FILE")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .display()
            )));
        }
        (Some(cert), Some(key)) => Some((cert, key)),
        (None, None) => None,
        _ => {
            return Err(Failure::config(
                "set both KUMOBA_CERT_FILE and KUMOBA_KEY_FILE to present a client certificate",
            ));
        }
    };
    let paired = identity.is_some();
    let verifier = crate::dial::roots_verifier(roots).map_err(Failure::config)?;
    let connector = crate::dial::connector(verifier, identity).map_err(|error| {
        Failure::config(if paired {
            format!("KUMOBA_CERT_FILE and KUMOBA_KEY_FILE do not form a usable pair: {error}")
        } else {
            error
        })
    })?;
    Ok(Endpoint::Tls {
        address,
        name,
        connector,
    })
}

async fn handshake<S>(stream: S) -> Result<Sender, Failure>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    crate::dial::handshake(stream)
        .await
        .map_err(|error| Failure::unreachable(format!("kumobad handshake failed: {error}")))
}

impl Connection {
    pub async fn upgrade(
        &self,
        path: &str,
        body: Vec<u8>,
        protocol: &str,
    ) -> Result<hyper::upgrade::Upgraded, Failure> {
        let (host, mut sender) = self.connect().await?;
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", host)
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .header("connection", "upgrade")
            .header("upgrade", protocol)
            .body(full(Bytes::from(body)))
            .map_err(|error| Failure::usage(error.to_string()))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| self.closed("POST", &error))?;
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            return hyper::upgrade::on(response).await.map_err(|error| {
                maybe_ran(
                    "POST",
                    Failure::failed("protocol", format!("the shell connection failed: {error}")),
                )
            });
        }
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers());
        let bytes = read_all(response, usize::MAX)
            .await
            .map_err(|failure| maybe_ran("POST", failure))?;
        Err(Failure::rejected(status, retry_after, &bytes))
    }
}

pub fn maybe_ran(method: &str, failure: Failure) -> Failure {
    Failure {
        reason: (method != "GET").then(|| "outcome_unknown".to_string()),
        ..failure
    }
}

pub async fn read_all(response: Response<Incoming>, limit: usize) -> Result<Bytes, Failure> {
    http_body_util::Limited::new(response.into_body(), limit)
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .map_err(|error| {
            Failure::failed(
                "protocol",
                if error.is::<http_body_util::LengthLimitError>() {
                    format!("kumobad sent a reply over {} MiB", limit >> 20)
                } else {
                    format!("reading the kumobad response failed: {error}")
                },
            )
        })
}

pub enum CopyError {
    Read(Failure),
    Write(std::io::Error),
}

pub fn declared_size(headers: &hyper::HeaderMap) -> Option<u64> {
    headers.get("x-file-size")?.to_str().ok()?.parse().ok()
}

pub fn cut_short(received: u64, declared: Option<u64>, why: Option<String>) -> Failure {
    let of = declared
        .map(|declared| format!(" of {declared}"))
        .unwrap_or_default();
    let why = why.map(|error| format!(": {error}")).unwrap_or_default();
    Failure::failed(
        "protocol",
        format!("kumobad download ended after {received}{of} bytes{why}"),
    )
}

pub fn check_size(received: u64, declared: Option<u64>) -> Result<(), Failure> {
    match declared {
        Some(declared) if received < declared => Err(cut_short(received, Some(declared), None)),
        _ => Ok(()),
    }
}

pub async fn copy_body(
    response: Response<Incoming>,
    out: &mut impl std::io::Write,
) -> Result<(), CopyError> {
    let declared = declared_size(response.headers());
    let mut body = response.into_body();
    let mut received = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| {
            CopyError::Read(cut_short(received, declared, Some(error.to_string())))
        })?;
        if let Ok(data) = frame.into_data() {
            received += data.len() as u64;
            out.write_all(&data).map_err(CopyError::Write)?;
        }
    }
    out.flush().map_err(CopyError::Write)?;
    check_size(received, declared).map_err(CopyError::Read)
}

#[cfg(test)]
mod tests {
    use super::{Connection, Endpoint, Failure, check_size, declared_size, endpoint, request_body};
    use crate::args::Payload;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn a_file_payload_streams_and_a_pipe_has_no_declared_length() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive");
        let content: Vec<u8> = (0..3_000_000u32)
            .map(|byte| byte.to_le_bytes()[0])
            .collect();
        std::fs::write(&file, &content).unwrap();
        let Ok((body, length)) = request_body(Payload::File(file)) else {
            panic!("the file opens");
        };
        assert_eq!(length, Some(content.len() as u64));
        assert_eq!(body.collect().await.unwrap().to_bytes(), content);

        let fifo = dir.path().join("pipe");
        let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated path string inside the test tempdir.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let writer = {
            let fifo = fifo.clone();
            let content = content.clone();
            std::thread::spawn(move || std::fs::write(fifo, content).unwrap())
        };
        let Ok((body, length)) = request_body(Payload::File(fifo)) else {
            panic!("the pipe opens");
        };
        assert_eq!(length, None);
        assert_eq!(body.collect().await.unwrap().to_bytes(), content);
        writer.join().unwrap();
    }
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa,
        KeyPair,
    };
    use std::{collections::HashMap, ffi::OsString, path::Path, sync::Arc};

    fn issuer() -> CertifiedIssuer<'static, KeyPair> {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
    }

    fn leaf(
        issuer: &CertifiedIssuer<'static, KeyPair>,
        usage: ExtendedKeyUsagePurpose,
    ) -> (rcgen::Certificate, KeyPair) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.extended_key_usages = vec![usage];
        (params.signed_by(&key, issuer).unwrap(), key)
    }

    fn write(dir: &Path, name: &str, contents: &str) -> OsString {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path.into_os_string()
    }

    fn connection(url: &str, files: &[(&str, OsString)]) -> Result<Connection, Failure> {
        let env: HashMap<&str, OsString> = files.iter().cloned().collect();
        Ok(Connection {
            endpoint: endpoint(url, &|name: &str| env.get(name).cloned())?,
            pool: Arc::new(super::Pool::default()),
            token: "token".into(),
            transfer_token: None,
            transfer_token_file: None,
            display: super::shown_url(url),
            token_source: "KUMOBA_TOKEN".into(),
            home: std::path::PathBuf::from("/nonexistent-home"),
        })
    }

    async fn daemon(ca: &CertifiedIssuer<'static, KeyPair>) -> u16 {
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        let (cert, key) = leaf(ca, ExtendedKeyUsagePurpose::ServerAuth);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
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
                vec![cert.der().clone()],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let service =
                        hyper::service::service_fn(|request: hyper::Request<_>| async move {
                            let authorized = request.headers().get("authorization")
                                == Some(&hyper::header::HeaderValue::from_static("Bearer token"));
                            hyper::Response::builder()
                                .status(if authorized { 200 } else { 401 })
                                .body(http_body_util::Full::new(bytes::Bytes::from_static(b"{}")))
                        });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        port
    }

    async fn hanging_up_daemon(ca: &CertifiedIssuer<'static, KeyPair>) -> u16 {
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        let (cert, key) = leaf(ca, ExtendedKeyUsagePurpose::ServerAuth);
        let config = rustls::ServerConfig::builder_with_provider(crate::dial::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(acceptor.accept(stream).await);
            }
        });
        port
    }

    #[tokio::test]
    async fn only_a_read_interrupted_by_restore_is_sent_again_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = connection(&url, &[]).unwrap();
        let server = tokio::spawn(async move {
            for method in ["GET", "GET", "POST"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                assert!(head.starts_with(method.as_bytes()));
                let body = r#"{"error":"unavailable","reason":"sandbox_restored"}"#;
                let reply = format!(
                    "HTTP/1.1 503 Unavailable\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        for (method, path) in [
            ("GET", "/v1/sandboxes/id/files/list?path=/"),
            ("POST", "/v1/sandboxes/id/exec"),
        ] {
            let error = client.send(method, path, None).await.unwrap_err();
            assert_eq!(error.reason.as_deref(), Some("sandbox_restored"));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_daemon_that_hangs_up_is_not_blamed_on_the_client_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let ca = issuer();
        let url = format!("https://localhost:{}", hanging_up_daemon(&ca).await);
        let ca_file = ("KUMOBA_CA_FILE", write(dir.path(), "ca.pem", &ca.pem()));
        let failed = connection(&url, &[ca_file])
            .ok()
            .unwrap()
            .send("GET", "/v1/images", None)
            .await;
        let message = failed
            .err()
            .map(|failure| (failure.exit_code(), failure.message().to_string()));
        assert!(
            message.as_ref().is_some_and(|(code, text)| *code == 1
                && text.contains("closed the connection after it received the request")
                && !text.contains("certificate")),
            "{message:?}"
        );
    }

    #[tokio::test]
    async fn over_https_the_cli_trusts_the_ca_file_and_presents_its_client_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let ca = issuer();
        let port = daemon(&ca).await;
        let url = format!("https://localhost:{port}");
        let (client, client_key) = leaf(&ca, ExtendedKeyUsagePurpose::ClientAuth);
        let ca_file = ("KUMOBA_CA_FILE", write(dir.path(), "ca.pem", &ca.pem()));
        let identity = [
            (
                "KUMOBA_CERT_FILE",
                write(dir.path(), "client.pem", &client.pem()),
            ),
            (
                "KUMOBA_KEY_FILE",
                write(dir.path(), "client.key", &client_key.serialize_pem()),
            ),
        ];
        let full = [ca_file.clone(), identity[0].clone(), identity[1].clone()];
        let response = connection(&url, &full)
            .ok()
            .unwrap()
            .send("GET", "/v1/images", None)
            .await;
        assert_eq!(
            response.ok().map(|response| response.status().as_u16()),
            Some(200)
        );

        let refused = connection(&url, &[ca_file])
            .ok()
            .unwrap()
            .send("GET", "/v1/images", None)
            .await;
        let message = refused
            .err()
            .map(|failure| (failure.exit_code(), failure.message().to_string()));
        assert!(
            message.as_ref().is_some_and(|(code, text)| *code == 3
                && text.contains("closed the TLS connection")
                && text.contains("CertificateRequired")
                && text.contains("KUMOBA_CERT_FILE")),
            "{message:?}"
        );

        let untrusted = connection(&url, &identity)
            .ok()
            .unwrap()
            .send("GET", "/v1/images", None)
            .await;
        let message = untrusted.err().map(|failure| failure.message().to_string());
        assert!(
            message.as_deref().is_some_and(
                |text| text.contains("UnknownIssuer") && text.contains("KUMOBA_CA_FILE")
            ),
            "{message:?}"
        );
    }

    #[test]
    fn https_urls_and_tls_files_are_checked_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let address = |url: &str| match connection(url, &[])
            .ok()
            .map(|connection| connection.endpoint)
        {
            Some(Endpoint::Tls { address, .. }) => address,
            _ => panic!("{url} is not a TLS endpoint"),
        };
        assert_eq!(
            address("https://sandboxes.example.com"),
            "sandboxes.example.com:443"
        );
        assert_eq!(address("https://[fd00::1]:7788/"), "[fd00::1]:7788");
        assert_eq!(address("https://192.0.2.10:7788"), "192.0.2.10:7788");
        let usage = |files: &[(&str, OsString)]| {
            connection("https://localhost:7788", files)
                .err()
                .map(|failure| (failure.exit_code(), failure.message().to_string()))
        };
        let lone = usage(&[("KUMOBA_CERT_FILE", write(dir.path(), "c.pem", ""))]);
        assert!(
            lone.as_ref()
                .is_some_and(|(code, text)| *code == 2 && text.contains("KUMOBA_KEY_FILE")),
            "{lone:?}"
        );
        let missing = usage(&[(
            "KUMOBA_CA_FILE",
            dir.path().join("none.pem").into_os_string(),
        )]);
        assert!(
            missing
                .as_ref()
                .is_some_and(|(_, text)| text.starts_with("cannot read KUMOBA_CA_FILE")),
            "{missing:?}"
        );
        let empty = usage(&[("KUMOBA_CA_FILE", write(dir.path(), "empty.pem", ""))]);
        assert!(
            empty
                .as_ref()
                .is_some_and(|(_, text)| text.contains("holds no PEM certificate")),
            "{empty:?}"
        );
    }

    #[test]
    fn without_home_the_default_paths_come_from_the_user_record() {
        let env = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, OsString> = pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).into()))
                .collect();
            move |name: &str| map.get(name).cloned()
        };
        let user = || Some(std::path::PathBuf::from("/home/user"));
        let home = |pairs: &[(&str, &str)]| {
            super::home(&env(pairs), user).map_err(|failure| failure.message().to_string())
        };
        assert_eq!(home(&[]), Ok(Path::new("/home/user/.kumoba").into()));
        assert_eq!(
            home(&[("HOME", "")]),
            Ok(Path::new("/home/user/.kumoba").into())
        );
        assert_eq!(home(&[("HOME", "/h")]), Ok(Path::new("/h/.kumoba").into()));
        assert_eq!(home(&[("KUMOBA_HOME", "/k")]), Ok(Path::new("/k").into()));
        assert_eq!(
            super::home(&env(&[]), || None).map_err(|failure| failure.message().to_string()),
            Err("cannot find the home directory: set KUMOBA_HOME".to_string())
        );
    }

    #[test]
    fn a_url_is_shown_without_its_user_password_path_or_query() {
        for (given, shown) in [
            ("https://user:pw@host:7788/x?token=t#f", "https://host:7788"),
            ("http://127.0.0.1:7788", "http://127.0.0.1:7788"),
            ("https://[fd00::1]:7788/", "https://[fd00::1]:7788"),
            (
                "unix:///home/me/.kumoba/kumobad.sock",
                "unix:///home/me/.kumoba/kumobad.sock",
            ),
            ("user:pw@host", "..."),
            ("ftp://x", "ftp://x"),
            ("HTTPS://LOCALHOST:7788", "https://localhost:7788"),
            ("https://u:p/S3CRET@host:7788", "https://..."),
            ("https://u:p?S3CRET@host:7788", "https://..."),
            ("https://u:p#S3CRET@host:7788", "https://..."),
            ("https://u:p@S3CRET@host:7788", "https://host:7788"),
            ("https://S3/CRET@host:7788", "https://..."),
            ("https://u:S3CRET@", "https://..."),
            ("not a url", "..."),
            ("s3 cret://u:p@host", "..."),
        ] {
            assert_eq!(super::shown_url(given), shown, "{given}");
            assert!(!super::shown_url(given).contains("S3"), "{given}");
        }
    }

    #[test]
    fn a_download_shorter_than_its_declared_size_fails() {
        let failure = check_size(3, Some(10))
            .err()
            .map(|failure| failure.message().to_string());
        assert_eq!(
            failure.as_deref(),
            Some("kumobad download ended after 3 of 10 bytes")
        );
        assert!(check_size(10, Some(10)).is_ok());
        assert!(check_size(12, Some(10)).is_ok());
        assert!(check_size(0, Some(0)).is_ok());
        assert!(check_size(3, None).is_ok());
    }

    #[test]
    fn reads_the_declared_file_size() {
        let mut headers = hyper::HeaderMap::new();
        assert_eq!(declared_size(&headers), None);
        headers.insert("x-file-size", "42".parse().unwrap());
        assert_eq!(declared_size(&headers), Some(42));
        headers.insert("x-file-size", "-1".parse().unwrap());
        assert_eq!(declared_size(&headers), None);
    }

    #[test]
    fn plain_urls_reach_only_this_machine_and_never_carry_tls_files() {
        let tcp = |url: &str| match connection(url, &[])
            .ok()
            .map(|connection| connection.endpoint)
        {
            Some(Endpoint::Tcp(address)) => address,
            _ => panic!("{url} is not a plain TCP endpoint"),
        };
        assert_eq!(tcp("http://127.0.0.1:7788"), "127.0.0.1:7788");
        assert_eq!(tcp("http://localhost:7788/"), "localhost:7788");
        assert_eq!(tcp("HTTP://[::1]:7788"), "[::1]:7788");
        assert!(matches!(
            connection("unix:///run/kumobad.sock", &[]).ok().map(|connection| connection.endpoint),
            Some(Endpoint::Unix(path)) if path == Path::new("/run/kumobad.sock")
        ));
        assert!(matches!(
            connection("HTTPS://LOCALHOST:7788", &[]).ok().map(|connection| connection.endpoint),
            Some(Endpoint::Tls { address, .. }) if address == "localhost:7788"
        ));
        let usage = |url: &str, files: &[(&str, OsString)]| {
            connection(url, files)
                .err()
                .map(|failure| (failure.exit_code(), failure.message().to_string()))
        };
        for url in [
            "http://192.168.1.20:7788",
            "http://sandboxes.example.com:7788",
        ] {
            let refused = usage(url, &[]);
            assert!(
                refused
                    .as_ref()
                    .is_some_and(|(code, text)| *code == 2 && text.contains("unencrypted")),
                "{refused:?}"
            );
        }
        for url in ["http://127.0.0.1:7788", "unix:///run/kumobad.sock"] {
            for variable in ["KUMOBA_CA_FILE", "KUMOBA_CERT_FILE", "KUMOBA_KEY_FILE"] {
                let refused = usage(url, &[(variable, "/x.pem".into())]);
                assert!(
                    refused.as_ref().is_some_and(|(code, text)| *code == 2
                        && text.starts_with(&format!(
                            "{variable} is set, but it applies only to an https://"
                        ))),
                    "{refused:?}"
                );
            }
        }
        assert!(
            usage("ftp://x", &[]).is_some_and(|(_, text)| text.starts_with("KUMOBA_URL must be"))
        );
    }

    #[tokio::test]
    async fn connection_reuses_keepalive_and_recovers_from_dropped_idle_sockets() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let post_count = Arc::new(AtomicUsize::new(0));
        let post_count_srv = post_count.clone();
        let (drop_1_tx, drop_1_rx) = tokio::sync::oneshot::channel::<()>();
        let (drop_2_tx, drop_2_rx) = tokio::sync::oneshot::channel::<()>();
        let (dropped_2_tx, dropped_2_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            async fn read_head(stream: &mut tokio::net::TcpStream) -> String {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                String::from_utf8(head).unwrap()
            }

            // Conn 1: serve two sequential GETs on the SAME socket, then drop while idle.
            let (mut s1, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut s1).await.starts_with("GET /one "));
            s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            assert!(read_head(&mut s1).await.starts_with("GET /two "));
            s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            drop_1_rx.await.unwrap();
            drop(s1);

            // Conn 2: serve retried GET /three, then drop while idle before POST.
            let (mut s2, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut s2).await.starts_with("GET /three "));
            s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            drop_2_rx.await.unwrap();
            drop(s2);
            let _ = dropped_2_tx.send(());

            // Conn 3: serve POST /once on a fresh connection (never reuses idle s2).
            let (mut s3, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut s3).await.starts_with("POST /once "));
            post_count_srv.fetch_add(1, Ordering::SeqCst);
            s3.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();

            // Conn 4: read POST /drop on a fresh connection and hang up.
            let (mut s4, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut s4).await.starts_with("POST /drop "));
            post_count_srv.fetch_add(1, Ordering::SeqCst);
            drop(s4);
        });

        let client = connection(&url, &[]).unwrap();

        let r1 = client.send("GET", "/one", None).await.unwrap();
        let _ = super::read_all(r1, 1024).await.unwrap();
        // Let the hyper connection task transition back to idle so /two reuses Conn 1.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let r2 = client.send("GET", "/two", None).await.unwrap();
        let _ = super::read_all(r2, 1024).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Server drops idle Conn 1 right before GET /three -> must recover cleanly.
        drop_1_tx.send(()).unwrap();
        let r3 = client.send("GET", "/three", None).await.unwrap();
        let _ = super::read_all(r3, 1024).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Even with zero delay after Conn 2 drops, POST /once dials fresh and succeeds once.
        drop_2_tx.send(()).unwrap();
        dropped_2_rx.await.unwrap();
        let r4 = client.send("POST", "/once", None).await.unwrap();
        let _ = super::read_all(r4, 1024).await.unwrap();
        assert_eq!(post_count.load(Ordering::SeqCst), 1);

        // POST /drop where server drops after reading -> outcome_unknown, NO duplicate.
        let err = client.send("POST", "/drop", None).await.unwrap_err();
        assert_eq!(err.reason.as_deref(), Some("outcome_unknown"));
        assert_eq!(post_count.load(Ordering::SeqCst), 2);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn transfer_token_file_is_read_lazily_and_sent_on_checkpoint_import() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_req_head(stream: &mut tokio::net::TcpStream) -> String {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            String::from_utf8(head).unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let dir = tempfile::tempdir().unwrap();
        let missing_path = dir.path().join("does-not-exist-transfer-token");
        let valid_path = dir.path().join("valid-transfer-token");
        std::fs::write(&valid_path, "lazy-secret-value\n").unwrap();

        // 1. Unreadable KUMOBAD_TRANSFER_TOKEN_FILE must NOT break Connection::from_lookup or GETs.
        let mut env_missing = HashMap::<&str, OsString>::new();
        env_missing.insert("KUMOBA_URL", OsString::from(&url));
        env_missing.insert("KUMOBA_TOKEN", OsString::from("api-tok"));
        env_missing.insert(
            "KUMOBAD_TRANSFER_TOKEN_FILE",
            missing_path.as_os_str().to_os_string(),
        );
        let client_missing = Connection::from_lookup(
            |k| env_missing.get(k).cloned(),
            || Some(dir.path().to_path_buf()),
        )
        .expect("unreadable transfer token file must not fail general CLI connection");

        // 2. Readable KUMOBAD_TRANSFER_TOKEN_FILE sends `kumoba-transfer-token` on checkpoint import.
        let mut env_valid = HashMap::<&str, OsString>::new();
        env_valid.insert("KUMOBA_URL", OsString::from(&url));
        env_valid.insert("KUMOBA_TOKEN", OsString::from("api-tok"));
        env_valid.insert(
            "KUMOBAD_TRANSFER_TOKEN_FILE",
            valid_path.as_os_str().to_os_string(),
        );
        let client_valid = Connection::from_lookup(
            |k| env_valid.get(k).cloned(),
            || Some(dir.path().to_path_buf()),
        )
        .unwrap();

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let head1 = read_req_head(&mut s1).await;
            assert!(head1.starts_with("GET /v1/info "));
            assert!(!head1.to_ascii_lowercase().contains("kumoba-transfer-token"));
            s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();

            let (mut s2, _) = listener.accept().await.unwrap();
            let head2 = read_req_head(&mut s2).await;
            assert!(head2.starts_with("POST /v1/checkpoints/import "));
            assert!(
                head2
                    .to_ascii_lowercase()
                    .contains("kumoba-transfer-token: lazy-secret-value"),
                "expected transfer token header in:\n{head2}"
            );
            s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        });

        let r1 = client_missing.send("GET", "/v1/info", None).await.unwrap();
        let _ = super::read_all(r1, 1024).await.unwrap();

        let err = client_missing
            .send("POST", "/v1/checkpoints/import", None)
            .await
            .unwrap_err();
        assert!(err.message.contains("cannot read transfer token file"));

        let r2 = client_valid
            .send("POST", "/v1/checkpoints/import", None)
            .await
            .unwrap();
        let _ = super::read_all(r2, 1024).await.unwrap();

        server.await.unwrap();
    }
}

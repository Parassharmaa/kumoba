use super::{
    AccessDecision, AccessScope, AccessSink, Counted, Egress, EgressConfig, EgressEndpoint,
    HttpConnectPolicy, MAX_CONNECTIONS, MAX_HEADERS, MAX_WEB_CONNECTIONS, Policies, PolicySwitch,
    SETUP_TIMEOUT, Target, Tunnels,
    connect::{ClientLifetime, connect, connect_address, relay},
    policy::canonical_ip,
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, UnixListener, UnixStream},
    sync::{oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

pub(crate) struct Broker {
    task: Option<JoinHandle<io::Result<()>>>,
    stop: Option<oneshot::Sender<()>>,
    policy: PolicySwitch,
}

impl Broker {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(crate) async fn bind(
        path: &Path,
        policy: impl Into<Option<HttpConnectPolicy>>,
        inspection: Option<crate::secret_https::Inspection>,
        sink: Option<AccessSink>,
        egress: Arc<EgressConfig>,
    ) -> io::Result<Self> {
        let listener = UnixListener::bind(path)?;
        let (stop, stopped) = oneshot::channel();
        let (policy, policies) = watch::channel(policy.into().map(Arc::new));
        let tunnels = Arc::new(Tunnels::default());
        let task = tokio::spawn(serve(
            listener,
            policies,
            tunnels.clone(),
            inspection,
            sink,
            Egress::new(egress),
            stopped,
        ));
        Ok(Self {
            task: Some(task),
            stop: Some(stop),
            policy: PolicySwitch {
                policies: Arc::new(policy),
                tunnels,
            },
        })
    }

    pub(crate) fn policy(&self) -> PolicySwitch {
        self.policy.clone()
    }

    pub(crate) async fn wait(&mut self) -> io::Result<()> {
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        let result = task.await.map_err(io::Error::other);
        self.task = None;
        result?
    }

    pub(crate) async fn shutdown(&mut self) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.wait().await
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn serve(
    listener: UnixListener,
    mut policies: Policies,
    tunnels: Arc<Tunnels>,
    inspection: Option<crate::secret_https::Inspection>,
    sink: Option<AccessSink>,
    egress: Egress,
    mut stopped: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut relays = JoinSet::new();
    let mut watching = true;
    let result = loop {
        let limit = if policies
            .borrow()
            .as_ref()
            .is_some_and(|policy| policy.is_public_web())
        {
            MAX_WEB_CONNECTIONS
        } else {
            MAX_CONNECTIONS
        };
        tokio::select! {
            biased;
            _ = &mut stopped => break Ok(()),
            changed = policies.changed(), if watching => watching = changed.is_ok(),
            completed = relays.join_next(), if !relays.is_empty() => {
                if let Some(Err(error)) = completed {
                    break Err(io::Error::other(error));
                }
            }
            accepted = listener.accept(), if relays.len() < limit => {
                let (stream, _) = match accepted {
                    Ok(value) => value,
                    Err(error) => match accept_pause(&error) {
                        Some(pause) => {
                            tokio::time::sleep(pause).await;
                            continue;
                        }
                        None => break Err(error),
                    },
                };
                let policies = policies.clone();
                let tunnels = tunnels.clone();
                let inspection = inspection.clone();
                let scope = AccessScope::new(sink.clone());
                let egress = egress.clone();
                relays.spawn(async move { let _ = connection(stream, policies, &tunnels, inspection, scope, &egress).await; });
            }
        }
    };
    drop(listener);
    relays.shutdown().await;
    result
}

pub(super) fn accept_pause(error: &io::Error) -> Option<Duration> {
    match error.raw_os_error() {
        Some(libc::EMFILE | libc::ENFILE) => Some(Duration::from_millis(100)),
        Some(libc::ECONNABORTED) => Some(Duration::ZERO),
        _ => None,
    }
}

pub(crate) fn raw_target(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    let host = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-.:".contains(&byte));
    valid.then(|| port.parse().ok().map(|port| (host, port)))?
}

pub(super) fn raw_connect_target(head: &[u8]) -> Option<(String, u16)> {
    let line = head.split(|byte| *byte == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split_ascii_whitespace();
    (parts.next()? == "CONNECT").then(|| raw_target(parts.next()?))?
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn authority(value: &str) -> io::Result<Target> {
    let (host, port) = match value.strip_prefix('[') {
        Some(rest) => rest
            .split_once("]:")
            .ok_or_else(|| invalid("invalid CONNECT authority"))?,
        None => value
            .split_once(':')
            .ok_or_else(|| invalid("missing CONNECT port"))?,
    };
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid("invalid CONNECT port"));
    }
    let port: u16 = port.parse().map_err(|_| invalid("invalid CONNECT port"))?;
    if port == 0 {
        return Err(invalid("invalid CONNECT port"));
    }
    let address = if value.starts_with('[') {
        host.parse::<Ipv6Addr>().map(IpAddr::V6).ok()
    } else {
        host.parse::<Ipv4Addr>().map(IpAddr::V4).ok()
    };
    match address {
        Some(ip) => Ok(Target::Address(SocketAddr::new(canonical_ip(ip), port))),
        None if value.starts_with('[') => Err(invalid("invalid CONNECT authority")),
        None => EgressEndpoint::new(host, port)
            .map(Target::Name)
            .map_err(|_| invalid("invalid CONNECT authority")),
    }
}

pub(super) fn parse_headers(bytes: &[u8]) -> io::Result<Target> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("invalid CONNECT headers"))?;
    if !text.is_ascii() || !text.ends_with("\r\n\r\n") {
        return Err(invalid("invalid CONNECT headers"));
    }
    let mut lines = text[..text.len() - 4].split("\r\n");
    let mut request = lines.next().unwrap_or("").split(' ');
    if request.next() != Some("CONNECT") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only CONNECT is supported",
        ));
    }
    let endpoint = authority(request.next().unwrap_or(""))?;
    if !matches!(request.next(), Some("HTTP/1.1" | "HTTP/1.0")) || request.next().is_some() {
        return Err(invalid("invalid CONNECT request line"));
    }
    let mut host_seen = false;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid CONNECT header"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            || value
                .bytes()
                .any(|byte| byte < 0x20 && byte != b'\t' || byte == 0x7f)
        {
            return Err(invalid("invalid CONNECT header"));
        }
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
        {
            return Err(invalid("CONNECT request bodies are not supported"));
        }
        if name.eq_ignore_ascii_case("host") {
            if host_seen || authority(value.trim_matches([' ', '\t']))? != endpoint {
                return Err(invalid("conflicting CONNECT Host header"));
            }
            host_seen = true;
        }
    }
    Ok(endpoint)
}

async fn read_head(stream: &mut UnixStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut bytes = Vec::with_capacity(MAX_HEADERS);
    let mut buffer = [0u8; 1024];
    loop {
        let available = (MAX_HEADERS - bytes.len()).min(buffer.len());
        if available == 0 {
            return Err(invalid("CONNECT headers exceed 8 KiB"));
        }
        let count = stream.read(&mut buffer[..available]).await?;
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let search_start = bytes.len().saturating_sub(3);
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(offset) = bytes[search_start..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            let end = search_start + offset + 4;
            let pending = bytes.split_off(end);
            return Ok((bytes, pending));
        }
    }
}

#[cfg(test)]
pub(super) async fn read_request(stream: &mut UnixStream) -> io::Result<(Target, Vec<u8>)> {
    let (head, pending) = read_head(stream).await?;
    Ok((parse_headers(&head)?, pending))
}

async fn response(stream: &mut UnixStream, status: &'static [u8]) -> io::Result<()> {
    timeout(SETUP_TIMEOUT, stream.write_all(status)).await?
}

fn web(policy: Option<&HttpConnectPolicy>) -> bool {
    policy.is_some_and(HttpConnectPolicy::is_public_web)
}

const HTTP_400: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_403: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_405: &[u8] =
    b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_502: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

async fn dial_remote(
    client: &mut UnixStream,
    target: &Target,
    inspection: Option<crate::secret_https::Inspection>,
    scope: &AccessScope,
    egress: &Egress,
) -> io::Result<
    Option<(
        TcpStream,
        Option<(crate::secret_https::Inspection, EgressEndpoint)>,
    )>,
> {
    let (remote, inspection) = match target {
        Target::Name(endpoint) => (
            remote_for(endpoint, inspection.as_ref(), egress).await,
            inspection
                .filter(|inspection| inspection.covers(endpoint))
                .map(|inspection| (inspection, endpoint.clone())),
        ),
        Target::Address(address) => (connect_address(*address, egress).await, None),
    };
    let (host, port) = (target.host(), target.port());
    match remote {
        Ok(remote) => Ok(Some((remote, inspection))),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            scope.record(&host, port, AccessDecision::Denied);
            response(client, HTTP_403).await?;
            Ok(None)
        }
        Err(_) => {
            scope.record(&host, port, AccessDecision::Failed);
            response(client, HTTP_502).await?;
            Ok(None)
        }
    }
}

async fn connection(
    mut client: UnixStream,
    mut policies: Policies,
    tunnels: &Arc<Tunnels>,
    inspection: Option<crate::secret_https::Inspection>,
    scope: AccessScope,
    egress: &Egress,
) -> io::Result<()> {
    let head = timeout(SETUP_TIMEOUT, read_head(&mut client)).await;
    let policy = policies.borrow_and_update().clone();
    let (target, pending) = match head {
        Ok(Ok((head, pending))) => match parse_headers(&head) {
            Ok(target) => (target, pending),
            Err(error) if error.kind() == io::ErrorKind::Unsupported && web(policy.as_deref()) => {
                let revocation = scope.revocation();
                let mut opened = tunnels.open(Box::new(web), &scope);
                if !web(policies.borrow().as_deref()) {
                    revocation.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                return tokio::select! {
                    biased;
                    () = opened.revoked(revocation) => Ok(()),
                    result = crate::public_http::serve(client, head, pending, scope, egress) => result,
                };
            }
            Err(error) => {
                if let Some((host, port)) = raw_connect_target(&head)
                    && policy.is_some()
                {
                    scope.record(&host, port, AccessDecision::Denied);
                }
                let status = if error.kind() == io::ErrorKind::Unsupported {
                    HTTP_405
                } else {
                    HTTP_400
                };
                response(&mut client, status).await?;
                return Ok(());
            }
        },
        result => {
            let status = match result {
                Ok(Err(error)) if error.kind() == io::ErrorKind::Unsupported => HTTP_405,
                _ => HTTP_400,
            };
            response(&mut client, status).await?;
            return Ok(());
        }
    };
    let (host, port) = (target.host(), target.port());
    let allows = |policy: Option<&HttpConnectPolicy>| {
        policy.is_some_and(|policy| policy.allows_target(&target))
    };
    if !allows(policy.as_deref()) {
        if policy.is_some() {
            scope.record(&host, port, AccessDecision::Denied);
        }
        response(&mut client, HTTP_403).await?;
        return Ok(());
    }
    let Some((remote, inspection)) =
        dial_remote(&mut client, &target, inspection, &scope, egress).await?
    else {
        return Ok(());
    };
    let open = target.clone();
    let mut opened = tunnels.open(
        Box::new(move |policy| policy.is_some_and(|policy| policy.allows_target(&open))),
        &scope,
    );
    let policy = if policies.has_changed().unwrap_or(false) {
        policies.borrow_and_update().clone()
    } else {
        policy
    };
    if !allows(policy.as_deref()) {
        if policy.is_some() {
            scope.record(&host, port, AccessDecision::Denied);
        }
        response(&mut client, HTTP_403).await?;
        return Ok(());
    }
    response(&mut client, b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
    scope.established();
    scope
        .counters()
        .from_guest
        .fetch_add(pending.len() as u64, Ordering::Relaxed);
    let client = Counted::new(client, scope.counters());
    // Broker shutdown can abort the relay before the socket reports EOF.
    let _access = Established {
        scope: &scope,
        host: &host,
        port,
    };
    tokio::select! {
        biased;
        () = opened.revoked(scope.revocation()) => Ok(()),
        result = tunnel(client, pending, remote, web(policy.as_deref()), inspection) => result,
    }
}

struct Established<'a> {
    scope: &'a AccessScope,
    host: &'a str,
    port: u16,
}

impl Drop for Established<'_> {
    fn drop(&mut self) {
        self.scope
            .record(self.host, self.port, AccessDecision::Allowed);
    }
}

fn remote_for(
    endpoint: &EgressEndpoint,
    inspection: Option<&crate::secret_https::Inspection>,
    egress: &Egress,
) -> impl Future<Output = io::Result<TcpStream>> + use<> {
    let endpoint = endpoint.clone();
    let egress = egress.clone();
    #[cfg(test)]
    let test_route = inspection.and_then(|inspection| inspection.test_route(&endpoint));
    #[cfg(not(test))]
    let test_route: Option<SocketAddr> = {
        let _ = inspection;
        None
    };
    async move {
        if let Some(address) = test_route {
            return TcpStream::connect(address).await;
        }
        connect(&endpoint, &egress).await
    }
}

async fn tunnel<S>(
    client: S,
    pending: Vec<u8>,
    mut remote: TcpStream,
    public_web: bool,
    inspection: Option<(crate::secret_https::Inspection, EgressEndpoint)>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if let Some((inspection, endpoint)) = inspection {
        return inspection.serve(client, pending, remote, endpoint).await;
    }
    timeout(SETUP_TIMEOUT, remote.write_all(&pending)).await??;
    relay(
        client,
        remote,
        if public_web {
            ClientLifetime::Web
        } else {
            ClientLifetime::HalfClose
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_head_handles_split_terminator_at_every_offset_and_preserves_pending() {
        let prefix = b"CONNECT example.org:443 HTTP/1.1\r\nHost: example.org:443";
        let pending_data = b"\x16\x03\x01\x00tls-client-hello";
        let mut full = Vec::new();
        full.extend_from_slice(prefix);
        full.extend_from_slice(b"\r\n\r\n");
        full.extend_from_slice(pending_data);
        let head_len = prefix.len() + 4;

        for split in (prefix.len().saturating_sub(2))..=(head_len + 2) {
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            let first = full[..split].to_vec();
            let second = full[split..].to_vec();
            let send = tokio::spawn(async move {
                writer.write_all(&first).await.unwrap();
                tokio::task::yield_now().await;
                writer.write_all(&second).await.unwrap();
            });
            let (head, mut pending) = read_head(&mut reader).await.unwrap();
            send.await.unwrap();
            reader.read_to_end(&mut pending).await.unwrap();
            assert_eq!(head, &full[..head_len], "split={split}");
            assert_eq!(pending, pending_data, "split={split}");
        }
    }

    #[tokio::test]
    async fn read_head_accepts_exact_cap_and_rejects_oversized_or_eof() {
        // Exact 8 KiB header trickled in 16-byte chunks succeeds
        let mut exact = b"CONNECT example.org:443 HTTP/1.1\r\nX-Pad: ".to_vec();
        exact.resize(MAX_HEADERS - 4, b'x');
        exact.extend_from_slice(b"\r\n\r\n");
        assert_eq!(exact.len(), MAX_HEADERS);
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let to_send = exact.clone();
        let send = tokio::spawn(async move {
            for chunk in to_send.chunks(16) {
                writer.write_all(chunk).await.unwrap();
            }
        });
        let (head, pending) = read_head(&mut reader).await.unwrap();
        send.await.unwrap();
        assert_eq!(head, exact);
        assert_eq!(pending, b"");

        // Oversized (> 8 KiB without terminator) fails with InvalidData
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let oversized = vec![b'a'; MAX_HEADERS + 64];
        let send = tokio::spawn(async move {
            let _ = writer.write_all(&oversized).await;
        });
        let err = read_head(&mut reader).await.unwrap_err();
        send.await.unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Dropped connection mid-header fails with UnexpectedEof
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        writer
            .write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r")
            .await
            .unwrap();
        drop(writer);
        let err = read_head(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}

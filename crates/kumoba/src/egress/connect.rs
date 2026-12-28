use super::{
    CONNECT_STAGGER, Egress, EgressConfig, EgressEndpoint, IDLE_TIMEOUT, MAX_ADDRESSES,
    SETUP_TIMEOUT, TUNNEL_TIMEOUT, UpstreamProxy, address,
    auth::{AccessReason, AuthLatch, ProxyAuthenticator, ProxyError},
    broker::invalid,
    policy::canonical_ip,
    route::{AllowedProxy, CompiledAuth, ProxyHost, ProxyScheme},
};
use address::Reach;
use rustls::pki_types::ServerName;
use std::{
    collections::BTreeSet,
    ffi::CString,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout},
};
use tokio_rustls::TlsConnector;

pub(super) async fn lookup(
    endpoint: &EgressEndpoint,
    egress: &Egress,
) -> io::Result<Vec<SocketAddrV4>> {
    timeout(SETUP_TIMEOUT, async {
        let permit = egress
            .lookups
            .clone()
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        let target = endpoint.clone();
        let config = egress.config.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            resolve(&target, &config)
        })
        .await
        .map_err(io::Error::other)?
    })
    .await?
}

pub(crate) async fn connect(endpoint: &EgressEndpoint, egress: &Egress) -> io::Result<TcpStream> {
    let proxy = egress.config.proxy_for(&endpoint.host);
    if proxy.is_some_and(|proxy| proxy.by_name) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upstream proxy CONNECT by host is unsafe; use the checked address",
        ));
    }
    if proxy.is_some() && looks_internal(&endpoint.host) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "internal host names are not tunnelled through the upstream proxy",
        ));
    }
    let addresses = lookup(endpoint, egress).await?;
    if let Some(proxy) = proxy {
        let checked = *addresses
            .first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no destination addresses"))?;
        return connect_via_proxy(proxy, checked.into()).await;
    }
    dial(addresses, |address| tcp_connect(address.into())).await
}

pub(super) async fn connect_address(address: SocketAddr, egress: &Egress) -> io::Result<TcpStream> {
    let address = SocketAddr::new(canonical_ip(address.ip()), address.port());
    if !address_permitted(
        address.ip(),
        None,
        address.port(),
        local_addresses()?.as_ref(),
        &egress.config,
    ) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "destination address is not public",
        ));
    }
    if let Some(proxy) = egress.config.proxy_for_address(address.ip()) {
        return connect_via_proxy(proxy, address).await;
    }
    dial(vec![address], tcp_connect).await
}

#[cfg(test)]
pub(crate) static TEST_DIAL: Mutex<std::collections::BTreeMap<SocketAddr, SocketAddr>> =
    Mutex::new(std::collections::BTreeMap::new());

fn tcp_connect(
    address: SocketAddr,
) -> impl Future<Output = io::Result<TcpStream>> + Send + 'static {
    #[cfg(test)]
    let address = TEST_DIAL
        .lock()
        .unwrap()
        .get(&address)
        .copied()
        .unwrap_or(address);
    TcpStream::connect(address)
}

pub(super) async fn dial<A, T, F, Fut>(addresses: Vec<A>, connect: F) -> io::Result<T>
where
    T: Send + 'static,
    F: Fn(A) -> Fut,
    Fut: Future<Output = io::Result<T>> + Send + 'static,
{
    timeout(SETUP_TIMEOUT, async {
        let mut remaining = addresses.into_iter();
        let mut attempts = JoinSet::new();
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no destination addresses");
        loop {
            if let Some(address) = remaining.next() {
                attempts.spawn(connect(address));
            }
            if attempts.is_empty() {
                return Err(last);
            }
            tokio::select! {
                Some(joined) = attempts.join_next() => {
                    match joined.map_err(io::Error::other).and_then(|result| result) {
                        Ok(stream) => return Ok(stream),
                        Err(error) => last = error,
                    }
                }
                () = tokio::time::sleep(CONNECT_STAGGER), if !remaining.as_slice().is_empty() => {}
            }
        }
    })
    .await?
}

const INTERNAL_NAME_SUFFIXES: &[&str] = &[
    ".localhost",
    ".local",
    ".internal",
    ".intranet",
    ".lan",
    ".home",
    ".corp",
    ".private",
];

pub(super) fn looks_internal(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || !host.contains('.')
        || INTERNAL_NAME_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

const MAX_PROXY_HEAD: usize = 8192;
const PROXY_PEEK_CHUNK: usize = 4096;

fn find_header_end(tail: &[u8], chunk: &[u8]) -> Option<usize> {
    const TERM: &[u8; 4] = b"\r\n\r\n";
    let tail = &tail[tail.len().saturating_sub(TERM.len() - 1)..];
    let tail_len = tail.len();
    for start in 0..tail_len {
        let in_tail = tail_len - start;
        let in_chunk = TERM.len() - in_tail;
        if chunk.len() >= in_chunk
            && tail[start..] == TERM[..in_tail]
            && chunk[..in_chunk] == TERM[in_tail..]
        {
            return Some(in_chunk);
        }
    }
    chunk
        .windows(TERM.len())
        .position(|window| window == TERM)
        .map(|pos| pos + TERM.len())
}

async fn read_proxy_head(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(512);
    let mut scratch = vec![0u8; PROXY_PEEK_CHUNK];
    loop {
        let remaining = MAX_PROXY_HEAD - head.len();
        if remaining == 0 {
            return Err(invalid("upstream proxy closed before answering CONNECT"));
        }
        let limit = remaining.min(scratch.len());
        let count = stream.peek(&mut scratch[..limit]).await?;
        if count == 0 {
            return Err(invalid("upstream proxy closed before answering CONNECT"));
        }
        let tail = &head[head.len().saturating_sub(3)..];
        if let Some(consume) = find_header_end(tail, &scratch[..count]) {
            stream.read_exact(&mut scratch[..consume]).await?;
            head.extend_from_slice(&scratch[..consume]);
            return Ok(head);
        }
        stream.read_exact(&mut scratch[..count]).await?;
        head.extend_from_slice(&scratch[..count]);
    }
}

async fn connect_via_proxy(proxy: &UpstreamProxy, target: SocketAddr) -> io::Result<TcpStream> {
    use std::fmt::Write as _;

    let mut stream = timeout(
        SETUP_TIMEOUT,
        TcpStream::connect((proxy.host.as_str(), proxy.port)),
    )
    .await??;
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(authorization) = &proxy.authorization {
        let _ = write!(request, "Proxy-Authorization: {authorization}\r\n");
    }
    request.push_str("\r\n");
    timeout(SETUP_TIMEOUT, stream.write_all(request.as_bytes())).await??;
    let head = timeout(SETUP_TIMEOUT, read_proxy_head(&mut stream)).await??;
    let status = std::str::from_utf8(&head)
        .ok()
        .and_then(|head| head.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok());
    match status {
        Some(200) => Ok(stream),
        Some(403 | 407) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upstream proxy refused the destination",
        )),
        _ => Err(io::Error::other("upstream proxy rejected CONNECT")),
    }
}

pub(crate) enum RawProxyStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for RawProxyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RawProxyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, data),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, data),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// Outbound stream to a destination or upstream proxy (plain TCP or TLS), with optional
/// unread bytes buffered after a proxy `CONNECT` response head.
pub(crate) struct ProxyStream {
    inner: RawProxyStream,
    buffered: Vec<u8>,
    offset: usize,
}

impl ProxyStream {
    pub(crate) fn plain(stream: TcpStream) -> Self {
        Self {
            inner: RawProxyStream::Plain(stream),
            buffered: Vec::new(),
            offset: 0,
        }
    }

    fn with_buffered(inner: RawProxyStream, buffered: Vec<u8>) -> Self {
        Self {
            inner,
            buffered,
            offset: 0,
        }
    }
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.offset < this.buffered.len() {
            let remaining = &this.buffered[this.offset..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            this.offset += take;
            if this.offset == this.buffered.len() {
                this.buffered = Vec::new();
                this.offset = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

pub(crate) async fn dial_proxy_transport(
    allowed: &AllowedProxy,
) -> Result<RawProxyStream, ProxyError> {
    let dial_host = allowed.url.dial_host();
    let tcp = match timeout(
        SETUP_TIMEOUT,
        TcpStream::connect((dial_host.as_str(), allowed.url.port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            return Err(ProxyError::new(
                AccessReason::ProxyUnreachable,
                error.kind(),
                format!("could not reach proxy: {error}"),
            ));
        }
        Err(_) => {
            return Err(ProxyError::new(
                AccessReason::ProxyConnectTimeout,
                io::ErrorKind::TimedOut,
                "timed out connecting to proxy",
            ));
        }
    };
    match allowed.url.scheme {
        ProxyScheme::Http => Ok(RawProxyStream::Plain(tcp)),
        ProxyScheme::Https => {
            let Some(tls_config) = &allowed.tls_config else {
                return Err(ProxyError::new(
                    AccessReason::ProxyTlsFailed,
                    io::ErrorKind::Other,
                    "missing TLS configuration for https proxy",
                ));
            };
            let server_name = match &allowed.url.host {
                ProxyHost::Dns(name) => ServerName::try_from(name.clone()),
                ProxyHost::Ip(ip) => Ok(ServerName::IpAddress((*ip).into())),
            }
            .map_err(|_| {
                ProxyError::new(
                    AccessReason::ProxyTlsFailed,
                    io::ErrorKind::InvalidInput,
                    "invalid TLS server name for proxy",
                )
            })?;
            match timeout(
                SETUP_TIMEOUT,
                TlsConnector::from(Arc::clone(tls_config)).connect(server_name, tcp),
            )
            .await
            {
                Ok(Ok(tls)) => Ok(RawProxyStream::Tls(Box::new(tls))),
                Ok(Err(error)) => Err(ProxyError::new(
                    AccessReason::ProxyTlsFailed,
                    error.kind(),
                    format!("TLS handshake to proxy failed: {error}"),
                )),
                Err(_) => Err(ProxyError::new(
                    AccessReason::ProxyConnectTimeout,
                    io::ErrorKind::TimedOut,
                    "timed out during TLS handshake to proxy",
                )),
            }
        }
    }
}

async fn read_routed_proxy_head(
    stream: &mut RawProxyStream,
) -> Result<(Vec<u8>, Vec<u8>), ProxyError> {
    let mut bytes = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        if bytes.len() >= MAX_PROXY_HEAD {
            return Err(ProxyError::new(
                AccessReason::ProxyBadResponse,
                io::ErrorKind::InvalidData,
                "proxy response headers exceeded limit",
            ));
        }
        let max_read = (MAX_PROXY_HEAD - bytes.len()).min(chunk.len());
        let count = stream.read(&mut chunk[..max_read]).await.map_err(|error| {
            ProxyError::new(
                AccessReason::ProxyClosed,
                error.kind(),
                format!("proxy read failed before answering CONNECT: {error}"),
            )
        })?;
        if count == 0 {
            return Err(ProxyError::new(
                AccessReason::ProxyClosed,
                io::ErrorKind::UnexpectedEof,
                "proxy closed before answering CONNECT",
            ));
        }
        let search_start = bytes.len().saturating_sub(3);
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(pos) = bytes[search_start..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            let end = search_start + pos + 4;
            let leftover = bytes.split_off(end);
            return Ok((bytes, leftover));
        }
    }
}

fn parse_proxy_response(head: &[u8]) -> Result<(u16, Vec<String>), ProxyError> {
    let text = std::str::from_utf8(head).map_err(|_| {
        ProxyError::new(
            AccessReason::ProxyBadResponse,
            io::ErrorKind::InvalidData,
            "proxy returned non-UTF-8 CONNECT response",
        )
    })?;
    let trimmed = text.strip_suffix("\r\n\r\n").unwrap_or(text);
    let mut lines = trimmed.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_ascii_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(ProxyError::new(
            AccessReason::ProxyBadResponse,
            io::ErrorKind::InvalidData,
            "proxy returned malformed HTTP status line",
        ));
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            ProxyError::new(
                AccessReason::ProxyBadResponse,
                io::ErrorKind::InvalidData,
                "proxy returned malformed HTTP status code",
            )
        })?;
    let mut authenticate = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("proxy-authenticate")
        {
            authenticate.push(value.trim().to_string());
        }
    }
    Ok((status, authenticate))
}

/// Connects to `endpoint` by DNS name through an operator-allowed upstream proxy.
pub(crate) async fn connect_routed_proxy(
    endpoint: &EgressEndpoint,
    allowed: &AllowedProxy,
    auth: Option<&CompiledAuth>,
    latch: &AuthLatch,
) -> Result<ProxyStream, ProxyError> {
    use std::fmt::Write as _;

    let authenticator = ProxyAuthenticator::new(auth);
    let auth_header = authenticator.initial_header()?;
    let auth_key = (
        allowed.url.clone(),
        auth.map_or([0u8; 32], |entry| entry.fingerprint),
    );
    let permit = latch.acquire(auth_key, allowed.connect_timeout).await?;

    let mut stream = dial_proxy_transport(allowed).await?;
    let target = format!("{}:{}", endpoint.host(), endpoint.port());
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(header) = &auth_header {
        let _ = write!(request, "Proxy-Authorization: {header}\r\n");
    }
    request.push_str("\r\n");

    match timeout(SETUP_TIMEOUT, stream.write_all(request.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(ProxyError::new(
                AccessReason::ProxyClosed,
                error.kind(),
                format!("proxy write failed during CONNECT: {error}"),
            ));
        }
        Err(_) => {
            return Err(ProxyError::new(
                AccessReason::ProxyConnectTimeout,
                io::ErrorKind::TimedOut,
                "timed out sending CONNECT request to proxy",
            ));
        }
    }

    let (head, leftover) =
        match timeout(allowed.connect_timeout, read_routed_proxy_head(&mut stream)).await {
            Ok(Ok(parts)) => parts,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(ProxyError::new(
                    AccessReason::ProxyTunnelTimeout,
                    io::ErrorKind::TimedOut,
                    "proxy did not answer CONNECT before timeout",
                ));
            }
        };

    let (status, authenticate) = parse_proxy_response(&head)?;
    match status {
        200 => {
            permit.verify();
            Ok(ProxyStream::with_buffered(stream, leftover))
        }
        407 => {
            let error = authenticator.classify_407(authenticate.iter().map(String::as_str));
            permit.trip(error.reason);
            Err(error)
        }
        403 => {
            permit.verify();
            Err(ProxyError::new(
                AccessReason::ProxyRefused,
                io::ErrorKind::PermissionDenied,
                "upstream proxy refused CONNECT by rule (403)",
            ))
        }
        502 | 503 => {
            permit.verify();
            Err(ProxyError::new(
                AccessReason::ProxyUpstreamFailed,
                io::ErrorKind::Other,
                format!("upstream proxy failed reaching destination ({status})"),
            ))
        }
        504 => {
            permit.verify();
            Err(ProxyError::new(
                AccessReason::ProxyUpstreamTimeout,
                io::ErrorKind::TimedOut,
                "upstream proxy timed out reaching destination (504)",
            ))
        }
        other => Err(ProxyError::new(
            AccessReason::ProxyRejected,
            io::ErrorKind::Other,
            format!("upstream proxy rejected CONNECT ({other})"),
        )),
    }
}

#[cfg(test)]
pub(crate) static TEST_DNS: Mutex<std::collections::BTreeMap<String, Option<Vec<Ipv4Addr>>>> =
    Mutex::new(std::collections::BTreeMap::new());
#[cfg(test)]
pub(crate) static TEST_DNS_CHANGED: std::sync::Condvar = std::sync::Condvar::new();

#[cfg(test)]
fn test_answer(host: &str) -> Option<io::Result<Vec<Ipv4Addr>>> {
    let table = TEST_DNS.lock().unwrap();
    if !table.contains_key(host) {
        return None;
    }
    let table = TEST_DNS_CHANGED
        .wait_while(table, |table| matches!(table.get(host), Some(None)))
        .unwrap();
    Some(
        table
            .get(host)
            .cloned()
            .flatten()
            .ok_or_else(|| io::Error::other("test DNS gave up")),
    )
}

pub(super) fn resolve(
    endpoint: &EgressEndpoint,
    egress: &EgressConfig,
) -> io::Result<Vec<SocketAddrV4>> {
    struct Addresses(*mut libc::addrinfo);
    impl Drop for Addresses {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned by a successful `getaddrinfo` call and is freed once on drop.
            unsafe { libc::freeaddrinfo(self.0) };
        }
    }
    #[cfg(test)]
    if let Some(candidates) = test_answer(&endpoint.host) {
        return checked_addresses(
            candidates?,
            local_addresses()?.as_ref(),
            endpoint.port,
            &endpoint.host,
            egress,
        );
    }
    let host = CString::new(endpoint.host.as_str()).map_err(|_| invalid("invalid DNS hostname"))?;
    // SAFETY: `libc::addrinfo` is a plain C struct for which all-zeroes is a valid representation.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_INET;
    hints.ai_socktype = libc::SOCK_STREAM;
    hints.ai_protocol = libc::IPPROTO_TCP;
    let mut addresses = std::ptr::null_mut();
    // SAFETY: `host` is a valid NUL-terminated C string, `hints` is initialized, and `addresses` is writable.
    let code = unsafe {
        libc::getaddrinfo(
            host.as_ptr(),
            std::ptr::null(),
            &raw const hints,
            &raw mut addresses,
        )
    };
    if code != 0 {
        return Err(io::Error::other(format!("host DNS failed ({code})")));
    }
    let _addresses = Addresses(addresses);
    let mut candidates = Vec::new();
    let mut current = addresses;
    while !current.is_null() {
        if candidates.len() >= MAX_ADDRESSES {
            return Err(invalid("too many DNS addresses"));
        }
        // SAFETY: `current` is a non-null node in the `getaddrinfo` list kept alive by `_addresses`.
        let entry = unsafe { &*current };
        if entry.ai_family != libc::AF_INET
            || entry.ai_addr.is_null()
            || (entry.ai_addrlen as usize) < size_of::<libc::sockaddr_in>()
        {
            return Err(invalid("unexpected DNS address family"));
        }
        // SAFETY: `entry.ai_addr` is non-null, has family `AF_INET`, and is at least `size_of::<sockaddr_in>()` bytes.
        let address = unsafe { &*(entry.ai_addr.cast::<libc::sockaddr_in>()) };
        candidates.push(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)));
        current = entry.ai_next;
    }
    checked_addresses(
        candidates,
        local_addresses()?.as_ref(),
        endpoint.port,
        &endpoint.host,
        egress,
    )
}

const LOCAL_ADDRESS_FALLBACK_TTL: Duration = Duration::from_secs(1);

#[cfg(target_os = "linux")]
mod netlink {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub(super) struct Watcher {
        fd: OwnedFd,
    }

    impl Watcher {
        pub(super) fn open() -> io::Result<Self> {
            // SAFETY: `libc::socket` with `AF_NETLINK`, `SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC`,
            // and `NETLINK_ROUTE` has no pointer invariants to violate.
            let raw = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    libc::NETLINK_ROUTE,
                )
            };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw` is a newly created, open file descriptor owned exclusively here.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };

            // SAFETY: `libc::sockaddr_nl` is a plain C struct for which all-zeroes is valid.
            let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            addr.nl_family = u16::try_from(libc::AF_NETLINK).unwrap_or_default();
            addr.nl_groups =
                libc::RTMGRP_IPV4_IFADDR.cast_unsigned() | libc::RTMGRP_IPV6_IFADDR.cast_unsigned();

            // SAFETY: `fd` is a valid netlink socket and `&addr` points to an initialized
            // `sockaddr_nl` of the passed byte length.
            let bound = unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    (&raw const addr).cast::<libc::sockaddr>(),
                    u32::try_from(size_of::<libc::sockaddr_nl>()).unwrap_or(u32::MAX),
                )
            };
            if bound != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd })
        }

        #[cfg(test)]
        pub(super) const fn from_fd(fd: OwnedFd) -> Self {
            Self { fd }
        }

        /// Drains all pending netlink address-change notifications without blocking.
        ///
        /// Returns `Ok(true)` if any notification or `ENOBUFS` overflow was observed,
        /// `Ok(false)` if no notifications were queued, or `Err` if the socket failed.
        pub(super) fn drain_changed(&self) -> io::Result<bool> {
            let mut changed = false;
            let mut scratch = [0u8; 512];
            loop {
                // SAFETY: `self.fd` is an open socket fd and `scratch` is a valid writable
                // buffer of `scratch.len()` bytes.
                let read = unsafe {
                    libc::recv(
                        self.fd.as_raw_fd(),
                        scratch.as_mut_ptr().cast::<libc::c_void>(),
                        scratch.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if read > 0 {
                    changed = true;
                    continue;
                }
                if read == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    return Ok(changed);
                }
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if error.raw_os_error() == Some(libc::ENOBUFS) {
                    changed = true;
                    continue;
                }
                return Err(error);
            }
        }
    }
}

struct LocalAddressCache {
    cached: Option<(Arc<BTreeSet<IpAddr>>, std::time::Instant)>,
    #[cfg(target_os = "linux")]
    watcher: Option<netlink::Watcher>,
    #[cfg(target_os = "linux")]
    watcher_initialized: bool,
}

impl LocalAddressCache {
    const fn new() -> Self {
        Self {
            cached: None,
            #[cfg(target_os = "linux")]
            watcher: None,
            #[cfg(target_os = "linux")]
            watcher_initialized: false,
        }
    }

    #[cfg(target_os = "linux")]
    fn poll_invalidation(&mut self) -> bool {
        if !self.watcher_initialized {
            // Open and bind before the initial `getifaddrs` snapshot so any
            // interface change racing with the snapshot is queued on the socket.
            self.watcher = netlink::Watcher::open().ok();
            self.watcher_initialized = true;
            return true;
        }
        let Some(watcher) = &self.watcher else {
            return false;
        };
        if let Ok(changed) = watcher.drain_changed() {
            changed
        } else {
            self.watcher = None;
            true
        }
    }

    fn get_with(
        &mut self,
        fetch: impl FnOnce() -> io::Result<BTreeSet<IpAddr>>,
    ) -> io::Result<Arc<BTreeSet<IpAddr>>> {
        let now = std::time::Instant::now();
        #[cfg(target_os = "linux")]
        if self.poll_invalidation() {
            self.cached = None;
        }
        if let Some((addresses, refreshed_at)) = &self.cached
            && now.saturating_duration_since(*refreshed_at) < LOCAL_ADDRESS_FALLBACK_TTL
        {
            return Ok(Arc::clone(addresses));
        }
        self.cached = None;
        let addresses = Arc::new(fetch()?);
        self.cached = Some((Arc::clone(&addresses), std::time::Instant::now()));
        Ok(addresses)
    }
}

static LOCAL_ADDRESSES: Mutex<LocalAddressCache> = Mutex::new(LocalAddressCache::new());

/// Returns the set of IPv4 addresses currently assigned to local host network interfaces.
///
/// # Errors
///
/// Returns an I/O error if querying host interfaces via `getifaddrs` fails.
pub fn local_ipv4_addresses() -> io::Result<BTreeSet<Ipv4Addr>> {
    Ok(local_addresses()?
        .iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(*v4),
            IpAddr::V6(_) => None,
        })
        .collect())
}

pub(crate) fn local_addresses() -> io::Result<Arc<BTreeSet<IpAddr>>> {
    LOCAL_ADDRESSES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_with(fetch_local_addresses)
}

fn fetch_local_addresses() -> io::Result<BTreeSet<IpAddr>> {
    struct Interfaces(*mut libc::ifaddrs);
    impl Drop for Interfaces {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned by a successful `getifaddrs` call and is freed once on drop.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let mut interfaces = std::ptr::null_mut();
    // SAFETY: `interfaces` is a valid writable pointer to receive the allocated `ifaddrs` list.
    if unsafe { libc::getifaddrs(&raw mut interfaces) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _interfaces = Interfaces(interfaces);
    let mut result = BTreeSet::new();
    let mut current = interfaces;
    while !current.is_null() {
        // SAFETY: `current` is a non-null node in the `getifaddrs` list kept alive by `_interfaces`.
        let interface = unsafe { &*current };
        if !interface.ifa_addr.is_null() {
            // SAFETY: `interface.ifa_addr` was checked non-null and points to a valid `sockaddr` header.
            match i32::from(unsafe { (*interface.ifa_addr).sa_family }) {
                libc::AF_INET => {
                    // SAFETY: `sa_family == AF_INET` guarantees `ifa_addr` points to a valid `sockaddr_in`.
                    let address = unsafe { &*(interface.ifa_addr.cast::<libc::sockaddr_in>()) };
                    result.insert(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                        address.sin_addr.s_addr,
                    ))));
                }
                libc::AF_INET6 => {
                    // SAFETY: `sa_family == AF_INET6` guarantees `ifa_addr` points to a valid `sockaddr_in6`.
                    let address = unsafe { &*(interface.ifa_addr.cast::<libc::sockaddr_in6>()) };
                    result.insert(canonical_ip(IpAddr::V6(Ipv6Addr::from(
                        address.sin6_addr.s6_addr,
                    ))));
                }
                _ => {}
            }
        }
        current = interface.ifa_next;
    }
    Ok(result)
}

pub(super) fn address_permitted(
    ip: IpAddr,
    host: Option<&str>,
    port: u16,
    local: &BTreeSet<IpAddr>,
    egress: &EgressConfig,
) -> bool {
    let ip = canonical_ip(ip);
    match address::gate(ip.into(), local.contains(&ip)) {
        Reach::Never => false,
        Reach::Public => true,
        Reach::Private => egress.private_allowed(host.filter(|_| ip.is_ipv4()), ip, port),
    }
}

pub(super) fn checked_addresses(
    candidates: Vec<Ipv4Addr>,
    local: &BTreeSet<IpAddr>,
    port: u16,
    host: &str,
    egress: &EgressConfig,
) -> io::Result<Vec<SocketAddrV4>> {
    if candidates.is_empty()
        || candidates.len() > MAX_ADDRESSES
        || candidates
            .iter()
            .any(|ip| !address_permitted(IpAddr::V4(*ip), Some(host), port, local, egress))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "DNS destination is not public IPv4",
        ));
    }
    let mut seen = BTreeSet::new();
    Ok(candidates
        .into_iter()
        .filter(|ip| seen.insert(*ip))
        .map(|ip| SocketAddrV4::new(ip, port))
        .collect())
}

#[derive(Clone, Copy)]
pub(super) enum ClientLifetime {
    HalfClose,
    Web,
}

#[derive(Debug)]
pub(super) enum RelayError {
    Client(io::Error),
    Remote(io::Error),
    Timeout(io::Error),
}

impl RelayError {
    pub(super) fn into_io(self) -> io::Error {
        match self {
            Self::Client(err) | Self::Remote(err) | Self::Timeout(err) => err,
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
}

async fn copy_directional<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut reader: R,
    mut writer: W,
    activity: watch::Sender<Instant>,
    read_is_remote: bool,
) -> Result<(), RelayError> {
    let map_err = |err: io::Error, is_remote: bool| {
        if is_remote {
            RelayError::Remote(err)
        } else {
            RelayError::Client(err)
        }
    };
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let length = reader
            .read(&mut buffer)
            .await
            .map_err(|err| map_err(err, read_is_remote))?;
        if length == 0 {
            return writer
                .shutdown()
                .await
                .map_err(|err| map_err(err, !read_is_remote));
        }
        activity.send_replace(Instant::now());
        let mut offset = 0;
        while offset < length {
            let written = writer
                .write(&buffer[offset..length])
                .await
                .map_err(|err| map_err(err, !read_is_remote))?;
            if written == 0 {
                return Err(map_err(
                    io::Error::from(io::ErrorKind::WriteZero),
                    !read_is_remote,
                ));
            }
            offset += written;
            activity.send_replace(Instant::now());
        }
    }
}

pub(super) async fn relay_stream<S, R>(
    client: S,
    remote: R,
    lifetime: ClientLifetime,
) -> Result<(), RelayError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    R: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (client_read, client_write) = tokio::io::split(client);
    let (remote_read, remote_write) = tokio::io::split(remote);
    let (activity, changes) = watch::channel(Instant::now());
    let timed = timeout(TUNNEL_TIMEOUT, async {
        let copying = async {
            let upload = copy_directional(client_read, remote_write, activity.clone(), false);
            let download = copy_directional(remote_read, client_write, activity, true);
            match lifetime {
                ClientLifetime::HalfClose => {
                    tokio::try_join!(upload, download)?;
                    Ok(())
                }
                ClientLifetime::Web => tokio::select! {
                    result = upload => result,
                    result = download => result,
                },
            }
        };
        tokio::select! {
            result = copying => result,
            result = idle(changes, IDLE_TIMEOUT) => result.map_err(RelayError::Timeout),
        }
    })
    .await;
    match timed {
        Ok(result) => result,
        Err(elapsed) => Err(RelayError::Timeout(elapsed.into())),
    }
}

#[cfg(test)]
pub(super) async fn relay<S>(
    client: S,
    remote: TcpStream,
    lifetime: ClientLifetime,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    relay_stream(client, remote, lifetime)
        .await
        .map_err(RelayError::into_io)
}

pub(crate) async fn idle(mut changes: watch::Receiver<Instant>, limit: Duration) -> io::Result<()> {
    loop {
        let expires = *changes.borrow_and_update() + limit;
        tokio::select! {
            () = tokio::time::sleep_until(expires) => return Err(io::Error::new(io::ErrorKind::TimedOut, "egress tunnel idle")),
            update = changes.changed() => { if update.is_err() { return Ok(()); } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn find_header_end_handles_every_boundary_split() {
        assert_eq!(
            find_header_end(b"", b"HTTP/1.1 200 OK\r\n\r\nTLS"),
            Some(19)
        );
        assert_eq!(find_header_end(b"xx\r", b"\n\r\nTLS"), Some(3));
        assert_eq!(find_header_end(b"x\r\n", b"\r\nTLS"), Some(2));
        assert_eq!(find_header_end(b"\r\n\r", b"\nTLS"), Some(1));
        assert_eq!(find_header_end(b"\r\n\r", b"\n\r\n\r\n"), Some(1));
        assert_eq!(find_header_end(b"\r", b"\n"), None);
        assert_eq!(find_header_end(b"long-tail\r\n\r", b"\nbody"), Some(1));
        assert_eq!(find_header_end(b"abc", b"def"), None);
    }

    async fn proxy_connect_with(chunks: Vec<Vec<u8>>) -> io::Result<TcpStream> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 256];
            let _ = sock.read(&mut req).await;
            for chunk in chunks {
                if sock.write_all(&chunk).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let proxy = UpstreamProxy::parse(&format!("http://127.0.0.1:{}", addr.port())).unwrap();
        let target: SocketAddr = "93.184.216.34:443".parse().unwrap();
        connect_via_proxy(&proxy, target).await
    }

    #[tokio::test]
    async fn connect_via_proxy_preserves_pipelined_tls_bytes_for_large_and_split_headers() {
        let tls_payload = b"\x16\x03\x03\x00\x2aSERVER_HELLO_BYTES";

        // 4 KiB and exact 8 KiB headers with immediately pipelined TLS bytes
        for header_len in [4096usize, MAX_PROXY_HEAD] {
            let mut resp = b"HTTP/1.1 200 Connection Established\r\nX-Pad: ".to_vec();
            resp.resize(header_len - 4, b'p');
            resp.extend_from_slice(b"\r\n\r\n");
            assert_eq!(resp.len(), header_len);
            resp.extend_from_slice(tls_payload);

            let mut stream = proxy_connect_with(vec![resp]).await.unwrap();
            let mut got = vec![0u8; tls_payload.len()];
            stream.read_exact(&mut got).await.unwrap();
            assert_eq!(got, tls_payload, "header_len={header_len}");
        }

        // Split across \r\n\r\n at every boundary offset with pipelined TLS bytes
        let prefix = b"HTTP/1.1 200 OK";
        let mut full = Vec::new();
        full.extend_from_slice(prefix);
        full.extend_from_slice(b"\r\n\r\n");
        full.extend_from_slice(tls_payload);
        let head_len = prefix.len() + 4;
        for split in prefix.len()..=head_len {
            let mut stream =
                proxy_connect_with(vec![full[..split].to_vec(), full[split..].to_vec()])
                    .await
                    .unwrap();
            let mut got = vec![0u8; tls_payload.len()];
            stream.read_exact(&mut got).await.unwrap();
            assert_eq!(got, tls_payload, "split={split}");
        }

        // 1-byte trickled response with pipelined TLS bytes
        let trickled: Vec<Vec<u8>> = b"HTTP/1.1 200 OK\r\n\r\n"
            .iter()
            .map(|b| vec![*b])
            .chain(std::iter::once(tls_payload.to_vec()))
            .collect();
        let mut stream = proxy_connect_with(trickled).await.unwrap();
        let mut got = vec![0u8; tls_payload.len()];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(got, tls_payload);
    }

    #[tokio::test]
    async fn connect_via_proxy_rejects_oversized_eof_and_error_statuses() {
        // Oversized header (8193 bytes before terminator ends)
        let mut oversized = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
        oversized.resize(MAX_PROXY_HEAD - 3, b'x');
        oversized.extend_from_slice(b"\r\n\r\n");
        assert_eq!(oversized.len(), MAX_PROXY_HEAD + 1);
        let err = proxy_connect_with(vec![oversized]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Dropped connection mid-header
        let err = proxy_connect_with(vec![b"HTTP/1.1 200 OK\r\n\r".to_vec()])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 403 / 407 -> PermissionDenied
        for status in [403u16, 407] {
            let resp = format!("HTTP/1.1 {status} Denied\r\n\r\n").into_bytes();
            let err = proxy_connect_with(vec![resp]).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn local_addresses_matches_uncached_and_handles_concurrency() {
        let fresh = fetch_local_addresses().unwrap();
        let cached = local_addresses().unwrap();
        assert_eq!(*cached, fresh);
        let v4 = local_ipv4_addresses().unwrap();
        let expected_v4: BTreeSet<Ipv4Addr> = fresh
            .iter()
            .filter_map(|ip| match ip {
                IpAddr::V4(v4) => Some(*v4),
                IpAddr::V6(_) => None,
            })
            .collect();
        assert_eq!(v4, expected_v4);

        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..100 {
                        let addrs = local_addresses().unwrap();
                        assert!(addrs.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn local_address_cache_hits_and_expires_on_fallback_ttl() {
        let mut cache = LocalAddressCache::new();
        #[cfg(target_os = "linux")]
        {
            cache.watcher_initialized = true;
            cache.watcher = None;
        }
        let calls = AtomicUsize::new(0);
        let make_set = |last_octet: u8| {
            let mut set = BTreeSet::new();
            set.insert(IpAddr::V4(Ipv4Addr::new(127, 0, 0, last_octet)));
            set
        };

        let first = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(make_set(1))
            })
            .unwrap();
        let second = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(make_set(2))
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&first, &second));

        // Backdate timestamp past TTL -> must refresh.
        if let Some((_, refreshed_at)) = cache.cached.as_mut() {
            *refreshed_at -= LOCAL_ADDRESS_FALLBACK_TTL + Duration::from_millis(10);
        }
        let third = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(make_set(3))
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(third.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_watcher_immediately_invalidates_and_never_serves_stale_after_refresh_error() {
        use std::os::unix::net::UnixDatagram;

        let (sender, receiver) = UnixDatagram::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();

        let mut cache = LocalAddressCache {
            cached: None,
            watcher: Some(netlink::Watcher::from_fd(receiver.into())),
            watcher_initialized: true,
        };
        let calls = AtomicUsize::new(0);
        let ip1 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

        // Initial fill
        let first = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeSet::from([ip1]))
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(first.contains(&ip1));

        // Idle watcher -> cache hit
        let hit = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeSet::from([ip2]))
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&first, &hit));

        // Deliver a notification -> immediate refresh on the very next call
        sender.send(b"rtm-newaddr").unwrap();
        let refreshed = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeSet::from([ip1, ip2]))
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(refreshed.contains(&ip2));

        // Notification followed by transient fetch error must NOT retain stale cache
        sender.send(b"rtm-deladdr").unwrap();
        let err = cache.get_with(|| Err(io::Error::other("transient")));
        assert!(err.is_err());
        let recovered = cache
            .get_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeSet::from([ip1]))
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(!recovered.contains(&ip2));
    }
}

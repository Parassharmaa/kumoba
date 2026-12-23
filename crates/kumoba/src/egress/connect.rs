use super::{
    CONNECT_STAGGER, Egress, EgressConfig, EgressEndpoint, IDLE_TIMEOUT, MAX_ADDRESSES,
    SETUP_TIMEOUT, TUNNEL_TIMEOUT, UpstreamProxy, address, broker::invalid, policy::canonical_ip,
};
use address::Reach;
use std::{
    collections::BTreeSet,
    ffi::CString,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout},
};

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
        &local_addresses()?,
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
pub(crate) static TEST_DIAL: std::sync::Mutex<std::collections::BTreeMap<SocketAddr, SocketAddr>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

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
    let mut head = Vec::new();
    timeout(SETUP_TIMEOUT, async {
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() >= 8192 || stream.read(&mut byte).await? == 0 {
                return Err(invalid("upstream proxy closed before answering CONNECT"));
            }
            head.push(byte[0]);
        }
        Ok(())
    })
    .await??;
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

#[cfg(test)]
pub(crate) static TEST_DNS: std::sync::Mutex<
    std::collections::BTreeMap<String, Option<Vec<Ipv4Addr>>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());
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
            &local_addresses()?,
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
        &local_addresses()?,
        endpoint.port,
        &endpoint.host,
        egress,
    )
}

/// Returns the set of IPv4 addresses currently assigned to local host network interfaces.
///
/// # Errors
///
/// Returns an I/O error if querying host interfaces via `getifaddrs` fails.
pub fn local_ipv4_addresses() -> io::Result<BTreeSet<Ipv4Addr>> {
    Ok(local_addresses()?
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        })
        .collect())
}

pub(crate) fn local_addresses() -> io::Result<BTreeSet<IpAddr>> {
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

async fn copy_active<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut reader: R,
    mut writer: W,
    activity: watch::Sender<Instant>,
) -> io::Result<()> {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let length = reader.read(&mut buffer).await?;
        if length == 0 {
            return writer.shutdown().await;
        }
        activity.send_replace(Instant::now());
        let mut offset = 0;
        while offset < length {
            let written = writer.write(&buffer[offset..length]).await?;
            if written == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            offset += written;
            activity.send_replace(Instant::now());
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ClientLifetime {
    HalfClose,
    Web,
}
pub(super) async fn relay<S>(
    client: S,
    remote: TcpStream,
    lifetime: ClientLifetime,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (client_read, client_write) = tokio::io::split(client);
    let (remote_read, remote_write) = remote.into_split();
    let (activity, changes) = watch::channel(Instant::now());
    timeout(TUNNEL_TIMEOUT, async {
        let copying = async {
            let upload = copy_active(client_read, remote_write, activity.clone());
            let download = copy_active(remote_read, client_write, activity);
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
        tokio::select! { result = copying => result, result = idle(changes, IDLE_TIMEOUT) => result }
    }).await?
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

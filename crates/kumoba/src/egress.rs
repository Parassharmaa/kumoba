mod address;
mod auth;
mod broker;
mod connect;
mod name;
mod network;
mod policy;
mod route;
mod route_match;
#[cfg(test)]
pub(crate) mod tests;

pub use auth::AccessReason;
pub(crate) use auth::{AuthLatch, ProxyAuthenticator};
pub(crate) use broker::{Broker, raw_target};
#[cfg(test)]
use broker::{accept_pause, parse_headers, read_request};
pub use connect::local_ipv4_addresses;
#[cfg(test)]
use connect::{
    ClientLifetime, TEST_DIAL, address_permitted, checked_addresses, connect_address, dial, lookup,
    relay,
};
#[cfg(test)]
pub(crate) use connect::{TEST_DNS, TEST_DNS_CHANGED};
pub(crate) use connect::{connect, dial_proxy_transport, idle};
pub(crate) use policy::Target;
pub use policy::{
    EgressConfig, EgressEndpoint, HttpConnectPolicy, PrivateAllow, PrivatePorts, UpstreamProxy,
};
pub use route::{
    AllowedProxy, AllowedProxyInfo, DEFAULT_PROXY_CONNECT_TIMEOUT, EgressRouteAction,
    EgressRouteInput, EgressRouteMeta, MAX_EGRESS_ROUTE_PATTERNS, MAX_EGRESS_ROUTES,
    MAX_PROXY_CONNECT_TIMEOUT, MAX_ROUTE_NAME_LEN, MIN_PROXY_CONNECT_TIMEOUT, ProxyEndpoint,
    ProxyHost, ProxyPolicy, ProxyPolicyHandle, ProxyScheme, RouteAuthInput, RouteAuthMeta,
    RouteAuthScheme, RouteCredentialsStatus, RoutePattern, RouteTable,
};
pub(crate) use route::{RouteKey, RouteMatch};

use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Semaphore, watch},
};

const MAX_ENDPOINTS: usize = 128;
const MAX_HEADERS: usize = 8 * 1024;
const MAX_ADDRESSES: usize = 64;
const MAX_CONNECTIONS: usize = 16;
const MAX_WEB_CONNECTIONS: usize = 32;
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_STAGGER: Duration = Duration::from_millis(250);
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const TUNNEL_TIMEOUT: Duration = Duration::from_secs(3600);
const DNS_LOOKUPS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessDecision {
    Allowed,
    Denied,
    Failed,
    Revoked,
    /// An established connection cut off when the VM hibernated.
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessRecord {
    pub host: String,
    pub port: u16,
    pub decision: AccessDecision,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub started: SystemTime,
    pub completed: SystemTime,
    pub route: Option<String>,
    pub reason: Option<String>,
}

pub(crate) type AccessSink = Arc<dyn Fn(AccessRecord) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) from_guest: AtomicU64,
    pub(crate) to_guest: AtomicU64,
}

pub(crate) struct Counted<S> {
    inner: S,
    counters: Arc<Counters>,
}

impl<S> Counted<S> {
    pub(crate) fn new(inner: S, counters: Arc<Counters>) -> Self {
        Self { inner, counters }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            let read = (buf.filled().len() - before) as u64;
            self.counters.from_guest.fetch_add(read, Ordering::Relaxed);
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, data);
        if let Poll::Ready(Ok(written)) = &result {
            self.counters
                .to_guest
                .fetch_add(*written as u64, Ordering::Relaxed);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

const PENDING: u8 = 0;
const ESTABLISHED: u8 = 1;
const REVOKED: u8 = 2;
const RECORDED: u8 = 3;
const RESET: u8 = 4;

pub(crate) struct AccessScope {
    sink: Option<AccessSink>,
    counters: Arc<Counters>,
    started: SystemTime,
    revoked: Arc<std::sync::atomic::AtomicBool>,
    stage: Arc<std::sync::atomic::AtomicU8>,
}

impl AccessScope {
    pub(crate) fn new(sink: Option<AccessSink>) -> Self {
        Self {
            sink,
            counters: Arc::new(Counters::default()),
            started: SystemTime::now(),
            revoked: Arc::default(),
            stage: Arc::default(),
        }
    }
    pub(crate) fn established(&self) {
        let _ =
            self.stage
                .compare_exchange(PENDING, ESTABLISHED, Ordering::SeqCst, Ordering::SeqCst);
    }
    pub(crate) fn counters(&self) -> Arc<Counters> {
        self.counters.clone()
    }
    fn revocation(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.revoked.clone()
    }
    pub(crate) fn record(&self, host: &str, port: u16, decision: AccessDecision) {
        self.record_with(host, port, decision, None, None);
    }
    pub(crate) fn record_with(
        &self,
        host: &str,
        port: u16,
        decision: AccessDecision,
        route: Option<&str>,
        reason: Option<AccessReason>,
    ) {
        let Some(sink) = &self.sink else { return };
        let (decision, reason) = match decision {
            AccessDecision::Allowed => match self.stage.swap(RECORDED, Ordering::SeqCst) {
                RESET => (AccessDecision::Reset, None),
                REVOKED => (AccessDecision::Revoked, None),
                _ if self.revoked.load(Ordering::SeqCst) => (AccessDecision::Revoked, None),
                _ => (AccessDecision::Allowed, reason),
            },
            decision => {
                self.stage.store(RECORDED, Ordering::SeqCst);
                (decision, reason)
            }
        };
        sink(AccessRecord {
            host: host.chars().take(253).collect(),
            port,
            decision,
            bytes_in: self.counters.to_guest.load(Ordering::Relaxed),
            bytes_out: self.counters.from_guest.load(Ordering::Relaxed),
            started: self.started,
            completed: SystemTime::now(),
            route: route.map(str::to_string),
            reason: reason.map(|entry| entry.as_str().to_string()),
        });
    }
}

#[derive(Clone)]
pub(crate) struct Egress {
    pub(crate) config: Arc<EgressConfig>,
    pub(crate) lookups: Arc<Semaphore>,
    pub(crate) auth_latch: AuthLatch,
}

impl Egress {
    pub(crate) fn new(config: Arc<EgressConfig>) -> Self {
        Self {
            config,
            lookups: Arc::new(Semaphore::new(DNS_LOOKUPS)),
            auth_latch: AuthLatch::new(),
        }
    }
}

impl Default for Egress {
    fn default() -> Self {
        Self::new(Arc::default())
    }
}

type Policies = watch::Receiver<Option<Arc<HttpConnectPolicy>>>;
type Routes = watch::Receiver<Arc<RouteTable>>;

type Keep =
    Box<dyn Fn(Option<&HttpConnectPolicy>, &RouteTable, &ProxyPolicy) -> bool + Send + Sync>;

struct Open {
    keep: Keep,
    doom: watch::Sender<Option<u64>>,
    stage: Arc<std::sync::atomic::AtomicU8>,
}

#[derive(Default)]
struct Registry {
    open: std::collections::BTreeMap<u64, Open>,
    switches: u64,
}

#[derive(Default)]
struct Tunnels {
    registry: std::sync::Mutex<Registry>,
    next: AtomicU64,
    closed: tokio::sync::Notify,
}

impl Tunnels {
    fn open(self: &Arc<Self>, keep: Keep, scope: &AccessScope) -> Tunnel {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (doom, doomed) = watch::channel(None);
        let stage = scope.stage.clone();
        self.registry().open.insert(id, Open { keep, doom, stage });
        Tunnel {
            tunnels: self.clone(),
            id,
            doomed,
        }
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn doomed_by(&self, switch: u64) -> bool {
        self.registry()
            .open
            .values()
            .any(|open| open.doom.borrow().is_some_and(|doomed| doomed <= switch))
    }
}

struct Tunnel {
    tunnels: Arc<Tunnels>,
    id: u64,
    doomed: watch::Receiver<Option<u64>>,
}

impl Tunnel {
    async fn revoked(&mut self, revocation: Arc<std::sync::atomic::AtomicBool>) {
        let _ = self.doomed.wait_for(Option::is_some).await;
        revocation.store(true, Ordering::SeqCst);
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.tunnels.registry().open.remove(&self.id);
        self.tunnels.closed.notify_waiters();
    }
}

#[derive(Clone)]
pub(crate) struct PolicySwitch {
    policies: Arc<watch::Sender<Option<Arc<HttpConnectPolicy>>>>,
    routes: Arc<watch::Sender<Arc<RouteTable>>>,
    proxy_policy: ProxyPolicyHandle,
    auth_latch: AuthLatch,
    tunnels: Arc<Tunnels>,
}

impl PolicySwitch {
    // Mark only live tunnels after a successful checkpoint, before killing
    // the worker. A fork keeps its parent worker and never calls this.
    pub(crate) fn hibernating(&self) {
        for open in self.tunnels.registry().open.values() {
            let _ =
                open.stage
                    .compare_exchange(ESTABLISHED, RESET, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    fn evaluate(
        &self,
        policy: Option<&HttpConnectPolicy>,
        routes: &RouteTable,
        proxy_policy: &ProxyPolicy,
    ) -> usize {
        let mut registry = self.tunnels.registry();
        registry.switches += 1;
        let switch = registry.switches;
        let mut revoked = 0;
        for open in registry.open.values() {
            if open.doom.borrow().is_none() && !(open.keep)(policy, routes, proxy_policy) {
                open.doom.send_replace(Some(switch));
                if open
                    .stage
                    .compare_exchange(ESTABLISHED, REVOKED, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    revoked += 1;
                }
            }
        }
        revoked
    }

    pub(crate) fn set(&self, policy: Option<HttpConnectPolicy>) -> usize {
        let policy = policy.map(Arc::new);
        let routes = self.routes.borrow().clone();
        let proxy_policy = self.proxy_policy.current();
        let revoked = self.evaluate(policy.as_deref(), &routes, &proxy_policy);
        self.policies.send_replace(policy);
        revoked
    }

    pub(crate) fn set_routes(&self, routes: Arc<RouteTable>) -> usize {
        self.auth_latch.retain_keys(&routes.active_auth_keys());
        let policy = self.policies.borrow().clone();
        let proxy_policy = self.proxy_policy.current();
        let revoked = self.evaluate(policy.as_deref(), &routes, &proxy_policy);
        self.routes.send_replace(routes);
        revoked
    }

    pub(crate) fn recheck_proxy_policy(&self) -> usize {
        let policy = self.policies.borrow().clone();
        let routes = self.routes.borrow().clone();
        let proxy_policy = self.proxy_policy.current();
        self.evaluate(policy.as_deref(), &routes, &proxy_policy)
    }

    pub(crate) fn settled(&self) -> impl Future<Output = ()> + Send + 'static {
        let tunnels = self.tunnels.clone();
        let switch = tunnels.registry().switches;
        async move {
            loop {
                let closed = tunnels.closed.notified();
                tokio::pin!(closed);
                closed.as_mut().enable();
                if !tunnels.doomed_by(switch) {
                    return;
                }
                closed.await;
            }
        }
    }
}

#[cfg(test)]
impl PolicySwitch {
    pub(crate) fn detached() -> Self {
        Self {
            policies: Arc::new(watch::channel(None).0),
            routes: Arc::new(watch::channel(Arc::new(RouteTable::default())).0),
            proxy_policy: ProxyPolicyHandle::default(),
            auth_latch: AuthLatch::new(),
            tunnels: Arc::default(),
        }
    }
}

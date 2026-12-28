use super::{
    EgressEndpoint,
    policy::canonical_ip,
    route_match::{
        PATTERN_ANY, PATTERN_EXACT, PATTERN_WILDCARD, allow_covers_bytes, is_hard_blocked,
        pattern_matches_bytes,
    },
};
use crate::{Error, Result};
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::{IpAddr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::Duration,
};
use tokio::sync::watch;
use zeroize::Zeroizing;

pub const MAX_EGRESS_ROUTES: usize = 256;
pub const MAX_EGRESS_ROUTE_PATTERNS: usize = 512;
pub const MAX_ROUTE_NAME_LEN: usize = 128;
pub const DEFAULT_PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const MIN_PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProxyScheme {
    Http,
    Https,
}

impl ProxyScheme {
    fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Http => 3128,
            Self::Https => 443,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProxyHost {
    Dns(String),
    Ip(IpAddr),
}

impl ProxyHost {
    /// Returns the host string suitable for TCP dialing or TLS SNI.
    #[must_use]
    pub fn as_dial_host(&self) -> String {
        match self {
            Self::Dns(name) => name.clone(),
            Self::Ip(ip) => ip.to_string(),
        }
    }
}

/// Canonical upstream proxy endpoint (`http://` or `https://`, normalized host or IP, explicit port).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProxyEndpoint {
    pub scheme: ProxyScheme,
    pub host: ProxyHost,
    pub port: u16,
}

impl ProxyEndpoint {
    /// Parses and canonicalizes an `http://` or `https://` proxy URL (without embedded credentials).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the scheme, authority, host, or port is invalid,
    /// or if credentials or a path/query/fragment are present.
    pub fn parse(url: &str) -> Result<Self> {
        let trimmed = url.trim();
        let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("http://") {
            (ProxyScheme::Http, rest)
        } else if let Some(rest) = trimmed.strip_prefix("https://") {
            (ProxyScheme::Https, rest)
        } else {
            return Err(Error::InvalidInput(
                "proxy URL must start with http:// or https://".into(),
            ));
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() || rest.contains(['/', '?', '#']) {
            return Err(Error::InvalidInput(
                "proxy URL must contain only scheme, host, and optional port".into(),
            ));
        }
        if rest.contains('@') {
            return Err(Error::InvalidInput(
                "proxy URL must not embed credentials; pass them in auth".into(),
            ));
        }
        let (host_str, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
            let (inside, after_close) = after_open
                .split_once(']')
                .ok_or_else(|| Error::InvalidInput("invalid IPv6 proxy host".into()))?;
            let port_str = match after_close {
                "" => None,
                s => Some(
                    s.strip_prefix(':')
                        .ok_or_else(|| Error::InvalidInput("invalid proxy port".into()))?,
                ),
            };
            let ip: Ipv6Addr = inside
                .parse()
                .map_err(|_| Error::InvalidInput("invalid IPv6 proxy host".into()))?;
            let port = parse_proxy_port(port_str, scheme)?;
            return Ok(Self {
                scheme,
                host: ProxyHost::Ip(canonical_ip(IpAddr::V6(ip))),
                port,
            });
        } else if rest.matches(':').count() > 1 {
            return Err(Error::InvalidInput(
                "IPv6 proxy host must be enclosed in brackets".into(),
            ));
        } else {
            match rest.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (rest, None),
            }
        };
        let port = parse_proxy_port(port_str, scheme)?;
        if let Ok(ip) = host_str.parse::<IpAddr>() {
            return Ok(Self {
                scheme,
                host: ProxyHost::Ip(canonical_ip(ip)),
                port,
            });
        }
        let endpoint = EgressEndpoint::new(host_str, port)
            .map_err(|_| Error::InvalidInput("invalid proxy hostname".into()))?;
        Ok(Self {
            scheme,
            host: ProxyHost::Dns(endpoint.host().to_string()),
            port,
        })
    }

    /// Returns the host string for TCP dialing.
    #[must_use]
    pub fn dial_host(&self) -> String {
        self.host.as_dial_host()
    }
}

fn parse_proxy_port(port: Option<&str>, scheme: ProxyScheme) -> Result<u16> {
    match port {
        None => Ok(scheme.default_port()),
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(Error::InvalidInput("invalid proxy port".into()));
            }
            let value: u16 = raw
                .parse()
                .map_err(|_| Error::InvalidInput("invalid proxy port".into()))?;
            if value == 0 {
                return Err(Error::InvalidInput("proxy port must be nonzero".into()));
            }
            Ok(value)
        }
    }
}

impl fmt::Display for ProxyEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            ProxyHost::Dns(host) => write!(f, "{}://{host}:{}", self.scheme.as_str(), self.port),
            ProxyHost::Ip(IpAddr::V4(ip)) => {
                write!(f, "{}://{ip}:{}", self.scheme.as_str(), self.port)
            }
            ProxyHost::Ip(IpAddr::V6(ip)) => {
                write!(f, "{}://[{ip}]:{}", self.scheme.as_str(), self.port)
            }
        }
    }
}

impl Serialize for ProxyEndpoint {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ProxyEndpoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// A validated host-matching pattern for an egress proxy route (`host`, `*.domain`, or `*`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RoutePattern {
    Exact(String),
    Wildcard(String),
    Any,
}

impl RoutePattern {
    /// Parses a host pattern (`exact`, `*.domain`, or `*`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the pattern is not a valid DNS name pattern,
    /// names an IP address, or targets a hard-blocked host such as `localhost` or cloud metadata.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed == "*" {
            return Ok(Self::Any);
        }
        if let Some(rest) = trimmed.strip_prefix("*.") {
            let domain = EgressEndpoint::new(rest, 443)
                .map_err(|_| Error::InvalidInput(format!("invalid route host pattern {raw:?}")))?
                .host()
                .to_string();
            if is_hard_blocked(domain.as_bytes()) {
                return Err(Error::InvalidInput(format!(
                    "route host pattern {raw:?} targets a reserved host"
                )));
            }
            return Ok(Self::Wildcard(domain));
        }
        if trimmed.contains('*') {
            return Err(Error::InvalidInput(format!(
                "invalid route host pattern {raw:?}: use exact host, *.domain, or *"
            )));
        }
        let host = EgressEndpoint::new(trimmed, 443)
            .map_err(|_| Error::InvalidInput(format!("invalid route host pattern {raw:?}")))?
            .host()
            .to_string();
        if is_hard_blocked(host.as_bytes()) {
            return Err(Error::InvalidInput(format!(
                "route host pattern {raw:?} targets a reserved host"
            )));
        }
        Ok(Self::Exact(host))
    }

    fn as_parts(&self) -> (u8, &[u8]) {
        match self {
            Self::Exact(host) => (PATTERN_EXACT, host.as_bytes()),
            Self::Wildcard(domain) => (PATTERN_WILDCARD, domain.as_bytes()),
            Self::Any => (PATTERN_ANY, b""),
        }
    }

    /// Returns true if `host` (a validated lowercase DNS hostname) matches this pattern.
    #[must_use]
    pub fn matches(&self, host: &str) -> bool {
        let normalized = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        let (kind, bytes) = self.as_parts();
        pattern_matches_bytes(kind, bytes, normalized.as_bytes())
    }

    /// Returns true if every host matched by `requested` is also matched by `self`.
    #[must_use]
    pub fn covers(&self, requested: &Self) -> bool {
        let (ak, ab) = self.as_parts();
        let (rk, rb) = requested.as_parts();
        allow_covers_bytes(ak, ab, rk, rb)
    }

    /// Returns true if this pattern is the catch-all `*`.
    #[must_use]
    pub fn is_any(&self) -> bool {
        matches!(self, Self::Any)
    }
}

impl fmt::Display for RoutePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(host) => f.write_str(host),
            Self::Wildcard(domain) => write!(f, "*.{domain}"),
            Self::Any => f.write_str("*"),
        }
    }
}

impl Serialize for RoutePattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for RoutePattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Non-secret summary of an operator-allowed upstream proxy exposed via `GET /v1/info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedProxyInfo {
    pub url: ProxyEndpoint,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_by_name: Vec<RoutePattern>,
    #[serde(default)]
    pub allow_wildcard: bool,
    pub connect_timeout_ms: u64,
}

#[derive(Clone)]
pub struct AllowedProxy {
    pub url: ProxyEndpoint,
    pub allow_by_name: Vec<RoutePattern>,
    pub allow_wildcard: bool,
    pub connect_timeout: Duration,
    pub(crate) tls_config: Option<Arc<ClientConfig>>,
}

impl fmt::Debug for AllowedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AllowedProxy")
            .field("url", &self.url)
            .field("allow_by_name", &self.allow_by_name)
            .field("allow_wildcard", &self.allow_wildcard)
            .field("connect_timeout", &self.connect_timeout)
            .field("has_tls_config", &self.tls_config.is_some())
            .finish()
    }
}

impl AllowedProxy {
    /// Returns true if this proxy policy permits all patterns in `requested`.
    #[must_use]
    pub fn permits_patterns(&self, requested: &[RoutePattern]) -> bool {
        requested.iter().all(|pattern| {
            if pattern.is_any() {
                self.allow_wildcard
            } else {
                self.allow_wildcard
                    || self
                        .allow_by_name
                        .iter()
                        .any(|allowed| allowed.covers(pattern))
            }
        })
    }

    /// Returns true if this proxy policy permits tunnelling `host` by name.
    #[must_use]
    pub fn permits_host(&self, host: &str) -> bool {
        let normalized = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if is_hard_blocked(normalized.as_bytes()) {
            return false;
        }
        self.allow_wildcard
            || self
                .allow_by_name
                .iter()
                .any(|allowed| allowed.matches(&normalized))
    }

    #[must_use]
    pub fn info(&self) -> AllowedProxyInfo {
        AllowedProxyInfo {
            url: self.url.clone(),
            allow_by_name: self.allow_by_name.clone(),
            allow_wildcard: self.allow_wildcard,
            connect_timeout_ms: u64::try_from(self.connect_timeout.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProxyPolicyFile {
    #[serde(default)]
    proxies: Vec<AllowedProxyFileEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AllowedProxyFileEntry {
    url: String,
    #[serde(default)]
    allow_by_name: Vec<String>,
    #[serde(default)]
    allow_wildcard: bool,
    #[serde(default)]
    connect_timeout_ms: Option<u64>,
    #[serde(default)]
    ca_file: Option<PathBuf>,
}

fn proxy_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| {
        #[allow(deprecated)]
        Arc::new(rustls::crypto::ring::default_provider())
    }))
}

fn build_proxy_tls_config(ca_file: Option<&Path>) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = ca_file {
        let pem = std::fs::read(path).map_err(|error| {
            Error::InvalidInput(format!(
                "cannot read proxy CA file {}: {error}",
                path.display()
            ))
        })?;
        let certs: Vec<CertificateDer<'static>> =
            rustls::pki_types::pem::PemObject::pem_slice_iter(&pem)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| {
                    Error::InvalidInput(format!(
                        "invalid PEM certificate in proxy CA file {}: {error}",
                        path.display()
                    ))
                })?;
        if certs.is_empty() {
            return Err(Error::InvalidInput(format!(
                "proxy CA file {} contains no certificates",
                path.display()
            )));
        }
        let (added, _) = roots.add_parsable_certificates(certs);
        if added == 0 {
            return Err(Error::InvalidInput(format!(
                "proxy CA file {} contains no valid certificates",
                path.display()
            )));
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let config = ClientConfig::builder_with_provider(proxy_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::InvalidInput(format!("invalid TLS configuration: {error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Operator policy controlling which upstream proxies per-sandbox routes may use.
#[derive(Debug, Clone, Default)]
pub struct ProxyPolicy {
    proxies: BTreeMap<ProxyEndpoint, AllowedProxy>,
}

impl ProxyPolicy {
    /// Parses a JSON proxy policy document.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the JSON or any proxy entry is invalid.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let file: ProxyPolicyFile = serde_json::from_slice(bytes)
            .map_err(|error| Error::InvalidInput(format!("invalid proxy policy JSON: {error}")))?;
        let mut proxies = BTreeMap::new();
        for entry in file.proxies {
            let url = ProxyEndpoint::parse(&entry.url)?;
            if proxies.contains_key(&url) {
                return Err(Error::InvalidInput(format!(
                    "duplicate proxy policy entry for {url}"
                )));
            }
            let mut allow_by_name = Vec::with_capacity(entry.allow_by_name.len());
            for raw in &entry.allow_by_name {
                let pattern = RoutePattern::parse(raw)?;
                if pattern.is_any() {
                    return Err(Error::InvalidInput(format!(
                        "proxy {url}: set allowWildcard: true instead of \"*\" in allowByName"
                    )));
                }
                allow_by_name.push(pattern);
            }
            if allow_by_name.is_empty() && !entry.allow_wildcard {
                return Err(Error::InvalidInput(format!(
                    "proxy {url}: must set non-empty allowByName or allowWildcard: true"
                )));
            }
            let connect_timeout = match entry.connect_timeout_ms {
                None => DEFAULT_PROXY_CONNECT_TIMEOUT,
                Some(ms) => {
                    let duration = Duration::from_millis(ms);
                    if duration < MIN_PROXY_CONNECT_TIMEOUT || duration > MAX_PROXY_CONNECT_TIMEOUT
                    {
                        return Err(Error::InvalidInput(format!(
                            "proxy {url}: connectTimeoutMs must be between {} and {}",
                            MIN_PROXY_CONNECT_TIMEOUT.as_millis(),
                            MAX_PROXY_CONNECT_TIMEOUT.as_millis()
                        )));
                    }
                    duration
                }
            };
            let tls_config = match (url.scheme, entry.ca_file.as_deref()) {
                (ProxyScheme::Https, ca) => Some(build_proxy_tls_config(ca)?),
                (ProxyScheme::Http, Some(_)) => {
                    return Err(Error::InvalidInput(format!(
                        "proxy {url}: caFile is only valid for https:// proxies"
                    )));
                }
                (ProxyScheme::Http, None) => None,
            };
            proxies.insert(
                url.clone(),
                AllowedProxy {
                    url,
                    allow_by_name,
                    allow_wildcard: entry.allow_wildcard,
                    connect_timeout,
                    tls_config,
                },
            );
        }
        Ok(Self { proxies })
    }

    /// Loads a JSON proxy policy file from disk.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the file cannot be read or is invalid.
    pub fn from_file(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|error| {
            Error::InvalidInput(format!(
                "cannot read proxy policy file {}: {error}",
                path.display()
            ))
        })?;
        Self::from_json(&bytes)
    }

    /// Returns true if no proxies are configured (feature disabled).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.proxies.is_empty()
    }

    /// Returns the number of configured proxies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.proxies.len()
    }

    /// Looks up a canonical proxy endpoint in the policy.
    #[must_use]
    pub fn get(&self, endpoint: &ProxyEndpoint) -> Option<&AllowedProxy> {
        self.proxies.get(endpoint)
    }

    /// Checks whether `endpoint` is allowed and permits every pattern in `patterns`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] describing the disallowed proxy or host pattern.
    pub fn check_route(&self, endpoint: &ProxyEndpoint, patterns: &[RoutePattern]) -> Result<()> {
        if self.proxies.is_empty() {
            return Err(Error::InvalidInput(
                "per-sandbox proxy routes are disabled on this host (no proxy policy configured)"
                    .into(),
            ));
        }
        let Some(allowed) = self.proxies.get(endpoint) else {
            return Err(Error::InvalidInput(format!(
                "proxy {endpoint} is not allowed by this host's proxy policy"
            )));
        };
        for pattern in patterns {
            if pattern.is_any() && !allowed.allow_wildcard {
                return Err(Error::InvalidInput(format!(
                    "proxy {endpoint} does not allow catch-all \"*\" routes on this host"
                )));
            }
            if !pattern.is_any()
                && !allowed.allow_wildcard
                && !allowed
                    .allow_by_name
                    .iter()
                    .any(|rule| rule.covers(pattern))
            {
                return Err(Error::InvalidInput(format!(
                    "proxy {endpoint} does not allow by-name routing for pattern \"{pattern}\""
                )));
            }
        }
        Ok(())
    }

    /// Re-checks on each connection whether `endpoint` may still tunnel `host` by name.
    #[must_use]
    pub fn permits_host(&self, endpoint: &ProxyEndpoint, host: &str) -> Option<&AllowedProxy> {
        let allowed = self.proxies.get(endpoint)?;
        allowed.permits_host(host).then_some(allowed)
    }

    /// Returns non-secret info summaries for `GET /v1/info`.
    #[must_use]
    pub fn info_entries(&self) -> Vec<AllowedProxyInfo> {
        self.proxies.values().map(AllowedProxy::info).collect()
    }
}

/// Shared, atomically reloadable handle to the host's [`ProxyPolicy`].
#[derive(Clone)]
pub struct ProxyPolicyHandle {
    policy: Arc<RwLock<Arc<ProxyPolicy>>>,
    generation: Arc<watch::Sender<u64>>,
}

impl fmt::Debug for ProxyPolicyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyPolicyHandle")
            .field("proxies", &self.current().len())
            .finish()
    }
}

impl Default for ProxyPolicyHandle {
    fn default() -> Self {
        Self::new(ProxyPolicy::default())
    }
}

impl ProxyPolicyHandle {
    #[must_use]
    pub fn new(policy: ProxyPolicy) -> Self {
        let (generation, _) = watch::channel(0u64);
        Self {
            policy: Arc::new(RwLock::new(Arc::new(policy))),
            generation: Arc::new(generation),
        }
    }

    /// Returns a snapshot of the current operator proxy policy.
    #[must_use]
    pub fn current(&self) -> Arc<ProxyPolicy> {
        Arc::clone(
            &self
                .policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Atomically replaces the active policy and notifies running brokers to re-check tunnels.
    pub fn replace(&self, next: ProxyPolicy) {
        {
            let mut guard = self
                .policy
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Arc::new(next);
        }
        let next_gen = self.generation.borrow().wrapping_add(1);
        let _ = self.generation.send(next_gen);
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }
}

/// Supported upstream proxy authentication schemes (extensible without wire breaks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteAuthScheme {
    Basic,
}

impl<'de> Deserialize<'de> for RouteAuthScheme {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.to_ascii_lowercase().as_str() {
            "basic" => Ok(Self::Basic),
            other => Err(serde::de::Error::custom(format!(
                "unsupported proxy auth type {other:?}; supported types: basic"
            ))),
        }
    }
}

/// Write-only proxy authentication input on sandbox create or update.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteAuthInput {
    #[serde(rename = "type")]
    pub scheme: RouteAuthScheme,
    pub username: String,
    #[serde(default)]
    pub password: Option<String>,
}

impl fmt::Debug for RouteAuthInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouteAuthInput")
            .field("scheme", &self.scheme)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Persisted and read-back proxy authentication metadata (never contains passwords).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteAuthMeta {
    #[serde(rename = "type")]
    pub scheme: RouteAuthScheme,
    pub username: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub password_required: bool,
}

/// Action taken by an egress route entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EgressRouteAction {
    Direct,
    Proxy,
}

/// Input specification for a single per-sandbox egress route.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressRouteInput {
    #[serde(default)]
    pub name: Option<String>,
    pub hosts: Vec<String>,
    pub action: EgressRouteAction,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub auth: Option<RouteAuthInput>,
}

/// Persisted and read-back metadata for a single per-sandbox egress route (no passwords).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressRouteMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub hosts: Vec<RoutePattern>,
    pub action: EgressRouteAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RouteAuthMeta>,
}

/// Runtime credential readiness status for a sandbox's egress routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteCredentialsStatus {
    Loaded,
    Missing,
}

/// Zeroized in-memory proxy secret.
#[derive(Clone)]
pub(crate) struct RouteAuthSecret(Arc<Zeroizing<String>>);

impl RouteAuthSecret {
    pub(crate) fn new(secret: String) -> Self {
        Self(Arc::new(Zeroizing::new(secret)))
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for RouteAuthSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledAuth {
    pub(crate) scheme: RouteAuthScheme,
    pub(crate) username: String,
    pub(crate) password_required: bool,
    pub(crate) secret: Option<RouteAuthSecret>,
    pub(crate) fingerprint: [u8; 32],
}

impl CompiledAuth {
    fn fingerprint_for(
        scheme: RouteAuthScheme,
        username: &str,
        password: Option<&str>,
    ) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(match scheme {
            RouteAuthScheme::Basic => b"basic\0",
        });
        hasher.update(username.as_bytes());
        hasher.update(b"\0");
        if let Some(password) = password {
            hasher.update(b"1:");
            hasher.update(password.as_bytes());
        } else {
            hasher.update(b"0");
        }
        hasher.finalize().into()
    }

    pub(crate) fn basic_credentials(&self) -> Option<String> {
        let password = match (self.password_required, &self.secret) {
            (true, Some(secret)) => secret.as_str(),
            (true, None) => return None,
            (false, _) => "",
        };
        Some(format!("{}:{password}", self.username))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum CompiledTarget {
    Direct,
    Proxy {
        proxy: ProxyEndpoint,
        auth: Option<CompiledAuth>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledRoute {
    pub(crate) name: Option<String>,
    pub(crate) patterns: Vec<RoutePattern>,
    pub(crate) target: CompiledTarget,
}

/// Resolution identity of a connection's effective route, used to revoke tunnels on change.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RouteKey {
    Unrouted,
    Direct,
    Proxy {
        proxy: ProxyEndpoint,
        auth_fingerprint: Option<[u8; 32]>,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum RouteMatch<'a> {
    Unrouted,
    Direct {
        route_name: Option<&'a str>,
    },
    Proxy {
        route_name: Option<&'a str>,
        proxy: &'a ProxyEndpoint,
        auth: Option<&'a CompiledAuth>,
    },
}

impl RouteMatch<'_> {
    pub(crate) fn key(&self) -> RouteKey {
        match self {
            Self::Unrouted => RouteKey::Unrouted,
            Self::Direct { .. } => RouteKey::Direct,
            Self::Proxy { proxy, auth, .. } => RouteKey::Proxy {
                proxy: (*proxy).clone(),
                auth_fingerprint: auth.map(|entry| entry.fingerprint),
            },
        }
    }
}

fn validate_route_name(name: Option<&str>) -> Result<Option<String>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput("route name must not be empty".into()));
    }
    if trimmed.len() > MAX_ROUTE_NAME_LEN || trimmed.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(Error::InvalidInput(format!(
            "route name must be at most {MAX_ROUTE_NAME_LEN} printable characters"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_auth_input(input: &RouteAuthInput) -> Result<(CompiledAuth, RouteAuthMeta)> {
    if input.username.is_empty()
        || input
            .username
            .bytes()
            .any(|byte| byte < 0x20 || byte == 0x7f || byte == b':')
    {
        return Err(Error::InvalidInput(
            "proxy auth username must be non-empty, printable, and contain no ':'".into(),
        ));
    }
    if let Some(password) = &input.password
        && password.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(Error::InvalidInput(
            "proxy auth password must not contain control characters".into(),
        ));
    }
    let password_required = input
        .password
        .as_deref()
        .is_some_and(|password| !password.is_empty());
    let fingerprint =
        CompiledAuth::fingerprint_for(input.scheme, &input.username, input.password.as_deref());
    let secret = if password_required {
        input.password.clone().map(RouteAuthSecret::new)
    } else {
        None
    };
    let compiled = CompiledAuth {
        scheme: input.scheme,
        username: input.username.clone(),
        password_required,
        secret,
        fingerprint,
    };
    let meta = RouteAuthMeta {
        scheme: input.scheme,
        username: input.username.clone(),
        password_required,
    };
    Ok((compiled, meta))
}

/// Compiled, validated per-sandbox egress route table (holding optional in-memory credentials).
#[derive(Clone, Debug, Default)]
pub struct RouteTable {
    routes: Vec<CompiledRoute>,
}

impl RouteTable {
    /// Compiles and validates write-only route inputs into a runtime [`RouteTable`] and persisted metadata.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if limits, patterns, proxy URLs, or auth fields are invalid.
    pub fn compile_input(inputs: &[EgressRouteInput]) -> Result<(Self, Vec<EgressRouteMeta>)> {
        if inputs.len() > MAX_EGRESS_ROUTES {
            return Err(Error::InvalidInput(format!(
                "at most {MAX_EGRESS_ROUTES} egress routes are allowed"
            )));
        }
        let mut total_patterns = 0usize;
        let mut routes = Vec::with_capacity(inputs.len());
        let mut persisted = Vec::with_capacity(inputs.len());
        for input in inputs {
            let name = validate_route_name(input.name.as_deref())?;
            if input.hosts.is_empty() {
                return Err(Error::InvalidInput(
                    "egress route must include at least one host pattern".into(),
                ));
            }
            total_patterns = total_patterns.saturating_add(input.hosts.len());
            if total_patterns > MAX_EGRESS_ROUTE_PATTERNS {
                return Err(Error::InvalidInput(format!(
                    "at most {MAX_EGRESS_ROUTE_PATTERNS} total route host patterns are allowed"
                )));
            }
            let mut patterns = Vec::with_capacity(input.hosts.len());
            for raw in &input.hosts {
                patterns.push(RoutePattern::parse(raw)?);
            }
            match input.action {
                EgressRouteAction::Direct => {
                    if input.proxy.is_some() || input.auth.is_some() {
                        return Err(Error::InvalidInput(
                            "direct egress route must not set proxy or auth".into(),
                        ));
                    }
                    persisted.push(EgressRouteMeta {
                        name: name.clone(),
                        hosts: patterns.clone(),
                        action: EgressRouteAction::Direct,
                        proxy: None,
                        auth: None,
                    });
                    routes.push(CompiledRoute {
                        name,
                        patterns,
                        target: CompiledTarget::Direct,
                    });
                }
                EgressRouteAction::Proxy => {
                    let raw_proxy = input.proxy.as_deref().ok_or_else(|| {
                        Error::InvalidInput("proxy egress route requires a proxy URL".into())
                    })?;
                    let proxy = ProxyEndpoint::parse(raw_proxy)?;
                    let (compiled_auth, meta_auth) = match &input.auth {
                        Some(auth) => {
                            let (c, m) = validate_auth_input(auth)?;
                            (Some(c), Some(m))
                        }
                        None => (None, None),
                    };
                    persisted.push(EgressRouteMeta {
                        name: name.clone(),
                        hosts: patterns.clone(),
                        action: EgressRouteAction::Proxy,
                        proxy: Some(proxy.clone()),
                        auth: meta_auth,
                    });
                    routes.push(CompiledRoute {
                        name,
                        patterns,
                        target: CompiledTarget::Proxy {
                            proxy,
                            auth: compiled_auth,
                        },
                    });
                }
            }
        }
        Ok((Self { routes }, persisted))
    }

    /// Reconstructs a runtime [`RouteTable`] from persisted metadata (without passwords in memory).
    ///
    /// Routes with `password_required: true` fail closed until credentials are re-supplied.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if persisted metadata is malformed.
    pub fn from_persisted(metas: &[EgressRouteMeta]) -> Result<Self> {
        if metas.len() > MAX_EGRESS_ROUTES {
            return Err(Error::InvalidInput(format!(
                "at most {MAX_EGRESS_ROUTES} egress routes are allowed"
            )));
        }
        let mut total_patterns = 0usize;
        let mut routes = Vec::with_capacity(metas.len());
        for meta in metas {
            let name = validate_route_name(meta.name.as_deref())?;
            if meta.hosts.is_empty() {
                return Err(Error::InvalidInput(
                    "egress route must include at least one host pattern".into(),
                ));
            }
            total_patterns = total_patterns.saturating_add(meta.hosts.len());
            if total_patterns > MAX_EGRESS_ROUTE_PATTERNS {
                return Err(Error::InvalidInput(format!(
                    "at most {MAX_EGRESS_ROUTE_PATTERNS} total route host patterns are allowed"
                )));
            }
            match meta.action {
                EgressRouteAction::Direct => {
                    routes.push(CompiledRoute {
                        name,
                        patterns: meta.hosts.clone(),
                        target: CompiledTarget::Direct,
                    });
                }
                EgressRouteAction::Proxy => {
                    let proxy = meta.proxy.clone().ok_or_else(|| {
                        Error::InvalidInput("proxy egress route requires a proxy URL".into())
                    })?;
                    let auth = meta.auth.as_ref().map(|a| CompiledAuth {
                        scheme: a.scheme,
                        username: a.username.clone(),
                        password_required: a.password_required,
                        secret: None,
                        fingerprint: CompiledAuth::fingerprint_for(a.scheme, &a.username, None),
                    });
                    routes.push(CompiledRoute {
                        name,
                        patterns: meta.hosts.clone(),
                        target: CompiledTarget::Proxy { proxy, auth },
                    });
                }
            }
        }
        Ok(Self { routes })
    }

    /// Returns a copy of this route table with all in-memory passwords stripped (for forks).
    #[must_use]
    pub fn without_secrets(&self) -> Self {
        let routes = self
            .routes
            .iter()
            .map(|route| CompiledRoute {
                name: route.name.clone(),
                patterns: route.patterns.clone(),
                target: match &route.target {
                    CompiledTarget::Direct => CompiledTarget::Direct,
                    CompiledTarget::Proxy { proxy, auth } => CompiledTarget::Proxy {
                        proxy: proxy.clone(),
                        auth: auth.as_ref().map(|a| CompiledAuth {
                            scheme: a.scheme,
                            username: a.username.clone(),
                            password_required: a.password_required,
                            secret: None,
                            fingerprint: CompiledAuth::fingerprint_for(a.scheme, &a.username, None),
                        }),
                    },
                },
            })
            .collect();
        Self { routes }
    }

    /// Validates that every proxy route in this table is permitted by `policy`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if any proxy or host pattern is disallowed by `policy`.
    pub fn validate_against(&self, policy: &ProxyPolicy) -> Result<()> {
        for route in &self.routes {
            if let CompiledTarget::Proxy { proxy, .. } = &route.target {
                policy.check_route(proxy, &route.patterns)?;
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Returns `Some(Loaded)` / `Some(Missing)` when any route requires a password, or `None` otherwise.
    #[must_use]
    pub fn credentials_status(&self) -> Option<RouteCredentialsStatus> {
        let mut any_required = false;
        let mut any_missing = false;
        for route in &self.routes {
            if let CompiledTarget::Proxy {
                auth: Some(auth), ..
            } = &route.target
                && auth.password_required
            {
                any_required = true;
                if auth.secret.is_none() {
                    any_missing = true;
                }
            }
        }
        if !any_required {
            None
        } else if any_missing {
            Some(RouteCredentialsStatus::Missing)
        } else {
            Some(RouteCredentialsStatus::Loaded)
        }
    }

    /// Returns true if any route currently holds a password in memory.
    #[must_use]
    pub fn has_loaded_secrets(&self) -> bool {
        self.routes.iter().any(|route| {
            matches!(
                &route.target,
                CompiledTarget::Proxy {
                    auth: Some(CompiledAuth {
                        secret: Some(_),
                        ..
                    }),
                    ..
                }
            )
        })
    }

    /// Returns true if any route uses a catch-all `*` pattern.
    #[must_use]
    pub fn has_wildcard(&self) -> bool {
        self.routes
            .iter()
            .any(|route| route.patterns.iter().any(RoutePattern::is_any))
    }

    /// Returns the number of distinct proxies referenced by this route table.
    #[must_use]
    pub fn proxy_count(&self) -> usize {
        let unique: BTreeSet<&ProxyEndpoint> = self
            .routes
            .iter()
            .filter_map(|route| match &route.target {
                CompiledTarget::Proxy { proxy, .. } => Some(proxy),
                CompiledTarget::Direct => None,
            })
            .collect();
        unique.len()
    }

    /// Resolves the first matching route for `host`.
    #[must_use]
    pub(crate) fn resolve(&self, host: &str) -> RouteMatch<'_> {
        let normalized = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if is_hard_blocked(normalized.as_bytes()) {
            return RouteMatch::Unrouted;
        }
        for route in &self.routes {
            if route
                .patterns
                .iter()
                .any(|pattern| pattern.matches(&normalized))
            {
                return match &route.target {
                    CompiledTarget::Direct => RouteMatch::Direct {
                        route_name: route.name.as_deref(),
                    },
                    CompiledTarget::Proxy { proxy, auth } => RouteMatch::Proxy {
                        route_name: route.name.as_deref(),
                        proxy,
                        auth: auth.as_ref(),
                    },
                };
            }
        }
        RouteMatch::Unrouted
    }

    pub(crate) fn active_auth_keys(&self) -> BTreeSet<(ProxyEndpoint, [u8; 32])> {
        self.routes
            .iter()
            .filter_map(|route| match &route.target {
                CompiledTarget::Proxy { proxy, auth } => {
                    let fp = auth.as_ref().map_or([0u8; 32], |entry| entry.fingerprint);
                    Some((proxy.clone(), fp))
                }
                CompiledTarget::Direct => None,
            })
            .collect()
    }
}

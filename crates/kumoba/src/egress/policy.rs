use super::{MAX_ENDPOINTS, address, name, network};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::CString,
    net::{IpAddr, SocketAddr},
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "EndpointData")]
pub struct EgressEndpoint {
    pub(super) host: String,
    pub(super) port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointData {
    host: String,
    port: u16,
}

impl TryFrom<EndpointData> for EgressEndpoint {
    type Error = Error;
    fn try_from(value: EndpointData) -> Result<Self> {
        Self::new(value.host, value.port)
    }
}

impl EgressEndpoint {
    pub(crate) fn host(&self) -> &str {
        &self.host
    }
    pub(crate) fn port(&self) -> u16 {
        self.port
    }
    /// Constructs a validated DNS hostname and nonzero port egress endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if `port` is zero or `host` is not a valid ASCII DNS hostname.
    pub fn new(host: impl Into<String>, port: u16) -> Result<Self> {
        let host = host.into();
        let host = host.strip_suffix('.').unwrap_or(&host).to_ascii_lowercase();
        if port == 0
            || !name::hostname(host.as_bytes())
            || host.parse::<IpAddr>().is_ok()
            || numeric_host(&host)
        {
            return Err(Error::InvalidInput(
                "egress requires an ASCII DNS hostname and a nonzero port".into(),
            ));
        }
        Ok(Self { host, port })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Name(EgressEndpoint),
    Address(SocketAddr),
}

impl Target {
    pub(crate) fn host(&self) -> String {
        match self {
            Self::Name(endpoint) => endpoint.host.clone(),
            Self::Address(address) => address.ip().to_string(),
        }
    }
    pub(crate) fn port(&self) -> u16 {
        match self {
            Self::Name(endpoint) => endpoint.port,
            Self::Address(address) => address.port(),
        }
    }
}

pub(crate) fn canonical_ip(ip: IpAddr) -> IpAddr {
    address::canonical(ip.into()).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct IpNetwork {
    pub(super) address: IpAddr,
    pub(super) prefix: u8,
}

impl IpNetwork {
    pub(crate) fn new(address: IpAddr, prefix: u8) -> Result<Self> {
        match network::exact(address.into(), prefix) {
            Ok((address, prefix)) => Ok(Self {
                address: address.into(),
                prefix,
            }),
            Err(network::Malformed::TooLong { limit }) => Err(Error::InvalidInput(format!(
                "an IPv{} prefix length is at most {limit}",
                if limit == 32 { 4 } else { 6 }
            ))),
            Err(network::Malformed::HostBits { address, prefix }) => {
                Err(Error::InvalidInput(format!(
                    "{}/{prefix} has bits set past its prefix length",
                    IpAddr::from(address)
                )))
            }
        }
    }

    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        network::contains(self.address.into(), self.prefix, ip.into())
    }
}

impl std::fmt::Display for IpNetwork {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}/{}", self.address, self.prefix)
    }
}

impl std::str::FromStr for IpNetwork {
    type Err = Error;
    fn from_str(text: &str) -> Result<Self> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().map_err(|_| {
            Error::InvalidInput(format!("{address:?} is not an IPv4 or IPv6 address"))
        })?;
        let prefix = match prefix {
            None => match address {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            },
            Some(prefix)
                if !prefix.is_empty()
                    && prefix.len() <= 3
                    && prefix.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                prefix
                    .parse()
                    .map_err(|_| Error::InvalidInput("invalid prefix length".into()))?
            }
            Some(_) => return Err(Error::InvalidInput("invalid prefix length".into())),
        };
        Self::new(address, prefix)
    }
}

impl Serialize for IpNetwork {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for IpNetwork {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "AddressRuleData")]
pub(crate) struct AddressRule {
    network: IpNetwork,
    pub(super) port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddressRuleData {
    network: IpNetwork,
    pub(super) port: u16,
}

impl TryFrom<AddressRuleData> for AddressRule {
    type Error = Error;
    fn try_from(value: AddressRuleData) -> Result<Self> {
        if value.port == 0 {
            return Err(Error::InvalidInput("egress requires a nonzero port".into()));
        }
        Ok(Self {
            network: value.network,
            port: value.port,
        })
    }
}

enum Entry {
    Name(String),
    Domain(String),
    Network(IpNetwork),
}

fn entry_port(text: &str) -> Result<u16> {
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse::<u16>().ok())
        .flatten()
        .filter(|port| *port != 0)
        .ok_or_else(|| Error::InvalidInput("a port is a number from 1 to 65535".into()))
}

fn parse_entry(entry: &str) -> Result<(Entry, Option<u16>)> {
    if let Some(rest) = entry.strip_prefix('[') {
        let (inside, after) = rest
            .split_once(']')
            .ok_or_else(|| Error::InvalidInput("a [ has no matching ]".into()))?;
        let port = match after {
            "" => None,
            after => Some(entry_port(after.strip_prefix(':').ok_or_else(|| {
                Error::InvalidInput("write a port after ] as :port".into())
            })?)?),
        };
        if !inside.contains(':') {
            return Err(Error::InvalidInput(
                "brackets hold IPv6 addresses only".into(),
            ));
        }
        return Ok((Entry::Network(inside.parse()?), port));
    }
    if entry.matches(':').count() > 1 {
        return Err(Error::InvalidInput(IPV6_BRACKETS.into()));
    }
    let (host, port) = match entry.split_once(':') {
        Some((host, port)) => (host, Some(entry_port(port)?)),
        None => (entry, None),
    };
    if host.contains('/') || host.parse::<IpAddr>().is_ok() {
        return Ok((Entry::Network(host.parse()?), port));
    }
    let name = |host: &str| {
        EgressEndpoint::new(host, 443)
            .map(|endpoint| endpoint.host)
            .map_err(|_| Error::InvalidInput("not a host name, address or range".into()))
    };
    Ok(match host.strip_prefix("*.") {
        Some(domain) => (Entry::Domain(name(domain)?), port),
        None => (Entry::Name(name(host)?), port),
    })
}

const IPV6_BRACKETS: &str = "write an IPv6 address or range in brackets, like [2600:1f18:abcd::10]:5432 or [2600:1f18:abcd::/56]";

fn numeric_host(host: &str) -> bool {
    let Ok(name) = CString::new(host) else {
        return true;
    };
    // SAFETY: `libc::addrinfo` is a plain C struct for which all-zeroes is a valid representation.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_flags = libc::AI_NUMERICHOST;
    hints.ai_family = libc::AF_UNSPEC;
    let mut addresses = std::ptr::null_mut();
    // SAFETY: `name` is a valid NUL-terminated C string, `hints` is initialized, and `addresses` is writable.
    let code = unsafe {
        libc::getaddrinfo(
            name.as_ptr(),
            std::ptr::null(),
            &raw const hints,
            &raw mut addresses,
        )
    };
    if code == 0 {
        // SAFETY: `addresses` was returned by a successful `getaddrinfo` call and is freed once here.
        unsafe { libc::freeaddrinfo(addresses) };
    }
    code == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PolicyData")]
pub struct HttpConnectPolicy {
    pub(super) endpoints: Vec<EgressEndpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    domain_endpoints: Vec<EgressEndpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    addresses: Vec<AddressRule>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    public_web: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyData {
    endpoints: Vec<EgressEndpoint>,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default)]
    domain_endpoints: Vec<EgressEndpoint>,
    #[serde(default)]
    addresses: Vec<AddressRule>,
    #[serde(default)]
    public_web: bool,
}

impl TryFrom<PolicyData> for HttpConnectPolicy {
    type Error = Error;
    fn try_from(value: PolicyData) -> Result<Self> {
        if value.public_web {
            if !value.endpoints.is_empty()
                || !value.domains.is_empty()
                || !value.domain_endpoints.is_empty()
                || !value.addresses.is_empty()
            {
                return Err(Error::InvalidInput(
                    "public-web policy cannot contain endpoint grants".into(),
                ));
            }
            Ok(Self::public_web())
        } else {
            Self::build(
                value.endpoints,
                value.domains,
                value.domain_endpoints,
                value.addresses,
            )
        }
    }
}

fn capped<T: Ord>(items: impl IntoIterator<Item = T>, what: &str) -> Result<Vec<T>> {
    let mut unique = BTreeSet::new();
    for (index, item) in items.into_iter().enumerate() {
        if index >= MAX_ENDPOINTS {
            return Err(Error::InvalidInput(format!(
                "egress allows at most 128 {what} entries"
            )));
        }
        unique.insert(item);
    }
    Ok(unique.into_iter().collect())
}

impl HttpConnectPolicy {
    /// Constructs a policy permitting only the specified endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the policy is empty or exceeds the entry cap.
    pub fn new(endpoints: impl IntoIterator<Item = EgressEndpoint>) -> Result<Self> {
        Self::with_domains(endpoints, Vec::new())
    }

    /// Constructs a policy permitting the specified endpoints and subdomains.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if any domain is invalid, the policy is empty, or entries
    /// exceed the entry cap.
    pub fn with_domains(
        endpoints: impl IntoIterator<Item = EgressEndpoint>,
        domains: impl IntoIterator<Item = String>,
    ) -> Result<Self> {
        Self::build(endpoints, domains, Vec::new(), Vec::new())
    }

    /// Parses a list of allowlist entries (hosts, subdomains, IP/CIDR rules, and optional ports).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if any entry is malformed, the list is empty, or entries
    /// exceed the entry cap.
    pub fn allowlist<S: AsRef<str>>(entries: impl IntoIterator<Item = S>) -> Result<Self> {
        let mut endpoints = Vec::new();
        let mut domains = Vec::new();
        let mut domain_endpoints = Vec::new();
        let mut addresses = Vec::new();
        for entry in entries {
            let entry = entry.as_ref();
            let (rule, port) = parse_entry(entry).map_err(|error| {
                let shown: String = entry.chars().take(100).collect();
                Error::InvalidInput(format!("allowlist entry {shown:?}: {}", reason(error)))
            })?;
            match rule {
                Entry::Domain(domain) if port.is_none() => domains.push(domain),
                Entry::Domain(domain) => {
                    if let Some(port) = port {
                        domain_endpoints.push(EgressEndpoint { host: domain, port });
                    }
                }
                Entry::Name(host) => {
                    let ports: &[u16] = match port {
                        Some(ref port) => std::slice::from_ref(port),
                        None => &[80, 443],
                    };
                    endpoints.extend(ports.iter().map(|&port| EgressEndpoint {
                        host: host.clone(),
                        port,
                    }));
                }
                Entry::Network(network) => {
                    let ports: &[u16] = match port {
                        Some(ref port) => std::slice::from_ref(port),
                        None => &[80, 443],
                    };
                    addresses.extend(ports.iter().map(|&port| AddressRule { network, port }));
                }
            }
        }
        Self::build(endpoints, domains, domain_endpoints, addresses)
    }

    fn build(
        endpoints: impl IntoIterator<Item = EgressEndpoint>,
        domains: impl IntoIterator<Item = String>,
        domain_endpoints: impl IntoIterator<Item = EgressEndpoint>,
        addresses: impl IntoIterator<Item = AddressRule>,
    ) -> Result<Self> {
        let endpoints = capped(endpoints, "endpoint")?;
        let domains = capped(domains, "domain")?
            .into_iter()
            .map(|domain| EgressEndpoint::new(domain, 443).map(|endpoint| endpoint.host))
            .collect::<Result<BTreeSet<_>>>()?
            .into_iter()
            .collect::<Vec<_>>();
        let domain_endpoints = capped(domain_endpoints, "domain")?;
        let addresses = capped(addresses, "address")?;
        if endpoints.is_empty()
            && domains.is_empty()
            && domain_endpoints.is_empty()
            && addresses.is_empty()
        {
            return Err(Error::InvalidInput(
                "egress endpoint policy is empty".into(),
            ));
        }
        Ok(Self {
            endpoints,
            domains,
            domain_endpoints,
            addresses,
            public_web: false,
        })
    }

    #[must_use]
    pub fn public_web() -> Self {
        Self {
            endpoints: Vec::new(),
            domains: Vec::new(),
            domain_endpoints: Vec::new(),
            addresses: Vec::new(),
            public_web: true,
        }
    }
    pub(crate) fn is_public_web(&self) -> bool {
        self.public_web
    }
    pub(crate) fn endpoints(&self) -> &[EgressEndpoint] {
        &self.endpoints
    }

    #[must_use]
    pub fn allows_any_of(&self, scope: &Self) -> bool {
        scope
            .endpoints()
            .iter()
            .any(|endpoint| self.allows(endpoint))
    }

    pub(crate) fn allows(&self, endpoint: &EgressEndpoint) -> bool {
        if self.public_web {
            return matches!(endpoint.port, 80 | 443);
        }
        self.endpoints.binary_search(endpoint).is_ok()
            || (matches!(endpoint.port, 80 | 443)
                && self
                    .domains
                    .iter()
                    .any(|domain| name::below(domain.as_bytes(), endpoint.host.as_bytes())))
            || self.domain_endpoints.iter().any(|domain| {
                domain.port == endpoint.port
                    && name::below(domain.host.as_bytes(), endpoint.host.as_bytes())
            })
    }

    pub(crate) fn allows_address(&self, address: SocketAddr) -> bool {
        !self.public_web
            && self
                .addresses
                .iter()
                .any(|rule| rule.port == address.port() && rule.network.contains(address.ip()))
    }

    pub(crate) fn allows_target(&self, target: &Target) -> bool {
        match target {
            Target::Name(endpoint) => {
                self.allows(endpoint) && !(self.public_web && endpoint.port != 443)
            }
            Target::Address(address) => self.allows_address(*address),
        }
    }
}

fn reason(error: Error) -> String {
    match error {
        Error::InvalidInput(reason) => reason,
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivatePorts {
    Web,
    One(u16),
    Any,
}

impl PrivatePorts {
    fn allows(self, port: u16) -> bool {
        match self {
            Self::Web => matches!(port, 80 | 443),
            Self::One(allowed) => allowed == port,
            Self::Any => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivateAllow {
    Host {
        pattern: String,
        ports: PrivatePorts,
    },
    Cidr {
        network: IpAddr,
        prefix: u8,
        ports: PrivatePorts,
    },
}

fn private_ports(text: &str) -> Result<PrivatePorts> {
    if text == "*" {
        Ok(PrivatePorts::Any)
    } else {
        entry_port(text).map(PrivatePorts::One)
    }
}

pub(super) fn parse_private_allow(item: &str) -> Result<PrivateAllow> {
    let invalid =
        || Error::InvalidInput(format!("invalid KUMOBAD_ALLOW_PRIVATE_HOSTS entry {item}"));
    let (target, ports) = if let Some(rest) = item.strip_prefix('[') {
        let (inside, after) = rest.split_once(']').ok_or_else(invalid)?;
        if !inside.contains(':') {
            return Err(invalid());
        }
        let ports = match after {
            "" => PrivatePorts::Web,
            after => private_ports(after.strip_prefix(':').ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
        };
        (inside, ports)
    } else if item.matches(':').count() > 1 {
        return Err(Error::InvalidInput(format!(
            "invalid KUMOBAD_ALLOW_PRIVATE_HOSTS entry {item}: {IPV6_BRACKETS}"
        )));
    } else {
        match item.split_once(':') {
            Some((target, port)) => (target, private_ports(port).map_err(|_| invalid())?),
            None => (item, PrivatePorts::Web),
        }
    };
    if target.contains('/') || target.parse::<IpAddr>().is_ok() {
        let (address, prefix) = match target.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (target, None),
        };
        let address: IpAddr = address.parse().map_err(|_| invalid())?;
        let prefix = match prefix {
            None => match address {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            },
            Some(prefix)
                if !prefix.is_empty()
                    && prefix.len() <= 3
                    && prefix.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                prefix.parse().map_err(|_| invalid())?
            }
            Some(_) => return Err(invalid()),
        };
        let (network, _, prefix) =
            network::masked(address.into(), prefix).map_err(|_| invalid())?;
        return Ok(PrivateAllow::Cidr {
            network: network.into(),
            prefix,
            ports,
        });
    }
    EgressEndpoint::new(target, 443).map_err(|_| invalid())?;
    Ok(PrivateAllow::Host {
        pattern: target.to_ascii_lowercase(),
        ports,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamProxy {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) authorization: Option<String>,
    pub(super) by_name: bool,
}

impl UpstreamProxy {
    /// Parses an `http://` upstream proxy URL.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the URL scheme, host, or port is invalid.
    pub fn parse(url: &str) -> Result<Self> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| Error::InvalidInput("upstream proxy must be an http:// URL".into()))?;
        let rest = rest.trim_end_matches('/');
        let (credentials, authority) = match rest.rsplit_once('@') {
            Some((credentials, authority)) => (Some(credentials), authority),
            None => (None, rest),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (
                host,
                port.parse::<u16>()
                    .map_err(|_| Error::InvalidInput("invalid upstream proxy port".into()))?,
            ),
            None => (authority, 3128),
        };
        if host.is_empty() || host.contains(['/', '?', '#']) {
            return Err(Error::InvalidInput("invalid upstream proxy host".into()));
        }
        let authorization = credentials.map(|credentials| {
            use base64::Engine;
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(credentials)
            )
        });
        Ok(Self {
            host: host.to_string(),
            port,
            authorization,
            by_name: false,
        })
    }

    /// Host-name CONNECT is refused for host targets because the proxy could
    /// resolve a different address from the one checked locally.
    #[must_use]
    #[deprecated(note = "hostname CONNECT is unsafe; use the default checked-address mode")]
    pub fn connect_by_name(mut self, by_name: bool) -> Self {
        self.by_name = by_name;
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct EgressConfig {
    pub private_allow: Vec<PrivateAllow>,
    pub upstream_proxy: Option<UpstreamProxy>,
    pub no_proxy: Vec<String>,
    pub proxy_policy: super::ProxyPolicyHandle,
}

impl PartialEq for EgressConfig {
    fn eq(&self, other: &Self) -> bool {
        self.private_allow == other.private_allow
            && self.upstream_proxy == other.upstream_proxy
            && self.no_proxy == other.no_proxy
    }
}

impl Eq for EgressConfig {}

pub(super) fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim_start_matches('.');
    let pattern = pattern
        .strip_suffix('.')
        .unwrap_or(pattern)
        .to_ascii_lowercase();
    !pattern.is_empty()
        && name::at_or_below(pattern.as_bytes(), host.to_ascii_lowercase().as_bytes())
}

impl EgressConfig {
    /// Parses egress private-allow rules, an optional upstream proxy URL, and no-proxy hosts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if any private-allow rule or upstream proxy URL is invalid.
    pub fn parse(
        private_allow: &str,
        upstream_proxy: Option<&str>,
        no_proxy: &str,
    ) -> Result<Self> {
        Ok(Self {
            private_allow: private_allow
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(parse_private_allow)
                .collect::<Result<_>>()?,
            upstream_proxy: upstream_proxy
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(UpstreamProxy::parse)
                .transpose()?,
            no_proxy: no_proxy
                .split(',')
                .map(str::trim)
                .map(|item| item.trim_start_matches('.').to_ascii_lowercase())
                .filter(|item| !item.is_empty())
                .collect(),
            proxy_policy: super::ProxyPolicyHandle::default(),
        })
    }

    pub(super) fn proxy_for(&self, host: &str) -> Option<&UpstreamProxy> {
        let proxy = self.upstream_proxy.as_ref()?;
        let bypass = self
            .no_proxy
            .iter()
            .any(|pattern| host_matches(pattern, host))
            || self.private_allow.iter().any(|allow| match allow {
                PrivateAllow::Host { pattern, .. } => host_matches(pattern, host),
                PrivateAllow::Cidr { .. } => false,
            });
        (!bypass).then_some(proxy)
    }

    pub(super) fn proxy_for_address(&self, ip: IpAddr) -> Option<&UpstreamProxy> {
        let proxy = self.upstream_proxy.as_ref()?;
        let bypass = self.no_proxy.iter().any(|item| {
            item.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|listed| canonical_ip(listed) == ip)
        });
        (!bypass).then_some(proxy)
    }

    pub(crate) fn private_allowed(&self, host: Option<&str>, ip: IpAddr, port: u16) -> bool {
        self.private_allow.iter().any(|allow| match allow {
            PrivateAllow::Host { pattern, ports } => {
                ports.allows(port) && host.is_some_and(|host| host_matches(pattern, host))
            }
            PrivateAllow::Cidr {
                network,
                prefix,
                ports,
            } => {
                ports.allows(port)
                    && IpNetwork {
                        address: *network,
                        prefix: *prefix,
                    }
                    .contains(ip)
            }
        })
    }
}

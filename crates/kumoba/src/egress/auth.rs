use super::route::{CompiledAuth, ProxyEndpoint, RouteAuthScheme};
use base64::Engine as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{sync::watch, time::timeout};

/// Structured failure reason recorded on access log entries for routed proxy failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessReason {
    ProxyNotAllowed,
    ProxyCredentialsMissing,
    ProxyAuthRejected,
    ProxyAuthRequired,
    ProxyAuthUnsupportedScheme,
    ProxyRefused,
    ProxyUnreachable,
    ProxyConnectTimeout,
    ProxyTlsFailed,
    ProxyTunnelTimeout,
    ProxyClosed,
    ProxyBadResponse,
    ProxyUpstreamFailed,
    ProxyUpstreamTimeout,
    ProxyRejected,
    ProxyTunnelReset,
}

impl AccessReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProxyNotAllowed => "proxy_not_allowed",
            Self::ProxyCredentialsMissing => "proxy_credentials_missing",
            Self::ProxyAuthRejected => "proxy_auth_rejected",
            Self::ProxyAuthRequired => "proxy_auth_required",
            Self::ProxyAuthUnsupportedScheme => "proxy_auth_unsupported_scheme",
            Self::ProxyRefused => "proxy_refused",
            Self::ProxyUnreachable => "proxy_unreachable",
            Self::ProxyConnectTimeout => "proxy_connect_timeout",
            Self::ProxyTlsFailed => "proxy_tls_failed",
            Self::ProxyTunnelTimeout => "proxy_tunnel_timeout",
            Self::ProxyClosed => "proxy_closed",
            Self::ProxyBadResponse => "proxy_bad_response",
            Self::ProxyUpstreamFailed => "proxy_upstream_failed",
            Self::ProxyUpstreamTimeout => "proxy_upstream_timeout",
            Self::ProxyRejected => "proxy_rejected",
            Self::ProxyTunnelReset => "proxy_tunnel_reset",
        }
    }
}

impl fmt::Display for AccessReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured I/O-level error carrying an [`AccessReason`] and optional route label.
#[derive(Debug)]
pub(crate) struct ProxyError {
    pub(crate) reason: AccessReason,
    pub(crate) message: String,
}

impl ProxyError {
    pub(crate) fn new(
        reason: AccessReason,
        _kind: io::ErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason, self.message)
    }
}

impl std::error::Error for ProxyError {}

/// Parses one or more `Proxy-Authenticate` header values into lowercased scheme names.
///
/// Handles comma-separated challenges and quoted parameters (`Basic realm="a, b", NTLM`).
pub(crate) fn parse_proxy_authenticate<'a>(
    headers: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut schemes = Vec::new();
    for raw in headers {
        let mut in_quotes = false;
        let mut escaped = false;
        let mut segment_start = 0usize;
        let mut segments = Vec::new();
        for (index, ch) in raw.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if in_quotes {
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_quotes = false;
                }
                continue;
            }
            match ch {
                '"' => in_quotes = true,
                ',' => {
                    segments.push(&raw[segment_start..index]);
                    segment_start = index + 1;
                }
                _ => {}
            }
        }
        segments.push(&raw[segment_start..]);
        for segment in segments {
            let trimmed = segment.trim();
            if trimmed.is_empty() {
                continue;
            }
            // A parameter continuation (e.g. `charset="UTF-8"` or `stale=true`) has `=` in its first token.
            let first = trimmed.split_ascii_whitespace().next().unwrap_or("");
            if first.is_empty() || first.contains('=') {
                continue;
            }
            let scheme = first.to_ascii_lowercase();
            if !schemes.contains(&scheme) {
                schemes.push(scheme);
            }
        }
    }
    schemes
}

/// Extensible proxy authenticator (currently Basic; structured for multi-round schemes later).
pub(crate) struct ProxyAuthenticator<'a> {
    auth: Option<&'a CompiledAuth>,
}

impl<'a> ProxyAuthenticator<'a> {
    pub(crate) fn new(auth: Option<&'a CompiledAuth>) -> Self {
        Self { auth }
    }

    /// Returns the initial `Proxy-Authorization` header value, if credentials are configured.
    ///
    /// Returns `Err(ProxyCredentialsMissing)` when a password is required but not loaded in memory.
    pub(crate) fn initial_header(&self) -> Result<Option<String>, ProxyError> {
        let Some(auth) = self.auth else {
            return Ok(None);
        };
        match auth.scheme {
            RouteAuthScheme::Basic => {
                let Some(pair) = auth.basic_credentials() else {
                    return Err(ProxyError::new(
                        AccessReason::ProxyCredentialsMissing,
                        io::ErrorKind::PermissionDenied,
                        "proxy route credentials are not loaded in memory",
                    ));
                };
                let encoded = base64::engine::general_purpose::STANDARD.encode(pair.as_bytes());
                Ok(Some(format!("Basic {encoded}")))
            }
        }
    }

    /// Classifies a `407 Proxy Authentication Required` response using its `Proxy-Authenticate` headers.
    pub(crate) fn classify_407<'h>(
        &self,
        authenticate_headers: impl IntoIterator<Item = &'h str>,
    ) -> ProxyError {
        let offered = parse_proxy_authenticate(authenticate_headers);
        let offers_basic = offered.iter().any(|scheme| scheme == "basic");
        if !offered.is_empty() && !offers_basic {
            return ProxyError::new(
                AccessReason::ProxyAuthUnsupportedScheme,
                io::ErrorKind::PermissionDenied,
                format!(
                    "proxy requires unsupported authentication scheme ({})",
                    offered.join(", ")
                ),
            );
        }
        if self.auth.is_none() {
            return ProxyError::new(
                AccessReason::ProxyAuthRequired,
                io::ErrorKind::PermissionDenied,
                "proxy requires authentication and route has no credentials",
            );
        }
        ProxyError::new(
            AccessReason::ProxyAuthRejected,
            io::ErrorKind::PermissionDenied,
            "proxy rejected route credentials",
        )
    }
}

pub(crate) type AuthKey = (ProxyEndpoint, [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    Probing,
    Verified,
    Tripped(AccessReason),
}

struct Slot {
    tx: watch::Sender<SlotState>,
}

/// Per-sandbox single-flight auth probe and failure latch.
///
/// Ensures at most one authentication probe is sent for an unverified `(proxy, credential)` pair
/// even under concurrent connections, and immediately latches `407` failures so subsequent
/// connections fail locally without repeating rejected logins.
#[derive(Clone, Default)]
pub(crate) struct AuthLatch {
    slots: Arc<Mutex<BTreeMap<AuthKey, Arc<Slot>>>>,
}

pub(crate) enum LatchPermit {
    Verified,
    Prober(ProbeGuard),
}

impl LatchPermit {
    pub(crate) fn verify(self) {
        if let Self::Prober(mut guard) = self {
            guard.finish(SlotState::Verified);
        }
    }

    pub(crate) fn trip(self, reason: AccessReason) {
        if let Self::Prober(mut guard) = self {
            guard.finish(SlotState::Tripped(reason));
        }
    }
}

pub(crate) struct ProbeGuard {
    latch: AuthLatch,
    key: AuthKey,
    slot: Arc<Slot>,
    settled: bool,
}

impl ProbeGuard {
    fn finish(&mut self, state: SlotState) {
        if !self.settled {
            self.settled = true;
            self.slot.tx.send_replace(state);
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if !self.settled {
            // Transient network/timeout error (not a 407): remove the probing slot so a future
            // connection can retry, and wake any waiters by removing & dropping the sender.
            let mut slots = self
                .latch
                .slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if slots
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
            {
                slots.remove(&self.key);
            }
        }
    }
}

impl AuthLatch {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Acquires permission to dial `key`, serializing concurrent callers while the first
    /// connection verifies credentials.
    pub(crate) async fn acquire(
        &self,
        key: AuthKey,
        wait_timeout: Duration,
    ) -> Result<LatchPermit, ProxyError> {
        loop {
            let mut rx = {
                let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(slot) = slots.get(&key) {
                    let current = *slot.tx.borrow();
                    match current {
                        SlotState::Verified => return Ok(LatchPermit::Verified),
                        SlotState::Tripped(reason) => {
                            return Err(ProxyError::new(
                                reason,
                                io::ErrorKind::PermissionDenied,
                                "proxy authentication failed on an earlier connection for this route",
                            ));
                        }
                        SlotState::Probing => slot.tx.subscribe(),
                    }
                } else {
                    let (tx, _) = watch::channel(SlotState::Probing);
                    let slot = Arc::new(Slot { tx });
                    slots.insert(key.clone(), Arc::clone(&slot));
                    return Ok(LatchPermit::Prober(ProbeGuard {
                        latch: self.clone(),
                        key,
                        slot,
                        settled: false,
                    }));
                }
            };
            match timeout(wait_timeout, rx.changed()).await {
                Ok(Ok(())) => {
                    let state = *rx.borrow();
                    match state {
                        SlotState::Verified => return Ok(LatchPermit::Verified),
                        SlotState::Tripped(reason) => {
                            return Err(ProxyError::new(
                                reason,
                                io::ErrorKind::PermissionDenied,
                                "proxy authentication failed on an earlier connection for this route",
                            ));
                        }
                        SlotState::Probing => {}
                    }
                }
                Ok(Err(_)) => {
                    // Prober dropped on transient error; loop to elect a new prober.
                }
                Err(_) => {
                    return Err(ProxyError::new(
                        AccessReason::ProxyTunnelTimeout,
                        io::ErrorKind::TimedOut,
                        "timed out waiting for initial proxy authentication check",
                    ));
                }
            }
        }
    }

    /// Drops latch state for credentials no longer present in the sandbox's active route table.
    pub(crate) fn retain_keys(&self, active: &BTreeSet<AuthKey>) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.retain(|key, _| active.contains(key));
    }
}

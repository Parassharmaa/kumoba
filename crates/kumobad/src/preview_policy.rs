use vstd::prelude::*;

pub const PREVIEW_TOKEN_HEADER: &str = "x-kumoba-preview-token";
#[cfg(test)]
pub const FORWARDED_AUTHORIZATION_HEADER: &str = "x-kumoba-forwarded-authorization";
pub const BOOTSTRAP_COOKIE_NAME: &str = "kumoba_preview";
pub const BOOTSTRAP_SECURE_COOKIE_NAME: &str = "__Host-kumoba_preview";
pub const BOOTSTRAP_PATH: &str = "/_kumoba/auth";
pub const BOOTSTRAP_QUERY_TOKEN: &str = "_kumoba_token";
pub const DEFAULT_PROXY_MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_PROXY_HEAD_TIMEOUT_SECONDS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortProxyRoute<'a> {
    pub sandbox_id: &'a str,
    pub port_raw: &'a str,
    pub guest_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WildcardTarget {
    pub port: u16,
    pub sandbox_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetWildcardTarget {
    pub host_id: String,
    pub port: u16,
    pub sandbox_id: String,
}

verus! {

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    BearerToken,
    PreviewToken,
    BootstrapCookie,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestHeaderDecision {
    Forward,
    Strip,
    PromoteToAuthorization,
}

pub open spec fn lower_byte_spec(b: u8) -> u8 {
    if b'A' <= b && b <= b'Z' {
        (b + 32) as u8
    } else {
        b
    }
}

#[allow(clippy::manual_range_contains)]
pub fn lower_byte(b: u8) -> (r: u8)
    ensures
        r == lower_byte_spec(b),
{
    if b'A' <= b && b <= b'Z' {
        b + 32
    } else {
        b
    }
}

pub open spec fn eq_icase_spec(a: Seq<u8>, b: Seq<u8>) -> bool {
    a.len() == b.len() && forall|i: int|
        0 <= i < a.len() ==> lower_byte_spec(a[i]) == lower_byte_spec(b[i])
}

pub open spec fn starts_with_icase_spec(a: Seq<u8>, prefix: Seq<u8>) -> bool {
    prefix.len() <= a.len() && forall|i: int|
        0 <= i < prefix.len() ==> lower_byte_spec(a[i]) == lower_byte_spec(prefix[i])
}

fn eq_icase(a: &[u8], b: &[u8]) -> (r: bool)
    ensures
        r == eq_icase_spec(a@, b@),
{
    if a.len() != b.len() {
        return false;
    }
    let mut i: usize = 0;
    while i < a.len()
        invariant
            i <= a@.len(),
            a@.len() == b@.len(),
            forall|j: int| 0 <= j < i ==> lower_byte_spec(a@[j]) == lower_byte_spec(b@[j]),
        decreases a@.len() - i,
    {
        if lower_byte(a[i]) != lower_byte(b[i]) {
            return false;
        }
        i += 1;
    }
    true
}

fn starts_with_icase(a: &[u8], prefix: &[u8]) -> (r: bool)
    ensures
        r == starts_with_icase_spec(a@, prefix@),
{
    if a.len() < prefix.len() {
        return false;
    }
    let mut i: usize = 0;
    while i < prefix.len()
        invariant
            i <= prefix@.len(),
            prefix@.len() <= a@.len(),
            forall|j: int| 0 <= j < i ==> lower_byte_spec(a@[j]) == lower_byte_spec(prefix@[j]),
        decreases prefix@.len() - i,
    {
        if lower_byte(a[i]) != lower_byte(prefix[i]) {
            return false;
        }
        i += 1;
    }
    true
}

pub open spec fn is_preview_token_header_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"x-kumoba-preview-token"@)
}

pub open spec fn is_forwarded_auth_header_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"x-kumoba-forwarded-authorization"@)
}

pub open spec fn is_authorization_header_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"authorization"@)
}

pub open spec fn is_host_header_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"host"@)
}

pub open spec fn is_upgrade_header_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"upgrade"@)
}

pub open spec fn is_connection_header_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"connection"@)
}

pub open spec fn is_sec_websocket_header_spec(name: Seq<u8>) -> bool {
    starts_with_icase_spec(name, b"sec-websocket-"@)
}

pub open spec fn is_strict_hop_by_hop_spec(name: Seq<u8>) -> bool {
    eq_icase_spec(name, b"keep-alive"@)
        || eq_icase_spec(name, b"proxy-authenticate"@)
        || eq_icase_spec(name, b"proxy-authorization"@)
        || eq_icase_spec(name, b"proxy-connection"@)
        || eq_icase_spec(name, b"te"@)
        || eq_icase_spec(name, b"trailer"@)
        || eq_icase_spec(name, b"transfer-encoding"@)
}

pub open spec fn is_always_stripped_request_spec(name: Seq<u8>) -> bool {
    is_preview_token_header_spec(name)
        || is_host_header_spec(name)
        || is_connection_header_spec(name)
        || is_strict_hop_by_hop_spec(name)
}

pub open spec fn request_header_decision_spec(
    name: Seq<u8>,
    auth: AuthMode,
    upgrading: bool,
    in_connection_list: bool,
    is_daemon_credential: bool,
) -> RequestHeaderDecision {
    if is_preview_token_header_spec(name) {
        RequestHeaderDecision::Strip
    } else if is_forwarded_auth_header_spec(name) {
        match auth {
            AuthMode::BearerToken => RequestHeaderDecision::PromoteToAuthorization,
            AuthMode::PreviewToken | AuthMode::BootstrapCookie => RequestHeaderDecision::Strip,
        }
    } else if is_host_header_spec(name)
        || is_connection_header_spec(name)
        || is_strict_hop_by_hop_spec(name)
    {
        RequestHeaderDecision::Strip
    } else if is_authorization_header_spec(name) {
        if is_daemon_credential {
            RequestHeaderDecision::Strip
        } else {
            match auth {
                AuthMode::BearerToken => RequestHeaderDecision::Strip,
                AuthMode::PreviewToken | AuthMode::BootstrapCookie => {
                    if in_connection_list {
                        RequestHeaderDecision::Strip
                    } else {
                        RequestHeaderDecision::Forward
                    }
                }
            }
        }
    } else if is_upgrade_header_spec(name) {
        if upgrading {
            RequestHeaderDecision::Forward
        } else {
            RequestHeaderDecision::Strip
        }
    } else if in_connection_list {
        if upgrading && is_sec_websocket_header_spec(name) {
            RequestHeaderDecision::Forward
        } else {
            RequestHeaderDecision::Strip
        }
    } else {
        RequestHeaderDecision::Forward
    }
}

pub fn decide_request_header(
    name: &[u8],
    auth: AuthMode,
    upgrading: bool,
    in_connection_list: bool,
    is_daemon_credential: bool,
) -> (r: RequestHeaderDecision)
    ensures
        r == request_header_decision_spec(
            name@,
            auth,
            upgrading,
            in_connection_list,
            is_daemon_credential,
        ),
        is_preview_token_header_spec(name@) ==> r == RequestHeaderDecision::Strip,
        is_forwarded_auth_header_spec(name@) ==> r != RequestHeaderDecision::Forward,
        (is_authorization_header_spec(name@) && (auth == AuthMode::BearerToken || is_daemon_credential))
            ==> r == RequestHeaderDecision::Strip,
        is_strict_hop_by_hop_spec(name@) ==> r == RequestHeaderDecision::Strip,
        is_connection_header_spec(name@) ==> r == RequestHeaderDecision::Strip,
        is_host_header_spec(name@) ==> r == RequestHeaderDecision::Strip,
{
    if eq_icase(name, b"x-kumoba-preview-token") {
        return RequestHeaderDecision::Strip;
    }
    if eq_icase(name, b"x-kumoba-forwarded-authorization") {
        return match auth {
            AuthMode::BearerToken => RequestHeaderDecision::PromoteToAuthorization,
            AuthMode::PreviewToken | AuthMode::BootstrapCookie => RequestHeaderDecision::Strip,
        };
    }
    if eq_icase(name, b"host")
        || eq_icase(name, b"connection")
        || eq_icase(name, b"keep-alive")
        || eq_icase(name, b"proxy-authenticate")
        || eq_icase(name, b"proxy-authorization")
        || eq_icase(name, b"proxy-connection")
        || eq_icase(name, b"te")
        || eq_icase(name, b"trailer")
        || eq_icase(name, b"transfer-encoding")
    {
        return RequestHeaderDecision::Strip;
    }
    if eq_icase(name, b"authorization") {
        if is_daemon_credential {
            return RequestHeaderDecision::Strip;
        }
        return match auth {
            AuthMode::BearerToken => RequestHeaderDecision::Strip,
            AuthMode::PreviewToken | AuthMode::BootstrapCookie => {
                if in_connection_list {
                    RequestHeaderDecision::Strip
                } else {
                    RequestHeaderDecision::Forward
                }
            }
        };
    }
    if eq_icase(name, b"upgrade") {
        return if upgrading {
            RequestHeaderDecision::Forward
        } else {
            RequestHeaderDecision::Strip
        };
    }
    if in_connection_list {
        return if upgrading && starts_with_icase(name, b"sec-websocket-") {
            RequestHeaderDecision::Forward
        } else {
            RequestHeaderDecision::Strip
        };
    }
    RequestHeaderDecision::Forward
}

pub open spec fn response_header_forwarded_spec(
    name: Seq<u8>,
    status_101: bool,
    in_connection_list: bool,
) -> bool {
    if is_strict_hop_by_hop_spec(name) {
        false
    } else if is_connection_header_spec(name) || is_upgrade_header_spec(name) {
        status_101
    } else if in_connection_list {
        status_101 && is_sec_websocket_header_spec(name)
    } else {
        true
    }
}

pub fn should_forward_response_header(
    name: &[u8],
    status_101: bool,
    in_connection_list: bool,
) -> (r: bool)
    ensures
        r == response_header_forwarded_spec(name@, status_101, in_connection_list),
        is_strict_hop_by_hop_spec(name@) ==> !r,
        (!status_101 && (is_connection_header_spec(name@) || is_upgrade_header_spec(name@)))
            ==> !r,
{
    if eq_icase(name, b"keep-alive")
        || eq_icase(name, b"proxy-authenticate")
        || eq_icase(name, b"proxy-authorization")
        || eq_icase(name, b"proxy-connection")
        || eq_icase(name, b"te")
        || eq_icase(name, b"trailer")
        || eq_icase(name, b"transfer-encoding")
    {
        return false;
    }
    if eq_icase(name, b"connection") || eq_icase(name, b"upgrade") {
        return status_101;
    }
    if in_connection_list {
        return status_101 && starts_with_icase(name, b"sec-websocket-");
    }
    true
}

pub proof fn kumoba_credentials_never_leak_to_guest(
    name: Seq<u8>,
    auth: AuthMode,
    upgrading: bool,
    in_connection_list: bool,
    is_daemon_credential: bool,
)
    ensures
        is_preview_token_header_spec(name) ==> request_header_decision_spec(
            name,
            auth,
            upgrading,
            in_connection_list,
            is_daemon_credential,
        ) == RequestHeaderDecision::Strip,
        is_forwarded_auth_header_spec(name) ==> request_header_decision_spec(
            name,
            auth,
            upgrading,
            in_connection_list,
            is_daemon_credential,
        ) != RequestHeaderDecision::Forward,
        (is_authorization_header_spec(name) && (auth == AuthMode::BearerToken || is_daemon_credential))
            ==> request_header_decision_spec(
                name,
                auth,
                upgrading,
                in_connection_list,
                is_daemon_credential,
            ) == RequestHeaderDecision::Strip,
{
}

pub open spec fn is_lower_alnum_spec(b: u8) -> bool {
    (b'a' <= b && b <= b'z') || (b'0' <= b && b <= b'9')
}

pub open spec fn is_label_char_spec(b: u8) -> bool {
    is_lower_alnum_spec(b) || b == b'-'
}

pub open spec fn is_digit_spec(b: u8) -> bool {
    b'0' <= b && b <= b'9'
}

pub open spec fn is_valid_id_label_spec(s: Seq<u8>) -> bool {
    1 <= s.len() <= 63 && is_lower_alnum_spec(s[0]) && is_lower_alnum_spec(s[s.len() - 1])
        && forall|i: int| 0 <= i < s.len() ==> is_label_char_spec(s[i])
}

pub open spec fn is_canonical_port_digits_spec(s: Seq<u8>) -> bool {
    1 <= s.len() <= 5 && b'1' <= s[0] && s[0] <= b'9' && forall|i: int|
        0 <= i < s.len() ==> is_digit_spec(s[i])
}

pub open spec fn digits_value_spec(s: Seq<u8>) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        digits_value_spec(s.drop_last()) * 10 + (s.last() - b'0') as int
    }
}

pub open spec fn is_valid_port_sandbox_label_spec(label: Seq<u8>, port: u16, dash: int) -> bool {
    &&& 3 <= label.len() <= 63
    &&& 1 <= dash < label.len() - 1
    &&& label[dash] == b'-'
    &&& forall|i: int| 0 <= i < label.len() ==> label[i] != b'.'
    &&& is_canonical_port_digits_spec(label.subrange(0, dash))
    &&& 1 <= port <= 65535
    &&& digits_value_spec(label.subrange(0, dash)) == port as int
    &&& is_valid_id_label_spec(label.subrange(dash + 1, label.len() as int))
}

pub open spec fn wildcard_subdomain_prefix_spec(host: Seq<u8>, domain: Seq<u8>, prefix_len: int) -> bool {
    &&& 0 < prefix_len
    &&& domain.len() > 0
    &&& host.len() == prefix_len + 1 + domain.len()
    &&& host[prefix_len] == b'.'
    &&& host.subrange(prefix_len + 1, host.len() as int) == domain
}

#[allow(clippy::len_zero)]
pub fn strip_wildcard_suffix(host: &[u8], domain: &[u8]) -> (r: Option<usize>)
    ensures
        match r {
            Some(prefix_len) => wildcard_subdomain_prefix_spec(host@, domain@, prefix_len as int),
            None => forall|p: int| !wildcard_subdomain_prefix_spec(host@, domain@, p),
        },
{
    if domain.len() == 0 || host.len() <= domain.len() || host.len() - domain.len() < 2 {
        return None;
    }
    let prefix_len = host.len() - domain.len() - 1;
    if host[prefix_len] != b'.' {
        return None;
    }
    let base = prefix_len + 1;
    let mut i: usize = 0;
    while i < domain.len()
        invariant
            i <= domain@.len(),
            base == prefix_len + 1,
            host@.len() == base + domain@.len(),
            forall|j: int| 0 <= j < i ==> host@[base + j] == domain@[j],
        decreases domain@.len() - i,
    {
        if host[base + i] != domain[i] {
            assert(host@.subrange(base as int, host@.len() as int)[i as int] != domain@[i as int]);
            return None;
        }
        i += 1;
    }
    assert(host@.subrange(base as int, host@.len() as int) =~= domain@);
    Some(prefix_len)
}

pub proof fn wildcard_suffix_rejects_apex_and_lookalike(domain: Seq<u8>, prefix: Seq<u8>)
    requires
        domain.len() > 0,
        prefix.len() > 0,
        prefix.last() != b'.',
    ensures
        forall|p: int| !wildcard_subdomain_prefix_spec(domain, domain, p),
        forall|p: int| !wildcard_subdomain_prefix_spec(prefix + domain, domain, p),
{
    assert forall|p: int| !wildcard_subdomain_prefix_spec(prefix + domain, domain, p) by {
        if wildcard_subdomain_prefix_spec(prefix + domain, domain, p) {
            assert(p == prefix.len() - 1);
            assert((prefix + domain)[p] == prefix.last());
        }
    };
}

#[allow(clippy::len_zero, clippy::manual_range_contains)]
fn is_valid_id_slice(s: &[u8]) -> (r: bool)
    ensures
        r == is_valid_id_label_spec(s@),
{
    if s.len() == 0 || s.len() > 63 {
        return false;
    }
    let first = s[0];
    let last = s[s.len() - 1];
    let first_ok = (b'a' <= first && first <= b'z') || (b'0' <= first && first <= b'9');
    let last_ok = (b'a' <= last && last <= b'z') || (b'0' <= last && last <= b'9');
    if !first_ok || !last_ok {
        return false;
    }
    let mut i: usize = 0;
    while i < s.len()
        invariant
            i <= s@.len(),
            forall|j: int| 0 <= j < i ==> is_label_char_spec(s@[j]),
        decreases s@.len() - i,
    {
        let b = s[i];
        let ok = (b'a' <= b && b <= b'z') || (b'0' <= b && b <= b'9') || b == b'-';
        if !ok {
            return false;
        }
        i += 1;
    }
    true
}

#[allow(
    clippy::manual_range_contains,
    clippy::cast_lossless,
    clippy::cast_possible_truncation
)]
pub fn parse_port_sandbox_label(label: &[u8]) -> (r: Option<(u16, usize)>)
    ensures
        match r {
            Some((port, dash)) => is_valid_port_sandbox_label_spec(label@, port, dash as int),
            None => true,
        },
{
    if label.len() < 3 || label.len() > 63 {
        return None;
    }
    // Find the first '-'. Every byte before it must be a canonical port digit.
    let mut dash: usize = 0;
    while dash < label.len() && label[dash] != b'-'
        invariant
            dash <= label@.len(),
            forall|j: int| 0 <= j < dash ==> label@[j] != b'-',
        decreases label@.len() - dash,
    {
        dash += 1;
    }
    if dash == label.len() || dash == 0 || dash > 5 || dash + 1 >= label.len() {
        return None;
    }
    if label[0] < b'1' || label[0] > b'9' {
        return None;
    }
    let mut port_val: u32 = 0;
    let mut i: usize = 0;
    while i < dash
        invariant
            i <= dash,
            dash <= 5,
            dash < label@.len(),
            b'1' <= label@[0] <= b'9',
            port_val as int == digits_value_spec(label@.subrange(0, i as int)),
            port_val < 100_000,
            forall|j: int| 0 <= j < i ==> is_digit_spec(label@[j]),
            i > 0 ==> port_val >= 1,
        decreases dash - i,
    {
        let b = label[i];
        if b < b'0' || b > b'9' {
            return None;
        }
        let d = (b - b'0') as u32;
        assert(label@.subrange(0, (i + 1) as int).drop_last() =~= label@.subrange(0, i as int));
        assert(label@.subrange(0, (i + 1) as int).last() == b);
        if i == 0 {
            assert(d >= 1);
            port_val = d;
        } else {
            // Bound port_val before multiplying by 10: at most 4 digits so far (< 10_000)
            if port_val >= 10_000 {
                return None;
            }
            port_val = port_val * 10 + d;
        }
        i += 1;
    }
    if port_val == 0 || port_val > 65_535 {
        return None;
    }
    let id_slice = &label[dash + 1..];
    if !is_valid_id_slice(id_slice) {
        return None;
    }
    assert(id_slice@ =~= label@.subrange((dash + 1) as int, label@.len() as int));
    assert forall|j: int| 0 <= j < label@.len() implies label@[j] != b'.' by {
        if j < dash as int {
            assert(is_digit_spec(label@[j]));
        } else if j == dash as int {
            assert(label@[j] == b'-');
        } else {
            let k = j - (dash as int + 1);
            assert(id_slice@[k] == label@[j]);
            assert(is_label_char_spec(id_slice@[k]));
        }
    };
    Some((port_val as u16, dash))
}

proof fn canonical_digits_unique(a: Seq<u8>, b: Seq<u8>)
    requires
        is_canonical_port_digits_spec(a),
        is_canonical_port_digits_spec(b),
        digits_value_spec(a) == digits_value_spec(b),
    ensures
        a =~= b,
    decreases a.len() + b.len(),
{
    lemma_canonical_digits_pos(a);
    lemma_canonical_digits_pos(b);
    let da = (a.last() - b'0') as int;
    let db = (b.last() - b'0') as int;
    let pa = digits_value_spec(a.drop_last());
    let pb = digits_value_spec(b.drop_last());
    assert(0 <= da < 10 && 0 <= db < 10);
    assert(pa * 10 + da == pb * 10 + db);
    assert(pa == pb && da == db) by (nonlinear_arith)
        requires
            pa * 10 + da == pb * 10 + db,
            0 <= da < 10,
            0 <= db < 10,
    ;
    assert(a.last() == b.last());
    if a.len() == 1 && b.len() == 1 {
        assert(a =~= b);
    } else if a.len() == 1 {
        lemma_canonical_digits_pos(b.drop_last());
        assert(pa == 0);
        assert(pb > 0);
    } else if b.len() == 1 {
        lemma_canonical_digits_pos(a.drop_last());
        assert(pb == 0);
        assert(pa > 0);
    } else {
        canonical_digits_unique(a.drop_last(), b.drop_last());
        assert(a =~= a.drop_last().push(a.last()));
        assert(b =~= b.drop_last().push(b.last()));
    }
}

proof fn lemma_canonical_digits_pos(s: Seq<u8>)
    requires
        is_canonical_port_digits_spec(s),
    ensures
        digits_value_spec(s) >= 1,
    decreases s.len(),
{
    if s.len() == 1 {
        assert(s.drop_last() =~= Seq::<u8>::empty());
        assert(digits_value_spec(s.drop_last()) == 0);
        assert(s.last() == s[0]);
    } else {
        lemma_canonical_digits_pos(s.drop_last());
    }
}

pub proof fn valid_port_sandbox_labels_are_injective(
    a: Seq<u8>,
    b: Seq<u8>,
    port: u16,
    dash_a: int,
    dash_b: int,
)
    requires
        is_valid_port_sandbox_label_spec(a, port, dash_a),
        is_valid_port_sandbox_label_spec(b, port, dash_b),
        a.subrange(dash_a + 1, a.len() as int) == b.subrange(dash_b + 1, b.len() as int),
    ensures
        a =~= b,
{
    let pa = a.subrange(0, dash_a);
    let pb = b.subrange(0, dash_b);
    canonical_digits_unique(pa, pb);
    assert(dash_a == dash_b);
    assert(a =~= pa + seq![b'-'] + a.subrange(dash_a + 1, a.len() as int));
    assert(b =~= pb + seq![b'-'] + b.subrange(dash_b + 1, b.len() as int));
}

pub open spec fn is_safe_cookie_token_byte_spec(b: u8) -> bool {
    (b'a' <= b && b <= b'z')
        || (b'A' <= b && b <= b'Z')
        || (b'0' <= b && b <= b'9')
        || b == b'-'
        || b == b'_'
        || b == b'.'
}

pub open spec fn is_safe_cookie_token_spec(token: Seq<u8>) -> bool {
    token.len() > 0 && forall|i: int| 0 <= i < token.len() ==> is_safe_cookie_token_byte_spec(token[i])
}

#[allow(clippy::len_zero, clippy::manual_range_contains)]
pub fn is_safe_cookie_token(token: &[u8]) -> (r: bool)
    ensures
        r == is_safe_cookie_token_spec(token@),
{
    if token.len() == 0 {
        return false;
    }
    let mut i: usize = 0;
    while i < token.len()
        invariant
            i <= token@.len(),
            forall|j: int| 0 <= j < i ==> is_safe_cookie_token_byte_spec(token@[j]),
        decreases token@.len() - i,
    {
        let b = token[i];
        let ok = (b'a' <= b && b <= b'z')
            || (b'A' <= b && b <= b'Z')
            || (b'0' <= b && b <= b'9')
            || b == b'-'
            || b == b'_'
            || b == b'.';
        if !ok {
            return false;
        }
        i += 1;
    }
    true
}

pub open spec fn domain_attr_prefix_spec() -> Seq<u8> {
    seq![b'd', b'o', b'm', b'a', b'i', b'n', b'=']
}

/// Checks whether a semicolon-separated attribute slice begins with `domain=` (case-insensitive)
/// after leading ASCII spaces.
pub open spec fn attr_is_domain_spec(cookie: Seq<u8>, start: int) -> bool {
    0 <= start <= cookie.len() && starts_with_icase_spec(
        cookie.subrange(start, cookie.len() as int),
        domain_attr_prefix_spec(),
    )
}

/// A Set-Cookie header value is strictly host-only (RFC 6265 §5.3) when no byte position
/// immediately following `;` or `; ` begins a `domain=` attribute.
pub open spec fn cookie_has_no_domain_attribute_spec(cookie: Seq<u8>) -> bool {
    forall|i: int|
        0 <= i < cookie.len() && #[trigger] cookie[i] == b';' ==> (
            !attr_is_domain_spec(cookie, i + 1)
            && !(i + 1 < cookie.len() && cookie[i + 1] == b' ' && attr_is_domain_spec(cookie, i + 2))
        )
}

pub open spec fn cookie_prefix_spec(secure: bool) -> Seq<u8> {
    if secure {
        seq![
            b'_', b'_', b'H', b'o', b's', b't', b'-',
            b'k', b'u', b'm', b'o', b'b', b'a', b'_', b'p', b'r', b'e', b'v', b'i', b'e', b'w',
            b'=',
        ]
    } else {
        seq![
            b'k', b'u', b'm', b'o', b'b', b'a', b'_', b'p', b'r', b'e', b'v', b'i', b'e', b'w',
            b'=',
        ]
    }
}

pub open spec fn cookie_mid_spec() -> Seq<u8> {
    seq![
        b';', b' ', b'P', b'a', b't', b'h', b'=', b'/',
        b';', b' ', b'H', b't', b't', b'p', b'O', b'n', b'l', b'y',
        b';', b' ', b'S', b'a', b'm', b'e', b'S', b'i', b't', b'e', b'=', b'L', b'a', b'x',
        b';', b' ', b'M', b'a', b'x', b'-', b'A', b'g', b'e', b'=',
    ]
}

pub open spec fn httponly_attr_spec() -> Seq<u8> {
    seq![b';', b' ', b'H', b't', b't', b'p', b'O', b'n', b'l', b'y']
}

pub open spec fn cookie_has_httponly_attribute_spec(cookie: Seq<u8>) -> bool {
    exists|i: int|
        0 <= i && i + httponly_attr_spec().len() <= cookie.len()
            && #[trigger] cookie.subrange(i, i + httponly_attr_spec().len())
                == httponly_attr_spec()
}

pub open spec fn cookie_sec_spec() -> Seq<u8> {
    seq![b';', b' ', b'S', b'e', b'c', b'u', b'r', b'e']
}

pub open spec fn bootstrap_cookie_bytes_spec(
    token: Seq<u8>,
    max_age_digits: Seq<u8>,
    secure: bool,
) -> Seq<u8> {
    let base = cookie_prefix_spec(secure) + token + cookie_mid_spec() + max_age_digits;
    if secure {
        base + cookie_sec_spec()
    } else {
        base
    }
}

pub open spec fn all_digits_spec(s: Seq<u8>) -> bool {
    s.len() > 0 && forall|i: int| 0 <= i < s.len() ==> is_digit_spec(s[i])
}

#[allow(clippy::len_zero, clippy::manual_range_contains)]
pub fn is_all_digits(s: &[u8]) -> (r: bool)
    ensures
        r == all_digits_spec(s@),
{
    if s.len() == 0 {
        return false;
    }
    let mut i: usize = 0;
    while i < s.len()
        invariant
            i <= s@.len(),
            forall|j: int| 0 <= j < i ==> is_digit_spec(s@[j]),
        decreases s@.len() - i,
    {
        if s[i] < b'0' || s[i] > b'9' {
            return false;
        }
        i += 1;
    }
    true
}

pub proof fn bootstrap_cookie_is_always_host_only_and_httponly(
    token: Seq<u8>,
    max_age_digits: Seq<u8>,
    secure: bool,
)
    requires
        is_safe_cookie_token_spec(token),
        all_digits_spec(max_age_digits),
    ensures
        cookie_has_no_domain_attribute_spec(
            bootstrap_cookie_bytes_spec(token, max_age_digits, secure),
        ),
        cookie_has_httponly_attribute_spec(
            bootstrap_cookie_bytes_spec(token, max_age_digits, secure),
        ),
        secure ==> bootstrap_cookie_bytes_spec(token, max_age_digits, secure).subrange(
            bootstrap_cookie_bytes_spec(token, max_age_digits, secure).len() - 8,
            bootstrap_cookie_bytes_spec(token, max_age_digits, secure).len() as int,
        ) == cookie_sec_spec(),
{
    let prefix = cookie_prefix_spec(secure);
    let mid = cookie_mid_spec();
    let sec = cookie_sec_spec();
    let cookie = bootstrap_cookie_bytes_spec(token, max_age_digits, secure);
    let p0 = prefix.len();
    let p1 = p0 + token.len();
    let p2 = p1 + mid.len();
    let p3 = p2 + max_age_digits.len();

    assert forall|i: int| 0 <= i < cookie.len() && #[trigger] cookie[i] == b';' implies (
        !attr_is_domain_spec(cookie, i + 1)
        && !(i + 1 < cookie.len() && cookie[i + 1] == b' ' && attr_is_domain_spec(cookie, i + 2))
    ) by {
        if i < p0 {
            assert(cookie[i] == prefix[i]);
            assert(prefix[i] != b';');
        } else if i < p1 {
            assert(cookie[i] == token[i - p0]);
            assert(is_safe_cookie_token_byte_spec(token[i - p0]));
        } else if i < p2 {
            let k = i - p1;
            assert(cookie[i] == mid[k]);
            assert(k == 0 || k == 8 || k == 18 || k == 32);
            if k == 0 {
                assert(cookie[i + 1] == b' ');
                assert(cookie[i + 2] == b'P');
                assert(cookie.subrange(i + 1, cookie.len() as int)[0] == b' ');
                assert(cookie.subrange(i + 2, cookie.len() as int)[0] == b'P');
                assert(domain_attr_prefix_spec()[0] == b'd');
            } else if k == 8 {
                assert(cookie[i + 1] == b' ');
                assert(cookie[i + 2] == b'H');
                assert(cookie.subrange(i + 1, cookie.len() as int)[0] == b' ');
                assert(cookie.subrange(i + 2, cookie.len() as int)[0] == b'H');
                assert(domain_attr_prefix_spec()[0] == b'd');
            } else if k == 18 {
                assert(cookie[i + 1] == b' ');
                assert(cookie[i + 2] == b'S');
                assert(cookie.subrange(i + 1, cookie.len() as int)[0] == b' ');
                assert(cookie.subrange(i + 2, cookie.len() as int)[0] == b'S');
                assert(domain_attr_prefix_spec()[0] == b'd');
            } else {
                assert(k == 32);
                assert(cookie[i + 1] == b' ');
                assert(cookie[i + 2] == b'M');
                assert(cookie.subrange(i + 1, cookie.len() as int)[0] == b' ');
                assert(cookie.subrange(i + 2, cookie.len() as int)[0] == b'M');
                assert(domain_attr_prefix_spec()[0] == b'd');
            }
        } else if i < p3 {
            assert(cookie[i] == max_age_digits[i - p2]);
            assert(is_digit_spec(max_age_digits[i - p2]));
        } else {
            assert(secure);
            let k = i - p3;
            assert(cookie[i] == sec[k]);
            assert(k == 0);
            assert(cookie[i + 1] == b' ');
            assert(cookie[i + 2] == b'S');
            assert(cookie.subrange(i + 1, cookie.len() as int)[0] == b' ');
            assert(cookie.subrange(i + 2, cookie.len() as int)[0] == b'S');
            assert(domain_attr_prefix_spec()[0] == b'd');
        }
    };
    let ho_start: int = (p1 + 8) as int;
    assert(cookie.subrange(ho_start, ho_start + httponly_attr_spec().len() as int) =~= httponly_attr_spec());
    if secure {
        assert(cookie.subrange(cookie.len() - 8, cookie.len() as int) =~= sec);
    }
}

fn append_slice(out: &mut Vec<u8>, src: &[u8])
    ensures
        final(out)@ =~= old(out)@ + src@,
{
    let ghost orig = out@;
    let mut i: usize = 0;
    while i < src.len()
        invariant
            i <= src@.len(),
            out@ =~= orig + src@.subrange(0, i as int),
        decreases src@.len() - i,
    {
        out.push(src[i]);
        assert(src@.subrange(0, (i + 1) as int) =~= src@.subrange(0, i as int).push(src@[i as int]));
        i += 1;
    }
    assert(src@.subrange(0, src@.len() as int) =~= src@);
}

#[allow(clippy::byte_char_slices)]
pub fn build_bootstrap_cookie_bytes(
    token: &[u8],
    max_age_digits: &[u8],
    secure: bool,
) -> (r: Vec<u8>)
    requires
        is_safe_cookie_token_spec(token@),
        all_digits_spec(max_age_digits@),
    ensures
        r@ == bootstrap_cookie_bytes_spec(token@, max_age_digits@, secure),
        cookie_has_no_domain_attribute_spec(r@),
        cookie_has_httponly_attribute_spec(r@),
{
    let mut out: Vec<u8> = Vec::new();
    let host_prefix: [u8; 22] = [
        b'_', b'_', b'H', b'o', b's', b't', b'-', b'k', b'u', b'm', b'o', b'b', b'a', b'_', b'p',
        b'r', b'e', b'v', b'i', b'e', b'w', b'=',
    ];
    let plain_prefix: [u8; 15] = [
        b'k', b'u', b'm', b'o', b'b', b'a', b'_', b'p', b'r', b'e', b'v', b'i', b'e', b'w', b'=',
    ];
    let prefix: &[u8] = if secure {
        &host_prefix
    } else {
        &plain_prefix
    };
    let mid: [u8; 42] = [
        b';', b' ', b'P', b'a', b't', b'h', b'=', b'/', b';', b' ', b'H', b't', b't', b'p', b'O',
        b'n', b'l', b'y', b';', b' ', b'S', b'a', b'm', b'e', b'S', b'i', b't', b'e', b'=', b'L',
        b'a', b'x', b';', b' ', b'M', b'a', b'x', b'-', b'A', b'g', b'e', b'=',
    ];
    let sec: [u8; 8] = [b';', b' ', b'S', b'e', b'c', b'u', b'r', b'e'];
    assert(prefix@ =~= cookie_prefix_spec(secure));
    assert(mid@ =~= cookie_mid_spec());
    assert(sec@ =~= cookie_sec_spec());
    append_slice(&mut out, prefix);
    append_slice(&mut out, token);
    append_slice(&mut out, &mid);
    append_slice(&mut out, max_age_digits);
    if secure {
        append_slice(&mut out, &sec);
    }
    proof {
        assert(out@ =~= bootstrap_cookie_bytes_spec(token@, max_age_digits@, secure));
        bootstrap_cookie_is_always_host_only_and_httponly(token@, max_age_digits@, secure);
    }
    out
}

pub open spec fn claims_authorize_target_spec(
    claims_sandbox_id: Seq<u8>,
    claims_port: u16,
    claims_exp_ms: u64,
    claims_is_control: bool,
    claims_is_host_view: bool,
    target_sandbox_id: Seq<u8>,
    target_port: u16,
    now_ms: u64,
) -> bool {
    claims_exp_ms > now_ms
        && claims_is_control
        && !claims_is_host_view
        && claims_port == target_port
        && claims_sandbox_id == target_sandbox_id
}

#[allow(clippy::too_many_arguments)]
pub fn claims_authorize_target(
    claims_sandbox_id: &[u8],
    claims_port: u16,
    claims_exp_ms: u64,
    claims_is_control: bool,
    claims_is_host_view: bool,
    target_sandbox_id: &[u8],
    target_port: u16,
    now_ms: u64,
) -> (r: bool)
    ensures
        r == claims_authorize_target_spec(
            claims_sandbox_id@,
            claims_port,
            claims_exp_ms,
            claims_is_control,
            claims_is_host_view,
            target_sandbox_id@,
            target_port,
            now_ms,
        ),
{
    if claims_exp_ms <= now_ms
        || !claims_is_control
        || claims_is_host_view
        || claims_port != target_port
    {
        return false;
    }
    if claims_sandbox_id.len() != target_sandbox_id.len() {
        return false;
    }
    let mut i: usize = 0;
    while i < claims_sandbox_id.len()
        invariant
            i <= claims_sandbox_id@.len(),
            claims_sandbox_id@.len() == target_sandbox_id@.len(),
            forall|j: int| 0 <= j < i ==> claims_sandbox_id@[j] == target_sandbox_id@[j],
        decreases claims_sandbox_id@.len() - i,
    {
        if claims_sandbox_id[i] != target_sandbox_id[i] {
            return false;
        }
        i += 1;
    }
    assert(claims_sandbox_id@ =~= target_sandbox_id@);
    true
}

pub fn is_bootstrap_cookie_name(name: &[u8]) -> (r: bool)
    ensures
        r == (eq_icase_spec(name@, b"kumoba_preview"@)
            || eq_icase_spec(name@, b"__Host-kumoba_preview"@)),
{
    eq_icase(name, b"kumoba_preview") || eq_icase(name, b"__Host-kumoba_preview")
}

} // verus!

/// Parse `/v1/sandboxes/{id}/ports/{port}/proxy` or `/v1/sandboxes/{id}/ports/{port}/proxy/{*path}`.
pub fn parse_port_proxy_route(path: &str) -> Option<PortProxyRoute<'_>> {
    let rest = path.strip_prefix("/v1/sandboxes/")?;
    let (sandbox_id, rest) = rest.split_once('/')?;
    if sandbox_id.is_empty() {
        return None;
    }
    let rest = rest.strip_prefix("ports/")?;
    let (port_raw, rest) = rest.split_once('/')?;
    if port_raw.is_empty() {
        return None;
    }
    let guest_path = if rest == "proxy" {
        "/".to_string()
    } else {
        let tail = rest.strip_prefix("proxy/")?;
        format!("/{tail}")
    };
    Some(PortProxyRoute {
        sandbox_id,
        port_raw,
        guest_path,
    })
}

/// Parse a guest TCP port string strictly (`1..=65535`, no leading zeros or whitespace).
pub fn parse_port_str(raw: &str) -> Option<u16> {
    if raw.is_empty() || raw.len() > 5 || raw.starts_with('0') {
        return None;
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok().filter(|port| *port > 0)
}

/// Validate and normalize `KUMOBAD_PREVIEW_WILDCARD_DOMAIN` (or `KUMOBA_FLEET_PREVIEW_WILDCARD_DOMAIN`).
pub fn normalize_wildcard_domain(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix('.').unwrap_or(trimmed);
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.is_empty() || lowered.len() > 253 {
        return Err(format!("invalid preview wildcard domain {raw:?}"));
    }
    let labels: Vec<&str> = lowered.split('.').collect();
    if labels.len() < 2 {
        return Err(format!(
            "invalid preview wildcard domain {raw:?}: expected a domain with at least two labels, such as preview.example.com"
        ));
    }
    for label in labels {
        if !(1..=63).contains(&label.len())
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "invalid preview wildcard domain {raw:?}: contains invalid DNS label {label:?}"
            ));
        }
    }
    Ok(lowered)
}

/// Strip an optional `:port` suffix from an HTTP `Host` header and normalize to lowercase.
fn strip_host_port(host_header: &str) -> Option<String> {
    let trimmed = host_header.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('[')
        || trimmed.bytes().any(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    let host = match trimmed.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() || port.contains(':') || parse_port_str(port).is_none() {
                return None;
            }
            host
        }
        None => trimmed,
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Parse `<port>-<sandboxId>.<wildcard_domain>[:hostPort]` on a standalone `kumobad`.
pub fn parse_wildcard_host(host_header: &str, wildcard_domain: &str) -> Option<WildcardTarget> {
    let host = strip_host_port(host_header)?;
    let prefix_len = strip_wildcard_suffix(host.as_bytes(), wildcard_domain.as_bytes())?;
    let label = &host.as_bytes()[..prefix_len];
    let (port, dash) = parse_port_sandbox_label(label)?;
    let sandbox_id = std::str::from_utf8(&label[dash + 1..]).ok()?.to_string();
    Some(WildcardTarget { port, sandbox_id })
}

/// Parse `<port>-<sandboxId>.<hostId>.<wildcard_domain>[:hostPort]` on `kumobad fleet`.
pub fn parse_fleet_wildcard_host(
    host_header: &str,
    wildcard_domain: &str,
) -> Option<FleetWildcardTarget> {
    let host = strip_host_port(host_header)?;
    let prefix_len = strip_wildcard_suffix(host.as_bytes(), wildcard_domain.as_bytes())?;
    let prefix = &host[..prefix_len];
    let (port_sandbox, host_id) = prefix.split_once('.')?;
    if host_id.contains('.') || !crate::host::valid_host_id(host_id) {
        return None;
    }
    let (port, dash) = parse_port_sandbox_label(port_sandbox.as_bytes())?;
    let sandbox_id = std::str::from_utf8(&port_sandbox.as_bytes()[dash + 1..])
        .ok()?
        .to_string();
    Some(FleetWildcardTarget {
        host_id: host_id.to_string(),
        port,
        sandbox_id,
    })
}

/// Format a strictly host-only bootstrap `Set-Cookie` header value (never includes `Domain=`).
/// Built directly by the Verus-verified `build_bootstrap_cookie_bytes` function.
pub fn format_bootstrap_cookie(token: &str, max_age_seconds: u64, secure: bool) -> Option<String> {
    if !is_safe_cookie_token(token.as_bytes()) {
        return None;
    }
    let max_age = max_age_seconds.to_string();
    if !is_all_digits(max_age.as_bytes()) {
        return None;
    }
    let bytes = build_bootstrap_cookie_bytes(token.as_bytes(), max_age.as_bytes(), secure);
    String::from_utf8(bytes).ok()
}

/// Maximum number of `kumoba_preview` / `__Host-kumoba_preview` cookie candidates verified per
/// request (caps unauthenticated verification work against cookie-stuffing amplification).
pub const MAX_BOOTSTRAP_COOKIE_CANDIDATES: usize = 4;

/// Extract all candidate values of `__Host-kumoba_preview` and `kumoba_preview` cookies from
/// incoming `Cookie` headers, prioritizing `__Host-kumoba_preview` first so a tossed non-host
/// cookie cannot shadow a valid secure bootstrap cookie. Parses raw bytes so non-ASCII bytes in
/// an unrelated application cookie never lock out preview authentication.
pub fn extract_bootstrap_cookies(headers: &hyper::HeaderMap) -> Vec<String> {
    let mut host_prefixed = Vec::new();
    let mut plain = Vec::new();
    for value in headers.get_all(hyper::header::COOKIE) {
        for pair in value.as_bytes().split(|&b| b == b';') {
            let trimmed = trim_ascii_bytes(pair);
            let Some(eq) = trimmed.iter().position(|&b| b == b'=') else {
                continue;
            };
            let name = trim_ascii_bytes(&trimmed[..eq]);
            let val = trim_ascii_bytes(&trimmed[eq + 1..]);
            if val.is_empty() {
                continue;
            }
            let Ok(val_str) = std::str::from_utf8(val) else {
                continue;
            };
            // Match bootstrap cookie names case-sensitively when extracting so a
            // sibling sandbox cannot exhaust the candidate cap with mixed-case
            // names like `Kumoba_preview`, while keeping stripping case-insensitive.
            if name == BOOTSTRAP_SECURE_COOKIE_NAME.as_bytes() {
                host_prefixed.push(val_str.to_string());
            } else if name == BOOTSTRAP_COOKIE_NAME.as_bytes() {
                plain.push(val_str.to_string());
            }
        }
    }
    host_prefixed.extend(plain);
    host_prefixed
}

/// Sanitize a guest `Set-Cookie` header value (raw bytes) on wildcard preview origins:
/// - Drops any cookie attempting to set `kumoba_preview` or `__Host-kumoba_preview`.
/// - Strips any `Domain=...` attribute so a guest app cannot toss cookies onto sibling sandboxes.
/// - Preserves non-ASCII bytes in application cookie values rather than dropping the header.
pub fn sanitize_guest_set_cookie_bytes(set_cookie: &[u8]) -> Option<Vec<u8>> {
    let mut parts = set_cookie.split(|&b| b == b';');
    let first = trim_ascii_bytes(parts.next()?);
    let eq = first.iter().position(|&b| b == b'=')?;
    let name = trim_ascii_bytes(&first[..eq]);
    if is_bootstrap_cookie_name(name) {
        return None;
    }
    let mut out = first.to_vec();
    for attr in parts {
        let trimmed = trim_ascii_bytes(attr);
        if trimmed.is_empty() {
            continue;
        }
        let attr_name = match trimmed.iter().position(|&b| b == b'=') {
            Some(pos) => trim_ascii_bytes(&trimmed[..pos]),
            None => trimmed,
        };
        if attr_name.eq_ignore_ascii_case(b"domain") {
            continue;
        }
        out.extend_from_slice(b"; ");
        out.extend_from_slice(trimmed);
    }
    Some(out)
}

#[cfg(test)]
pub fn sanitize_guest_set_cookie(set_cookie: &str) -> Option<String> {
    sanitize_guest_set_cookie_bytes(set_cookie.as_bytes())
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// Returns true only for a genuine WebSocket upgrade request: `GET` with `Upgrade: websocket`
/// and `Connection` containing the `upgrade` token (case-insensitive).
pub fn is_websocket_upgrade_request(method: &hyper::Method, headers: &hyper::HeaderMap) -> bool {
    if method != hyper::Method::GET {
        return false;
    }
    let has_ws_upgrade = headers.get_all(hyper::header::UPGRADE).iter().any(|val| {
        val.as_bytes().split(|&b| b == b',').any(|part| {
            let trimmed = trim_ascii_bytes(part);
            trimmed.eq_ignore_ascii_case(b"websocket")
        })
    });
    if !has_ws_upgrade {
        return false;
    }
    connection_header_tokens(headers)
        .iter()
        .any(|token| token == "upgrade")
}

/// Verify that an HTTP `Origin` header matches the target wildcard `Host` header (preventing
/// cross-sandbox WebSocket hijacking and sibling-subdomain CSRF in cookie auth mode).
pub fn origin_matches_host(origin: &str, host_header: &str, is_https: bool) -> bool {
    let Ok(parsed) = url::Url::parse(origin.trim()) else {
        return false;
    };
    let expected_scheme = if is_https { "https" } else { "http" };
    if !parsed.scheme().eq_ignore_ascii_case(expected_scheme) {
        return false;
    }
    let Some(origin_host) = parsed.host_str() else {
        return false;
    };
    let default_port = if is_https { 443 } else { 80 };
    let origin_port = parsed.port().unwrap_or(default_port);

    let trimmed_host = host_header.trim();
    if trimmed_host.is_empty() || trimmed_host.starts_with('[') {
        return false;
    }
    let (req_host, req_port) = match trimmed_host.split_once(':') {
        Some((h, p)) => {
            let Some(port) = parse_port_str(p) else {
                return false;
            };
            (h, port)
        }
        None => (trimmed_host, default_port),
    };
    origin_host.eq_ignore_ascii_case(req_host) && origin_port == req_port
}

/// Check whether a cookie-authenticated upgrade or unsafe method has an acceptable origin.
/// Requires `Origin` matching `host_header`, except when `Origin: null` is paired with
/// `Sec-Fetch-Site: same-origin` (sent by browsers on same-origin form posts from pages with
/// `Referrer-Policy: no-referrer`, while still rejecting sibling-subdomain `same-site` requests).
pub fn cookie_request_origin_allowed(
    headers: &hyper::HeaderMap,
    host_header: &str,
    is_https: bool,
) -> bool {
    let Some(origin) = headers
        .get(hyper::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    if origin_matches_host(origin, host_header, is_https) {
        return true;
    }
    if origin.trim().eq_ignore_ascii_case("null") {
        return headers
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|site| site.trim().eq_ignore_ascii_case("same-origin"));
    }
    false
}

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Remove only the `kumoba_preview` / `__Host-kumoba_preview` cookie from a raw `Cookie` header
/// byte slice, preserving all other application cookies (including non-ASCII bytes) intact.
/// Returns `None` if no cookies remain.
pub fn strip_bootstrap_cookie_bytes(cookie_header: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for pair in cookie_header.split(|&b| b == b';') {
        let trimmed = trim_ascii_bytes(pair);
        if trimmed.is_empty() {
            continue;
        }
        if let Some(eq) = trimmed.iter().position(|&b| b == b'=') {
            let name = trim_ascii_bytes(&trimmed[..eq]);
            if is_bootstrap_cookie_name(name) {
                continue;
            }
        }
        if !out.is_empty() {
            out.extend_from_slice(b"; ");
        }
        out.extend_from_slice(trimmed);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
pub fn strip_bootstrap_cookie_value(cookie_header: &str) -> Option<String> {
    strip_bootstrap_cookie_bytes(cookie_header.as_bytes())
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// Collect lowercased header names nominated in all `Connection` headers, parsing raw bytes so
/// non-ASCII bytes in one token cannot cause sibling nominated headers to skip stripping.
pub fn connection_header_tokens(headers: &hyper::HeaderMap) -> Vec<String> {
    let mut tokens = Vec::new();
    for value in headers.get_all(hyper::header::CONNECTION) {
        for part in value.as_bytes().split(|&b| b == b',') {
            let trimmed = trim_ascii_bytes(part);
            if !trimmed.is_empty()
                && let Ok(text) = std::str::from_utf8(trimmed)
            {
                tokens.push(text.to_ascii_lowercase());
            }
        }
    }
    tokens
}

/// Validate a relative redirect path for bootstrap redirects (prevents open redirects including
/// protocol-relative `//evil` and backslash `/\evil`).
pub fn safe_relative_redirect(next: Option<&str>) -> String {
    match next {
        Some(path)
            if path.starts_with('/')
                && !path.starts_with("//")
                && !path.starts_with("/\\")
                && !path.chars().any(char::is_control) =>
        {
            path.to_string()
        }
        _ => "/".to_string(),
    }
}

/// Parse `KUMOBAD_PROXY_MAX_BODY_BYTES` (`0` means unlimited, default 256 MiB).
pub fn parse_proxy_max_body_bytes(raw: Option<std::ffi::OsString>) -> Result<u64, String> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_PROXY_MAX_BODY_BYTES);
    };
    let text = raw
        .into_string()
        .map_err(|_| "KUMOBAD_PROXY_MAX_BODY_BYTES must be UTF-8".to_string())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_PROXY_MAX_BODY_BYTES);
    }
    trimmed.parse::<u64>().map_err(|_| {
        format!(
            "KUMOBAD_PROXY_MAX_BODY_BYTES must be a non-negative byte count (0 for unlimited), not {trimmed:?}"
        )
    })
}

/// Parse `KUMOBAD_PROXY_HEAD_TIMEOUT_SECONDS` (`0` means unlimited, default 60 s).
pub fn parse_proxy_head_timeout_seconds(raw: Option<std::ffi::OsString>) -> Result<u64, String> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_PROXY_HEAD_TIMEOUT_SECONDS);
    };
    let text = raw
        .into_string()
        .map_err(|_| "KUMOBAD_PROXY_HEAD_TIMEOUT_SECONDS must be UTF-8".to_string())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_PROXY_HEAD_TIMEOUT_SECONDS);
    }
    trimmed.parse::<u64>().map_err(|_| {
        format!(
            "KUMOBAD_PROXY_HEAD_TIMEOUT_SECONDS must be a non-negative number of seconds (0 for unlimited), not {trimmed:?}"
        )
    })
}

/// Build the wildcard origin URL (`scheme://label.wildcard_domain[:port]`) from the configured
/// preview base URL and wildcard domain.
pub fn wildcard_origin(preview_url: Option<&str>, wildcard_domain: &str, label: &str) -> String {
    let parsed = preview_url.and_then(|url| url::Url::parse(url).ok());
    let scheme = parsed.as_ref().map_or("https", url::Url::scheme);
    match parsed.as_ref().and_then(url::Url::port) {
        Some(port) => format!("{scheme}://{label}.{wildcard_domain}:{port}"),
        None => format!("{scheme}://{label}.{wildcard_domain}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn request_header_decisions_strip_credentials_and_hop_by_hop_while_preserving_app_headers() {
        // Bearer mode: daemon Authorization is stripped, X-Kumoba-Forwarded-Authorization promoted
        assert_eq!(
            decide_request_header(b"Authorization", AuthMode::BearerToken, false, false, true),
            RequestHeaderDecision::Strip
        );
        assert_eq!(
            decide_request_header(
                b"X-Kumoba-Forwarded-Authorization",
                AuthMode::BearerToken,
                false,
                false,
                false,
            ),
            RequestHeaderDecision::PromoteToAuthorization
        );
        assert_eq!(
            decide_request_header(
                b"X-Kumoba-Preview-Token",
                AuthMode::BearerToken,
                false,
                false,
                false,
            ),
            RequestHeaderDecision::Strip
        );

        // PreviewToken mode: app Authorization passes untouched, daemon Authorization is ALWAYS stripped
        assert_eq!(
            decide_request_header(
                b"Authorization",
                AuthMode::PreviewToken,
                false,
                false,
                false
            ),
            RequestHeaderDecision::Forward
        );
        assert_eq!(
            decide_request_header(b"Authorization", AuthMode::PreviewToken, false, false, true),
            RequestHeaderDecision::Strip
        );
        assert_eq!(
            decide_request_header(
                b"Authorization",
                AuthMode::BootstrapCookie,
                false,
                false,
                true
            ),
            RequestHeaderDecision::Strip
        );
        assert_eq!(
            decide_request_header(
                b"X-Kumoba-Preview-Token",
                AuthMode::PreviewToken,
                true,
                false,
                false,
            ),
            RequestHeaderDecision::Strip
        );
        assert_eq!(
            decide_request_header(
                b"X-Kumoba-Forwarded-Authorization",
                AuthMode::PreviewToken,
                false,
                false,
                false,
            ),
            RequestHeaderDecision::Strip
        );

        // Application headers preserved
        for header in [
            &b"Cookie"[..],
            b"Origin",
            b"Range",
            b"If-None-Match",
            b"ETag",
            b"X-CSRF-Token",
            b"X-Custom-Rpc",
            b"Content-Type",
        ] {
            assert_eq!(
                decide_request_header(header, AuthMode::BearerToken, false, false, false),
                RequestHeaderDecision::Forward,
                "{:?}",
                String::from_utf8_lossy(header)
            );
        }

        // Hop-by-hop stripped, except Upgrade + Sec-WebSocket-* during upgrade
        assert_eq!(
            decide_request_header(b"Upgrade", AuthMode::BearerToken, false, false, false),
            RequestHeaderDecision::Strip
        );
        assert_eq!(
            decide_request_header(b"Upgrade", AuthMode::BearerToken, true, true, false),
            RequestHeaderDecision::Forward
        );
        assert_eq!(
            decide_request_header(
                b"Sec-WebSocket-Key",
                AuthMode::BearerToken,
                true,
                true,
                false
            ),
            RequestHeaderDecision::Forward
        );
        assert_eq!(
            decide_request_header(
                b"X-Connection-Listed",
                AuthMode::BearerToken,
                false,
                true,
                false
            ),
            RequestHeaderDecision::Strip
        );
    }

    #[test]
    fn wildcard_host_parsing_is_strict_and_rejects_spoofing() {
        let domain = normalize_wildcard_domain(".Preview.Example.COM").unwrap();
        assert_eq!(domain, "preview.example.com");

        let ok = parse_wildcard_host(
            "9001-6a0b2c4d-1e2f-4a5b-8c9d-0e1f2a3b4c5d.preview.example.com:8443",
            &domain,
        )
        .unwrap();
        assert_eq!(ok.port, 9001);
        assert_eq!(ok.sandbox_id, "6a0b2c4d-1e2f-4a5b-8c9d-0e1f2a3b4c5d");

        // Apex, look-alike, leading zero port, zero port, multi-label, invalid id
        for bad in [
            "preview.example.com",
            "9001-s1preview.example.com",
            "09001-s1.preview.example.com",
            "0-s1.preview.example.com",
            "70000-s1.preview.example.com",
            "9001-s1.extra.preview.example.com",
            "9001--s1.preview.example.com",
            "9001-s1-.preview.example.com",
            "9001-.preview.example.com",
        ] {
            assert_eq!(parse_wildcard_host(bad, &domain), None, "{bad}");
        }

        // Fleet wildcard host
        let fleet = parse_fleet_wildcard_host(
            "5005-6a0b2c4d-1e2f-4a5b-8c9d-0e1f2a3b4c5d.host-a.preview.example.com",
            &domain,
        )
        .unwrap();
        assert_eq!(fleet.host_id, "host-a");
        assert_eq!(fleet.port, 5005);
        assert_eq!(fleet.sandbox_id, "6a0b2c4d-1e2f-4a5b-8c9d-0e1f2a3b4c5d");
        assert_eq!(
            parse_fleet_wildcard_host("5005-s1.preview.example.com", &domain),
            None
        );
    }

    #[test]
    fn bootstrap_cookie_is_host_only_and_strips_cleanly_from_app_cookies() {
        let secure_cookie = format_bootstrap_cookie("abc.def_123-xyz", 600, true).unwrap();
        assert_eq!(
            secure_cookie,
            "__Host-kumoba_preview=abc.def_123-xyz; Path=/; HttpOnly; SameSite=Lax; Max-Age=600; Secure"
        );
        let plain_cookie = format_bootstrap_cookie("abc.def_123-xyz", 600, false).unwrap();
        assert_eq!(
            plain_cookie,
            "kumoba_preview=abc.def_123-xyz; Path=/; HttpOnly; SameSite=Lax; Max-Age=600"
        );
        assert!(!secure_cookie.to_ascii_lowercase().contains("domain="));
        assert!(format_bootstrap_cookie("bad; Domain=.example.com", 600, true).is_none());

        assert_eq!(
            strip_bootstrap_cookie_value(
                "session=abc; __Host-kumoba_preview=tok.sig; kumoba_preview=old.sig; csrf=xyz"
            ),
            Some("session=abc; csrf=xyz".into())
        );
        assert_eq!(strip_bootstrap_cookie_value("kumoba_preview=tok.sig"), None);
        assert_eq!(
            sanitize_guest_set_cookie("app_sid=111; Domain=preview.example.com; Path=/; HttpOnly"),
            Some("app_sid=111; Path=/; HttpOnly".into())
        );
        assert_eq!(
            sanitize_guest_set_cookie("kumoba_preview=evil; Domain=preview.example.com; Path=/"),
            None
        );
        assert_eq!(
            sanitize_guest_set_cookie("__Host-kumoba_preview=evil; Path=/; Secure"),
            None
        );

        // Non-ASCII sibling cookies must never break extraction, stripping, or Set-Cookie sanitization.
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::COOKIE,
            hyper::header::HeaderValue::from_bytes(
                "sess=abc; name=caf\u{00e9}; __Host-kumoba_preview=tok.sig".as_bytes(),
            )
            .unwrap(),
        );
        assert_eq!(extract_bootstrap_cookies(&headers), vec!["tok.sig"]);
        assert_eq!(
            strip_bootstrap_cookie_bytes(
                "sess=abc; name=caf\u{00e9}; __Host-kumoba_preview=tok.sig".as_bytes()
            ),
            Some("sess=abc; name=caf\u{00e9}".as_bytes().to_vec())
        );
        assert_eq!(
            sanitize_guest_set_cookie_bytes(
                "name=caf\u{00e9}; Domain=preview.example.com; Path=/".as_bytes()
            ),
            Some("name=caf\u{00e9}; Path=/".as_bytes().to_vec())
        );

        // Origin: null is accepted only when Sec-Fetch-Site: same-origin is present.
        let mut origin_headers = hyper::HeaderMap::new();
        origin_headers.insert(
            hyper::header::ORIGIN,
            hyper::header::HeaderValue::from_static("null"),
        );
        assert!(!cookie_request_origin_allowed(
            &origin_headers,
            "9001-s1.preview.example.com",
            true
        ));
        origin_headers.insert(
            "sec-fetch-site",
            hyper::header::HeaderValue::from_static("same-site"),
        );
        assert!(!cookie_request_origin_allowed(
            &origin_headers,
            "9001-s1.preview.example.com",
            true
        ));
        origin_headers.insert(
            "sec-fetch-site",
            hyper::header::HeaderValue::from_static("same-origin"),
        );
        assert!(cookie_request_origin_allowed(
            &origin_headers,
            "9001-s1.preview.example.com",
            true
        ));
    }
}

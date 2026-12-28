#[cfg(verus_keep_ghost)]
use super::name::subdomain_of;
use super::name::{at_or_below, below};
use vstd::prelude::*;

verus! {

pub(crate) const PATTERN_EXACT: u8 = 0;
pub(crate) const PATTERN_WILDCARD: u8 = 1;
pub(crate) const PATTERN_ANY: u8 = 2;

pub(crate) open spec fn hard_blocked_spec(host: Seq<u8>) -> bool {
    let localhost = b"localhost"@;
    let gcp_internal = b"metadata.google.internal"@;
    let gcp_short = b"metadata.goog"@;
    let aws_meta = b"instance-data"@;
    host == localhost || subdomain_of(host, localhost)
        || host == gcp_internal || subdomain_of(host, gcp_internal)
        || host == gcp_short || subdomain_of(host, gcp_short)
        || host == aws_meta || subdomain_of(host, aws_meta)
}

pub(crate) open spec fn pattern_matches_spec(kind: u8, pattern: Seq<u8>, host: Seq<u8>) -> bool {
    !hard_blocked_spec(host) && (
        if kind == PATTERN_EXACT {
            host == pattern
        } else if kind == PATTERN_WILDCARD {
            subdomain_of(host, pattern)
        } else if kind == PATTERN_ANY {
            true
        } else {
            false
        }
    )
}

pub(crate) open spec fn allow_covers_spec(
    allowed_kind: u8,
    allowed: Seq<u8>,
    req_kind: u8,
    req: Seq<u8>,
) -> bool {
    if allowed_kind == PATTERN_ANY {
        req_kind == PATTERN_EXACT || req_kind == PATTERN_WILDCARD || req_kind == PATTERN_ANY
    } else if allowed_kind == PATTERN_WILDCARD {
        if req_kind == PATTERN_EXACT {
            subdomain_of(req, allowed)
        } else if req_kind == PATTERN_WILDCARD {
            req == allowed || subdomain_of(req, allowed)
        } else {
            false
        }
    } else if allowed_kind == PATTERN_EXACT {
        req_kind == PATTERN_EXACT && req == allowed
    } else {
        false
    }
}

proof fn subdomain_transitive(host: Seq<u8>, mid: Seq<u8>, root: Seq<u8>)
    requires
        subdomain_of(host, mid),
        subdomain_of(mid, root),
    ensures
        subdomain_of(host, root),
{
    let l1 = choose|l: Seq<u8>| l.len() > 0 && host == #[trigger] (l + seq![b'.'] + mid);
    let l2 = choose|l: Seq<u8>| l.len() > 0 && mid == #[trigger] (l + seq![b'.'] + root);
    let combined = l1 + seq![b'.'] + l2;
    assert(combined.len() > 0);
    assert(host =~= combined + seq![b'.'] + root);
}

pub(crate) proof fn hard_blocked_never_matches_any_route(kind: u8, pattern: Seq<u8>, host: Seq<u8>)
    requires
        hard_blocked_spec(host),
    ensures
        !pattern_matches_spec(kind, pattern, host),
{
}

pub(crate) proof fn allow_covers_is_sound(
    allowed_kind: u8,
    allowed: Seq<u8>,
    req_kind: u8,
    req: Seq<u8>,
    host: Seq<u8>,
)
    requires
        allow_covers_spec(allowed_kind, allowed, req_kind, req),
        pattern_matches_spec(req_kind, req, host),
    ensures
        pattern_matches_spec(allowed_kind, allowed, host),
{
    if allowed_kind == PATTERN_WILDCARD && req_kind == PATTERN_WILDCARD && subdomain_of(req, allowed) {
        subdomain_transitive(host, req, allowed);
    }
}

fn bytes_eq(left: &[u8], right: &[u8]) -> (r: bool)
    ensures
        r == (left@ == right@),
{
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len()
        invariant
            i <= left@.len(),
            left@.len() == right@.len(),
            forall|j: int| 0 <= j < i ==> left@[j] == right@[j],
        decreases left@.len() - i,
    {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    assert(left@ =~= right@);
    true
}

pub(crate) fn is_hard_blocked(host: &[u8]) -> (r: bool)
    ensures
        r == hard_blocked_spec(host@),
{
    at_or_below(b"localhost", host)
        || at_or_below(b"metadata.google.internal", host)
        || at_or_below(b"metadata.goog", host)
        || at_or_below(b"instance-data", host)
}

pub(crate) fn pattern_matches_bytes(kind: u8, pattern: &[u8], host: &[u8]) -> (r: bool)
    ensures
        r == pattern_matches_spec(kind, pattern@, host@),
{
    if is_hard_blocked(host) {
        return false;
    }
    if kind == PATTERN_EXACT {
        bytes_eq(host, pattern)
    } else if kind == PATTERN_WILDCARD {
        below(pattern, host)
    } else {
        kind == PATTERN_ANY
    }
}

pub(crate) fn allow_covers_bytes(
    allowed_kind: u8,
    allowed: &[u8],
    req_kind: u8,
    req: &[u8],
) -> (r: bool)
    ensures
        r == allow_covers_spec(allowed_kind, allowed@, req_kind, req@),
{
    if allowed_kind == PATTERN_ANY {
        req_kind == PATTERN_EXACT || req_kind == PATTERN_WILDCARD || req_kind == PATTERN_ANY
    } else if allowed_kind == PATTERN_WILDCARD {
        if req_kind == PATTERN_EXACT {
            below(allowed, req)
        } else if req_kind == PATTERN_WILDCARD {
            at_or_below(allowed, req)
        } else {
            false
        }
    } else if allowed_kind == PATTERN_EXACT {
        req_kind == PATTERN_EXACT && bytes_eq(req, allowed)
    } else {
        false
    }
}

} // verus!

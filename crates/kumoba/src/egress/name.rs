use vstd::prelude::*;

verus! {

pub(crate) open spec fn subdomain_of(host: Seq<u8>, domain: Seq<u8>) -> bool {
    exists|label: Seq<u8>| label.len() > 0 && host == #[trigger] (label + seq![b'.'] + domain)
}

pub(crate) proof fn a_wildcard_never_matches_its_apex_or_a_look_alike(domain: Seq<u8>, label: Seq<u8>)
    requires
        label.len() > 0,
        label.last() != b'.',
    ensures
        !subdomain_of(domain, domain),
        !subdomain_of(label + domain, domain),
        subdomain_of(label + seq![b'.'] + domain, domain),
{
    if subdomain_of(domain, domain) {
        let other = choose|other: Seq<u8>| other.len() > 0 && domain == #[trigger] (other + seq![b'.'] + domain);
        assert((other + seq![b'.'] + domain).len() == other.len() + 1 + domain.len());
    }
    if subdomain_of(label + domain, domain) {
        let other = choose|other: Seq<u8>| other.len() > 0 && label + domain == #[trigger] (other + seq![b'.'] + domain);
        let at = label.len() - 1;
        assert((label + domain).len() == (other + seq![b'.'] + domain).len());
        assert(at == other.len());
        assert((label + domain)[at] == label.last());
        assert((other + seq![b'.'] + domain)[at] == b'.');
    }
}

pub(crate) proof fn a_name_rule_never_matches_a_look_alike(domain: Seq<u8>, label: Seq<u8>)
    requires
        label.len() > 0,
        label.last() != b'.',
    ensures
        !(label + domain == domain || subdomain_of(label + domain, domain)),
        domain == domain || subdomain_of(domain, domain),
        label + seq![b'.'] + domain == domain || subdomain_of(label + seq![b'.'] + domain, domain),
{
    a_wildcard_never_matches_its_apex_or_a_look_alike(domain, label);
    assert((label + domain).len() == label.len() + domain.len());
}

fn ends_with(host: &[u8], domain: &[u8]) -> (r: bool)
    ensures
        r == (domain@.len() <= host@.len() && host@.subrange(host@.len() - domain@.len(), host@.len() as int) == domain@),
{
    let end = host.len();
    if domain.len() > end {
        return false;
    }
    let base = end - domain.len();
    let mut i = 0;
    while i < domain.len()
        invariant
            i <= domain@.len(),
            end == host@.len(),
            base == end - domain@.len(),
            forall|j: int| 0 <= j < i ==> host@[base + j] == domain@[j],
        decreases domain@.len() - i,
    {
        if host[base + i] != domain[i] {
            assert(host@.subrange(base as int, host@.len() as int)[i as int] != domain@[i as int]);
            return false;
        }
        i += 1;
    }
    assert(host@.subrange(base as int, host@.len() as int) =~= domain@);
    true
}

proof fn subdomain_by_its_last_bytes(host: Seq<u8>, domain: Seq<u8>)
    ensures
        subdomain_of(host, domain) == (host.len() >= domain.len() + 2
            && host.subrange(host.len() - domain.len(), host.len() as int) == domain
            && host[host.len() - domain.len() - 1] == b'.'),
{
    let base = host.len() - domain.len();
    if subdomain_of(host, domain) {
        let label = choose|label: Seq<u8>| label.len() > 0 && host == #[trigger] (label + seq![b'.'] + domain);
        assert(host.subrange(base, host.len() as int) =~= domain);
        assert(host[base - 1] == (label + seq![b'.'] + domain)[base - 1]);
    } else if host.len() >= domain.len() + 2 && host.subrange(base, host.len() as int) == domain && host[base - 1] == b'.' {
        let label = host.subrange(0, base - 1);
        assert(host =~= label + seq![b'.'] + domain);
    }
}

pub(crate) fn below(domain: &[u8], host: &[u8]) -> (r: bool)
    ensures
        r == subdomain_of(host@, domain@),
{
    proof {
        subdomain_by_its_last_bytes(host@, domain@);
    }
    host.len() > domain.len() && host.len() - domain.len() >= 2 && ends_with(host, domain)
        && host[host.len() - domain.len() - 1] == b'.'
}

pub(crate) fn at_or_below(domain: &[u8], host: &[u8]) -> (r: bool)
    ensures
        r == (host@ == domain@ || subdomain_of(host@, domain@)),
{
    proof {
        if host@.len() == domain@.len() {
            assert(host@.subrange(0, host@.len() as int) =~= host@);
        }
    }
    (host.len() == domain.len() && ends_with(host, domain)) || below(domain, host)
}


pub(crate) open spec fn alnum(byte: u8) -> bool {
    (b'a' <= byte <= b'z') || (b'0' <= byte <= b'9')
}

pub(crate) open spec fn ldh(byte: u8) -> bool {
    alnum(byte) || byte == b'-'
}

pub(crate) open spec fn digit(byte: u8) -> bool {
    b'0' <= byte <= b'9'
}

pub(crate) open spec fn hex(byte: u8) -> bool {
    digit(byte) || (b'a' <= byte <= b'f')
}

pub(crate) open spec fn label_start(host: Seq<u8>, i: int) -> int
    decreases i,
{
    if i <= 0 || host[i - 1] == b'.' {
        i
    } else {
        label_start(host, i - 1)
    }
}

pub(crate) open spec fn at_edge(host: Seq<u8>, i: int) -> bool {
    i == 0 || host[i - 1] == b'.' || i == host.len() - 1 || host[i + 1] == b'.'
}

pub(crate) open spec fn dns_name(host: Seq<u8>) -> bool {
    &&& 1 <= host.len() <= 253
    &&& forall|i: int| 0 <= i < host.len() ==> #[trigger] host[i] == b'.' || ldh(host[i])
    &&& forall|i: int| 0 <= i < host.len() && #[trigger] at_edge(host, i) ==> alnum(host[i])
    &&& forall|i: int| 0 <= i < host.len() && host[i] != b'.' ==> i - #[trigger] label_start(host, i) < 63
}

pub(crate) open spec fn dots(host: Seq<u8>, n: int) -> int
    decreases n,
{
    if n <= 0 {
        0
    } else {
        dots(host, n - 1) + if host[n - 1] == b'.' {
            1int
        } else {
            0int
        }
    }
}

pub(crate) open spec fn hex_label(host: Seq<u8>, start: int) -> bool {
    start + 1 < host.len() && host[start] == b'0' && host[start + 1] == b'x'
}

pub(crate) open spec fn numeric_byte(host: Seq<u8>, i: int) -> bool {
    let start = label_start(host, i);
    if hex_label(host, start) {
        i <= start + 1 || hex(host[i])
    } else {
        digit(host[i])
    }
}

pub(crate) open spec fn numeric_ipv4(host: Seq<u8>) -> bool {
    &&& dots(host, host.len() as int) <= 3
    &&& forall|i: int| 0 <= i < host.len() && host[i] != b'.' ==> #[trigger] numeric_byte(host, i)
}

#[allow(clippy::manual_range_contains)]
fn is_digit(byte: u8) -> (r: bool)
    ensures
        r == digit(byte),
{
    b'0' <= byte && byte <= b'9'
}

#[allow(clippy::manual_range_contains)]
fn is_alnum(byte: u8) -> (r: bool)
    ensures
        r == alnum(byte),
{
    (b'a' <= byte && byte <= b'z') || is_digit(byte)
}

#[allow(clippy::manual_range_contains)]
fn is_hex(byte: u8) -> (r: bool)
    ensures
        r == hex(byte),
{
    is_digit(byte) || (b'a' <= byte && byte <= b'f')
}

pub(crate) fn hostname(host: &[u8]) -> (r: bool)
    ensures
        r == (dns_name(host@) && !numeric_ipv4(host@)),
{
    let n = host.len();
    if n == 0 || n > 253 {
        return false;
    }
    let mut i = 0;
    let mut start = 0;
    let mut dotted: usize = 0;
    let mut numeric = true;
    while i < n
        invariant
            n == host@.len(),
            1 <= n <= 253,
            start <= i <= n,
            start == label_start(host@, i as int),
            dotted == dots(host@, i as int),
            dotted <= i,
            forall|j: int| 0 <= j < i ==> #[trigger] host@[j] == b'.' || ldh(host@[j]),
            forall|j: int|
                0 <= j < i && (j == 0 || host@[j - 1] == b'.' || j == n - 1 || (j + 1 < i && host@[j + 1] == b'.'))
                    ==> #[trigger] alnum(host@[j]),
            forall|j: int| 0 <= j < i && host@[j] != b'.' ==> j - #[trigger] label_start(host@, j) < 63,
            numeric <==> (forall|j: int| 0 <= j < i && host@[j] != b'.' ==> #[trigger] numeric_byte(host@, j)),
        decreases n - i,
    {
        let byte = host[i];
        if (i == 0 || host[i - 1] == b'.' || i == n - 1) && !is_alnum(byte) {
            assert(at_edge(host@, i as int));
            return false;
        }
        if byte == b'.' {
            if !is_alnum(host[i - 1]) {
                assert(at_edge(host@, i - 1));
                return false;
            }
            dotted += 1;
            start = i + 1;
        } else {
            if !(is_alnum(byte) || byte == b'-') {
                assert(!(host@[i as int] == b'.' || ldh(host@[i as int])));
                return false;
            }
            if i - start >= 63 {
                assert(label_start(host@, i as int) == start);
                return false;
            }
            let hexed = start + 1 < n && host[start] == b'0' && host[start + 1] == b'x';
            let fits = if hexed {
                i <= start + 1 || is_hex(byte)
            } else {
                is_digit(byte)
            };
            assert(fits == numeric_byte(host@, i as int));
            if !fits {
                numeric = false;
            }
        }
        proof {
            assert(label_start(host@, i + 1) == start);
            if numeric {
                assert forall|j: int| 0 <= j < i + 1 && host@[j] != b'.' implies #[trigger] numeric_byte(host@, j) by {
                    if j < i {
                    }
                }
            }
        }
        i += 1;
    }
    proof {
        assert forall|j: int| 0 <= j < n && #[trigger] at_edge(host@, j) implies alnum(host@[j]) by {
            if j == n - 1 {
            }
        }
    }
    !(numeric && dotted <= 3)
}

}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric_ipv4_name(host: &str) -> bool {
        let mut labels = host.split('.');
        labels.clone().count() <= 4
            && labels.all(|label| {
                if let Some(hex) = label
                    .strip_prefix("0x")
                    .or_else(|| label.strip_prefix("0X"))
                {
                    hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                } else {
                    !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_digit())
                }
            })
    }

    fn reference(host: &str) -> bool {
        !(host.is_empty()
            || host.len() > 253
            || !host.is_ascii()
            || numeric_ipv4_name(host)
            || host.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || !label.as_bytes()[0].is_ascii_alphanumeric()
                    || !label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    || !label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }))
    }

    #[test]
    fn hostname_accepts_exactly_what_the_label_rules_accept() {
        let alphabet = "0xX9aF.-gZé".as_bytes();
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut roll = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % bound as u64).unwrap()
        };
        let mut cases: Vec<Vec<u8>> = vec![
            b"0x".to_vec(),
            b"0x.0x.0x.0x".to_vec(),
            b"0x.0x.0x.0x.0x".to_vec(),
            b"1.2.3.4".to_vec(),
            b"1.2.3.4.5".to_vec(),
            b"0xfg".to_vec(),
            b"a".repeat(63),
            b"a".repeat(64),
            [
                b"a".repeat(63),
                b".".to_vec(),
                b"b".repeat(63),
                b".".to_vec(),
                b"c".repeat(63),
                b".".to_vec(),
                b"d".repeat(61),
            ]
            .concat(),
            [
                b"a".repeat(63),
                b".".to_vec(),
                b"b".repeat(63),
                b".".to_vec(),
                b"c".repeat(63),
                b".".to_vec(),
                b"d".repeat(62),
            ]
            .concat(),
        ];
        for _ in 0..200_000 {
            let length = roll(12);
            cases.push(
                (0..length)
                    .map(|_| alphabet[roll(alphabet.len())])
                    .collect(),
            );
        }
        for case in cases {
            let Ok(text) = std::str::from_utf8(&case) else {
                continue;
            };
            let lowered = text.to_ascii_lowercase();
            assert_eq!(hostname(lowered.as_bytes()), reference(text), "{text:?}");
        }
    }
}

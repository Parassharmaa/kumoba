//! Pure, Verus-verified Linux kernel command-line builder for direct `/dev/vda`
//! boots without `libkrun_init`.

use vstd::prelude::*;

verus! {

/// Maximum Linux kernel command-line size supported by `kumoba-vmm`, including
/// the trailing NUL byte.
pub const MAX_CMDLINE_BYTES: usize = 4096;

/// Base command line for booting `/dev/vda` directly into `kumoba-guest`.
pub const BASE_CMDLINE: &str = "console=hvc0 quiet 8250.nr_uarts=0 no_timer_check random.trust_cpu=on reboot=k panic=-1 root=/dev/vda rw rootfstype=ext4 rootflags=discard init=/usr/local/bin/kumoba-guest";

/// Suffix appended when the guest egress proxy is enabled.
pub const EGRESS_FLAG: &str = " kumoba.egress=1";

/// Specification: a NUL-terminated ASCII command-line buffer fits within
/// `MAX_CMDLINE_BYTES`, contains no interior NULs, and ends with `0`.
pub open spec fn valid_cmdline_bytes(bytes: Seq<u8>) -> bool {
    1 <= bytes.len() <= MAX_CMDLINE_BYTES
        && bytes[bytes.len() - 1] == 0u8
        && forall|i: int| 0 <= i < bytes.len() - 1 ==> bytes[i] != 0u8
}

/// Validates that `bytes` is a NUL-terminated kernel command-line buffer
/// fitting within `MAX_CMDLINE_BYTES` with no embedded NUL bytes.
#[must_use]
pub fn validate_cmdline_bytes(bytes: &[u8]) -> (ok: bool)
    ensures
        ok == valid_cmdline_bytes(bytes@),
{
    if bytes.is_empty() || bytes.len() > MAX_CMDLINE_BYTES {
        return false;
    }
    let last = bytes.len() - 1;
    if bytes[last] != 0u8 {
        return false;
    }
    let mut i: usize = 0;
    while i < last
        invariant
            last == bytes.len() - 1,
            i <= last,
            forall|k: int| 0 <= k < i ==> bytes@[k] != 0u8,
        decreases last - i,
    {
        if bytes[i] == 0u8 {
            return false;
        }
        i += 1;
    }
    true
}

/// Builds a NUL-terminated Linux kernel command-line buffer for direct
/// `/dev/vda` boot.
///
/// Formally verified to always return a buffer satisfying `valid_cmdline_bytes`.
#[must_use]
#[allow(clippy::bool_to_int_with_if)]
pub fn build_linux_cmdline(egress_enabled: bool, extra_args: &[u8]) -> (result: Option<Vec<u8>>)
    ensures
        match result {
            Some(buf) => valid_cmdline_bytes(buf@),
            None => true,
        },
{
    let base = BASE_CMDLINE.as_bytes();
    let egress = EGRESS_FLAG.as_bytes();
    let extra_prefix_len: usize = if extra_args.is_empty() { 0 } else { 1 };

    if base.len() > MAX_CMDLINE_BYTES || egress.len() > MAX_CMDLINE_BYTES {
        return None;
    }
    let mut total: usize = base.len();
    if egress_enabled {
        if total > MAX_CMDLINE_BYTES - egress.len() {
            return None;
        }
        total += egress.len();
    }
    if extra_args.len() > MAX_CMDLINE_BYTES || extra_prefix_len > MAX_CMDLINE_BYTES - extra_args.len()
    {
        return None;
    }
    let extra_total = extra_prefix_len + extra_args.len();
    if extra_total > MAX_CMDLINE_BYTES || total > MAX_CMDLINE_BYTES - extra_total {
        return None;
    }
    total += extra_total;
    if total >= MAX_CMDLINE_BYTES {
        return None;
    }
    let final_len = total + 1;

    let mut buf: Vec<u8> = Vec::with_capacity(final_len);

    // Append base bytes, verifying no NUL byte is present.
    let mut i: usize = 0;
    while i < base.len()
        invariant
            i <= base.len(),
            buf@.len() == i,
            forall|k: int| 0 <= k < buf@.len() ==> buf@[k] != 0u8,
        decreases base.len() - i,
    {
        let b = base[i];
        if b == 0u8 {
            return None;
        }
        buf.push(b);
        i += 1;
    }

    if egress_enabled {
        let mut j: usize = 0;
        while j < egress.len()
            invariant
                j <= egress.len(),
                buf@.len() == base.len() + j,
                forall|k: int| 0 <= k < buf@.len() ==> buf@[k] != 0u8,
            decreases egress.len() - j,
        {
            let b = egress[j];
            if b == 0u8 {
                return None;
            }
            buf.push(b);
            j += 1;
        }
    }

    if !extra_args.is_empty() {
        buf.push(b' ');
        let mut m: usize = 0;
        while m < extra_args.len()
            invariant
                m <= extra_args.len(),
                buf@.len() == (if egress_enabled { base.len() + egress.len() } else { base.len() as int }) + 1 + m,
                forall|k: int| 0 <= k < buf@.len() ==> buf@[k] != 0u8,
            decreases extra_args.len() - m,
        {
            let b = extra_args[m];
            if b == 0u8 {
                return None;
            }
            buf.push(b);
            m += 1;
        }
    }

    buf.push(0u8);
    assert(buf@.len() == final_len);
    assert(valid_cmdline_bytes(buf@));
    Some(buf)
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_cmdline_with_and_without_egress() {
        let plain = build_linux_cmdline(false, b"").expect("plain cmdline");
        assert!(validate_cmdline_bytes(&plain));
        assert_eq!(plain.last(), Some(&0));
        let text = std::str::from_utf8(&plain[..plain.len() - 1]).unwrap();
        assert!(text.contains("root=/dev/vda"));
        assert!(text.contains("rootflags=discard"));
        assert!(text.contains("init=/usr/local/bin/kumoba-guest"));
        assert!(!text.contains("kumoba.egress=1"));

        let egress = build_linux_cmdline(true, b"quiet").expect("egress cmdline");
        assert!(validate_cmdline_bytes(&egress));
        let text = std::str::from_utf8(&egress[..egress.len() - 1]).unwrap();
        assert!(text.contains("kumoba.egress=1"));
        assert!(text.ends_with(" quiet"));
    }

    #[test]
    fn rejects_interior_nul_and_oversized_cmdline() {
        assert!(build_linux_cmdline(false, b"a\0b").is_none());
        let huge = vec![b'a'; MAX_CMDLINE_BYTES];
        assert!(build_linux_cmdline(false, &huge).is_none());
        assert!(!validate_cmdline_bytes(b""));
        assert!(!validate_cmdline_bytes(b"no-nul"));
        assert!(!validate_cmdline_bytes(b"mid\0nul\0"));
    }
}

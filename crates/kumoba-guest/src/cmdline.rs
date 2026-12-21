//! Pure, Verus-verified Linux kernel command-line parser used by `kumoba-guest`
//! when booting directly as PID 1 without `libkrun_init`.

use vstd::prelude::*;

verus! {

/// Returns whether the byte is treated as whitespace in `/proc/cmdline`.
pub open spec fn is_space_spec(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r'
}

fn is_space(b: u8) -> (res: bool)
    ensures
        res == is_space_spec(b),
{
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r'
}

/// Specification: `cmdline[start..end]` equals `token` and is delimited by
/// whitespace or buffer boundaries on both sides.
pub open spec fn token_matches_at(cmdline: Seq<u8>, token: Seq<u8>, start: int) -> bool {
    let end = start + token.len();
    0 <= start && end <= cmdline.len()
        && (start == 0 || is_space_spec(cmdline[start - 1]))
        && (end == cmdline.len() || is_space_spec(cmdline[end]))
        && cmdline.subrange(start, end) =~= token
}

/// Specification: `cmdline` contains `token` as a standalone whitespace-delimited token.
pub open spec fn has_token_spec(cmdline: Seq<u8>, token: Seq<u8>) -> bool {
    token.len() > 0 && exists|start: int| token_matches_at(cmdline, token, start)
}

fn slice_eq(cmdline: &[u8], start: usize, token: &[u8]) -> (eq: bool)
    requires
        start + token.len() <= cmdline.len(),
    ensures
        eq == (cmdline@.subrange(start as int, (start + token.len()) as int) =~= token@),
{
    let mut i: usize = 0;
    while i < token.len()
        invariant
            i <= token.len(),
            start + token.len() <= cmdline.len(),
            forall|k: int| 0 <= k < i ==> cmdline@[start as int + k] == token@[k],
        decreases token.len() - i,
    {
        if cmdline[start + i] != token[i] {
            assert(cmdline@.subrange(start as int, (start + token.len()) as int)[i as int]
                != token@[i as int]);
            return false;
        }
        i += 1;
    }
    true
}

/// Checks whether `cmdline` contains `token` as a standalone whitespace-delimited
/// token.
///
/// Formally verified to never panic or index out of bounds, and to return `true`
/// if and only if `token` appears delimited by start/end or ASCII whitespace.
pub fn has_token(cmdline: &[u8], token: &[u8]) -> (found: bool)
    ensures
        found == has_token_spec(cmdline@, token@),
{
    if token.is_empty() || token.len() > cmdline.len() {
        return false;
    }
    let last_start = cmdline.len() - token.len();
    let mut pos: usize = 0;
    while pos <= last_start
        invariant
            last_start == cmdline.len() - token.len(),
            token.len() > 0,
            pos <= last_start + 1,
            forall|s: int| 0 <= s < pos ==> !token_matches_at(cmdline@, token@, s),
        decreases (last_start + 1) - pos,
    {
        let left_ok = pos == 0 || is_space(cmdline[pos - 1]);
        let end = pos + token.len();
        let right_ok = end == cmdline.len() || is_space(cmdline[end]);
        if left_ok && right_ok && slice_eq(cmdline, pos, token) {
            assert(token_matches_at(cmdline@, token@, pos as int));
            return true;
        }
        pos += 1;
    }
    assert forall|s: int| !token_matches_at(cmdline@, token@, s) by {
        if 0 <= s && s + token@.len() <= cmdline@.len() {
            assert(s < pos);
        }
    };
    false
}

/// Returns whether `/proc/cmdline` enables the guest egress proxy (`kumoba.egress=1`).
pub fn has_egress_flag(cmdline: &[u8]) -> (enabled: bool)
    ensures
        enabled == has_token_spec(cmdline@, b"kumoba.egress=1"@),
{
    has_token(cmdline, b"kumoba.egress=1")
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_standalone_egress_flag() {
        assert!(has_egress_flag(b"kumoba.egress=1"));
        assert!(has_egress_flag(
            b"console=hvc0 root=/dev/vda rw kumoba.egress=1\n"
        ));
        assert!(has_egress_flag(b"kumoba.egress=1 root=/dev/vda"));
        assert!(has_egress_flag(b"a\tkumoba.egress=1\r\n"));
    }

    #[test]
    fn rejects_partial_or_missing_egress_flag() {
        assert!(!has_egress_flag(b""));
        assert!(!has_egress_flag(b"root=/dev/vda rw"));
        assert!(!has_egress_flag(b"kumoba.egress=0"));
        assert!(!has_egress_flag(b"kumoba.egress=10"));
        assert!(!has_egress_flag(b"notkumoba.egress=1"));
    }
}

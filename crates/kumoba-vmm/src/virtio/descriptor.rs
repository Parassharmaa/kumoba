//! Bounded reads of guest supplied descriptor buffers.

use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

pub(crate) fn append_guest_bytes(
    mem: &GuestMemoryMmap,
    output: &mut Vec<u8>,
    addr: GuestAddress,
    len: u32,
    max_chain_bytes: usize,
) -> bool {
    let Ok(len) = usize::try_from(len) else {
        return false;
    };
    let Some(total) = output.len().checked_add(len) else {
        return false;
    };
    if len == 0 {
        return true;
    }
    if total > max_chain_bytes || !GuestMemoryBackend::check_range(mem, addr, len) {
        return false;
    }
    if output.try_reserve_exact(len).is_err() {
        return false;
    }
    let old_len = output.len();
    output.resize(total, 0);
    if mem.read_slice(&mut output[old_len..], addr).is_err() {
        output.truncate(old_len);
        return false;
    }
    true
}

pub(crate) fn valid_guest_buffers(
    mem: &GuestMemoryMmap,
    descs: &[(GuestAddress, u32, bool)],
    max_chain_bytes: usize,
) -> bool {
    let mut total = 0usize;
    for &(addr, len, _) in descs {
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        let Some(next) = total.checked_add(len) else {
            return false;
        };
        if next > max_chain_bytes || (len != 0 && !GuestMemoryBackend::check_range(mem, addr, len))
        {
            return false;
        }
        total = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_large_descriptor_without_allocating() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        let mut output = Vec::new();
        assert!(!append_guest_bytes(
            &mem,
            &mut output,
            GuestAddress(4090),
            u32::MAX,
            usize::MAX
        ));
        assert!(output.is_empty());
    }

    #[test]
    fn rejects_aggregate_over_budget_and_accepts_valid_bytes() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        mem.write_slice(b"abcdefgh", GuestAddress(0)).unwrap();
        let mut output = Vec::new();
        assert!(append_guest_bytes(&mem, &mut output, GuestAddress(0), 4, 7));
        assert!(!append_guest_bytes(
            &mem,
            &mut output,
            GuestAddress(4),
            4,
            7
        ));
        assert_eq!(output, b"abcd");
        assert!(append_guest_bytes(&mem, &mut output, GuestAddress(4), 4, 8));
        assert_eq!(output, b"abcdefgh");
    }

    #[test]
    fn validates_block_buffers_before_io() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4096)]).unwrap();
        assert!(valid_guest_buffers(&mem, &[(GuestAddress(0), 4, false)], 4));
        assert!(!valid_guest_buffers(
            &mem,
            &[(GuestAddress(4090), u32::MAX, false)],
            usize::MAX
        ));
        assert!(!valid_guest_buffers(
            &mem,
            &[(GuestAddress(0), 4, false), (GuestAddress(4), 4, false)],
            7
        ));
    }
}

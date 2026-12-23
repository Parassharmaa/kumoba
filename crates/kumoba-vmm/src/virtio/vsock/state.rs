//! Verus-verified Virtio-vsock stream credit accounting, backpressure, and
//! half-close / zero-credit EOF state machine.
//!
//! Formally proves the invariants that prevent the classic vsock close and flow
//! control bugs:
//! - Host-to-guest sends never exceed available peer credit (under wrapping 32-bit
//!   Virtio byte counters `tx_cnt - peer_fwd_cnt`).
//! - When peer credit is zero, the proxy peeks (`MSG_PEEK`) instead of discarding
//!   or stalling on EOF: an empty EOF emits `SHUTDOWN_SEND` without consuming
//!   credit, while queued bytes wait for the next `CREDIT_UPDATE`.
//! - Half-close (`SHUTDOWN_SEND` / `SHUTDOWN_RCV`) is idempotent and preserves
//!   the opposite direction until both halves close or `RST` arrives.

use vstd::prelude::*;

verus! {

/// Default host receive buffer window advertised to the guest (256 KiB).
pub const HOST_BUF_ALLOC: u32 = 256 * 1024;

/// `VIRTIO_VSOCK_SHUTDOWN_RCV` flag bit: peer will not receive further data.
pub const SHUTDOWN_RCV: u32 = 1;

/// `VIRTIO_VSOCK_SHUTDOWN_SEND` flag bit: peer will not send further data.
pub const SHUTDOWN_SEND: u32 = 2;

/// Lifecycle phase of a single Virtio-vsock stream connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnPhase {
    /// Host sent `OP_REQUEST` to guest and awaits `OP_RESPONSE`.
    Connecting,
    /// Handshake complete; bidirectional stream traffic may flow.
    Established,
    /// Connection is shutting down or reset and should be reaped once drained.
    Closed,
}

/// Decision returned by `plan_host_read` when a host Unix socket is readable or
/// reports `POLLHUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostReadAction {
    /// Read up to `max_len` bytes from the host socket and forward as `OP_RW`.
    DeliverBytes {
        /// Strict upper bound (`1 <= max_len <= peer_credit` and `<= rx_buf_cap`).
        max_len: u32,
    },
    /// Peer credit is zero: issue a non-consuming 1-byte `MSG_PEEK` so an empty
    /// EOF still emits `SHUTDOWN_SEND` while queued bytes wait for credit.
    PeekForZeroCreditEof,
    /// Do not read (connection not established, host EOF already sent, guest
    /// disabled RX, or no RX buffer capacity available).
    Skip,
}

/// Action returned when the guest sends `VIRTIO_VSOCK_OP_SHUTDOWN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestShutdownAction {
    /// Whether the host should call `shutdown(fd, SHUT_WR)` on the Unix socket.
    pub shutdown_host_write: bool,
    /// Whether both directions are now closed and the host should emit `OP_RST`
    /// and remove the connection.
    pub close_connection: bool,
}

/// Pure, Verus-verified state for a single Virtio-vsock stream connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsockConnState {
    /// Current lifecycle phase.
    pub phase: ConnPhase,
    /// Host -> guest bytes transmitted (wrapping 32-bit counter).
    pub tx_cnt: u32,
    /// Last `fwd_cnt` reported by the guest (wrapping 32-bit counter).
    pub peer_fwd_cnt: u32,
    /// Last `buf_alloc` reported by the guest.
    pub peer_buf_alloc: u32,
    /// Guest -> host bytes forwarded to the host Unix socket (wrapping 32-bit).
    pub fwd_cnt: u32,
    /// Host receive buffer window advertised to the guest.
    pub buf_alloc: u32,
    /// True once the host has observed EOF and emitted `SHUTDOWN_SEND` to guest.
    pub host_eof_sent: bool,
    /// True once the guest sent `SHUTDOWN_SEND` (guest will send no more data).
    pub guest_send_closed: bool,
    /// True once the guest sent `SHUTDOWN_RCV` (guest will receive no more data).
    pub guest_recv_closed: bool,
}

/// Wrapping 32-bit subtraction `a.wrapping_sub(b)` in mathematical spec form.
pub open spec fn wrap_sub_u32(a: u32, b: u32) -> u32 {
    if a >= b {
        (a - b) as u32
    } else {
        (a as int + 0x1_0000_0000int - b as int) as u32
    }
}

/// Wrapping 32-bit addition `a.wrapping_add(b)` in mathematical spec form.
pub open spec fn wrap_add_u32(a: u32, b: u32) -> u32 {
    if a as int + b as int <= u32::MAX as int {
        (a + b) as u32
    } else {
        (a as int + b as int - 0x1_0000_0000int) as u32
    }
}

/// Specification of currently available peer receive credit.
pub open spec fn peer_credit_spec(s: VsockConnState) -> u32 {
    let in_flight = wrap_sub_u32(s.tx_cnt, s.peer_fwd_cnt);
    if s.peer_buf_alloc > in_flight {
        (s.peer_buf_alloc - in_flight) as u32
    } else {
        0u32
    }
}

impl VsockConnState {
    /// Creates a connection initiated by the host (`Connecting`, awaiting `OP_RESPONSE`).
    #[must_use]
    pub fn new_connecting() -> (s: Self)
        ensures
            s.phase == ConnPhase::Connecting,
            s.tx_cnt == 0,
            s.peer_fwd_cnt == 0,
            s.peer_buf_alloc == 0,
            s.fwd_cnt == 0,
            s.buf_alloc == HOST_BUF_ALLOC,
            !s.host_eof_sent,
            !s.guest_send_closed,
            !s.guest_recv_closed,
    {
        Self {
            phase: ConnPhase::Connecting,
            tx_cnt: 0,
            peer_fwd_cnt: 0,
            peer_buf_alloc: 0,
            fwd_cnt: 0,
            buf_alloc: HOST_BUF_ALLOC,
            host_eof_sent: false,
            guest_send_closed: false,
            guest_recv_closed: false,
        }
    }

    /// Creates a connection initiated by the guest (`Established`, after host
    /// connects to the target Unix socket and replies `OP_RESPONSE`).
    #[must_use]
    pub fn new_established(peer_buf_alloc: u32, peer_fwd_cnt: u32) -> (s: Self)
        ensures
            s.phase == ConnPhase::Established,
            s.peer_buf_alloc == peer_buf_alloc,
            s.peer_fwd_cnt == peer_fwd_cnt,
            s.tx_cnt == 0,
            s.fwd_cnt == 0,
            s.buf_alloc == HOST_BUF_ALLOC,
            !s.host_eof_sent,
            !s.guest_send_closed,
            !s.guest_recv_closed,
    {
        Self {
            phase: ConnPhase::Established,
            tx_cnt: 0,
            peer_fwd_cnt,
            peer_buf_alloc,
            fwd_cnt: 0,
            buf_alloc: HOST_BUF_ALLOC,
            host_eof_sent: false,
            guest_send_closed: false,
            guest_recv_closed: false,
        }
    }

    /// Computes remaining peer receive credit using wrapping 32-bit Virtio
    /// counters (`peer_buf_alloc.saturating_sub(tx_cnt.wrapping_sub(peer_fwd_cnt))`).
    #[must_use]
    pub fn peer_credit(&self) -> (credit: u32)
        ensures
            credit == peer_credit_spec(*self),
            credit <= self.peer_buf_alloc,
    {
        let in_flight = self.tx_cnt.wrapping_sub(self.peer_fwd_cnt);
        self.peer_buf_alloc.saturating_sub(in_flight)
    }

    /// Transitions a host-initiated connection to `Established` upon receiving
    /// `OP_RESPONSE` from the guest.
    pub fn on_guest_response(&mut self, peer_buf_alloc: u32, peer_fwd_cnt: u32) -> (ok: bool)
        ensures
            ok == (old(self).phase == ConnPhase::Connecting),
            ok ==> (final(self).phase == ConnPhase::Established
                && final(self).peer_buf_alloc == peer_buf_alloc
                && final(self).peer_fwd_cnt == peer_fwd_cnt),
            !ok ==> (*final(self) == *old(self)),
    {
        if !matches!(self.phase, ConnPhase::Connecting) {
            return false;
        }
        self.phase = ConnPhase::Established;
        self.peer_buf_alloc = peer_buf_alloc;
        self.peer_fwd_cnt = peer_fwd_cnt;
        true
    }

    /// Updates peer credit state from any incoming packet header (`buf_alloc`, `fwd_cnt`).
    pub fn on_peer_credit(&mut self, peer_buf_alloc: u32, peer_fwd_cnt: u32)
        ensures
            final(self).peer_buf_alloc == peer_buf_alloc,
            final(self).peer_fwd_cnt == peer_fwd_cnt,
            final(self).phase == old(self).phase,
            final(self).tx_cnt == old(self).tx_cnt,
            final(self).host_eof_sent == old(self).host_eof_sent,
    {
        self.peer_buf_alloc = peer_buf_alloc;
        self.peer_fwd_cnt = peer_fwd_cnt;
    }

    /// Decides what action to take when the host Unix socket is readable or has
    /// `POLLHUP`, given an available guest RX buffer capacity `rx_buf_cap`.
    ///
    /// Formally guarantees:
    /// - Never returns `DeliverBytes { max_len }` with `max_len == 0` or `max_len > peer_credit`.
    /// - When `peer_credit == 0` on an established, open stream, returns
    ///   `PeekForZeroCreditEof` so empty EOFs still emit `SHUTDOWN_SEND` without
    ///   losing queued data.
    #[must_use]
    pub fn plan_host_read(&self, rx_buf_cap: u32) -> (action: HostReadAction)
        ensures
            match action {
                HostReadAction::DeliverBytes { max_len } => {
                    &&& self.phase == ConnPhase::Established
                    &&& !self.host_eof_sent
                    &&& !self.guest_recv_closed
                    &&& 1 <= max_len
                    &&& max_len <= peer_credit_spec(*self)
                    &&& max_len <= rx_buf_cap
                }
                HostReadAction::PeekForZeroCreditEof => {
                    &&& self.phase == ConnPhase::Established
                    &&& !self.host_eof_sent
                    &&& !self.guest_recv_closed
                    &&& peer_credit_spec(*self) == 0
                }
                HostReadAction::Skip => {
                    self.phase != ConnPhase::Established
                        || self.host_eof_sent
                        || self.guest_recv_closed
                        || (peer_credit_spec(*self) > 0 && rx_buf_cap == 0)
                }
            },
    {
        if !matches!(self.phase, ConnPhase::Established)
            || self.host_eof_sent
            || self.guest_recv_closed
        {
            return HostReadAction::Skip;
        }
        let credit = self.peer_credit();
        if credit == 0 {
            return HostReadAction::PeekForZeroCreditEof;
        }
        if rx_buf_cap == 0 {
            return HostReadAction::Skip;
        }
        let max_len = if credit < rx_buf_cap { credit } else { rx_buf_cap };
        HostReadAction::DeliverBytes { max_len }
    }

    /// Records `bytes` transmitted from host to guest as `OP_RW`.
    ///
    /// Requires `bytes <= peer_credit()`, proving the host never exceeds the
    /// guest's advertised buffer window and that remaining credit decreases by
    /// exactly `bytes`.
    pub fn record_host_sent(&mut self, bytes: u32)
        requires
            bytes <= peer_credit_spec(*old(self)),
        ensures
            final(self).tx_cnt == wrap_add_u32(old(self).tx_cnt, bytes),
            peer_credit_spec(*final(self)) == peer_credit_spec(*old(self)) - bytes,
            final(self).phase == old(self).phase,
    {
        let old_tx = self.tx_cnt;
        let new_tx = old_tx.wrapping_add(bytes);
        self.tx_cnt = new_tx;
        proof {
            if bytes > 0 {
                let old_fwd = self.peer_fwd_cnt;
                let old_alloc = self.peer_buf_alloc;
                let old_inflight = wrap_sub_u32(old_tx, old_fwd);
                let new_inflight = wrap_sub_u32(new_tx, old_fwd);
                assert(old_alloc > old_inflight);
                assert(old_inflight as int + bytes as int <= old_alloc as int);
                assert(old_inflight as int + bytes as int <= u32::MAX as int);
                assert(new_inflight as int == old_inflight as int + bytes as int);
            }
        };
    }

    /// Records `bytes` forwarded from guest to host Unix socket.
    pub fn record_guest_forwarded(&mut self, bytes: u32)
        ensures
            final(self).fwd_cnt == wrap_add_u32(old(self).fwd_cnt, bytes),
            final(self).phase == old(self).phase,
    {
        self.fwd_cnt = self.fwd_cnt.wrapping_add(bytes);
    }

    /// Records host-side EOF on the Unix socket.
    ///
    /// Returns `true` if `VIRTIO_VSOCK_OP_SHUTDOWN` (`SHUTDOWN_SEND`) should be
    /// sent to the guest. Guaranteed idempotent (returns `true` at most once).
    pub fn on_host_eof(&mut self) -> (send_shutdown: bool)
        ensures
            final(self).host_eof_sent,
            send_shutdown == (old(self).phase == ConnPhase::Established && !old(self).host_eof_sent),
            (final(self).host_eof_sent && final(self).guest_send_closed) ==> final(self).phase == ConnPhase::Closed,
    {
        if !matches!(self.phase, ConnPhase::Established) || self.host_eof_sent {
            self.host_eof_sent = true;
            if self.guest_send_closed {
                self.phase = ConnPhase::Closed;
            }
            return false;
        }
        self.host_eof_sent = true;
        if self.guest_send_closed {
            self.phase = ConnPhase::Closed;
        }
        true
    }

    /// Handles an incoming `VIRTIO_VSOCK_OP_SHUTDOWN` packet from the guest.
    pub fn on_guest_shutdown(&mut self, flags: u32) -> (action: GuestShutdownAction)
        ensures
            ((flags & SHUTDOWN_SEND) != 0) ==> final(self).guest_send_closed,
            ((flags & SHUTDOWN_RCV) != 0) ==> final(self).guest_recv_closed,
            action.close_connection ==> final(self).phase == ConnPhase::Closed,
    {
        let mut shutdown_host_write = false;
        if (flags & SHUTDOWN_SEND) != 0 && !self.guest_send_closed {
            self.guest_send_closed = true;
            shutdown_host_write = true;
        }
        if (flags & SHUTDOWN_RCV) != 0 {
            self.guest_recv_closed = true;
        }
        let close_connection =
            (self.guest_send_closed && (self.host_eof_sent || self.guest_recv_closed))
                || self.phase == ConnPhase::Closed;
        if close_connection {
            self.phase = ConnPhase::Closed;
        }
        GuestShutdownAction {
            shutdown_host_write,
            close_connection,
        }
    }

    /// Marks the connection closed upon `OP_RST` or unrecoverable socket error.
    pub fn reset(&mut self)
        ensures
            final(self).phase == ConnPhase::Closed,
    {
        self.phase = ConnPhase::Closed;
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_accounting_handles_wraparound_and_zero_credit_eof() {
        let mut c = VsockConnState::new_established(4096, u32::MAX - 100);
        c.tx_cnt = u32::MAX - 100;
        assert_eq!(c.peer_credit(), 4096);

        // Send 200 bytes across the u32 wrap boundary.
        assert_eq!(
            c.plan_host_read(200),
            HostReadAction::DeliverBytes { max_len: 200 }
        );
        c.record_host_sent(200);
        assert_eq!(c.peer_credit(), 3896);

        // Drain all remaining credit -> zero credit triggers peek, not drop.
        c.record_host_sent(3896);
        assert_eq!(c.peer_credit(), 0);
        assert_eq!(c.plan_host_read(1024), HostReadAction::PeekForZeroCreditEof);

        // Empty EOF on zero credit still sends SHUTDOWN_SEND once.
        assert!(c.on_host_eof());
        assert!(!c.on_host_eof());
        assert_eq!(c.plan_host_read(1024), HostReadAction::Skip);
    }

    #[test]
    fn half_close_preserves_opposite_direction_until_both_close() {
        let mut c = VsockConnState::new_established(4096, 0);
        let act = c.on_guest_shutdown(SHUTDOWN_SEND);
        assert!(act.shutdown_host_write);
        assert!(!act.close_connection);
        assert_eq!(c.phase, ConnPhase::Established);
        // Host can still deliver bytes to guest after guest closes its write half.
        assert_eq!(
            c.plan_host_read(1024),
            HostReadAction::DeliverBytes { max_len: 1024 }
        );
        // Once host hits EOF too, connection closes.
        assert!(c.on_host_eof());
        assert_eq!(c.phase, ConnPhase::Closed);
    }
}

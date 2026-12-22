//! `virtio-vsock` device (`VIRTIO_ID_VSOCK = 19`, guest CID 3) bridging
//! `AGENT_PORT` and optional `EGRESS_PORT` to host Unix domain sockets.

pub mod state;

use crate::{
    Result, VmmError,
    virtio::{
        VIRTIO_F_VERSION_1,
        descriptor::append_guest_bytes,
        device_id,
        mmio::{InterruptTrigger, VirtioDevice},
        queue::DescriptorWalkBudget,
        vsock::state::{ConnPhase, HostReadAction, SHUTDOWN_SEND, VsockConnState},
    },
};
use std::{
    collections::{HashMap, VecDeque},
    io::{ErrorKind, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// Host CID defined by Virtio-vsock (`VMADDR_CID_HOST = 2`).
pub const HOST_CID: u64 = 2;
/// Guest CID used by kumoba sandboxes.
pub const GUEST_CID: u64 = 3;

const VSOCK_HDR_LEN: usize = 44;
const VIRTIO_VSOCK_TYPE_STREAM: u16 = 1;

const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;

const RX_QUEUE: usize = 0;
const TX_QUEUE: usize = 1;
const QUEUE_SIZES: &[u16] = &[256, 256, 16];
const MAX_RX_PAYLOAD: usize = 64 * 1024;
const MAX_TX_CHAIN_BYTES: usize = VSOCK_HDR_LEN + MAX_RX_PAYLOAD;
const MAX_WRITE_BUF: usize = 512 * 1024;
const EPHEMERAL_HOST_PORT_START: u32 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ConnKey {
    host_port: u32,
    guest_port: u32,
}

type RxChain = (u16, Vec<(GuestAddress, u32, bool)>);

#[derive(Debug, Clone, Copy)]
struct VsockHeader {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    kind: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl VsockHeader {
    fn from_bytes(b: &[u8; VSOCK_HDR_LEN]) -> Self {
        Self {
            src_cid: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            dst_cid: u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            src_port: u32::from_le_bytes([b[16], b[17], b[18], b[19]]),
            dst_port: u32::from_le_bytes([b[20], b[21], b[22], b[23]]),
            len: u32::from_le_bytes([b[24], b[25], b[26], b[27]]),
            kind: u16::from_le_bytes([b[28], b[29]]),
            op: u16::from_le_bytes([b[30], b[31]]),
            flags: u32::from_le_bytes([b[32], b[33], b[34], b[35]]),
            buf_alloc: u32::from_le_bytes([b[36], b[37], b[38], b[39]]),
            fwd_cnt: u32::from_le_bytes([b[40], b[41], b[42], b[43]]),
        }
    }

    fn to_bytes(self) -> [u8; VSOCK_HDR_LEN] {
        let mut b = [0u8; VSOCK_HDR_LEN];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.kind.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }

    fn control(key: ConnKey, op: u16, flags: u32, buf_alloc: u32, fwd_cnt: u32) -> Self {
        Self {
            src_cid: HOST_CID,
            dst_cid: GUEST_CID,
            src_port: key.host_port,
            dst_port: key.guest_port,
            len: 0,
            kind: VIRTIO_VSOCK_TYPE_STREAM,
            op,
            flags,
            buf_alloc,
            fwd_cnt,
        }
    }
}

struct UnixConn {
    stream: UnixStream,
    state: VsockConnState,
    /// Buffered guest -> host bytes waiting for Unix socket writability.
    write_buf: VecDeque<u8>,
    /// Deferred `shutdown(SHUT_WR)` once `write_buf` drains.
    pending_host_shutdown_wr: bool,
}

impl UnixConn {
    fn new(stream: UnixStream, state: VsockConnState) -> Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            state,
            write_buf: VecDeque::new(),
            pending_host_shutdown_wr: false,
        })
    }

    fn flush_writes(&mut self) -> std::io::Result<usize> {
        let mut flushed = 0usize;
        while !self.write_buf.is_empty() {
            let (first, _) = self.write_buf.as_slices();
            match self.stream.write(first) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        ErrorKind::WriteZero,
                        "unix socket write returned 0",
                    ));
                }
                Ok(n) => {
                    self.write_buf.drain(..n);
                    flushed += n;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if self.write_buf.is_empty() && self.pending_host_shutdown_wr {
            self.pending_host_shutdown_wr = false;
            let _ = self.stream.shutdown(Shutdown::Write);
        }
        Ok(flushed)
    }
}

/// Result of attempting to read from a host Unix socket according to `VsockConnState`.
#[derive(Debug, PartialEq, Eq)]
enum SocketReadOutcome {
    Data(Vec<u8>),
    Eof,
    WaitForCredit,
    WouldBlock,
    Skip,
}

fn read_socket_for_guest(
    fd: RawFd,
    state: &VsockConnState,
    rx_buf_cap: u32,
) -> std::io::Result<SocketReadOutcome> {
    match state.plan_host_read(rx_buf_cap) {
        HostReadAction::Skip => Ok(SocketReadOutcome::Skip),
        HostReadAction::PeekForZeroCreditEof => loop {
            let mut byte = [0u8; 1];
            // SAFETY: Valid non-blocking MSG_PEEK into a 1-byte stack buffer.
            let n = unsafe {
                libc::recv(
                    fd,
                    byte.as_mut_ptr().cast::<libc::c_void>(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n == 0 {
                return Ok(SocketReadOutcome::Eof);
            }
            if n > 0 {
                return Ok(SocketReadOutcome::WaitForCredit);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == ErrorKind::WouldBlock {
                return Ok(SocketReadOutcome::WouldBlock);
            }
            return Err(err);
        },
        HostReadAction::DeliverBytes { max_len } => {
            let cap = usize::try_from(max_len).unwrap_or(0).min(MAX_RX_PAYLOAD);
            let mut buf = vec![0u8; cap];
            loop {
                // SAFETY: Valid non-blocking recv into `buf[..cap]`.
                let n = unsafe {
                    libc::recv(
                        fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        cap,
                        libc::MSG_DONTWAIT,
                    )
                };
                if n == 0 {
                    return Ok(SocketReadOutcome::Eof);
                }
                if n > 0 {
                    let count = usize::try_from(n).unwrap_or(0);
                    buf.truncate(count);
                    return Ok(SocketReadOutcome::Data(buf));
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == ErrorKind::WouldBlock {
                    return Ok(SocketReadOutcome::WouldBlock);
                }
                return Err(err);
            }
        }
    }
}

/// Configured port mapping between a vsock port and a host Unix socket.
#[derive(Debug, Clone)]
pub struct VsockUnixPort {
    /// Guest or host vsock port number.
    pub port: u32,
    /// Host Unix domain socket path.
    pub path: PathBuf,
    /// If `true`, host listens on `path` and forwards incoming host connections
    /// to guest `port` (`AGENT_PORT`). If `false`, guest connects to `port` and
    /// host dials `path` (`EGRESS_PORT`).
    pub listen: bool,
}

struct WakePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakePipe {
    fn new() -> Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: Standard pipe creation on Unix.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(VmmError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `fds` are freshly created valid pipe descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_nonblocking_cloexec(read_fd.as_raw_fd())?;
        set_nonblocking_cloexec(write_fd.as_raw_fd())?;
        Ok(Self { read_fd, write_fd })
    }

    fn wake(&self) {
        let b = [1u8; 1];
        // SAFETY: Best-effort single-byte write to non-blocking wakeup pipe.
        unsafe {
            let _ = libc::write(self.write_fd.as_raw_fd(), b.as_ptr().cast(), 1);
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: Non-blocking drain of wakeup pipe.
            let n =
                unsafe { libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

fn set_nonblocking_cloexec(fd: RawFd) -> Result<()> {
    // SAFETY: Standard fcntl calls on an owned pipe fd.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(VmmError::Io(std::io::Error::last_os_error()));
        }
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 || libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(VmmError::Io(std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

const VIRTIO_VSOCK_EVENT_TRANSPORT_RESET: u32 = 0;

struct VsockEngine {
    mem: Arc<GuestMemoryMmap>,
    rx_queue: Queue,
    event_queue: Option<Queue>,
    interrupt: Arc<InterruptTrigger>,
    listeners: Vec<(u32, UnixListener)>,
    connect_ports: HashMap<u32, PathBuf>,
    connections: HashMap<ConnKey, UnixConn>,
    pending_ctrl: VecDeque<(VsockHeader, Vec<u8>)>,
    next_host_port: u32,
}

impl VsockEngine {
    fn inject_transport_reset(&mut self) -> Result<()> {
        let Some(event_q) = self.event_queue.as_mut() else {
            return Ok(());
        };
        let mem = self.mem.as_ref();
        if let Some(chain) = event_q.pop_descriptor_chain(mem) {
            let head = chain.head_index();
            let mut wrote = false;
            for desc in chain {
                if desc.is_write_only() && desc.len() >= 4 {
                    let event_bytes = VIRTIO_VSOCK_EVENT_TRANSPORT_RESET.to_le_bytes();
                    if mem.write_slice(&event_bytes, desc.addr()).is_ok() {
                        wrote = true;
                        break;
                    }
                }
            }
            let used_len = if wrote { 4 } else { 0 };
            let _ = event_q.add_used(mem, head, used_len);
            self.interrupt.signal_used_queue()?;
        }
        Ok(())
    }
    fn alloc_host_port(&mut self) -> u32 {
        let port = self.next_host_port;
        self.next_host_port = self.next_host_port.wrapping_add(1);
        if self.next_host_port < EPHEMERAL_HOST_PORT_START {
            self.next_host_port = EPHEMERAL_HOST_PORT_START;
        }
        port
    }

    fn enqueue_ctrl(&mut self, hdr: VsockHeader) {
        self.pending_ctrl.push_back((hdr, Vec::new()));
    }

    fn handle_tx_packet(&mut self, hdr: VsockHeader, payload: &[u8]) {
        if hdr.kind != VIRTIO_VSOCK_TYPE_STREAM {
            return;
        }
        let key = ConnKey {
            host_port: hdr.dst_port,
            guest_port: hdr.src_port,
        };
        match hdr.op {
            OP_REQUEST => {
                if let Some(path) = self.connect_ports.get(&hdr.dst_port).cloned()
                    && let Ok(stream) = UnixStream::connect(&path)
                {
                    let state = VsockConnState::new_established(hdr.buf_alloc, hdr.fwd_cnt);
                    if let Ok(conn) = UnixConn::new(stream, state) {
                        let resp = VsockHeader::control(
                            key,
                            OP_RESPONSE,
                            0,
                            conn.state.buf_alloc,
                            conn.state.fwd_cnt,
                        );
                        self.connections.insert(key, conn);
                        self.enqueue_ctrl(resp);
                        return;
                    }
                }
                self.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
            }
            OP_RESPONSE => {
                if let Some(conn) = self.connections.get_mut(&key) {
                    if !conn.state.on_guest_response(hdr.buf_alloc, hdr.fwd_cnt) {
                        conn.state.reset();
                        self.connections.remove(&key);
                        self.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
                    }
                } else {
                    self.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
                }
            }
            OP_RW => {
                let mut reset_needed = false;
                if let Some(conn) = self.connections.get_mut(&key) {
                    conn.state.on_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                    if conn.state.phase != ConnPhase::Established
                        || conn.write_buf.len().saturating_add(payload.len()) > MAX_WRITE_BUF
                    {
                        reset_needed = true;
                    } else {
                        conn.write_buf.extend(payload);
                        match conn.flush_writes() {
                            Ok(flushed) => {
                                if let Ok(flushed_u32) = u32::try_from(flushed)
                                    && flushed_u32 > 0
                                {
                                    conn.state.record_guest_forwarded(flushed_u32);
                                    let credit = VsockHeader::control(
                                        key,
                                        OP_CREDIT_UPDATE,
                                        0,
                                        conn.state.buf_alloc,
                                        conn.state.fwd_cnt,
                                    );
                                    self.enqueue_ctrl(credit);
                                }
                            }
                            Err(_) => reset_needed = true,
                        }
                    }
                } else {
                    reset_needed = true;
                }
                if reset_needed {
                    self.connections.remove(&key);
                    self.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
                }
            }
            OP_SHUTDOWN => {
                let mut rst_hdr = None;
                if let Some(conn) = self.connections.get_mut(&key) {
                    conn.state.on_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                    let action = conn.state.on_guest_shutdown(hdr.flags);
                    if action.shutdown_host_write {
                        if conn.write_buf.is_empty() {
                            let _ = conn.stream.shutdown(Shutdown::Write);
                        } else {
                            conn.pending_host_shutdown_wr = true;
                        }
                    }
                    if action.close_connection {
                        rst_hdr = Some(VsockHeader::control(
                            key,
                            OP_RST,
                            0,
                            conn.state.buf_alloc,
                            conn.state.fwd_cnt,
                        ));
                    }
                }
                if let Some(rst) = rst_hdr {
                    self.connections.remove(&key);
                    self.enqueue_ctrl(rst);
                }
            }
            OP_RST => {
                self.connections.remove(&key);
            }
            OP_CREDIT_UPDATE => {
                if let Some(conn) = self.connections.get_mut(&key) {
                    conn.state.on_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                }
            }
            OP_CREDIT_REQUEST => {
                if let Some(conn) = self.connections.get_mut(&key) {
                    conn.state.on_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                    let credit = VsockHeader::control(
                        key,
                        OP_CREDIT_UPDATE,
                        0,
                        conn.state.buf_alloc,
                        conn.state.fwd_cnt,
                    );
                    self.enqueue_ctrl(credit);
                }
            }
            _ => {}
        }
    }

    fn accept_listeners(&mut self) {
        let mut accepted = Vec::new();
        for &(guest_port, ref listener) in &self.listeners {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => accepted.push((guest_port, stream)),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        for (guest_port, stream) in accepted {
            let host_port = self.alloc_host_port();
            let key = ConnKey {
                host_port,
                guest_port,
            };
            let state = VsockConnState::new_connecting();
            if let Ok(conn) = UnixConn::new(stream, state) {
                let req = VsockHeader::control(
                    key,
                    OP_REQUEST,
                    0,
                    conn.state.buf_alloc,
                    conn.state.fwd_cnt,
                );
                self.connections.insert(key, conn);
                self.enqueue_ctrl(req);
            }
        }
    }

    fn flush_all_writes(&mut self) {
        let keys: Vec<ConnKey> = self.connections.keys().copied().collect();
        let mut failed = Vec::new();
        let mut updates = Vec::new();
        for key in keys {
            if let Some(conn) = self.connections.get_mut(&key)
                && !conn.write_buf.is_empty()
            {
                match conn.flush_writes() {
                    Ok(flushed) => {
                        if let Ok(flushed_u32) = u32::try_from(flushed)
                            && flushed_u32 > 0
                        {
                            conn.state.record_guest_forwarded(flushed_u32);
                            updates.push(VsockHeader::control(
                                key,
                                OP_CREDIT_UPDATE,
                                0,
                                conn.state.buf_alloc,
                                conn.state.fwd_cnt,
                            ));
                        }
                    }
                    Err(_) => failed.push(key),
                }
            }
        }
        for hdr in updates {
            self.enqueue_ctrl(hdr);
        }
        for key in failed {
            self.connections.remove(&key);
            self.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
        }
    }

    fn write_rx_packet(
        mem: &GuestMemoryMmap,
        descs: &[(GuestAddress, u32, bool)],
        hdr: &VsockHeader,
        payload: &[u8],
    ) -> Option<u32> {
        let hdr_bytes = hdr.to_bytes();
        let total_needed = VSOCK_HDR_LEN + payload.len();
        let mut remaining_hdr = &hdr_bytes[..];
        let mut remaining_payload = payload;
        let mut written: usize = 0;

        for &(addr, len, write_only) in descs {
            if !write_only {
                continue;
            }
            let mut dst_off: u64 = 0;
            let mut avail = usize::try_from(len).unwrap_or(0);
            if !remaining_hdr.is_empty() && avail > 0 {
                let n = avail.min(remaining_hdr.len());
                mem.write_slice(&remaining_hdr[..n], GuestAddress(addr.0 + dst_off))
                    .ok()?;
                remaining_hdr = &remaining_hdr[n..];
                dst_off += u64::try_from(n).unwrap_or(0);
                avail -= n;
                written += n;
            }
            if remaining_hdr.is_empty() && !remaining_payload.is_empty() && avail > 0 {
                let n = avail.min(remaining_payload.len());
                mem.write_slice(&remaining_payload[..n], GuestAddress(addr.0 + dst_off))
                    .ok()?;
                remaining_payload = &remaining_payload[n..];
                written += n;
            }
            if written == total_needed {
                break;
            }
        }
        if written == total_needed {
            u32::try_from(written).ok()
        } else {
            None
        }
    }

    fn rx_chain_payload_cap(descs: &[(GuestAddress, u32, bool)]) -> u32 {
        let mut total: usize = 0;
        for &(_, len, write_only) in descs {
            if write_only {
                total = total.saturating_add(usize::try_from(len).unwrap_or(0));
            }
        }
        let payload_cap = total.saturating_sub(VSOCK_HDR_LEN).min(MAX_RX_PAYLOAD);
        u32::try_from(payload_cap).unwrap_or(u32::MAX)
    }

    fn collect_rx_chain(&mut self) -> Option<RxChain> {
        let mem = self.mem.as_ref();
        let queue_size = self.rx_queue.size();
        let chain = self.rx_queue.pop_descriptor_chain(mem)?;
        let head = chain.head_index();
        let mut budget = DescriptorWalkBudget::new(queue_size);
        let mut descs = Vec::new();
        for desc in chain {
            if !budget.step(head) {
                break;
            }
            descs.push((desc.addr(), desc.len(), desc.is_write_only()));
        }
        Some((head, descs))
    }

    /// Drains control packets and readable Unix sockets into the guest RX queue.
    fn drive_rx(&mut self) -> Result<()> {
        let mut used_any = false;

        // 1. Deliver queued control packets first.
        while let Some((hdr, payload_len)) = self.pending_ctrl.front().map(|(h, p)| (*h, p.len())) {
            let Some((head, descs)) = self.collect_rx_chain() else {
                break;
            };
            if Self::rx_chain_payload_cap(&descs) as usize >= payload_len {
                let (_, payload) = self.pending_ctrl.pop_front().unwrap();
                if let Some(used_len) =
                    Self::write_rx_packet(self.mem.as_ref(), &descs, &hdr, &payload)
                {
                    let _ = self.rx_queue.add_used(self.mem.as_ref(), head, used_len);
                    used_any = true;
                }
            } else {
                // Unexpectedly tiny RX buffer: return unused to avoid stalling.
                let _ = self.rx_queue.add_used(self.mem.as_ref(), head, 0);
                used_any = true;
                break;
            }
        }

        // 2. Deliver host socket data / EOF into guest RX buffers.
        let keys: Vec<ConnKey> = self.connections.keys().copied().collect();
        let mut closed_keys = Vec::new();
        for key in keys {
            while let Some(conn) = self.connections.get(&key) {
                if conn.state.phase != ConnPhase::Established
                    || conn.state.host_eof_sent
                    || conn.state.guest_recv_closed
                {
                    break;
                }
                // Check zero-credit peek first (consumes an RX buffer only if EOF!).
                if conn.state.peer_credit() == 0 {
                    match read_socket_for_guest(conn.stream.as_raw_fd(), &conn.state, 0) {
                        Ok(SocketReadOutcome::Eof) => {
                            let Some((head, descs)) = self.collect_rx_chain() else {
                                break;
                            };
                            let Some(conn) = self.connections.get_mut(&key) else {
                                break;
                            };
                            if conn.state.on_host_eof() {
                                let hdr = VsockHeader::control(
                                    key,
                                    OP_SHUTDOWN,
                                    SHUTDOWN_SEND,
                                    conn.state.buf_alloc,
                                    conn.state.fwd_cnt,
                                );
                                if let Some(used_len) =
                                    Self::write_rx_packet(self.mem.as_ref(), &descs, &hdr, &[])
                                {
                                    let _ =
                                        self.rx_queue.add_used(self.mem.as_ref(), head, used_len);
                                    used_any = true;
                                }
                            }
                            if conn.state.phase == ConnPhase::Closed {
                                closed_keys.push(key);
                            }
                            break;
                        }
                        Ok(
                            SocketReadOutcome::WaitForCredit
                            | SocketReadOutcome::WouldBlock
                            | SocketReadOutcome::Skip,
                        ) => break,
                        Ok(SocketReadOutcome::Data(_)) => break,
                        Err(_) => {
                            closed_keys.push(key);
                            self.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
                            break;
                        }
                    }
                }

                // Peer has credit: grab an RX descriptor chain, then read up to min(credit, cap).
                let Some((head, descs)) = self.collect_rx_chain() else {
                    break;
                };
                let cap = Self::rx_chain_payload_cap(&descs);
                let fd = self.connections.get(&key).map(|c| c.stream.as_raw_fd());
                let Some(fd) = fd else {
                    let _ = self.rx_queue.add_used(self.mem.as_ref(), head, 0);
                    used_any = true;
                    break;
                };
                let state_copy = self.connections[&key].state;
                match read_socket_for_guest(fd, &state_copy, cap) {
                    Ok(SocketReadOutcome::Data(data)) => {
                        let len_u32 = u32::try_from(data.len()).unwrap_or(0);
                        let conn = self.connections.get_mut(&key).unwrap();
                        conn.state.record_host_sent(len_u32);
                        let hdr = VsockHeader {
                            src_cid: HOST_CID,
                            dst_cid: GUEST_CID,
                            src_port: key.host_port,
                            dst_port: key.guest_port,
                            len: len_u32,
                            kind: VIRTIO_VSOCK_TYPE_STREAM,
                            op: OP_RW,
                            flags: 0,
                            buf_alloc: conn.state.buf_alloc,
                            fwd_cnt: conn.state.fwd_cnt,
                        };
                        if let Some(used_len) =
                            Self::write_rx_packet(self.mem.as_ref(), &descs, &hdr, &data)
                        {
                            let _ = self.rx_queue.add_used(self.mem.as_ref(), head, used_len);
                            used_any = true;
                        }
                    }
                    Ok(SocketReadOutcome::Eof) => {
                        let conn = self.connections.get_mut(&key).unwrap();
                        if conn.state.on_host_eof() {
                            let hdr = VsockHeader::control(
                                key,
                                OP_SHUTDOWN,
                                SHUTDOWN_SEND,
                                conn.state.buf_alloc,
                                conn.state.fwd_cnt,
                            );
                            if let Some(used_len) =
                                Self::write_rx_packet(self.mem.as_ref(), &descs, &hdr, &[])
                            {
                                let _ = self.rx_queue.add_used(self.mem.as_ref(), head, used_len);
                                used_any = true;
                            }
                        } else {
                            let _ = self.rx_queue.add_used(self.mem.as_ref(), head, 0);
                            used_any = true;
                        }
                        if conn.state.phase == ConnPhase::Closed {
                            closed_keys.push(key);
                        }
                        break;
                    }
                    Ok(
                        SocketReadOutcome::WouldBlock
                        | SocketReadOutcome::WaitForCredit
                        | SocketReadOutcome::Skip,
                    ) => {
                        // Return the unused RX chain to the guest queue by rewinding
                        // next_avail (one descriptor chain back).
                        let cur = self.rx_queue.next_avail();
                        self.rx_queue.set_next_avail(cur.wrapping_sub(1));
                        break;
                    }
                    Err(_) => {
                        let hdr = VsockHeader::control(key, OP_RST, 0, 0, 0);
                        if let Some(used_len) =
                            Self::write_rx_packet(self.mem.as_ref(), &descs, &hdr, &[])
                        {
                            let _ = self.rx_queue.add_used(self.mem.as_ref(), head, used_len);
                            used_any = true;
                        }
                        closed_keys.push(key);
                        break;
                    }
                }
            }
        }
        for key in closed_keys {
            self.connections.remove(&key);
        }

        if used_any {
            self.interrupt.signal_used_queue()?;
        }
        Ok(())
    }

    fn build_poll_fds(&self, wake_fd: RawFd) -> Vec<libc::pollfd> {
        let mut fds = Vec::with_capacity(1 + self.listeners.len() + self.connections.len());
        fds.push(libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        for (_, listener) in &self.listeners {
            fds.push(libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        for conn in self.connections.values() {
            let mut events: libc::c_short = 0;
            if conn.state.phase == ConnPhase::Established
                && !conn.state.host_eof_sent
                && !conn.state.guest_recv_closed
            {
                events |= libc::POLLIN;
            }
            if !conn.write_buf.is_empty() {
                events |= libc::POLLOUT;
            }
            if events != 0 {
                fds.push(libc::pollfd {
                    fd: conn.stream.as_raw_fd(),
                    events,
                    revents: 0,
                });
            }
        }
        fds
    }
}

struct ActiveVsock {
    mem: Arc<GuestMemoryMmap>,
    tx_queue: Queue,
    interrupt: Arc<InterruptTrigger>,
    engine: Arc<Mutex<VsockEngine>>,
    wake: Arc<WakePipe>,
    stop: Arc<AtomicBool>,
    poller: Option<JoinHandle<()>>,
}

impl Drop for ActiveVsock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.wake();
        if let Some(handle) = self.poller.take() {
            let _ = handle.join();
        }
    }
}

/// Virtio-vsock device bridging guest CID 3 to host Unix domain sockets.
pub struct VirtioVsock {
    guest_cid: u64,
    ports: Vec<VsockUnixPort>,
    stale_connections: Vec<(u32, u32)>,
    active: Option<ActiveVsock>,
}

impl VirtioVsock {
    /// Creates a new `virtio-vsock` device with the configured Unix socket port mappings.
    pub fn new(guest_cid: u64, ports: Vec<VsockUnixPort>) -> Self {
        Self {
            guest_cid,
            ports,
            stale_connections: Vec::new(),
            active: None,
        }
    }

    fn bind_listener(path: &Path) -> Result<UnixListener> {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    fn spawn_poller(
        engine: Arc<Mutex<VsockEngine>>,
        wake: Arc<WakePipe>,
        stop: Arc<AtomicBool>,
    ) -> Result<JoinHandle<()>> {
        std::thread::Builder::new()
            .name("kumoba-vsock".into())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let mut pollfds = {
                        let Ok(guard) = engine.lock() else {
                            break;
                        };
                        guard.build_poll_fds(wake.read_fd.as_raw_fd())
                    };
                    let nfds = libc::nfds_t::try_from(pollfds.len()).unwrap_or(0);
                    // SAFETY: `pollfds` is a valid mutable slice of `pollfd` structs.
                    let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), nfds, 50) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    wake.drain();
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Ok(mut guard) = engine.lock() {
                        guard.accept_listeners();
                        guard.flush_all_writes();
                        let _ = guard.drive_rx();
                    }
                }
            })
            .map_err(VmmError::Io)
    }
}

impl VirtioDevice for VirtioVsock {
    fn device_id(&self) -> u32 {
        device_id::VSOCK
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let cfg = self.guest_cid.to_le_bytes();
        let start = usize::try_from(offset).unwrap_or(cfg.len());
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = start
                .checked_add(i)
                .and_then(|p| cfg.get(p).copied())
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        mut queues: Vec<Queue>,
        interrupt: Arc<InterruptTrigger>,
        _acked_features: u64,
    ) -> Result<()> {
        if queues.len() < 2 {
            return Err(VmmError::InvalidConfig(
                "virtio-vsock requires at least 2 queues (rx, tx)".into(),
            ));
        }
        let event_queue = if queues.len() >= 3 {
            Some(queues.remove(2))
        } else {
            None
        };
        let tx_queue = queues.remove(1);
        let rx_queue = queues.remove(0);

        let mut listeners = Vec::new();
        let mut connect_ports = HashMap::new();
        for mapping in &self.ports {
            if mapping.listen {
                listeners.push((mapping.port, Self::bind_listener(&mapping.path)?));
            } else {
                connect_ports.insert(mapping.port, mapping.path.clone());
            }
        }

        let wake = Arc::new(WakePipe::new()?);
        let stop = Arc::new(AtomicBool::new(false));
        let engine = Arc::new(Mutex::new(VsockEngine {
            mem: Arc::clone(&mem),
            rx_queue,
            event_queue,
            interrupt: Arc::clone(&interrupt),
            listeners,
            connect_ports,
            connections: HashMap::new(),
            pending_ctrl: VecDeque::new(),
            next_host_port: EPHEMERAL_HOST_PORT_START,
        }));

        let poller = Self::spawn_poller(Arc::clone(&engine), Arc::clone(&wake), Arc::clone(&stop))?;

        self.active = Some(ActiveVsock {
            mem,
            tx_queue,
            interrupt,
            engine,
            wake,
            stop,
            poller: Some(poller),
        });
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        match queue_index {
            RX_QUEUE => {
                if let Ok(mut eng) = active.engine.lock() {
                    eng.drive_rx()?;
                }
                active.wake.wake();
            }
            TX_QUEUE => {
                let mem = active.mem.as_ref();
                let queue_size = active.tx_queue.size();
                let mut used_any = false;
                let mut packets: Vec<(VsockHeader, Vec<u8>)> = Vec::new();

                let mut chains = Vec::new();
                while let Some(chain) = active.tx_queue.pop_descriptor_chain(mem) {
                    chains.push(chain);
                }

                for chain in chains {
                    let head = chain.head_index();
                    let mut budget = DescriptorWalkBudget::new(queue_size);
                    let mut raw = Vec::new();
                    let mut valid = true;
                    for desc in chain {
                        if !budget.step(head) {
                            break;
                        }
                        if desc.is_write_only() {
                            continue;
                        }
                        if !append_guest_bytes(
                            mem,
                            &mut raw,
                            desc.addr(),
                            desc.len(),
                            MAX_TX_CHAIN_BYTES,
                        ) {
                            valid = false;
                            break;
                        }
                    }
                    if valid && raw.len() >= VSOCK_HDR_LEN {
                        let mut hdr_bytes = [0u8; VSOCK_HDR_LEN];
                        hdr_bytes.copy_from_slice(&raw[..VSOCK_HDR_LEN]);
                        let hdr = VsockHeader::from_bytes(&hdr_bytes);
                        let payload_len = usize::try_from(hdr.len())
                            .unwrap_or(0)
                            .min(raw.len() - VSOCK_HDR_LEN);
                        packets.push((
                            hdr,
                            raw[VSOCK_HDR_LEN..VSOCK_HDR_LEN + payload_len].to_vec(),
                        ));
                    }
                    let _ = active.tx_queue.add_used(mem, head, 0);
                    used_any = true;
                }

                if used_any {
                    active.interrupt.signal_used_queue()?;
                }
                if !packets.is_empty() {
                    if let Ok(mut eng) = active.engine.lock() {
                        for (hdr, payload) in &packets {
                            eng.handle_tx_packet(*hdr, payload);
                        }
                        eng.drive_rx()?;
                    }
                    active.wake.wake();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.active = None;
    }

    fn pause(&mut self) -> Result<()> {
        if let Some(active) = self.active.as_mut() {
            active.stop.store(true, Ordering::Release);
            active.wake.wake();
            if let Some(handle) = active.poller.take() {
                let _ = handle.join();
            }
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if let Some(active) = self.active.as_mut()
            && active.poller.is_none()
        {
            active.stop.store(false, Ordering::Release);
            active.poller = Some(Self::spawn_poller(
                Arc::clone(&active.engine),
                Arc::clone(&active.wake),
                Arc::clone(&active.stop),
            )?);
            active.wake.wake();
        }
        Ok(())
    }

    fn queue_indices(&self) -> Vec<(u16, u16)> {
        let Some(active) = self.active.as_ref() else {
            return Vec::new();
        };
        let tx = (active.tx_queue.next_avail(), active.tx_queue.next_used());
        if let Ok(eng) = active.engine.lock() {
            let rx = (eng.rx_queue.next_avail(), eng.rx_queue.next_used());
            let ev = eng
                .event_queue
                .as_ref()
                .map_or((0, 0), |q| (q.next_avail(), q.next_used()));
            vec![rx, tx, ev]
        } else {
            vec![(0, 0), tx, (0, 0)]
        }
    }

    fn snapshot_device_state(&self) -> Result<serde_json::Value> {
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        if let Some(active) = self.active.as_ref()
            && let Ok(eng) = active.engine.lock()
        {
            for key in eng.connections.keys() {
                pairs.push((key.host_port, key.guest_port));
            }
        }
        Ok(serde_json::json!({ "active_connections": pairs }))
    }

    fn restore_device_state(&mut self, state: &serde_json::Value) -> Result<()> {
        self.stale_connections.clear();
        if let Some(arr) = state
            .get("active_connections")
            .and_then(serde_json::Value::as_array)
        {
            for item in arr {
                if let Some(pair) = item.as_array()
                    && pair.len() == 2
                    && let (Some(h), Some(g)) = (pair[0].as_u64(), pair[1].as_u64())
                    && let (Ok(hp), Ok(gp)) = (u32::try_from(h), u32::try_from(g))
                {
                    self.stale_connections.push((hp, gp));
                }
            }
        }
        Ok(())
    }

    fn on_post_restore(&mut self) -> Result<()> {
        let stale = std::mem::take(&mut self.stale_connections);
        if let Some(active) = self.active.as_ref() {
            if let Ok(mut eng) = active.engine.lock() {
                eng.inject_transport_reset()?;
                for (host_port, guest_port) in stale {
                    let key = ConnKey {
                        host_port,
                        guest_port,
                    };
                    eng.enqueue_ctrl(VsockHeader::control(key, OP_RST, 0, 0, 0));
                }
                eng.drive_rx()?;
            }
            active.wake.wake();
        }
        Ok(())
    }
}

impl VsockHeader {
    fn len(self) -> u32 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn close_regressions_zero_credit_eof_and_queued_bytes_with_real_socket_pair() {
        // Case 1: Empty EOF with zero peer credit -> emits Eof (no stall).
        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        drop(b);
        let mut s = VsockConnState::new_established(16, 0);
        s.record_host_sent(16);
        assert_eq!(s.peer_credit(), 0);
        assert_eq!(
            read_socket_for_guest(a.as_raw_fd(), &s, 1024).unwrap(),
            SocketReadOutcome::Eof
        );

        // Case 2: Queued bytes + peer closed (combined POLLIN | POLLHUP) with zero credit
        // -> waits for credit without dropping buffered bytes, then delivers all bytes, then EOF!
        let (a, mut b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.write_all(b"hello world").unwrap();
        drop(b);
        let mut s = VsockConnState::new_established(4, 0);
        s.record_host_sent(4);
        assert_eq!(s.peer_credit(), 0);
        assert_eq!(
            read_socket_for_guest(a.as_raw_fd(), &s, 1024).unwrap(),
            SocketReadOutcome::WaitForCredit
        );

        // Peer forwards 4 bytes of credit -> partial delivery of "hell".
        s.on_peer_credit(4, 4);
        let first = read_socket_for_guest(a.as_raw_fd(), &s, 1024).unwrap();
        assert_eq!(first, SocketReadOutcome::Data(b"hell".to_vec()));
        s.record_host_sent(4);

        // Zero credit again with "o world" still buffered -> WaitForCredit.
        assert_eq!(
            read_socket_for_guest(a.as_raw_fd(), &s, 1024).unwrap(),
            SocketReadOutcome::WaitForCredit
        );

        // Forward full credit -> delivers "o world", then subsequent read sees Eof!
        s.on_peer_credit(64, 8);
        let rest = read_socket_for_guest(a.as_raw_fd(), &s, 1024).unwrap();
        assert_eq!(rest, SocketReadOutcome::Data(b"o world".to_vec()));
        s.record_host_sent(7);
        assert_eq!(
            read_socket_for_guest(a.as_raw_fd(), &s, 1024).unwrap(),
            SocketReadOutcome::Eof
        );
    }

    #[test]
    fn write_half_close_preserves_host_to_guest_stream() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let mut conn = UnixConn::new(a, VsockConnState::new_established(1024, 0)).unwrap();
        let action = conn.state.on_guest_shutdown(SHUTDOWN_SEND);
        assert!(action.shutdown_host_write);
        assert!(!action.close_connection);
        conn.stream.shutdown(Shutdown::Write).unwrap();

        // Host peer can still write a response after seeing SHUT_WR from guest.
        b.write_all(b"reply-after-half-close").unwrap();
        drop(b);
        assert_eq!(
            read_socket_for_guest(conn.stream.as_raw_fd(), &conn.state, 1024).unwrap(),
            SocketReadOutcome::Data(b"reply-after-half-close".to_vec())
        );
        assert_eq!(
            read_socket_for_guest(conn.stream.as_raw_fd(), &conn.state, 1024).unwrap(),
            SocketReadOutcome::Eof
        );
    }
}

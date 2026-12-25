use base64::{Engine, engine::general_purpose::STANDARD};
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::io::{self, Read, Write};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const MAX_INCOMING: usize = 256 * 1024;
const MAX_BUFFERED: usize = 1024 * 1024;
const _: () = assert!(MAX_BUFFERED >= MAX_INCOMING + 14);
const MAX_CONTROL: usize = 125;

pub fn accept_key(key: &str) -> String {
    let mut hash = Sha1::new();
    hash.update(key.trim().as_bytes());
    hash.update(GUID.as_bytes());
    STANDARD.encode(hash.finalize())
}

pub fn frame_header(opcode: u8, length: usize) -> ([u8; 10], usize) {
    let mut header = [0u8; 10];
    header[0] = 0x80 | opcode;
    if length < 126 {
        header[1] = u8::try_from(length).unwrap_or(0);
        (header, 2)
    } else if let Ok(short) = u16::try_from(length) {
        header[1] = 126;
        header[2..4].copy_from_slice(&short.to_be_bytes());
        (header, 4)
    } else {
        header[1] = 127;
        header[2..10].copy_from_slice(&(length as u64).to_be_bytes());
        (header, 10)
    }
}

pub fn close_frame(code: u16, reason: &str) -> Vec<u8> {
    const MAX_REASON: usize = 123;
    let mut end = reason.len().min(MAX_REASON);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    let (header, used) = frame_header(0x8, 2 + end);
    let mut frame = header[..used].to_vec();
    frame.extend_from_slice(&code.to_be_bytes());
    frame.extend_from_slice(&reason.as_bytes()[..end]);
    frame
}

pub enum Message {
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

#[derive(Default)]
pub struct Reader {
    buffer: Vec<u8>,
    start: usize,
    partial: Vec<u8>,
}

impl Reader {
    pub fn fill(&mut self, stream: &mut impl Read) -> io::Result<bool> {
        self.buffer.drain(..self.start);
        self.start = 0;
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let room = MAX_BUFFERED
                .saturating_sub(self.buffer.len())
                .min(chunk.len());
            if room == 0 {
                return Ok(true);
            }
            match stream.read(&mut chunk[..room]) {
                Ok(0) => return Ok(false),
                Ok(count) => self.buffer.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub fn next(&mut self) -> io::Result<Option<Message>> {
        loop {
            if self.buffer.len() - self.start < 2 {
                return Ok(None);
            }
            let frame = &self.buffer[self.start..];
            let (first, second) = (frame[0], frame[1]);
            if second & 0x80 == 0 {
                return Err(io::Error::other("client frame is not masked"));
            }
            let (length, offset) = match second & 0x7f {
                126 => {
                    if self.buffer.len() - self.start < 4 {
                        return Ok(None);
                    }
                    (usize::from(u16::from_be_bytes([frame[2], frame[3]])), 4)
                }
                127 => {
                    if self.buffer.len() - self.start < 10 {
                        return Ok(None);
                    }
                    let mut wide = [0u8; 8];
                    wide.copy_from_slice(&frame[2..10]);
                    let length = usize::try_from(u64::from_be_bytes(wide))
                        .map_err(|_| io::Error::other("client frame is too large"))?;
                    (length, 10)
                }
                short => (usize::from(short), 2),
            };
            if length > MAX_INCOMING {
                return Err(io::Error::other("client frame is too large"));
            }
            let last = first & 0x80 != 0;
            if first & 0x08 != 0 && (length > MAX_CONTROL || !last) {
                return Err(io::Error::other(
                    "client control frame is too large or fragmented",
                ));
            }
            let total = offset + 4 + length;
            if self.buffer.len() - self.start < total {
                return Ok(None);
            }
            let mask = [
                frame[offset],
                frame[offset + 1],
                frame[offset + 2],
                frame[offset + 3],
            ];
            let mut payload: Vec<u8> = frame[offset + 4..total].to_vec();
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
            self.start += total;
            match first & 0x0f {
                0x8 => return Ok(Some(Message::Close)),
                0x9 => return Ok(Some(Message::Ping(payload))),
                0xa => return Ok(Some(Message::Pong)),
                0x0..=0x2 => {
                    if self.partial.len() + payload.len() > MAX_INCOMING {
                        return Err(io::Error::other("client message is too large"));
                    }
                    self.partial.append(&mut payload);
                    if last {
                        return Ok(Some(Message::Binary(std::mem::take(&mut self.partial))));
                    }
                }
                _ => return Err(io::Error::other("unknown client frame")),
            }
        }
    }
}

const MAX_HEAD: usize = 32;
const MAX_SPARE: usize = 8;
const MAX_RETAINED_CAPACITY: usize = 2 * 1024 * 1024;

struct Outbound {
    head: [u8; MAX_HEAD],
    head_len: usize,
    body: Vec<u8>,
}

impl Outbound {
    fn len(&self) -> usize {
        self.head_len + self.body.len()
    }
}

#[derive(Default)]
pub struct Writer {
    queue: VecDeque<Outbound>,
    pong: Option<Outbound>,
    spare: Vec<Vec<u8>>,
    offset: usize,
    queued: usize,
}

impl Writer {
    pub fn push(&mut self, payload: &[u8]) {
        self.frame(0x2, payload);
    }

    pub fn take_buffer(&mut self) -> Vec<u8> {
        let Some((best, _)) = self
            .spare
            .iter()
            .enumerate()
            .max_by_key(|(_, buf)| buf.capacity())
        else {
            return Vec::new();
        };
        let mut buf = self.spare.swap_remove(best);
        buf.clear();
        buf
    }

    pub fn push_owned(&mut self, prefix: &[u8], body: Vec<u8>) {
        let total_payload = prefix.len() + body.len();
        let (header, used) = frame_header(0x2, total_payload);
        let head_len = used + prefix.len();
        if head_len <= MAX_HEAD {
            let mut head = [0u8; MAX_HEAD];
            head[..used].copy_from_slice(&header[..used]);
            head[used..head_len].copy_from_slice(prefix);
            let outbound = Outbound {
                head,
                head_len,
                body,
            };
            self.queued += outbound.len();
            self.queue.push_back(outbound);
        } else {
            let mut merged = self.acquire(total_payload);
            merged.extend_from_slice(prefix);
            merged.extend_from_slice(&body);
            self.recycle(body);
            let mut head = [0u8; MAX_HEAD];
            head[..used].copy_from_slice(&header[..used]);
            let outbound = Outbound {
                head,
                head_len: used,
                body: merged,
            };
            self.queued += outbound.len();
            self.queue.push_back(outbound);
        }
    }

    pub fn ping(&mut self) {
        self.frame(0x9, &[]);
    }

    pub fn pong(&mut self, payload: &[u8]) {
        let payload = &payload[..payload.len().min(MAX_CONTROL)];
        let outbound = self.build(0xa, payload);
        self.queued += outbound.len();
        if let Some(waiting) = self.pong.replace(outbound) {
            self.queued -= waiting.len();
            self.recycle(waiting.body);
        }
    }

    fn build(&mut self, opcode: u8, payload: &[u8]) -> Outbound {
        let (header, used) = frame_header(opcode, payload.len());
        let mut head = [0u8; MAX_HEAD];
        head[..used].copy_from_slice(&header[..used]);
        if used + payload.len() <= MAX_HEAD {
            let head_len = used + payload.len();
            head[used..head_len].copy_from_slice(payload);
            Outbound {
                head,
                head_len,
                body: Vec::new(),
            }
        } else {
            let mut body = self.acquire(payload.len());
            body.extend_from_slice(payload);
            Outbound {
                head,
                head_len: used,
                body,
            }
        }
    }

    fn frame(&mut self, opcode: u8, payload: &[u8]) {
        let outbound = self.build(opcode, payload);
        self.queued += outbound.len();
        self.queue.push_back(outbound);
    }

    fn acquire(&mut self, needed: usize) -> Vec<u8> {
        let mut best_fit: Option<(usize, usize)> = None;
        let mut largest: Option<(usize, usize)> = None;
        for (index, buf) in self.spare.iter().enumerate() {
            let cap = buf.capacity();
            if cap >= needed && best_fit.is_none_or(|(_, best_cap)| cap < best_cap) {
                best_fit = Some((index, cap));
            }
            if largest.is_none_or(|(_, max_cap)| cap > max_cap) {
                largest = Some((index, cap));
            }
        }
        if let Some((index, _)) = best_fit {
            let mut buf = self.spare.swap_remove(index);
            buf.clear();
            buf
        } else if let Some((index, _)) = largest {
            let mut buf = self.spare.swap_remove(index);
            buf.clear();
            buf.reserve(needed);
            buf
        } else {
            Vec::with_capacity(needed)
        }
    }

    fn recycle(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() > 0
            && buf.capacity() <= MAX_RETAINED_CAPACITY
            && self.spare.len() < MAX_SPARE
        {
            buf.clear();
            self.spare.push(buf);
        }
    }

    pub fn queued(&self) -> usize {
        self.queued
    }

    pub fn flush(&mut self, stream: &mut impl Write) -> io::Result<()> {
        loop {
            if self.offset == 0
                && let Some(pong) = self.pong.take()
            {
                self.queue.push_front(pong);
            }
            let Some(front) = self.queue.front() else {
                return Ok(());
            };
            let result = if self.offset < front.head_len {
                let head_rem = &front.head[self.offset..front.head_len];
                if front.body.is_empty() {
                    stream.write(head_rem)
                } else {
                    let slices = [io::IoSlice::new(head_rem), io::IoSlice::new(&front.body)];
                    stream.write_vectored(&slices)
                }
            } else {
                stream.write(&front.body[self.offset - front.head_len..])
            };
            match result {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    self.offset += count;
                    self.queued -= count;
                    if self.offset == front.len() {
                        if let Some(done) = self.queue.pop_front() {
                            self.recycle(done.body);
                        }
                        self.offset = 0;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_the_handshake_key_from_the_rfc() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frames_carry_their_length() {
        assert_eq!(frame_header(2, 5).1, 2);
        assert_eq!(frame_header(2, 300).1, 4);
        assert_eq!(frame_header(2, 70_000).1, 10);
    }

    #[test]
    fn a_close_frame_carries_its_code_and_as_much_of_the_reason_as_fits() {
        assert_eq!(close_frame(1011, "no"), [0x88, 4, 0x03, 0xf3, b'n', b'o']);
        let long = "é".repeat(100);
        let frame = close_frame(1011, &long);
        assert_eq!(frame[0], 0x88);
        assert_eq!(usize::from(frame[1]), frame.len() - 2);
        assert!(frame.len() - 2 <= 125);
        let reason = std::str::from_utf8(&frame[4..]).unwrap();
        assert_eq!(reason, "é".repeat(61));
    }

    #[test]
    fn reads_a_masked_message() {
        let mut reader = Reader::default();
        let mask = [1u8, 2, 3, 4];
        let body = b"hello";
        reader.buffer.extend_from_slice(&[0x82, 0x80 | 5]);
        reader.buffer.extend_from_slice(&mask);
        reader
            .buffer
            .extend(body.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        match reader.next().unwrap() {
            Some(Message::Binary(payload)) => assert_eq!(payload, body),
            _ => panic!("expected a message"),
        }
        assert!(reader.next().unwrap().is_none());
    }

    fn masked(body: &[u8]) -> Vec<u8> {
        let mask = [9u8, 8, 7, 6];
        let mut frame = vec![0x82, 0x80 | 127];
        frame.extend_from_slice(&(body.len() as u64).to_be_bytes());
        frame.extend_from_slice(&mask);
        frame.extend(body.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        frame
    }

    #[test]
    fn reads_a_message_longer_than_a_short_frame_allows() {
        let body: Vec<u8> = (0..70_000u32).map(|value| value as u8).collect();
        let mut reader = Reader {
            buffer: masked(&body),
            ..Reader::default()
        };
        match reader.next().unwrap() {
            Some(Message::Binary(payload)) => assert_eq!(payload, body),
            _ => panic!("expected a message"),
        }
    }

    #[test]
    fn refuses_a_message_over_the_limit() {
        let mut reader = Reader {
            buffer: masked(&vec![0u8; MAX_INCOMING + 1])[..14].to_vec(),
            ..Reader::default()
        };
        assert!(reader.next().is_err());
    }

    struct Trickle {
        data: Vec<u8>,
        at: usize,
    }

    impl Read for Trickle {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.at == self.data.len() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let count = out.len().min(self.data.len() - self.at);
            out[..count].copy_from_slice(&self.data[self.at..self.at + count]);
            self.at += count;
            Ok(count)
        }
    }

    #[test]
    fn more_than_the_buffer_waiting_on_the_socket_is_read_in_turns() {
        let bodies: Vec<Vec<u8>> = (0..12u8).map(|index| vec![index; 200_000]).collect();
        let mut stream = Trickle {
            data: bodies.iter().flat_map(|body| masked(body)).collect(),
            at: 0,
        };
        assert!(stream.data.len() > 2 * MAX_BUFFERED);
        let mut reader = Reader::default();
        let mut received = Vec::new();
        while received.len() < bodies.len() {
            assert!(reader.fill(&mut stream).unwrap());
            assert!(reader.buffer.len() <= MAX_BUFFERED);
            while let Some(message) = reader.next().unwrap() {
                match message {
                    Message::Binary(payload) => received.push(payload),
                    _ => panic!("expected a message"),
                }
            }
        }
        assert_eq!(received, bodies);
    }

    #[test]
    fn a_flood_of_pings_parses_in_linear_time_and_leaves_one_pong() {
        let ping = [0x89u8, 0x80, 1, 2, 3, 4];
        let count = MAX_BUFFERED / ping.len();
        let mut stream = Trickle {
            data: ping.repeat(count),
            at: 0,
        };
        let mut reader = Reader::default();
        let mut writer = Writer::default();
        let started = std::time::Instant::now();
        let mut pings = 0;
        while pings < count {
            assert!(reader.fill(&mut stream).unwrap());
            while let Some(message) = reader.next().unwrap() {
                match message {
                    Message::Ping(payload) => writer.pong(&payload),
                    _ => panic!("expected a ping"),
                }
                pings += 1;
            }
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(writer.queued(), 2);
        let mut sent = Vec::new();
        writer.flush(&mut sent).unwrap();
        assert_eq!(sent, [0x8a, 0]);
    }

    #[test]
    fn a_pong_waits_for_the_frame_being_written() {
        struct Limited {
            sent: Vec<u8>,
            room: usize,
        }
        impl Write for Limited {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.room == 0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let count = data.len().min(self.room);
                self.room -= count;
                self.sent.extend_from_slice(&data[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Writer::default();
        writer.push(b"abcdef");
        let mut stream = Limited {
            sent: Vec::new(),
            room: 3,
        };
        writer.flush(&mut stream).unwrap();
        writer.pong(b"p");
        stream.room = usize::MAX;
        writer.flush(&mut stream).unwrap();
        assert_eq!(
            stream.sent,
            [0x82, 6, b'a', b'b', b'c', b'd', b'e', b'f', 0x8a, 1, b'p']
        );
        assert_eq!(writer.queued(), 0);
    }

    fn control(first: u8, body: &[u8]) -> Reader {
        let mask = [5u8, 6, 7, 8];
        let mut buffer = vec![first, 0x80 | 0x7e];
        buffer.extend_from_slice(&(body.len() as u16).to_be_bytes());
        buffer.extend_from_slice(&mask);
        buffer.extend(body.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        Reader {
            buffer,
            ..Reader::default()
        }
    }

    #[test]
    fn hands_over_a_ping_with_its_payload_and_notes_a_pong() {
        match control(0x89, b"are you there").next().unwrap() {
            Some(Message::Ping(payload)) => assert_eq!(payload, b"are you there"),
            _ => panic!("expected a ping"),
        }
        assert!(matches!(
            control(0x8a, b"").next().unwrap(),
            Some(Message::Pong)
        ));
    }

    #[test]
    fn a_ping_between_the_pieces_of_a_message_leaves_the_message_whole() {
        let mut reader = control(0x02, b"hel");
        reader.buffer.extend(control(0x89, b"x").buffer);
        reader.buffer.extend(control(0x80, b"lo").buffer);
        assert!(matches!(reader.next().unwrap(), Some(Message::Ping(_))));
        match reader.next().unwrap() {
            Some(Message::Binary(payload)) => assert_eq!(payload, b"hello"),
            _ => panic!("expected the message"),
        }
    }

    #[test]
    fn refuses_control_frames_that_are_too_long_or_split() {
        for opcode in [0x8, 0x9, 0xa] {
            assert!(control(0x80 | opcode, &[0u8; 126]).next().is_err());
            assert!(control(opcode, b"part").next().is_err());
            assert!(control(0x80 | opcode, &[0u8; 125]).next().is_ok());
        }
    }

    #[test]
    fn writes_pings_and_only_the_latest_pong_as_short_control_frames() {
        let mut writer = Writer::default();
        writer.ping();
        writer.pong(b"abc");
        writer.pong(&[7u8; 300]);
        let mut sent = Vec::new();
        writer.flush(&mut sent).unwrap();
        let mut expected = vec![0x8a, 125];
        expected.extend_from_slice(&[7u8; 125]);
        expected.extend_from_slice(&[0x89, 0x00]);
        assert_eq!(sent, expected);
        assert_eq!(writer.queued(), 0);
    }

    #[test]
    fn push_owned_frames_exact_wire_bytes_across_sizes_partial_writes_and_recycles() {
        struct TrickleWrite {
            sent: Vec<u8>,
            limit: usize,
        }
        impl Write for TrickleWrite {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.limit == 0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let count = data.len().min(self.limit);
                self.limit -= count;
                self.sent.extend_from_slice(&data[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = Writer::default();
        let prefix = [2u8, 1, 0, 0, 0, 9, 8, 7, 6, 5, 4, 3, 2];
        for size in [10usize, 300, 70_000] {
            let mut body = writer.take_buffer();
            body.extend((0..size).map(|i| (i & 0xff) as u8));
            let expected_body = body.clone();
            writer.push_owned(&prefix, body);

            let mut out = TrickleWrite {
                sent: Vec::new(),
                limit: 0,
            };
            while writer.queued() > 0 {
                out.limit = 7;
                writer.flush(&mut out).unwrap();
            }

            let (header, used) = frame_header(0x2, prefix.len() + expected_body.len());
            let mut expected = Vec::with_capacity(used + prefix.len() + expected_body.len());
            expected.extend_from_slice(&header[..used]);
            expected.extend_from_slice(&prefix);
            expected.extend_from_slice(&expected_body);
            assert_eq!(out.sent, expected);
        }

        let recycled = writer.take_buffer();
        assert!(recycled.capacity() >= 70_000);
        assert_eq!(recycled.len(), 0);

        // Oversized buffers are dropped rather than retained indefinitely
        writer.push_owned(&prefix, vec![0u8; MAX_RETAINED_CAPACITY + 1024]);
        let mut sink = Vec::new();
        writer.flush(&mut sink).unwrap();
        assert_eq!(writer.queued(), 0);
        assert_eq!(writer.take_buffer().capacity(), 0);
    }
}

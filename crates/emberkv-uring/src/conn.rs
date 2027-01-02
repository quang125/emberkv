//! Per-connection byte buffers: framing of incoming requests and queueing of
//! outgoing responses (`docs/architecture.md` section 16).
//!
//! This module owns no kernel resources beyond the socket and does no I/O of
//! its own. The driver lends the kernel two windows of a connection's memory:
//! the free tail of the read buffer for a receive ([`Conn::recv_window`]) and
//! the unsent part of the write buffer for a send ([`Conn::send_window`]).
//! While a window is lent, the buffer behind it must not be touched, resized
//! or freed. The `recv_in_flight` / `send_in_flight` flags record that, and
//! every method that could move those bytes refuses to run while the matching
//! flag is set.
//!
//! A connection also counts its unanswered requests for the limit of
//! `docs/protocol.md` section 5 rule 4: a request stays unanswered from the
//! moment its frame is cut until the last byte of its response has been
//! written into the socket.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::VecDeque;
use std::net::TcpStream;

use emberkv_core::consts::CONN_PENDING_MAX;
use emberkv_proto::{
    encode_response, parse_request, Parsed, RequestFrame, ResponseFrame, Status, FRAME_REQ_MAX,
};

/// Initial size of a connection's read buffer. Enough for many small pipelined
/// requests per receive; the buffer grows for a larger frame and shrinks back
/// once it is empty.
pub(crate) const READ_BUF_INIT: usize = 64 * 1024;

/// Largest send buffer capacity kept once a send buffer drains. Sized to keep
/// pipelined bursts of 1 KiB values reused in place without `mmap`/`munmap`
/// page-zeroing churn while still bounding idle memory after slow-reader
/// bursts of larger values.
pub(crate) const SEND_BUF_KEEP: usize = 256 * 1024;

/// Largest read buffer: one whole request of the largest allowed `frame_len`
/// plus its `u32` length prefix (`docs/protocol.md` section 1). A partial frame
/// never needs more, because `parse_request` reports a longer `frame_len` as
/// `Fatal` as soon as the prefix has arrived.
pub(crate) const READ_BUF_MAX: usize = FRAME_REQ_MAX as usize + std::mem::size_of::<u32>();

/// Result of parsing a request, as returned by `parse_request`.
pub(crate) type ParsedRequest = Parsed<Result<RequestFrame, (u32, Status)>>;

/// One accepted client connection.
pub(crate) struct Conn {
    /// The socket. Closed when the `Conn` is dropped.
    stream: TcpStream,
    /// Read buffer. Bytes `rstart..rend` are received but not yet parsed;
    /// `rend..` is free space for the next receive.
    rbuf: Vec<u8>,
    rstart: usize,
    rend: usize,
    /// A receive into `rbuf[rend..]` is with the kernel.
    pub(crate) recv_in_flight: bool,
    /// Encoded responses waiting for the next send.
    out: Vec<u8>,
    /// Bytes of the current send; `wbuf[sent..]` is still to go.
    wbuf: Vec<u8>,
    sent: usize,
    /// A send of `wbuf[sent..]` is with the kernel.
    pub(crate) send_in_flight: bool,
    /// The connection is being closed: no new operation is started on it and
    /// it is dropped once nothing is in flight.
    pub(crate) closing: bool,
    /// The connection is on the driver's list of connections to flush.
    pub(crate) flush_queued: bool,
    /// The peer has shut down its sending side (a receive returned 0): no more
    /// receives, but replies still go out until none is owed.
    pub(crate) read_closed: bool,
    /// Requests handed to the machine whose reply has not been queued yet.
    awaiting_replies: usize,
    /// For each counted response not yet completely written into the socket,
    /// the stream offset just past its last byte, in increasing order.
    reply_ends: VecDeque<u64>,
    /// Response bytes queued so far: the stream offset of the next byte.
    queued_bytes: u64,
    /// Response bytes written into the socket so far.
    written_bytes: u64,
    /// Test-only: runs when this `Conn` is freed (and not when it is leaked).
    #[cfg(test)]
    pub(crate) probe: Option<FreeProbe>,
}

/// Test-only hook that runs its closure when dropped. Held by a [`Conn`], it
/// tells the tests the moment the connection, and with it its buffers, is
/// freed.
#[cfg(test)]
pub(crate) struct FreeProbe(pub(crate) Box<dyn FnMut()>);

#[cfg(test)]
impl Drop for FreeProbe {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Who answers a request frame, for [`Conn::queue_response`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The machine's reply to a request handed to it with
    /// [`Conn::request_to_machine`].
    Machine,
    /// The driver's own answer to a frame the machine never sees (`HELLO`, or
    /// a frame `parse_request` rejected).
    Driver,
}

impl Conn {
    /// Wraps a freshly accepted socket.
    pub(crate) fn new(stream: TcpStream) -> Conn {
        Conn {
            stream,
            rbuf: vec![0; READ_BUF_INIT],
            rstart: 0,
            rend: 0,
            recv_in_flight: false,
            out: Vec::new(),
            wbuf: Vec::new(),
            sent: 0,
            send_in_flight: false,
            closing: false,
            flush_queued: false,
            read_closed: false,
            awaiting_replies: 0,
            reply_ends: VecDeque::new(),
            queued_bytes: 0,
            written_bytes: 0,
            #[cfg(test)]
            probe: None,
        }
    }

    /// True when the peer has stopped sending and every reply it is owed has
    /// been written to the socket: the connection can be closed.
    pub(crate) fn drained(&self) -> bool {
        self.read_closed && self.awaiting_replies == 0 && !self.send_in_flight && !self.has_unsent()
    }

    /// Requests of this connection without a completely written response:
    /// handed to the machine and not replied to, or replied to (by the machine
    /// or the driver) with response bytes still unwritten.
    pub(crate) fn unanswered(&self) -> usize {
        self.awaiting_replies.saturating_add(self.reply_ends.len())
    }

    /// True when the connection has `CONN_PENDING_MAX` unanswered requests:
    /// no further frame may be cut off it, and it is not read, until one of
    /// them is answered.
    pub(crate) fn at_limit(&self) -> bool {
        self.unanswered() >= CONN_PENDING_MAX
    }

    /// Records that a request cut off this connection was handed to the machine.
    pub(crate) fn request_to_machine(&mut self) {
        self.awaiting_replies = self.awaiting_replies.saturating_add(1);
    }

    /// The socket.
    pub(crate) fn stream(&self) -> &TcpStream {
        &self.stream
    }

    /// True when neither a receive nor a send is with the kernel.
    pub(crate) fn idle(&self) -> bool {
        !self.recv_in_flight && !self.send_in_flight
    }

    /// Start and length of the free tail of the read buffer, for the next
    /// receive. Makes room first: moves unparsed bytes to the front, or grows
    /// the buffer when it is full of one partial frame. `None` when a receive
    /// is already in flight, or when no room can be made (the buffer is at
    /// `READ_BUF_MAX` and full, which `parse_request` rules out).
    ///
    /// The returned pointer stays valid, and its bytes are untouched by this
    /// type, until [`Conn::on_recv`] is called.
    pub(crate) fn recv_window(&mut self) -> Option<(*mut u8, usize)> {
        if self.recv_in_flight {
            return None;
        }
        if self.rend == self.rbuf.len() {
            self.compact();
        }
        if self.rend == self.rbuf.len() {
            let grown = self.rbuf.len().saturating_mul(2).min(READ_BUF_MAX);
            if grown <= self.rbuf.len() {
                return None;
            }
            self.rbuf.resize(grown, 0);
        }
        let free = self.rbuf.get_mut(self.rend..)?;
        Some((free.as_mut_ptr(), free.len()))
    }

    /// Records that the receive lent by `recv_window` returned `n` bytes.
    /// `false` (and nothing recorded) if `n` is larger than the window.
    pub(crate) fn on_recv(&mut self, n: usize) -> bool {
        match self.rend.checked_add(n) {
            Some(end) if end <= self.rbuf.len() => {
                self.rend = end;
                true
            }
            _ => false,
        }
    }

    /// Cuts the next request frame off the received bytes.
    ///
    /// A frame (good or carrying an error) is removed from the buffer. On
    /// `NeedMore` nothing is removed. A `consumed` count that does not fit the
    /// buffer, which `parse_request` never returns, is reported as `Fatal`
    /// rather than trusted.
    pub(crate) fn next_frame(&mut self) -> ParsedRequest {
        debug_assert!(!self.recv_in_flight, "read buffer parsed during a receive");
        let Some(pending) = self.rbuf.get(self.rstart..self.rend) else {
            return Parsed::Fatal;
        };
        match parse_request(pending) {
            Parsed::Frame { frame, consumed } => {
                if consumed == 0 || consumed > pending.len() {
                    return Parsed::Fatal;
                }
                self.rstart += consumed;
                if self.rstart == self.rend {
                    self.rstart = 0;
                    self.rend = 0;
                    self.shrink_if_large();
                }
                Parsed::Frame { frame, consumed }
            }
            other => other,
        }
    }

    /// Moves the unparsed bytes to the front of the read buffer.
    fn compact(&mut self) {
        debug_assert!(!self.recv_in_flight, "read buffer moved during a receive");
        if self.rstart > 0 {
            self.rbuf.copy_within(self.rstart..self.rend, 0);
            self.rend -= self.rstart;
            self.rstart = 0;
        }
    }

    /// Gives back the memory of a grown read buffer once it holds no bytes,
    /// reusing the allocation in place rather than allocating a fresh zeroed
    /// buffer.
    fn shrink_if_large(&mut self) {
        if self.rend == 0 && self.rbuf.len() > READ_BUF_INIT {
            self.rbuf.truncate(READ_BUF_INIT);
            self.rbuf.shrink_to_fit();
        }
    }

    /// Gives back excess capacity of a grown send buffer once it holds no
    /// bytes, retaining up to `SEND_BUF_KEEP` bytes for reuse so subsequent
    /// sends do not re-map and zero fresh pages.
    fn shrink_send_buf(buf: &mut Vec<u8>) {
        if buf.is_empty() && buf.capacity() > SEND_BUF_KEEP {
            buf.shrink_to(SEND_BUF_KEEP);
        }
    }

    /// Appends one encoded response to the bytes waiting to be sent, and
    /// counts it as unanswered until its last byte is written.
    ///
    /// A machine reply answers one request handed to the machine. One beyond
    /// those (which a correct machine never sends) is still sent, but is not
    /// counted, so it cannot make room for more requests than were answered.
    pub(crate) fn queue_response(&mut self, frame: &ResponseFrame, answer: Answer) {
        let before = self.out.len();
        encode_response(frame, &mut self.out);
        let len = u64::try_from(self.out.len().saturating_sub(before)).unwrap_or(u64::MAX);
        self.queued_bytes = self.queued_bytes.saturating_add(len);
        let counted = match answer {
            Answer::Driver => true,
            Answer::Machine if self.awaiting_replies > 0 => {
                self.awaiting_replies -= 1;
                true
            }
            Answer::Machine => false,
        };
        if counted {
            self.reply_ends.push_back(self.queued_bytes);
        }
    }

    /// Start and length of the bytes to send next. Starts a new send from the
    /// queued responses when the previous one is complete. `None` when a send
    /// is already in flight or nothing is waiting.
    ///
    /// The returned pointer stays valid, and its bytes are untouched by this
    /// type, until [`Conn::on_send`] is called.
    pub(crate) fn send_window(&mut self) -> Option<(*const u8, usize)> {
        if self.send_in_flight {
            return None;
        }
        if self.sent >= self.wbuf.len() {
            self.wbuf.clear();
            self.sent = 0;
            Self::shrink_send_buf(&mut self.wbuf);
            std::mem::swap(&mut self.wbuf, &mut self.out);
            Self::shrink_send_buf(&mut self.out);
        }
        let rest = self.wbuf.get(self.sent..)?;
        if rest.is_empty() {
            return None;
        }
        Some((rest.as_ptr(), rest.len()))
    }

    /// Records that the send lent by `send_window` wrote `n` bytes, which
    /// answers every request whose response ends within them.
    /// `false` (and nothing recorded) if `n` is larger than the window.
    pub(crate) fn on_send(&mut self, n: usize) -> bool {
        match self.sent.checked_add(n) {
            Some(sent) if sent <= self.wbuf.len() => {
                self.sent = sent;
                if self.sent == self.wbuf.len() {
                    self.wbuf.clear();
                    self.sent = 0;
                    Self::shrink_send_buf(&mut self.wbuf);
                    Self::shrink_send_buf(&mut self.out);
                }
                let n = u64::try_from(n).unwrap_or(u64::MAX);
                self.written_bytes = self.written_bytes.saturating_add(n);
                while self
                    .reply_ends
                    .front()
                    .is_some_and(|&end| end <= self.written_bytes)
                {
                    self.reply_ends.pop_front();
                }
                true
            }
            _ => false,
        }
    }

    /// True when some response bytes have not been handed to a send yet or
    /// are still in the current send.
    pub(crate) fn has_unsent(&self) -> bool {
        self.sent < self.wbuf.len() || !self.out.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_proto::{encode_request, Opcode, FRAME_REQ_MIN};
    use std::net::TcpListener;

    use emberkv_core::types::Class;

    /// A connected socket pair end; the tests only exercise the buffers.
    fn conn() -> (Conn, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (Conn::new(server), client)
    }

    fn request(req_id: u32, key: &[u8], value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_request(
            &RequestFrame {
                opcode: Opcode::Put,
                class: Class::Cache,
                req_id,
                ttl_s: 0,
                key: key.to_vec(),
                value: value.to_vec(),
            },
            &mut out,
        );
        out
    }

    /// Copies `bytes` into the receive window as the kernel would, and records them.
    /// Returns how many bytes fit.
    fn deliver(c: &mut Conn, bytes: &[u8]) -> usize {
        let (ptr, len) = c.recv_window().expect("window");
        let n = bytes.len().min(len);
        // SAFETY: `recv_window` returned `len` writable bytes at `ptr` inside
        // `c.rbuf`, nothing else borrows them, and `n <= len`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, n) };
        assert!(c.on_recv(n));
        n
    }

    fn frame_ids(c: &mut Conn) -> Vec<u32> {
        let mut ids = Vec::new();
        loop {
            match c.next_frame() {
                Parsed::Frame {
                    frame: Ok(f),
                    consumed,
                } => {
                    assert!(consumed > 0);
                    ids.push(f.req_id);
                }
                Parsed::Frame { frame: Err(e), .. } => panic!("bad frame {e:?}"),
                Parsed::NeedMore => return ids,
                Parsed::Fatal => panic!("fatal"),
            }
        }
    }

    #[test]
    fn frames_split_across_receives_are_cut_once_whole() {
        let (mut c, _peer) = conn();
        let mut bytes = Vec::new();
        for id in 0..50 {
            bytes.extend(request(id, b"key", b"some value"));
        }
        // Deliver in odd-sized pieces; every frame comes out exactly once, in order.
        let mut ids = Vec::new();
        for piece in bytes.chunks(7) {
            assert_eq!(deliver(&mut c, piece), piece.len());
            ids.extend(frame_ids(&mut c));
        }
        assert_eq!(ids, (0..50).collect::<Vec<_>>());
        assert_eq!((c.rstart, c.rend), (0, 0));
    }

    #[test]
    fn largest_frame_grows_the_buffer_to_the_max_and_back() {
        let (mut c, _peer) = conn();
        // A body of exactly FRAME_REQ_MAX bytes: the value is too large, but the
        // frame is valid and must be cut (as an ERR_TOO_LARGE frame).
        let key = b"k";
        let value = vec![7u8; FRAME_REQ_MAX as usize - FRAME_REQ_MIN as usize - key.len()];
        let bytes = request(9, key, &value);
        assert_eq!(bytes.len(), READ_BUF_MAX);
        let mut off = 0;
        while off < bytes.len() {
            assert!(matches!(c.next_frame(), Parsed::NeedMore));
            off += deliver(&mut c, &bytes[off..]);
        }
        assert_eq!(c.rbuf.len(), READ_BUF_MAX);
        match c.next_frame() {
            Parsed::Frame {
                frame: Err((9, Status::ErrTooLarge)),
                consumed,
            } => assert_eq!(consumed, READ_BUF_MAX),
            other => panic!("unexpected {other:?}"),
        }
        // Empty again: the buffer is back to its initial size.
        assert_eq!(c.rbuf.len(), READ_BUF_INIT);
    }

    #[test]
    fn full_buffer_with_parsed_prefix_is_compacted_not_grown() {
        let (mut c, _peer) = conn();
        // Fill the buffer exactly: whole frames, then the start of one more.
        let one = request(1, b"key", &[0u8; 100]);
        let mut bytes = Vec::new();
        while bytes.len() + one.len() <= READ_BUF_INIT {
            bytes.extend(&one);
        }
        let whole = bytes.len() / one.len();
        let tail = READ_BUF_INIT - bytes.len();
        bytes.extend(&one[..tail]);
        assert_eq!(deliver(&mut c, &bytes), READ_BUF_INIT);
        assert_eq!(frame_ids(&mut c).len(), whole);
        // The window comes from moving the partial frame to the front.
        let (_, len) = c.recv_window().expect("window");
        assert_eq!(len, READ_BUF_INIT - tail);
        assert_eq!(c.rbuf.len(), READ_BUF_INIT);
        assert_eq!((c.rstart, c.rend), (0, tail));
        // The rest of the frame completes the moved prefix.
        assert_eq!(deliver(&mut c, &one[tail..]), one.len() - tail);
        assert_eq!(frame_ids(&mut c), vec![1]);
        assert_eq!((c.rstart, c.rend), (0, 0));
    }

    #[test]
    fn bad_frame_len_is_fatal_before_the_body() {
        let (mut c, _peer) = conn();
        deliver(&mut c, &(FRAME_REQ_MAX + 1).to_le_bytes());
        assert!(matches!(c.next_frame(), Parsed::Fatal));
        let (mut c, _peer) = conn();
        deliver(&mut c, &(FRAME_REQ_MIN - 1).to_le_bytes());
        assert!(matches!(c.next_frame(), Parsed::Fatal));
    }

    #[test]
    fn windows_are_refused_while_in_flight() {
        let (mut c, _peer) = conn();
        c.recv_in_flight = true;
        assert!(c.recv_window().is_none());
        c.queue_response(
            &ResponseFrame {
                status: Status::Ok,
                req_id: 1,
                payload: Vec::new(),
            },
            Answer::Driver,
        );
        c.send_in_flight = true;
        assert!(c.send_window().is_none());
        assert!(!c.idle());
        c.recv_in_flight = false;
        c.send_in_flight = false;
        assert!(c.idle());
    }

    #[test]
    fn on_recv_and_on_send_reject_counts_past_the_window() {
        let (mut c, _peer) = conn();
        let (_, len) = c.recv_window().expect("window");
        assert!(!c.on_recv(len + 1));
        assert_eq!(c.rend, 0);
        assert!(c.on_recv(len));
        c.queue_response(
            &ResponseFrame {
                status: Status::NotFound,
                req_id: 3,
                payload: vec![1, 2, 3],
            },
            Answer::Driver,
        );
        let (_, n) = c.send_window().expect("window");
        assert!(!c.on_send(n + 1));
        assert_eq!(c.sent, 0);
    }

    /// A copy of the bytes `send_window` lends, as the kernel would read them.
    fn send_bytes(c: &mut Conn) -> Vec<u8> {
        let (ptr, len) = c.send_window().expect("window");
        // SAFETY: `send_window` returned `len` readable bytes at `ptr` inside
        // `c.wbuf`, which is not modified while this copy is made.
        unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
    }

    // A half-closed connection is drained only when no reply is owed by the
    // machine, none is waiting to be sent and none is being sent. A short send
    // whose completion arrives in the same batch as the end of stream leaves
    // bytes unsent with no send in flight: not drained.
    #[test]
    fn drained_needs_eof_no_reply_owed_and_every_byte_written() {
        let (mut c, _peer) = conn();
        assert!(!c.drained(), "the peer is still sending");
        c.read_closed = true;
        assert!(c.drained());

        c.awaiting_replies = 1;
        assert!(!c.drained(), "a reply is still with the machine");
        c.awaiting_replies = 0;

        let frame = ResponseFrame {
            status: Status::Ok,
            req_id: 1,
            payload: b"abcdef".to_vec(),
        };
        c.queue_response(&frame, Answer::Driver);
        assert!(!c.send_in_flight);
        assert!(!c.drained(), "a reply is queued, not yet sent");

        let window = send_bytes(&mut c);
        c.send_in_flight = true;
        assert!(!c.drained(), "a send is in flight");
        assert!(c.on_send(1));
        c.send_in_flight = false;
        assert!(c.has_unsent());
        assert!(!c.drained(), "a short send left bytes unsent");

        let rest = send_bytes(&mut c);
        assert_eq!(rest.len(), window.len() - 1);
        c.send_in_flight = true;
        assert!(c.on_send(rest.len()));
        c.send_in_flight = false;
        assert!(c.drained());
    }

    #[test]
    fn partial_sends_continue_and_new_responses_wait_their_turn() {
        let (mut c, _peer) = conn();
        let first = ResponseFrame {
            status: Status::Ok,
            req_id: 1,
            payload: b"abc".to_vec(),
        };
        let second = ResponseFrame {
            status: Status::NotFound,
            req_id: 2,
            payload: Vec::new(),
        };
        let mut encoded_first = Vec::new();
        encode_response(&first, &mut encoded_first);
        let mut encoded_second = Vec::new();
        encode_response(&second, &mut encoded_second);

        assert!(c.send_window().is_none());
        assert!(!c.has_unsent());
        c.queue_response(&first, Answer::Driver);
        assert!(c.has_unsent());
        let window = send_bytes(&mut c);
        assert_eq!(window, encoded_first);
        c.send_in_flight = true;
        // Queued while the first send is in flight: kept apart.
        c.queue_response(&second, Answer::Driver);
        c.send_in_flight = false;
        assert!(c.on_send(5));
        // The rest of the first response goes before the second.
        let window = send_bytes(&mut c);
        assert_eq!(window, &encoded_first[5..]);
        assert!(c.on_send(window.len()));
        let window = send_bytes(&mut c);
        assert_eq!(window, encoded_second);
        assert!(c.on_send(window.len()));
        assert!(!c.has_unsent());
        assert!(c.send_window().is_none());
    }

    fn reply(req_id: u32, payload_len: usize) -> ResponseFrame {
        ResponseFrame {
            status: Status::Ok,
            req_id,
            payload: vec![0; payload_len],
        }
    }

    fn encoded_len(frame: &ResponseFrame) -> usize {
        let mut out = Vec::new();
        encode_response(frame, &mut out);
        out.len()
    }

    // A request is unanswered from the moment it is handed to the machine
    // until the last byte of its reply is written: a reply queued, or written
    // all but one byte, still counts.
    #[test]
    fn request_is_unanswered_until_the_last_reply_byte_is_written() {
        let (mut c, _peer) = conn();
        assert_eq!(c.unanswered(), 0);
        c.request_to_machine();
        c.request_to_machine();
        assert_eq!(c.unanswered(), 2);
        let (a, b) = (reply(1, 10), reply(2, 20));
        c.queue_response(&a, Answer::Machine);
        assert_eq!(c.unanswered(), 2, "queued is not written");
        let (_, n) = c.send_window().expect("window");
        assert_eq!(n, encoded_len(&a));
        assert!(c.on_send(n - 1));
        assert_eq!(c.unanswered(), 2, "one byte of the reply is left");
        // The second reply is queued while the first is still being sent.
        c.queue_response(&b, Answer::Machine);
        assert!(c.on_send(1));
        assert_eq!(c.unanswered(), 1);
        let (_, n) = c.send_window().expect("window");
        assert_eq!(n, encoded_len(&b));
        assert!(c.on_send(n - 1));
        assert_eq!(c.unanswered(), 1);
        assert!(c.on_send(1));
        assert_eq!(c.unanswered(), 0);
    }

    // One send covering several replies answers each one whose last byte it
    // writes, and only those.
    #[test]
    fn one_send_answers_every_reply_it_completes() {
        let (mut c, _peer) = conn();
        for id in 0..3 {
            c.request_to_machine();
            c.queue_response(&reply(id, 5), Answer::Machine);
        }
        let one = encoded_len(&reply(0, 5));
        let (_, n) = c.send_window().expect("window");
        assert_eq!(n, 3 * one);
        assert!(c.on_send(2 * one + 1));
        assert_eq!(c.unanswered(), 1);
        assert!(c.on_send(one - 1));
        assert_eq!(c.unanswered(), 0);
    }

    // Frames the driver answers itself count until written too; a machine
    // reply with no request awaiting it is sent but not counted.
    #[test]
    fn driver_answers_count_and_stray_machine_replies_do_not() {
        let (mut c, _peer) = conn();
        c.queue_response(&reply(1, 0), Answer::Driver);
        assert_eq!(c.unanswered(), 1);
        c.queue_response(&reply(2, 0), Answer::Machine);
        assert_eq!(c.unanswered(), 1, "stray reply counted");
        assert!(c.has_unsent());
        let (_, n) = c.send_window().expect("window");
        assert!(c.on_send(n));
        assert_eq!(c.unanswered(), 0);
        // A rejected send count changes nothing.
        c.queue_response(&reply(3, 0), Answer::Driver);
        let (_, n) = c.send_window().expect("window");
        assert!(!c.on_send(n + 1));
        assert_eq!(c.unanswered(), 1);
    }

    // The limit is reached at exactly CONN_PENDING_MAX unanswered requests,
    // and left as soon as one is answered.
    #[test]
    fn limit_is_reached_at_conn_pending_max() {
        let (mut c, _peer) = conn();
        for _ in 0..CONN_PENDING_MAX - 1 {
            c.request_to_machine();
        }
        assert!(!c.at_limit());
        c.request_to_machine();
        assert!(c.at_limit());
        assert_eq!(c.unanswered(), 1024);
        c.queue_response(&reply(0, 0), Answer::Machine);
        assert!(c.at_limit());
        let (_, n) = c.send_window().expect("window");
        assert!(c.on_send(n));
        assert!(!c.at_limit());
        assert_eq!(c.unanswered(), 1023);
    }

    // H8: send buffers shrink back after a slow-reader burst drains.
    #[test]
    fn send_buffers_shrink_after_burst() {
        let (mut c, _peer) = conn();
        // First burst goes into `wbuf` (well above SEND_BUF_KEEP = 256 KiB).
        for id in 0..32u32 {
            c.queue_response(&reply(id, 8_192), Answer::Driver);
        }
        let (_, first_len) = c.send_window().expect("first window");
        assert!(c.wbuf.capacity() > SEND_BUF_KEEP);
        c.send_in_flight = true;

        // Second burst queues into `out` while the first send is in flight.
        for id in 32..64u32 {
            c.queue_response(&reply(id, 8_192), Answer::Driver);
        }
        assert!(c.out.capacity() > SEND_BUF_KEEP);

        // Drain the first send: `wbuf` shrinks immediately on completion.
        c.send_in_flight = false;
        assert!(c.on_send(first_len));
        assert!(c.wbuf.capacity() <= SEND_BUF_KEEP);

        // Swap in the second burst and drain it: both buffers shrink.
        let (_, second_len) = c.send_window().expect("second window");
        assert!(c.out.capacity() <= SEND_BUF_KEEP);
        assert!(c.wbuf.capacity() > SEND_BUF_KEEP);
        c.send_in_flight = true;
        c.send_in_flight = false;
        assert!(c.on_send(second_len));
        assert!(!c.has_unsent());
        assert!(c.wbuf.capacity() <= SEND_BUF_KEEP);
        assert!(c.out.capacity() <= SEND_BUF_KEEP);
        // Shrinking keeps a warm reusable allocation instead of dropping to 0.
        assert!(c.wbuf.capacity() > 0);
        assert!(c.out.capacity() > 0);
    }

    #[test]
    fn send_buffers_reuse_capacity_up_to_keep_limit_without_reallocating() {
        let (mut c, _peer) = conn();
        // Queue a 128 KiB pipelined batch (well below SEND_BUF_KEEP = 256 KiB).
        for id in 0..128u32 {
            c.queue_response(&reply(id, 1024), Answer::Driver);
        }
        let (_, first_len) = c.send_window().expect("first window");
        assert!(first_len > 64 * 1024 && first_len <= SEND_BUF_KEEP);
        let cap_before = c.wbuf.capacity();
        let ptr_before = c.wbuf.as_ptr();
        c.send_in_flight = true;
        c.send_in_flight = false;
        assert!(c.on_send(first_len));
        // Capacity is retained after drain (no munmap/mmap churn).
        assert_eq!(c.wbuf.capacity(), cap_before);
        assert_eq!(c.wbuf.as_ptr(), ptr_before);
    }
}

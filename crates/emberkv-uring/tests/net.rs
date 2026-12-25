//! Integration tests of the io_uring driver over real TCP sockets (T-2.8).
//!
//! Each test runs a `Driver` on its own thread, listening on 127.0.0.1 port 0,
//! with a test machine that records what it sees. Clients are plain
//! `TcpStream`s speaking through `emberkv-proto`. Every blocking step has a
//! timeout, so a hung ring fails the test instead of hanging the run.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use emberkv_buf::{AlignedBuf, ALIGN};
use emberkv_core::api::{Action, DiskView, Event, IoBuf, IoId, Machine, Op, Phase, Response};
use emberkv_core::consts::{KEY_MAX, VAL_MAX};
use emberkv_core::types::{Class, Time};
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, ResponseFrame, Status,
    FRAME_REQ_MAX, FRAME_REQ_MIN, FRAME_RESP_MIN, PROTO_VER,
};
use emberkv_uring::Driver;

/// Longest a client read may block.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest to wait for the driver thread to start or for `run` to return.
const THREAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest to wait for the machine to see something.
const SEEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Poll step while waiting for the machine to see something.
const POLL_STEP: Duration = Duration::from_millis(1);

// ---------------------------------------------------------------------------
// Test machine
// ---------------------------------------------------------------------------

/// One thing the test machine saw.
#[derive(Debug, Clone)]
enum Seen {
    Request {
        conn: u64,
        req_id: u32,
        op: Op,
        now: Time,
    },
    ConnClosed {
        conn: u64,
    },
    Tick {
        now: Time,
    },
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// Makes actions on the driver thread (actions are not `Send`).
type MakeActions = fn() -> Vec<Action>;

/// How the test machine answers a request.
#[derive(Clone, Copy)]
enum Mode {
    /// Reply at once, from `handle`.
    Echo,
    /// Hold every reply until the next `tick`.
    ReplyInTick,
    /// Hold every reply until this many more `tick`s have passed after the
    /// one that follows the request.
    ReplyAfterTicks(u32),
    /// Emit these actions, then the reply, from `handle`. A function because
    /// actions are not `Send` and must be made on the driver thread.
    Extra(MakeActions),
}

/// The variants of `Response`, picked by a GET of key `[b'r', index]`.
fn response_variant(index: u8) -> Option<Response> {
    let all = [
        Response::Ok,
        Response::Value(b"the value".to_vec()),
        Response::NotFound,
        Response::Stats("a=1\nb=2\n".to_string()),
        Response::ErrFull,
        Response::ErrTooLarge,
        Response::ErrBadRequest,
        Response::ErrWrongShard,
        Response::ErrCorrupt,
        Response::ErrShuttingDown,
        Response::ErrNotReady,
    ];
    all.get(usize::from(index)).cloned()
}

/// Key of a GET answered with `HUGE_REPLY_LEN` bytes of `HUGE_BYTE`.
const HUGE_KEY: &[u8] = b"huge";
/// Length of that value: more than loopback socket buffers can hold.
const HUGE_REPLY_LEN: usize = 64 << 20;
const HUGE_BYTE: u8 = b'h';

/// What the test machine answers to `op`: a chosen variant for `GET r<n>`, a
/// huge value for `GET huge`, a fixed text for STATS, and otherwise the op
/// itself, printed, as the value.
fn answer(op: &Op) -> Response {
    match op {
        Op::Get { key, .. } if key == HUGE_KEY => Response::Value(vec![HUGE_BYTE; HUGE_REPLY_LEN]),
        Op::Get { key, .. } if key.len() == 2 && key[0] == b'r' => {
            response_variant(key[1]).unwrap_or(Response::ErrBadRequest)
        }
        Op::Stats => Response::Stats("stats".to_string()),
        _ => Response::Value(format!("{op:?}").into_bytes()),
    }
}

struct TestMachine {
    mode: Mode,
    log: Log,
    /// Held replies, each with the number of ticks still to wait.
    held: Vec<(u32, Action)>,
}

impl TestMachine {
    fn record(&self, seen: Seen) {
        self.log.lock().expect("log").push(seen);
    }
}

impl Machine for TestMachine {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        match ev {
            Event::Request { conn, req_id, op } => {
                // Recorded before the answer is built: a 64 MiB answer can be
                // slow to allocate on a loaded machine, and tests waiting for
                // the request must not wait for it too.
                let resp_op = op.clone();
                self.record(Seen::Request {
                    conn,
                    req_id,
                    op,
                    now,
                });
                let reply = Action::Reply {
                    conn,
                    req_id,
                    resp: answer(&resp_op),
                };
                match self.mode {
                    Mode::Echo => out.push(reply),
                    Mode::ReplyInTick => self.held.push((0, reply)),
                    Mode::ReplyAfterTicks(ticks) => self.held.push((ticks, reply)),
                    Mode::Extra(extra) => {
                        out.extend(extra());
                        out.push(reply);
                    }
                }
            }
            Event::ConnClosed { conn } => self.record(Seen::ConnClosed { conn }),
            // A stage-2 shard stops at once (T-2.9 stop sequence).
            Event::Shutdown => out.push(Action::Stopped),
            other => panic!("unexpected event {other:?}"),
        }
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.record(Seen::Tick { now });
        let mut still_held = Vec::new();
        for (ticks, reply) in self.held.drain(..) {
            match ticks.checked_sub(1) {
                None => out.push(reply),
                Some(left) => still_held.push((left, reply)),
            }
        }
        self.held = still_held;
    }

    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }

    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// ---------------------------------------------------------------------------
// Server harness
// ---------------------------------------------------------------------------

fn test_hello() -> Hello {
    Hello {
        proto_ver: PROTO_VER,
        shard_id: 3,
        nshards: 7,
        hash_seed: 0x0123_4567_89AB_CDEF,
        key_max: KEY_MAX as u16,
        val_max: VAL_MAX as u32,
    }
}

/// A driver running on its own thread.
struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<io::Result<()>>,
    log: Log,
}

fn start(mode: Mode) -> Server {
    start_on(SocketAddr::from(([127, 0, 0, 1], 0)), mode)
}

/// Like `start`, listening on `listen`.
fn start_on(listen: SocketAddr, mode: Mode) -> Server {
    let log = Log::default();
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let (thread_log, thread_stop) = (log.clone(), stop.clone());
    thread::spawn(move || {
        let machine = TestMachine {
            mode,
            log: thread_log,
            held: Vec::new(),
        };
        let mut driver = match Driver::new(machine, listen, test_hello()) {
            Ok(driver) => driver,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };
        let _ = ready_tx.send(Ok(driver.local_addr()));
        let result = driver.run(&thread_stop);
        drop(driver);
        let _ = done_tx.send(result);
    });
    let addr = ready_rx
        .recv_timeout(THREAD_TIMEOUT)
        .expect("driver thread did not start")
        .expect("Driver::new");
    Server {
        addr,
        stop,
        done: done_rx,
        log,
    }
}

impl Server {
    /// Sets the stop flag and returns what `run` returned.
    fn stop(&self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.result()
    }

    /// Waits for `run` to return (the driver is dropped by then).
    fn result(&self) -> io::Result<()> {
        match self.done.recv_timeout(THREAD_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("run did not return"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("driver thread panicked"),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.log.lock().expect("log").clone()
    }

    /// Waits until the machine has seen what `cond` asks for.
    fn wait_for(&self, what: &str, cond: impl Fn(&[Seen]) -> bool) {
        let deadline = Instant::now() + SEEN_TIMEOUT;
        while !cond(&self.log.lock().expect("log")) {
            assert!(Instant::now() < deadline, "machine never saw {what}");
            thread::sleep(POLL_STEP);
        }
    }

    /// `(conn, req_id, op)` of every request the machine saw, in order.
    fn requests(&self) -> Vec<(u64, u32, Op)> {
        requests_in(&self.seen())
    }

    /// Connection id the machine saw `req_id` arrive on.
    fn conn_of(&self, req_id: u32) -> u64 {
        self.wait_for("the request", |s| {
            requests_in(s).iter().any(|r| r.1 == req_id)
        });
        let requests = self.requests();
        let found = requests
            .iter()
            .find(|r| r.1 == req_id)
            .expect("request seen");
        found.0
    }

    fn closed(&self) -> Vec<u64> {
        closed_in(&self.seen())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn requests_in(seen: &[Seen]) -> Vec<(u64, u32, Op)> {
    seen.iter()
        .filter_map(|s| match s {
            Seen::Request {
                conn, req_id, op, ..
            } => Some((*conn, *req_id, op.clone())),
            _ => None,
        })
        .collect()
}

fn closed_in(seen: &[Seen]) -> Vec<u64> {
    seen.iter()
        .filter_map(|s| match s {
            Seen::ConnClosed { conn } => Some(*conn),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Client {
    fn connect(addr: SocketAddr) -> Client {
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_read_timeout(Some(IO_TIMEOUT)).expect("timeout");
        stream.set_write_timeout(Some(IO_TIMEOUT)).expect("timeout");
        stream.set_nodelay(true).expect("nodelay");
        Client {
            stream,
            buf: Vec::new(),
        }
    }

    fn send(&mut self, reqs: &[RequestFrame]) {
        let mut bytes = Vec::new();
        for r in reqs {
            encode_request(r, &mut bytes);
        }
        self.send_raw(&bytes);
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write");
    }

    /// Reads one response frame.
    fn recv(&mut self) -> ResponseFrame {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match parse_response(&self.buf) {
                Parsed::Frame { frame, consumed } => {
                    self.buf.drain(..consumed);
                    return frame;
                }
                Parsed::Fatal => panic!("bad response frame"),
                Parsed::NeedMore => {}
            }
            let n = self.stream.read(&mut chunk).expect("read response");
            assert!(n > 0, "connection closed before the response");
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn recv_n(&mut self, n: usize) -> Vec<ResponseFrame> {
        (0..n).map(|_| self.recv()).collect()
    }

    /// Asserts the server closed the connection without sending anything more.
    fn expect_closed(&mut self) {
        assert!(self.buf.is_empty(), "unread response bytes");
        let mut chunk = [0u8; 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => {}
            Ok(n) => panic!("got {n} bytes instead of a close"),
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            Err(err) => panic!("expected a close, got {err}"),
        }
    }
}

fn request(opcode: Opcode, class: Class, req_id: u32, key: &[u8], value: &[u8]) -> RequestFrame {
    RequestFrame {
        opcode,
        class,
        req_id,
        ttl_s: req_id % 1000,
        key: key.to_vec(),
        value: value.to_vec(),
    }
}

/// Request number `i` of a mixed stream: every opcode the machine sees, both
/// classes, distinct keys and values.
fn sample_request(req_id: u32, i: usize) -> RequestFrame {
    let class = if i % 3 == 0 {
        Class::Durable
    } else {
        Class::Cache
    };
    let key = format!("key-{i}").into_bytes();
    match i % 4 {
        0 => request(Opcode::Get, class, req_id, &key, b""),
        1 => request(
            Opcode::Put,
            class,
            req_id,
            &key,
            format!("value-{i}").repeat(i % 7).as_bytes(),
        ),
        2 => request(Opcode::Delete, class, req_id, &key, b""),
        _ => request(Opcode::Stats, Class::Cache, req_id, b"", b""),
    }
}

/// The op the machine must see for a well-formed request other than HELLO.
fn op_for(r: &RequestFrame) -> Op {
    match r.opcode {
        Opcode::Get => Op::Get {
            class: r.class,
            key: r.key.clone(),
        },
        Opcode::Put => Op::Put {
            class: r.class,
            key: r.key.clone(),
            value: r.value.clone(),
            ttl_s: r.ttl_s,
        },
        Opcode::Delete => Op::Delete {
            class: r.class,
            key: r.key.clone(),
        },
        Opcode::Stats => Op::Stats,
        Opcode::Hello => panic!("HELLO has no op"),
    }
}

/// The response the client must get for `r` from the test machine, by the
/// status table of docs/protocol.md section 3.
fn expected(r: &RequestFrame) -> (Status, Vec<u8>) {
    match answer(&op_for(r)) {
        Response::Ok => (Status::Ok, Vec::new()),
        Response::Value(v) => (Status::Ok, v),
        Response::NotFound => (Status::NotFound, Vec::new()),
        Response::Stats(s) => (Status::Ok, s.into_bytes()),
        Response::ErrFull => (Status::ErrFull, Vec::new()),
        Response::ErrTooLarge => (Status::ErrTooLarge, Vec::new()),
        Response::ErrBadRequest => (Status::ErrBadRequest, Vec::new()),
        Response::ErrWrongShard => (Status::ErrWrongShard, Vec::new()),
        Response::ErrCorrupt => (Status::ErrCorrupt, Vec::new()),
        Response::ErrShuttingDown => (Status::ErrShuttingDown, Vec::new()),
        Response::ErrNotReady => (Status::ErrNotReady, Vec::new()),
    }
}

/// Checks that `resps` answer exactly `reqs`, each with its expected response.
fn check_answers(reqs: &[RequestFrame], resps: Vec<ResponseFrame>) {
    let mut by_id = BTreeMap::new();
    for r in resps {
        let id = r.req_id;
        assert!(by_id.insert(id, r).is_none(), "two responses for {id}");
    }
    assert_eq!(by_id.len(), reqs.len());
    for req in reqs {
        let resp = by_id.get(&req.req_id).expect("response for every req_id");
        let (status, payload) = expected(req);
        assert_eq!(resp.status, status, "req_id {}", req.req_id);
        assert_eq!(resp.payload, payload, "req_id {}", req.req_id);
    }
}

// ---------------------------------------------------------------------------
// Acceptance criteria
// ---------------------------------------------------------------------------

// Criterion 1: 1 000 pipelined requests on one connection get 1 000 replies
// with the right req_id; the machine sees each as the matching Op.
#[test]
fn c1_thousand_pipelined_requests_on_one_connection() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..1000)
        .map(|i| sample_request(0x1000_0000 + 7 * i as u32, i))
        .collect();
    client.send(&reqs);
    check_answers(&reqs, client.recv_n(1000));

    let seen = server.requests();
    assert_eq!(seen.len(), 1000);
    let conn = seen[0].0;
    for ((c, req_id, op), req) in seen.iter().zip(&reqs) {
        assert_eq!(*c, conn);
        assert_eq!(*req_id, req.req_id);
        assert_eq!(*op, op_for(req));
    }
    server.stop().expect("run");
}

// Criterion 2: 64 connections at once, 1 000 requests each: every reply
// arrives, nothing hangs.
#[test]
fn c2_sixty_four_connections_thousand_requests_each() {
    const CONNS: u32 = 64;
    const PER_CONN: usize = 1000;
    let server = start(Mode::Echo);
    let addr = server.addr;
    let clients: Vec<_> = (0..CONNS)
        .map(|c| {
            thread::spawn(move || {
                let mut client = Client::connect(addr);
                let reqs: Vec<RequestFrame> = (0..PER_CONN)
                    .map(|i| sample_request((c << 16) | i as u32, i))
                    .collect();
                client.send(&reqs);
                check_answers(&reqs, client.recv_n(PER_CONN));
            })
        })
        .collect();
    for client in clients {
        client.join().expect("client thread");
    }
    let seen = server.requests();
    assert_eq!(seen.len(), CONNS as usize * PER_CONN);
    let conns: BTreeSet<u64> = seen.iter().map(|r| r.0).collect();
    assert_eq!(conns.len(), CONNS as usize);
    server.stop().expect("run");
}

// Criterion 3: a client that closes midway (with a partial frame sent, or with
// replies still being written) does not crash the server, and the machine
// gets ConnClosed for exactly that connection. Connection ids are not reused.
#[test]
fn c3_client_closing_midway_gives_conn_closed() {
    let server = start(Mode::Echo);

    // A partial frame after ten whole ones, then close.
    let mut first = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..10).map(|i| sample_request(100 + i as u32, i)).collect();
    first.send(&reqs);
    let mut partial = Vec::new();
    encode_request(&sample_request(110, 1), &mut partial);
    first.send_raw(&partial[..partial.len() / 2]);
    let first_conn = server.conn_of(109);
    drop(first);
    server.wait_for("ConnClosed of the first", |s| {
        closed_in(s).contains(&first_conn)
    });

    // Big replies the client never reads (about 40 MiB, more than the socket
    // buffers hold), then close while they are still being sent.
    let mut second = Client::connect(server.addr);
    let big = vec![b'x'; VAL_MAX];
    let reqs: Vec<RequestFrame> = (0..1000)
        .map(|i| request(Opcode::Put, Class::Cache, 200 + i, b"big", &big))
        .collect();
    second.send(&reqs);
    // Every request has reached the machine: the driver is now sending.
    let second_conn = server.conn_of(1199);
    drop(second);
    server.wait_for("ConnClosed of the second", |s| {
        closed_in(s).contains(&second_conn)
    });

    // The server still serves a new connection, under a new id.
    let mut third = Client::connect(server.addr);
    let req = sample_request(5000, 4);
    third.send(std::slice::from_ref(&req));
    check_answers(std::slice::from_ref(&req), third.recv_n(1));
    let third_conn = server.conn_of(5000);
    assert_ne!(first_conn, second_conn);
    assert!(third_conn != first_conn && third_conn != second_conn);
    assert_eq!(server.closed(), vec![first_conn, second_conn]);
    // The half frame of the first client never reached the machine.
    assert!(!server.requests().iter().any(|r| r.1 == 110));
    server.stop().expect("run");
}

// Criterion 4: a frame_len out of bounds closes that connection only.
#[test]
fn c4_bad_frame_len_closes_only_that_connection() {
    let server = start(Mode::Echo);
    let mut good = Client::connect(server.addr);
    let req = sample_request(1, 0);
    good.send(std::slice::from_ref(&req));
    check_answers(std::slice::from_ref(&req), good.recv_n(1));
    let good_conn = server.conn_of(1);

    let bad_lens = [FRAME_REQ_MIN - 1, FRAME_REQ_MAX + 1, 0, u32::MAX];
    let mut bad_conns = Vec::new();
    for (i, &frame_len) in bad_lens.iter().enumerate() {
        let mut bad = Client::connect(server.addr);
        // One good request first, so the connection is known to work.
        let req_id = 10 + i as u32;
        let req = sample_request(req_id, 2);
        bad.send(std::slice::from_ref(&req));
        check_answers(std::slice::from_ref(&req), bad.recv_n(1));
        bad_conns.push(server.conn_of(req_id));
        let mut bytes = frame_len.to_le_bytes().to_vec();
        bytes.resize(4 + FRAME_REQ_MIN as usize, 0);
        bad.send_raw(&bytes);
        bad.expect_closed();
    }
    server.wait_for("ConnClosed of every bad connection", |s| {
        bad_conns.iter().all(|c| closed_in(s).contains(c))
    });

    // The good connection is untouched. A STATS request is exactly
    // FRAME_REQ_MIN bytes long, the smallest allowed frame.
    let reqs: Vec<RequestFrame> = (0..100).map(|i| sample_request(1000 + i, 3)).collect();
    let mut smallest = Vec::new();
    encode_request(&reqs[0], &mut smallest);
    assert_eq!(smallest.len(), 4 + FRAME_REQ_MIN as usize);
    good.send(&reqs);
    check_answers(&reqs, good.recv_n(100));
    assert!(!server.closed().contains(&good_conn));
    assert_eq!(server.closed(), bad_conns);
    assert_eq!(server.requests().len(), 1 + bad_lens.len() + 100);
    server.stop().expect("run");
}

// Criterion 5: a whole frame with a bad field (unknown opcode) is answered
// ERR_BAD_REQUEST with its req_id, without the machine, and the connection
// stays open. A too-large key or value likewise gets ERR_TOO_LARGE: the status
// from parse_request is passed through.
#[test]
fn c5_inner_frame_error_is_answered_without_the_machine() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);

    let unknown_opcode: u8 = 9;
    let bad_id: u32 = 0xA5A5_0001;
    let mut bytes = FRAME_REQ_MIN.to_le_bytes().to_vec();
    bytes.extend_from_slice(&[unknown_opcode, 0, 0, 0]);
    bytes.extend_from_slice(&bad_id.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    let good_before = sample_request(2, 1);
    let long_key = request(
        Opcode::Put,
        Class::Cache,
        0xA5A5_0003,
        &[b'k'; KEY_MAX + 1],
        b"v",
    );
    let long_value = request(
        Opcode::Put,
        Class::Cache,
        0xA5A5_0004,
        b"k",
        &[0; VAL_MAX + 1],
    );
    let good_after = sample_request(5, 2);
    for r in [&good_before, &long_key, &long_value, &good_after] {
        encode_request(r, &mut bytes);
    }
    client.send_raw(&bytes);

    let resps: BTreeMap<u32, ResponseFrame> = client
        .recv_n(5)
        .into_iter()
        .map(|r| (r.req_id, r))
        .collect();
    let error = |status| ResponseFrame {
        status,
        req_id: 0,
        payload: Vec::new(),
    };
    let strip = |r: &ResponseFrame| ResponseFrame {
        req_id: 0,
        ..r.clone()
    };
    assert_eq!(strip(&resps[&bad_id]), error(Status::ErrBadRequest));
    assert_eq!(strip(&resps[&0xA5A5_0003]), error(Status::ErrTooLarge));
    assert_eq!(strip(&resps[&0xA5A5_0004]), error(Status::ErrTooLarge));
    for good in [&good_before, &good_after] {
        assert_eq!(
            (
                resps[&good.req_id].status,
                resps[&good.req_id].payload.clone()
            ),
            expected(good)
        );
    }

    // The connection is kept.
    let more = sample_request(6, 0);
    client.send(std::slice::from_ref(&more));
    check_answers(std::slice::from_ref(&more), client.recv_n(1));
    // The machine saw only the well-formed requests.
    let ids: Vec<u32> = server.requests().iter().map(|r| r.1).collect();
    assert_eq!(ids, vec![2, 5, 6]);
    assert!(server.closed().is_empty());
    server.stop().expect("run");
}

// Criterion 6: HELLO is answered OK with the Hello given to Driver::new; the
// machine sees no request for it.
#[test]
fn c6_hello_is_answered_by_the_driver() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    let hello = |req_id| request(Opcode::Hello, Class::Cache, req_id, b"", b"");
    let stats = request(Opcode::Stats, Class::Cache, 2, b"", b"");
    client.send(&[hello(0x4E11_0001), stats.clone(), hello(0x4E11_0003)]);
    let resps: BTreeMap<u32, ResponseFrame> = client
        .recv_n(3)
        .into_iter()
        .map(|r| (r.req_id, r))
        .collect();
    for id in [0x4E11_0001, 0x4E11_0003] {
        let resp = &resps[&id];
        assert_eq!(resp.status, Status::Ok);
        assert_eq!(resp.payload.len(), 24);
        assert_eq!(Hello::decode(&resp.payload), Some(test_hello()));
    }
    assert_eq!(
        (resps[&2].status, resps[&2].payload.clone()),
        expected(&stats)
    );
    let seen = server.requests();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].2, Op::Stats);
    server.stop().expect("run");
}

// Criterion 7: with no connection, setting stop makes run return Ok(()) within
// one second.
#[test]
fn c7_stop_while_idle_returns_within_a_second() {
    let server = start(Mode::Echo);
    // One idle turn has passed, so run is inside a wait for completions.
    server.wait_for("a tick", |s| {
        s.iter().any(|e| matches!(e, Seen::Tick { .. }))
    });
    let set = Instant::now();
    let result = server.stop();
    let took = set.elapsed();
    result.expect("run");
    assert!(took < Duration::from_secs(1), "run took {took:?} to stop");
}

// ---------------------------------------------------------------------------
// Other parts of the contract
// ---------------------------------------------------------------------------

// Every Response variant reaches the client with the status and payload of the
// table in docs/protocol.md section 3.
#[test]
fn every_reply_variant_reaches_the_client() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..11u8)
        .map(|n| {
            request(
                Opcode::Get,
                Class::Cache,
                40 + u32::from(n),
                &[b'r', n],
                b"",
            )
        })
        .collect();
    assert!(response_variant(10).is_some() && response_variant(11).is_none());
    client.send(&reqs);
    let resps = client.recv_n(reqs.len());
    let statuses: BTreeSet<u8> = resps.iter().map(|r| r.status as u8).collect();
    assert_eq!(statuses.len(), 9, "all nine statuses appear");
    check_answers(&reqs, resps);
    server.stop().expect("run");
}

// A reply far larger than the socket buffers is written out in full, and a
// reply queued while that send is still in flight goes out after it, with no
// further request to trigger another send.
#[test]
fn reply_queued_behind_a_send_in_flight_goes_out() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    client.send(&[request(Opcode::Get, Class::Cache, 1, HUGE_KEY, b"")]);
    // The first bytes of the huge reply have arrived: its send is in flight,
    // and it cannot finish while this client reads nothing more (64 MiB is
    // more than loopback socket buffers hold).
    let mut head = [0u8; 4];
    client.stream.read_exact(&mut head).expect("frame_len");
    let huge_len = FRAME_RESP_MIN as usize + HUGE_REPLY_LEN;
    assert_eq!(u32::from_le_bytes(head) as usize, huge_len);
    let small = sample_request(2, 0);
    client.send(std::slice::from_ref(&small));
    server.conn_of(2);

    // Now read everything: the rest of the huge reply, then the small one.
    let mut body = vec![0u8; huge_len];
    client.stream.read_exact(&mut body).expect("huge reply");
    assert_eq!(body[0], Status::Ok as u8);
    // status, 3 reserved bytes, req_id (docs/protocol.md section 3), payload.
    assert_eq!(u32::from_le_bytes([body[4], body[5], body[6], body[7]]), 1);
    assert!(body[FRAME_RESP_MIN as usize..]
        .iter()
        .all(|&b| b == HUGE_BYTE));
    check_answers(std::slice::from_ref(&small), client.recv_n(1));
    server.stop().expect("run");
}

// Closing a connection (here for a bad frame_len) stops a send that is still
// in flight on it: the client gets a cut-short reply and then the close, not
// the whole 64 MiB.
#[test]
fn closing_a_connection_stops_its_send_in_flight() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    client.send(&[request(Opcode::Get, Class::Cache, 1, HUGE_KEY, b"")]);
    let mut head = [0u8; 4];
    client.stream.read_exact(&mut head).expect("frame_len");
    let conn = server.conn_of(1);
    client.send_raw(&0u32.to_le_bytes());
    server.wait_for("ConnClosed", |s| closed_in(s).contains(&conn));

    let mut total = head.len();
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        match client.stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => break,
            Err(err) => panic!("expected the close, got {err}"),
        }
    }
    let whole = 4 + FRAME_RESP_MIN as usize + HUGE_REPLY_LEN;
    assert!(total < whole, "the whole reply ({total} bytes) was sent");
    server.stop().expect("run");
}

// A client that sends its requests, shuts down its sending side, then reads
// (like `nc -N`) gets every reply in full, a 64 MiB one included, then the
// close. The machine gets ConnClosed once the connection is really closed.
#[test]
fn half_closed_client_gets_every_reply() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    let small = sample_request(2, 0);
    client.send(&[
        request(Opcode::Get, Class::Cache, 1, HUGE_KEY, b""),
        small.clone(),
    ]);
    client.stream.shutdown(Shutdown::Write).expect("shutdown");
    let conn = server.conn_of(1);

    let mut all = Vec::new();
    client
        .stream
        .read_to_end(&mut all)
        .expect("read to the close");
    let huge_frame = 4 + FRAME_RESP_MIN as usize + HUGE_REPLY_LEN;
    assert!(all.len() > huge_frame, "got {} bytes", all.len());
    let (huge, rest) = all.split_at(huge_frame);
    assert_eq!(
        u32::from_le_bytes([huge[0], huge[1], huge[2], huge[3]]) as usize,
        huge_frame - 4
    );
    // frame_len, status, 3 reserved bytes, req_id (docs/protocol.md section 3).
    assert_eq!(huge[4], Status::Ok as u8);
    assert_eq!(
        u32::from_le_bytes([huge[8], huge[9], huge[10], huge[11]]),
        1
    );
    assert!(huge[4 + FRAME_RESP_MIN as usize..]
        .iter()
        .all(|&b| b == HUGE_BYTE));
    match parse_response(rest) {
        Parsed::Frame { frame, consumed } => {
            assert_eq!(consumed, rest.len(), "bytes after the last reply");
            check_answers(std::slice::from_ref(&small), vec![frame]);
        }
        other => panic!("second reply missing: {other:?}"),
    }
    server.wait_for("ConnClosed", |s| closed_in(s).contains(&conn));
    server.stop().expect("run");
}

// A peer that shuts down its sending side when it is owed nothing is closed
// at once: it reads the close, and the machine gets ConnClosed.
#[test]
fn half_close_with_nothing_owed_closes_at_once() {
    let server = start(Mode::Echo);
    let mut client = Client::connect(server.addr);
    let req = sample_request(400, 0);
    client.send(std::slice::from_ref(&req));
    check_answers(std::slice::from_ref(&req), client.recv_n(1));
    let conn = server.conn_of(400);
    client.stream.shutdown(Shutdown::Write).expect("shutdown");
    client.expect_closed();
    server.wait_for("ConnClosed", |s| closed_in(s).contains(&conn));
    server.stop().expect("run");
}

// After the peer shuts down its sending side, the connection stays open until
// the machine has replied to every request it was handed, however late.
#[test]
fn half_close_waits_for_replies_still_with_the_machine() {
    let server = start(Mode::ReplyAfterTicks(3));
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..10)
        .map(|i| sample_request(300 + i, i as usize))
        .collect();
    client.send(&reqs);
    client.stream.shutdown(Shutdown::Write).expect("shutdown");
    let conn = server.conn_of(309);
    check_answers(&reqs, client.recv_n(reqs.len()));
    client.expect_closed();
    server.wait_for("ConnClosed", |s| closed_in(s).contains(&conn));
    server.stop().expect("run");
}

/// Environment variable that makes `accept_shortage_child` do its work.
const ACCEPT_CHILD_ENV: &str = "EMBERKV_URING_ACCEPT_CHILD";
/// How long the child counts ticks while accepts fail.
const MEASURE_WINDOW: Duration = Duration::from_secs(1);
/// Most ticks allowed in that window. An idle loop turns about every
/// 100 ms; a loop that re-arms a failing accept at once turns millions of times.
const MAX_TICKS_PER_WINDOW: usize = 100;

fn nofile_limit() -> libc::rlimit {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one `rlimit` into the struct passed, which
    // lives for the whole call.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    assert_eq!(rc, 0, "getrlimit: {}", io::Error::last_os_error());
    limit
}

fn set_nofile_limit(limit: &libc::rlimit) {
    // SAFETY: setrlimit only reads the struct passed, which lives for the call.
    let rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) };
    assert_eq!(rc, 0, "setrlimit: {}", io::Error::last_os_error());
}

/// The server side of `accept_pauses_on_fd_shortage_and_recovers`. It changes
/// the fd limit of its whole process, so it runs alone in a child process,
/// driven over stdin and stdout. Without the environment variable it does
/// nothing.
#[test]
#[ignore = "run in a child process by accept_pauses_on_fd_shortage_and_recovers"]
fn accept_shortage_child() {
    if std::env::var_os(ACCEPT_CHILD_ENV).is_none() {
        return;
    }
    let original = nofile_limit();
    // The soft limit is lowered before the driver starts, because the kernel
    // reads it when an io_uring accept is prepared, not when the fd is made.
    // It leaves FD_HEADROOM numbers above the lowest free one, enough for the
    // two fds the driver opens (the ring and the listener) wherever inherited
    // fds sit. Every number still free below the limit is then taken by a
    // filler, so no new fd can be made and every accept fails with EMFILE.
    const FD_HEADROOM: i32 = 64;
    let lowest_free = File::open("/dev/null").expect("open").as_raw_fd();
    set_nofile_limit(&libc::rlimit {
        rlim_cur: libc::rlim_t::try_from(lowest_free + FD_HEADROOM).expect("fd number"),
        rlim_max: original.rlim_max,
    });
    let server = start(Mode::Echo);
    let ticks = |seen: &[Seen]| {
        seen.iter()
            .filter(|s| matches!(s, Seen::Tick { .. }))
            .count()
    };
    // The kernel reserves an fd when it starts an accept and gives it back when
    // no connection is waiting. Filling in that moment would leave that one
    // number free (BUG-3), so the driver first gets past its first submission:
    // it ticks only after that.
    let started = Instant::now();
    while ticks(&server.seen()) == 0 {
        assert!(
            started.elapsed() < THREAD_TIMEOUT,
            "the driver never ticked"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let mut fillers = Vec::new();
    let no_fd_left = loop {
        match File::open("/dev/null") {
            Ok(file) => {
                assert!(
                    fillers.len() < FD_HEADROOM as usize,
                    "the limit is not enforced"
                );
                fillers.push(file);
            }
            Err(err) => break err.raw_os_error(),
        }
    };
    assert_eq!(no_fd_left, Some(libc::EMFILE));
    println!("PORT {}", server.addr.port());
    let mut lines = io::stdin().lock().lines();
    let mut next_line = || lines.next().expect("parent line").expect("read stdin");
    assert_eq!(next_line(), "MEASURE");
    let before = ticks(&server.seen());
    thread::sleep(MEASURE_WINDOW);
    let after = ticks(&server.seen());
    println!("TICKS {}", after - before);
    println!("REQUESTS {}", server.requests().len());
    drop(fillers);
    set_nofile_limit(&original);
    println!("RESTORED");
    assert_eq!(next_line(), "DONE");
    server.stop().expect("run");
    println!("STOPPED");
}

// An accept that fails for lack of fds (EMFILE) is not re-armed at once, so
// the loop does not spin; once fds are available again, the waiting
// connections are accepted and served.
#[test]
fn accept_pauses_on_fd_shortage_and_recovers() {
    let mut child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "accept_shortage_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ACCEPT_CHILD_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child");
    let mut to_child = child.stdin.take().expect("child stdin");
    let from_child = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(from_child).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let expect_line = |prefix: &str| -> String {
        loop {
            let line = rx
                .recv_timeout(THREAD_TIMEOUT)
                .unwrap_or_else(|_| panic!("child never printed {prefix:?}"));
            // libtest may have written "test name ... " on the same line first.
            if let Some((_, rest)) = line.split_once(prefix) {
                return rest.to_string();
            }
        }
    };

    let port: u16 = expect_line("PORT ").parse().expect("port");
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let reqs: Vec<RequestFrame> = (0..4u32).map(|i| sample_request(i, i as usize)).collect();
    let mut clients: Vec<Client> = reqs.iter().map(|_| Client::connect(addr)).collect();
    for (client, req) in clients.iter_mut().zip(&reqs) {
        client.send(std::slice::from_ref(req));
    }
    writeln!(to_child, "MEASURE").expect("to child");
    let ticks: usize = expect_line("TICKS ").parse().expect("ticks");
    let seen: usize = expect_line("REQUESTS ").parse().expect("requests");
    assert_eq!(seen, 0, "a connection was accepted despite the fd limit");
    assert!(
        ticks > 0 && ticks < MAX_TICKS_PER_WINDOW,
        "{ticks} ticks in {MEASURE_WINDOW:?}"
    );
    expect_line("RESTORED");
    for (client, req) in clients.iter_mut().zip(&reqs) {
        check_answers(std::slice::from_ref(req), client.recv_n(1));
    }
    writeln!(to_child, "DONE").expect("to child");
    expect_line("STOPPED");
    assert!(child.wait().expect("child exit").success());
}

// tick is called after each batch of events: a machine that answers only from
// tick still answers every request. The Time it gets is the raw clock.
#[test]
fn tick_follows_each_batch_and_time_is_the_raw_clock() {
    let server = start(Mode::ReplyInTick);
    let mut client = Client::connect(server.addr);
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let started = Instant::now();
    for round in 0..5u32 {
        let reqs: Vec<RequestFrame> = (0..10)
            .map(|i| sample_request(round * 100 + i as u32, i))
            .collect();
        client.send(&reqs);
        check_answers(&reqs, client.recv_n(10));
    }
    let elapsed = started.elapsed();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();

    let seen = server.seen();
    let times: Vec<Time> = seen
        .iter()
        .map(|s| match s {
            Seen::Request { now, .. } | Seen::Tick { now } => *now,
            Seen::ConnClosed { .. } => unreachable!(),
        })
        .collect();
    for pair in times.windows(2) {
        assert!(pair[0].mono_ns <= pair[1].mono_ns, "mono_ns went back");
    }
    let requests: Vec<Time> = seen
        .iter()
        .filter_map(|s| match s {
            Seen::Request { now, .. } => Some(*now),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 50);
    for t in &requests {
        let wall = u64::from(t.wall_s);
        assert!(
            before <= wall && wall <= after,
            "wall_s {wall} not in {before}..={after}"
        );
    }
    // Nanoseconds: the requests span no more than the real time they took.
    let span = requests[49].mono_ns - requests[0].mono_ns;
    assert!(
        span > 0 && u128::from(span) <= elapsed.as_nanos(),
        "span {span}"
    );
    server.stop().expect("run");
}

fn read_action() -> Vec<Action> {
    vec![Action::Read {
        io: IoId(1),
        offset: 0,
        len: ALIGN as u32,
    }]
}

fn write_action() -> Vec<Action> {
    let buf = AlignedBuf::zeroed(ALIGN).expect("buffer");
    vec![Action::Write {
        io: IoId(2),
        offset: 0,
        buf: IoBuf::Owned(buf),
    }]
}

fn sync_action() -> Vec<Action> {
    vec![Action::Sync { io: IoId(3) }]
}

fn trim_action() -> Vec<Action> {
    vec![Action::Trim {
        offset: 0,
        len: ALIGN as u64,
    }]
}

// Read, Write, Sync and Trim make run return an Unsupported error at this stage.
#[test]
fn file_actions_make_run_fail_as_unsupported() {
    let cases: [(MakeActions, &str); 4] = [
        (read_action, "Read"),
        (write_action, "Write"),
        (sync_action, "Sync"),
        (trim_action, "Trim"),
    ];
    for (extra, name) in cases {
        let server = start(Mode::Extra(extra));
        let mut client = Client::connect(server.addr);
        client.send(&[sample_request(1, 0)]);
        let err = server.result().expect_err("run must fail");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{name}");
        assert!(err.to_string().contains(name), "{name}: {err}");
        // The reply emitted after the failing action is not sent.
        client.expect_closed();
    }
}

fn past_wake() -> Vec<Action> {
    vec![Action::WakeAt { mono_ns: 0 }]
}

// A WakeAt already in the past (T-2.9 timers) does not disturb the replies
// after it, and run keeps going.
#[test]
fn wake_at_in_the_past_leaves_replies_alone() {
    let server = start(Mode::Extra(past_wake));
    let mut client = Client::connect(server.addr);
    for round in 0..3u32 {
        let reqs: Vec<RequestFrame> = (0..5).map(|i| sample_request(round * 10 + i, 1)).collect();
        client.send(&reqs);
        check_answers(&reqs, client.recv_n(5));
    }
    server.stop().expect("run");
}

// After run returns and the driver is dropped, every open connection is closed.
#[test]
fn dropping_the_driver_closes_open_connections() {
    let server = start(Mode::Echo);
    let mut clients: Vec<Client> = (0..4).map(|_| Client::connect(server.addr)).collect();
    for (i, client) in clients.iter_mut().enumerate() {
        let req = sample_request(i as u32, i);
        client.send(std::slice::from_ref(&req));
        check_answers(std::slice::from_ref(&req), client.recv_n(1));
    }
    server.stop().expect("run");
    for client in &mut clients {
        client.expect_closed();
    }
}

/// Rounds and connections of `dropping_the_driver_with_reads_in_flight_is_safe`.
const DROP_ROUNDS: u32 = 100;
const DROP_CONNS: u32 = 64;

// Acceptance 8: the driver is dropped while 64 connections are open, each with
// a receive in flight; the clients then send more data into them. 100 rounds:
// the drop never hangs or panics, and every client sees its connection closed.
#[test]
fn dropping_the_driver_with_reads_in_flight_is_safe() {
    let mut more = Vec::new();
    encode_request(
        &request(Opcode::Get, Class::Cache, 1, b"late", b""),
        &mut more,
    );
    for round in 0..DROP_ROUNDS {
        let server = start(Mode::Echo);
        let mut clients: Vec<Client> = (0..DROP_CONNS)
            .map(|_| Client::connect(server.addr))
            .collect();
        for (i, client) in (0..DROP_CONNS).zip(clients.iter_mut()) {
            let req = sample_request(i, i as usize);
            client.send(std::slice::from_ref(&req));
            // The driver arms the next receive before the machine sees the
            // request, so once the reply is here a receive is in flight.
            check_answers(std::slice::from_ref(&req), client.recv_n(1));
        }
        // Stops `run` and drops the driver, on its own thread, within
        // THREAD_TIMEOUT.
        server
            .stop()
            .unwrap_or_else(|err| panic!("round {round}: run: {err}"));
        for client in &mut clients {
            // The peer is gone: the write may fail, which is fine.
            let _ = client.stream.write_all(&more);
        }
        for client in &mut clients {
            client.expect_closed();
        }
    }
}

/// Binds a TCP socket to `addr` without `SO_REUSEADDR`; returns the errno of
/// a failed bind.
fn bind_without_reuseaddr(addr: SocketAddr) -> Result<(), i32> {
    let SocketAddr::V4(v4) = addr else {
        panic!("IPv4 only");
    };
    // SAFETY: socket takes no pointers; the result is checked below.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(fd >= 0, "socket: {}", io::Error::last_os_error());
    // SAFETY: `fd` is a new socket that nothing else owns; `OwnedFd` closes
    // it exactly once.
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: v4.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(v4.ip().octets()),
        },
        sin_zero: [0; 8],
    };
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_in>()).expect("len");
    // SAFETY: `sin` is a valid `sockaddr_in` that lives for the whole call,
    // and `len` is its size; `owned` keeps the fd open.
    let rc = unsafe {
        libc::bind(
            owned.as_raw_fd(),
            std::ptr::addr_of!(sin).cast::<libc::sockaddr>(),
            len,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    }
}

// The listening socket has SO_REUSEADDR: after a server goes away while its
// connections are still open on the client side, a new server binds the same
// port at once. Without the flag the port is refused, as the control shows.
#[test]
fn listener_rebinds_while_old_connections_linger() {
    let server = start(Mode::Echo);
    let addr = server.addr;
    let mut clients: Vec<Client> = (0..4).map(|_| Client::connect(addr)).collect();
    for (i, client) in (0..4u32).zip(clients.iter_mut()) {
        let req = sample_request(i, i as usize);
        client.send(std::slice::from_ref(&req));
        check_answers(std::slice::from_ref(&req), client.recv_n(1));
    }
    server.stop().expect("run");
    // The old server's sockets still hold the port.
    assert_eq!(bind_without_reuseaddr(addr), Err(libc::EADDRINUSE));

    let again = start_on(addr, Mode::Echo);
    assert_eq!(again.addr, addr);
    let mut client = Client::connect(addr);
    let req = sample_request(7, 7);
    client.send(std::slice::from_ref(&req));
    check_answers(std::slice::from_ref(&req), client.recv_n(1));
    again.stop().expect("run");
    drop(clients);
}

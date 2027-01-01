//! Integration tests of the driver's flow control (T-2.9): timers, the limit
//! on unanswered requests per connection, the stop sequence and
//! `Action::Fatal`. Tests that send signals are in `tests/signal.rs`.
//!
//! Each test runs a `Driver` on its own thread, listening on 127.0.0.1 port 0,
//! with a test machine built on that thread. Every blocking step has a
//! timeout, so a hung driver fails the test instead of hanging the run.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_core::api::{Action, DiskView, Event, Machine, Op, Phase, Response};
use emberkv_core::consts::{CONN_PENDING_MAX, KEY_MAX, VAL_MAX};
use emberkv_core::types::{Class, Time};
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, ResponseFrame, Status,
    FRAME_RESP_MIN, PROTO_VER,
};
use emberkv_uring::Driver;

/// Longest a client read or write may block.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest to wait for the driver thread to start or for `run` to return.
const THREAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest to wait for some state to be reached.
const STATE_TIMEOUT: Duration = Duration::from_secs(20);
/// Poll step while waiting for some state.
const POLL_STEP: Duration = Duration::from_millis(1);

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn test_hello() -> Hello {
    Hello {
        proto_ver: PROTO_VER,
        shard_id: 0,
        nshards: 1,
        hash_seed: 0,
        key_max: KEY_MAX as u16,
        val_max: VAL_MAX as u32,
    }
}

/// A driver running on its own thread.
struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<(io::Result<()>, Instant)>,
}

/// Starts a driver whose machine `make` builds on the driver thread (actions
/// are not `Send`), stopped by `stop`.
fn start_with<M, F>(make: F, stop: Arc<AtomicBool>) -> Server
where
    M: Machine + 'static,
    F: FnOnce() -> M + Send + 'static,
{
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let thread_stop = stop.clone();
    thread::spawn(move || {
        let listen = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut driver = match Driver::new(make(), listen, test_hello()) {
            Ok(driver) => driver,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };
        let _ = ready_tx.send(Ok(driver.local_addr()));
        let result = driver.run(&thread_stop);
        let returned = Instant::now();
        drop(driver);
        let _ = done_tx.send((result, returned));
    });
    let addr = ready_rx
        .recv_timeout(THREAD_TIMEOUT)
        .expect("driver thread did not start")
        .expect("Driver::new");
    Server {
        addr,
        stop,
        done: done_rx,
    }
}

fn start<M, F>(make: F) -> Server
where
    M: Machine + 'static,
    F: FnOnce() -> M + Send + 'static,
{
    start_with(make, Arc::new(AtomicBool::new(false)))
}

impl Server {
    fn set_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Waits for `run` to return; gives its result and when it returned.
    fn result(&self) -> (io::Result<()>, Instant) {
        match self.done.recv_timeout(THREAD_TIMEOUT) {
            Ok(done) => done,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("run did not return"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("driver thread panicked"),
        }
    }

    /// Sets the stop flag and returns what `run` returned.
    fn stop(&self) -> io::Result<()> {
        self.set_stop();
        self.result().0
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Waits until `cond` holds.
fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + STATE_TIMEOUT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL_STEP);
    }
}

/// Answers `Shutdown` with `Stopped`, as a stage-2 shard does.
fn stop_at_once(ev: &Event, out: &mut Vec<Action>) -> bool {
    if matches!(ev, Event::Shutdown) {
        out.push(Action::Stopped);
        return true;
    }
    false
}

fn get(req_id: u32, key: &[u8]) -> RequestFrame {
    RequestFrame {
        opcode: Opcode::Get,
        class: Class::Cache,
        req_id,
        ttl_s: 0,
        key: key.to_vec(),
        value: Vec::new(),
    }
}

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
    /// Bytes read off the socket so far.
    read_bytes: u64,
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
            read_bytes: 0,
        }
    }

    fn send(&mut self, reqs: &[RequestFrame]) {
        let mut bytes = Vec::new();
        for r in reqs {
            encode_request(r, &mut bytes);
        }
        self.stream.write_all(&bytes).expect("write");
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
            self.read_bytes += n as u64;
            self.buf.extend_from_slice(&chunk[..n]);
        }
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

// ---------------------------------------------------------------------------
// Socket queues, read from /proc/net/tcp
// ---------------------------------------------------------------------------

/// `/proc/net/tcp` spelling of an IPv4 socket address.
fn proc_addr(addr: SocketAddr) -> String {
    let IpAddr::V4(ip) = addr.ip() else {
        panic!("IPv4 only")
    };
    format!(
        "{:08X}:{:04X}",
        u32::from_le_bytes(ip.octets()),
        addr.port()
    )
}

/// `(tx_queue, rx_queue)` in bytes of the TCP socket from `local` to
/// `remote`, if there is one.
fn socket_queues(local: SocketAddr, remote: SocketAddr) -> Option<(u64, u64)> {
    let table = std::fs::read_to_string("/proc/net/tcp").expect("read /proc/net/tcp");
    let (local, remote) = (proc_addr(local), proc_addr(remote));
    for line in table.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 4 && fields[1] == local && fields[2] == remote {
            let (tx, rx) = fields[4].split_once(':').expect("tx:rx");
            let tx = u64::from_str_radix(tx, 16).expect("tx_queue");
            let rx = u64::from_str_radix(rx, 16).expect("rx_queue");
            return Some((tx, rx));
        }
    }
    None
}

/// Bytes the server has written into its socket towards `client`: what the
/// client read, what waits in the client's receive queue, and what is still in
/// the server's send queue. Loopback has nothing on the wire in between.
fn server_written_bytes(server: SocketAddr, client: &Client) -> u64 {
    let local = client.stream.local_addr().expect("local addr");
    // The server socket is gone once the server has closed a half-closed
    // connection, with nothing left to send.
    let (server_tx, _) = socket_queues(server, local).unwrap_or((0, 0));
    let (_, client_rx) = socket_queues(local, server).expect("client socket");
    client.read_bytes + client_rx + server_tx
}

// ---------------------------------------------------------------------------
// Criterion 1: limit on unanswered requests per connection
// ---------------------------------------------------------------------------

/// Payload of every reply in the flow-control tests, as the criterion asks.
const BIG_PAYLOAD: usize = 8 * 1024;
/// Bytes of one such reply on the wire: length prefix, fixed body, payload.
const BIG_REPLY_BYTES: u64 = 4 + FRAME_RESP_MIN as u64 + BIG_PAYLOAD as u64;
/// Requests sent without reading, as the criterion asks.
const FLOOD: u32 = 2000;
/// How long counters must stay unchanged to call the server paused.
const SETTLE: Duration = Duration::from_millis(400);

/// Replies at once with `BIG_PAYLOAD` bytes; counts the requests and the
/// closed connections it sees.
struct BigReply {
    requests: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
}

impl Machine for BigReply {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if stop_at_once(&ev, out) {
            return;
        }
        if let Event::ConnClosed { .. } = ev {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
        if let Event::Request { conn, req_id, .. } = ev {
            self.requests.fetch_add(1, Ordering::SeqCst);
            out.push(Action::Reply {
                conn,
                req_id,
                resp: Response::Value(vec![(req_id % 251) as u8; BIG_PAYLOAD]),
            });
        }
    }
    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

/// Checks a reply of the flow-control tests and returns its req_id.
fn check_big_reply(resp: &ResponseFrame) -> u32 {
    assert_eq!(resp.status, Status::Ok);
    assert_eq!(resp.payload.len(), BIG_PAYLOAD);
    let byte = (resp.req_id % 251) as u8;
    assert!(
        resp.payload.iter().all(|&b| b == byte),
        "payload of {}",
        resp.req_id
    );
    resp.req_id
}

/// Checks the bound of criterion 1 for the connection of `client`: the
/// machine has no more requests than replies fully written plus
/// `CONN_PENDING_MAX`. The request count is read before the written bytes,
/// which only grow. Returns both counts.
fn check_bound(server: SocketAddr, client: &Client, requests: &AtomicUsize) -> (usize, u64) {
    let machine = requests.load(Ordering::SeqCst);
    let replies = server_written_bytes(server, client) / BIG_REPLY_BYTES;
    assert!(
        machine as u64 <= replies + CONN_PENDING_MAX as u64,
        "machine has {machine} requests, {replies} replies written"
    );
    (machine, replies)
}

/// Checks the bound until the driver has stayed paused exactly at the limit,
/// short of all `FLOOD` requests, for `SETTLE`. Counts that stand still below
/// the limit do not end the wait: on a loaded machine the driver thread may
/// simply not have run. A driver that stays there fails after `STATE_TIMEOUT`.
fn expect_paused_at_limit(server: SocketAddr, client: &Client, requests: &AtomicUsize) {
    let deadline = Instant::now() + STATE_TIMEOUT;
    let mut last = check_bound(server, client, requests);
    let mut since = Instant::now();
    while since.elapsed() < SETTLE || last.0 as u64 != last.1 + CONN_PENDING_MAX as u64 {
        assert!(
            Instant::now() < deadline,
            "server never paused at the limit: {} requests, {} replies written",
            last.0,
            last.1
        );
        thread::sleep(POLL_STEP);
        let now = check_bound(server, client, requests);
        if now != last {
            last = now;
            since = Instant::now();
        }
    }
    // Paused: the socket buffers are full and the connection is at the limit.
    let (machine, replies) = last;
    eprintln!("paused with {machine} requests at the machine, {replies} replies written");
    assert!(machine < FLOOD as usize, "the limit never applied");
    assert_eq!(machine as u64, replies + CONN_PENDING_MAX as u64);
}

/// Reads all `FLOOD` replies, each once, checking the bound as it goes.
fn read_every_reply(server: SocketAddr, client: &mut Client, requests: &AtomicUsize) {
    let mut ids = BTreeSet::new();
    for n in 0..FLOOD {
        let resp = client.recv();
        assert!(ids.insert(check_big_reply(&resp)), "two replies");
        if n % 50 == 0 {
            check_bound(server, client, requests);
        }
    }
    assert_eq!(ids, (0..FLOOD).collect());
    assert_eq!(requests.load(Ordering::SeqCst), FLOOD as usize);
}

// Criterion 1: 8 KiB replies fill the socket buffers of a client that sends
// 2 000 requests and reads nothing. The machine never has more requests than
// replies fully written into the socket plus CONN_PENDING_MAX; once the driver
// is paused it has exactly that many. When the client reads, the rest is
// served and all 2 000 replies arrive.
#[test]
fn c1_unanswered_requests_are_capped_until_the_client_reads() {
    let requests = Arc::new(AtomicUsize::new(0));
    let (seen, closed) = (requests.clone(), Arc::new(AtomicUsize::new(0)));
    let server = start(move || BigReply {
        requests: seen,
        closed,
    });
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..FLOOD).map(|i| get(i, b"k")).collect();
    client.send(&reqs);
    expect_paused_at_limit(server.addr, &client, &requests);
    // Now read: the driver resumes and every request is answered, once.
    read_every_reply(server.addr, &mut client, &requests);
    server.stop().expect("run");
}

// Criterion 1 with a half-closed connection: the client sends 2 000 requests,
// shuts down its sending side and reads nothing. The driver still pauses at
// the limit with requests owed, resumes as replies are written, answers all
// 2 000, and only then closes the connection (the machine gets ConnClosed).
#[test]
fn c1_half_closed_connection_is_capped_and_gets_every_reply() {
    let requests = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let (seen, conn_closed) = (requests.clone(), closed.clone());
    let server = start(move || BigReply {
        requests: seen,
        closed: conn_closed,
    });
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..FLOOD).map(|i| get(i, b"k")).collect();
    client.send(&reqs);
    client.stream.shutdown(Shutdown::Write).expect("half-close");
    expect_paused_at_limit(server.addr, &client, &requests);
    assert_eq!(closed.load(Ordering::SeqCst), 0, "closed with replies owed");
    read_every_reply(server.addr, &mut client, &requests);
    client.expect_closed();
    wait_until("ConnClosed", || closed.load(Ordering::SeqCst) == 1);
    server.stop().expect("run");
}

/// Holds every reply until `release` is set, then sends them from `tick`.
struct Holder {
    requests: Arc<AtomicUsize>,
    release: Arc<AtomicBool>,
    held: Vec<Action>,
}

impl Machine for Holder {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if stop_at_once(&ev, out) {
            return;
        }
        if let Event::Request { conn, req_id, .. } = ev {
            self.requests.fetch_add(1, Ordering::SeqCst);
            let reply = Action::Reply {
                conn,
                req_id,
                resp: Response::Value(vec![(req_id % 251) as u8; BIG_PAYLOAD]),
            };
            if self.release.load(Ordering::SeqCst) {
                out.push(reply);
            } else {
                self.held.push(reply);
            }
        }
    }
    fn tick(&mut self, _now: Time, out: &mut Vec<Action>) {
        if self.release.load(Ordering::SeqCst) {
            out.append(&mut self.held);
        }
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// Criterion 1, the other half of "unanswered": a request the machine has not
// replied to counts too. With every reply held, exactly CONN_PENDING_MAX
// requests reach the machine, even though all 2 000 are already in the
// driver's read buffer; once replies flow, the rest is read and answered.
#[test]
fn c1_requests_without_a_reply_count_against_the_limit() {
    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let (seen, go) = (requests.clone(), release.clone());
    let server = start(move || Holder {
        requests: seen,
        release: go,
        held: Vec::new(),
    });
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..FLOOD).map(|i| get(i, b"k")).collect();
    client.send(&reqs);
    wait_until("the limit", || {
        requests.load(Ordering::SeqCst) >= CONN_PENDING_MAX
    });
    // Give the driver time to (wrongly) take more.
    thread::sleep(SETTLE);
    assert_eq!(requests.load(Ordering::SeqCst), CONN_PENDING_MAX);

    release.store(true, Ordering::SeqCst);
    let mut ids = BTreeSet::new();
    for _ in 0..FLOOD {
        assert!(ids.insert(check_big_reply(&client.recv())), "two replies");
    }
    assert_eq!(ids, (0..FLOOD).collect());
    assert_eq!(requests.load(Ordering::SeqCst), FLOOD as usize);
    server.stop().expect("run");
}

// The limit is per connection: one connection at the limit does not stop
// another one from being served.
#[test]
fn c1_a_paused_connection_does_not_block_others() {
    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let (seen, go) = (requests.clone(), release.clone());
    let server = start(move || Holder {
        requests: seen,
        release: go,
        held: Vec::new(),
    });
    let mut stuck = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..FLOOD).map(|i| get(i, b"k")).collect();
    stuck.send(&reqs);
    wait_until("the limit", || {
        requests.load(Ordering::SeqCst) >= CONN_PENDING_MAX
    });
    let mut other = Client::connect(server.addr);
    other.send(&[get(FLOOD, b"k")]);
    wait_until("the other request", || {
        requests.load(Ordering::SeqCst) == CONN_PENDING_MAX + 1
    });
    release.store(true, Ordering::SeqCst);
    assert_eq!(check_big_reply(&other.recv()), FLOOD);
    for _ in 0..FLOOD {
        check_big_reply(&stuck.recv());
    }
    server.stop().expect("run");
}

// ---------------------------------------------------------------------------
// A client that goes away while its requests wait (T-4.5)
// ---------------------------------------------------------------------------

/// Key whose GET is answered at once; every other reply is held.
const AT_ONCE: &[u8] = b"now";

/// Holds replies and sends them from `tick` up to a total of `release`.
struct SlowDisk {
    requests: Arc<AtomicUsize>,
    release: Arc<AtomicUsize>,
    released: usize,
    held: std::collections::VecDeque<Action>,
    /// Connections of the `ConnClosed` events, in order.
    closed: Arc<Mutex<Vec<u64>>>,
}

impl Machine for SlowDisk {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if stop_at_once(&ev, out) {
            return;
        }
        match ev {
            Event::Request { conn, req_id, op } => {
                let resp = Response::NotFound;
                let reply = Action::Reply { conn, req_id, resp };
                if matches!(&op, Op::Get { key, .. } if key == AT_ONCE) {
                    out.push(reply);
                } else {
                    self.held.push_back(reply);
                    self.requests.fetch_add(1, Ordering::SeqCst);
                }
            }
            Event::ConnClosed { conn } => self.closed.lock().expect("lock").push(conn),
            _ => {}
        }
    }
    fn tick(&mut self, _now: Time, out: &mut Vec<Action>) {
        while self.released < self.release.load(Ordering::SeqCst) {
            let Some(reply) = self.held.pop_front() else {
                break;
            };
            self.released += 1;
            out.push(reply);
        }
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

/// A client sends 100 GETs whose replies are held, and closes its socket for
/// good. The connection stays until the machine has answered, released up to
/// each total of `steps` in turn; then it is gone, the machine got exactly one
/// `ConnClosed`, and another connection was served all along.
fn client_closes_while_requests_wait(steps: &[usize]) {
    const GETS: usize = 100;
    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(Mutex::new(Vec::new()));
    let shared = (requests.clone(), release.clone(), closed.clone());
    let server = start(move || SlowDisk {
        requests: shared.0,
        release: shared.1,
        released: 0,
        held: Default::default(),
        closed: shared.2,
    });
    let mut other = Client::connect(server.addr);
    let mut ask_other = |req_id| {
        other.send(&[get(req_id, AT_ONCE)]);
        assert_eq!(other.recv().req_id, req_id);
    };
    ask_other(1);

    let mut client = Client::connect(server.addr);
    let client_addr = client.stream.local_addr().expect("local addr");
    let reqs: Vec<RequestFrame> = (0..GETS as u32).map(|i| get(i, b"cold")).collect();
    client.send(&reqs);
    wait_until("the requests", || requests.load(Ordering::SeqCst) == GETS);
    drop(client);
    ask_other(2);
    // Well past the idle wait of the loop: still there, still owed replies.
    thread::sleep(Duration::from_millis(250));
    assert!(closed.lock().expect("lock").is_empty(), "closed while owed");
    assert!(socket_queues(server.addr, client_addr).is_some());

    for &total in steps {
        release.store(total, Ordering::SeqCst);
        // Time for the reset that answers a reply to a closed socket.
        thread::sleep(Duration::from_millis(250));
        ask_other(3);
    }
    wait_until("ConnClosed", || !closed.lock().expect("lock").is_empty());
    wait_until("the socket to go", || {
        socket_queues(server.addr, client_addr).is_none()
    });
    // Later replies and turns bring no second ConnClosed.
    release.store(GETS, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(250));
    ask_other(4);
    assert_eq!(closed.lock().expect("lock").len(), 1);
    server.stop().expect("run");
}

// The connection closes once every reply is written.
#[test]
fn client_gone_while_waiting_is_closed_after_the_last_reply() {
    client_closes_while_requests_wait(&[100]);
}

// The first replies draw a reset; the next send fails and closes the connection
// while replies are still owed.
#[test]
fn client_gone_while_waiting_is_closed_by_a_failed_send() {
    client_closes_while_requests_wait(&[10, 20]);
}

// ---------------------------------------------------------------------------
// Criterion 2: WakeAt
// ---------------------------------------------------------------------------

/// Delay of every WakeAt in the timer tests, as the criterion asks.
const WAKE_DELAY_NS: u64 = 5_000_000;
/// Latest acceptable tick after a WakeAt, as the criterion asks.
const WAKE_LATEST_NS: u64 = 50_000_000;
/// A later WakeAt emitted alongside a 5 ms one.
const WAKE_LATER_NS: u64 = 40_000_000;
/// Rounds of the timer test.
const WAKE_ROUNDS: usize = 20;

#[derive(Debug, Clone, Copy)]
struct Round {
    /// `mono_ns` of the tick that emitted the WakeAt.
    emitted: u64,
    /// `mono_ns` of the first tick after it.
    next_tick: Option<u64>,
}

/// On each tick, records it as the first tick after the previous round's
/// WakeAt, then (while rounds are left) emits a WakeAt 5 ms ahead.
struct Waker {
    rounds: Arc<Mutex<Vec<Round>>>,
}

impl Machine for Waker {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        stop_at_once(&ev, out);
    }
    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        let mut rounds = self.rounds.lock().expect("rounds");
        if let Some(last) = rounds.last_mut() {
            if last.next_tick.is_none() {
                last.next_tick = Some(now.mono_ns);
            }
        }
        if rounds.len() >= WAKE_ROUNDS {
            return;
        }
        out.push(Action::WakeAt {
            mono_ns: now.mono_ns + WAKE_DELAY_NS,
        });
        rounds.push(Round {
            emitted: now.mono_ns,
            next_tick: None,
        });
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// Criterion 2: after a WakeAt 5 ms ahead, with nothing else happening, the
// next tick comes between 5 and 50 ms later (the idle wait alone is longer).
#[test]
fn c2_wake_at_brings_the_next_tick_within_5_to_50_ms() {
    let rounds = Arc::new(Mutex::new(Vec::new()));
    let log = rounds.clone();
    let server = start(move || Waker { rounds: log });
    wait_until("every round", || {
        let rounds = rounds.lock().expect("rounds");
        rounds.len() == WAKE_ROUNDS && rounds.iter().all(|r| r.next_tick.is_some())
    });
    server.stop().expect("run");
    for (i, r) in rounds.lock().expect("rounds").iter().enumerate() {
        let gap = r.next_tick.expect("tick") - r.emitted;
        assert!(
            (WAKE_DELAY_NS..=WAKE_LATEST_NS).contains(&gap),
            "round {i}: next tick {gap} ns after WakeAt"
        );
    }
}

/// `mono_ns` values of every tick, and of the tick that emitted the WakeAts.
struct TwoWakes {
    ticks: Arc<Mutex<Vec<u64>>>,
    emitted: Arc<Mutex<Option<u64>>>,
}

impl Machine for TwoWakes {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        stop_at_once(&ev, out);
    }
    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.ticks.lock().expect("ticks").push(now.mono_ns);
        let mut emitted = self.emitted.lock().expect("emitted");
        if emitted.is_none() {
            *emitted = Some(now.mono_ns);
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns + WAKE_LATER_NS,
            });
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns + WAKE_DELAY_NS,
            });
        }
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// Both of two pending WakeAts are honoured: the earlier one first, and the
// later one stays pending after it, so there is also a tick by the later
// deadline (well before the idle wait would bring one).
#[test]
fn wake_at_later_deadline_stays_pending_after_the_earlier_one() {
    let ticks = Arc::new(Mutex::new(Vec::new()));
    let emitted = Arc::new(Mutex::new(None));
    let (t, e) = (ticks.clone(), emitted.clone());
    let server = start(move || TwoWakes {
        ticks: t,
        emitted: e,
    });
    let start_ns = || emitted.lock().expect("emitted").expect("emitted");
    wait_until("a tick past the later deadline", || {
        emitted.lock().expect("emitted").is_some_and(|e| {
            ticks
                .lock()
                .expect("ticks")
                .iter()
                .any(|&t| t >= e + WAKE_LATER_NS)
        })
    });
    server.stop().expect("run");
    let e = start_ns();
    let after: Vec<u64> = ticks
        .lock()
        .expect("ticks")
        .iter()
        .filter(|&&t| t > e)
        .map(|&t| t - e)
        .collect();
    // First tick: for the 5 ms deadline.
    assert!(
        (WAKE_DELAY_NS..WAKE_LATER_NS).contains(&after[0]),
        "first tick {} ns after",
        after[0]
    );
    // First tick at or past the 40 ms deadline: no later than 40 + 10 ms.
    let late = after
        .iter()
        .find(|&&t| t >= WAKE_LATER_NS)
        .expect("tick past the later deadline");
    assert!(
        *late <= WAKE_LATER_NS + WAKE_DELAY_NS * 2,
        "later deadline served {late} ns after"
    );
}

// ---------------------------------------------------------------------------
// Criterion 3: the stop sequence
// ---------------------------------------------------------------------------

/// How long after `Shutdown` the stopping machine emits `Stopped`.
const STOP_DELAY_NS: u64 = 200_000_000;

#[derive(Default)]
struct StopLog {
    shutdowns: usize,
    shutdown_at: Option<Instant>,
    /// Deadline the machine set, and when it stopped, on the driver's clock.
    stop_due_ns: u64,
    stopped_ns: u64,
    stopped_at: Option<Instant>,
    /// Requests that arrived while draining.
    draining_requests: usize,
}

/// Takes `STOP_DELAY_NS` to stop: on `Shutdown` it asks to be woken then, and
/// emits `Stopped` from that tick. Requests while draining get
/// `ERR_SHUTTING_DOWN`.
struct SlowStop {
    log: Arc<Mutex<StopLog>>,
    stop_at: Option<u64>,
    stopped: bool,
}

impl Machine for SlowStop {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        assert!(!self.stopped, "event {ev:?} after Stopped");
        let mut log = self.log.lock().expect("log");
        match ev {
            Event::Shutdown => {
                log.shutdowns += 1;
                log.shutdown_at = Some(Instant::now());
                let at = now.mono_ns + STOP_DELAY_NS;
                log.stop_due_ns = at;
                self.stop_at = Some(at);
                out.push(Action::WakeAt { mono_ns: at });
            }
            Event::Request { conn, req_id, .. } => {
                let resp = if self.stop_at.is_some() {
                    log.draining_requests += 1;
                    Response::ErrShuttingDown
                } else {
                    Response::Ok
                };
                out.push(Action::Reply { conn, req_id, resp });
            }
            _ => {}
        }
    }
    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.stop_at.is_some_and(|at| now.mono_ns >= at) && !self.stopped {
            self.stopped = true;
            let mut log = self.log.lock().expect("log");
            log.stopped_at = Some(Instant::now());
            log.stopped_ns = emberkv_uring::sys::now().mono_ns;
            out.push(Action::Stopped);
        }
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

fn slow_stop(log: &Arc<Mutex<StopLog>>) -> impl FnOnce() -> SlowStop + Send + 'static {
    let log = log.clone();
    move || SlowStop {
        log,
        stop_at: None,
        stopped: false,
    }
}

// Criterion 3: with no connection, setting stop gives the machine one
// Shutdown; run keeps going until the machine emits Stopped, then returns
// Ok(()) within a second.
#[test]
fn c3_stop_sends_shutdown_and_run_returns_after_stopped() {
    let log = Arc::new(Mutex::new(StopLog::default()));
    let server = start(slow_stop(&log));
    let set = Instant::now();
    server.set_stop();
    let (result, returned) = server.result();
    result.expect("run");
    let log = log.lock().expect("log");
    assert_eq!(log.shutdowns, 1);
    let shutdown_at = log.shutdown_at.expect("Shutdown");
    let stopped_at = log.stopped_at.expect("Stopped before run returned");
    assert!(shutdown_at >= set);
    // Not `stopped_at - shutdown_at`: the thread may lose the CPU between the
    // time of the turn, which the deadline counts from, and `shutdown_at`.
    assert!(log.stopped_ns >= log.stop_due_ns, "Stopped came early");
    assert!(stopped_at >= shutdown_at);
    assert!(returned >= stopped_at, "run returned before Stopped");
    let took = returned.duration_since(stopped_at);
    assert!(
        took < Duration::from_secs(1),
        "run took {took:?} after Stopped"
    );
}

// Between Shutdown and Stopped the driver still serves connections: a request
// sent then reaches the machine and its answer reaches the client.
#[test]
fn requests_while_draining_reach_the_machine() {
    let log = Arc::new(Mutex::new(StopLog::default()));
    let server = start(slow_stop(&log));
    let mut client = Client::connect(server.addr);
    client.send(&[get(1, b"k")]);
    assert_eq!(client.recv().status, Status::Ok);
    server.set_stop();
    wait_until("Shutdown", || log.lock().expect("log").shutdowns == 1);
    client.send(&[get(2, b"k")]);
    let resp = client.recv();
    assert_eq!((resp.req_id, resp.status), (2, Status::ErrShuttingDown));
    assert_eq!(log.lock().expect("log").draining_requests, 1);
    server.result().0.expect("run");
    client.expect_closed();
}

/// Holds replies; on `Shutdown` emits them and then `Stopped` in the same
/// batch, as a stage-2 shard answers what arrived before the stop.
struct ReplyThenStop {
    requests: Arc<AtomicUsize>,
    held: Vec<Action>,
}

impl Machine for ReplyThenStop {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        match ev {
            Event::Request { conn, req_id, .. } => {
                self.requests.fetch_add(1, Ordering::SeqCst);
                self.held.push(Action::Reply {
                    conn,
                    req_id,
                    resp: Response::Value(vec![(req_id % 251) as u8; BIG_PAYLOAD]),
                });
            }
            Event::Shutdown => {
                out.append(&mut self.held);
                out.push(Action::Stopped);
            }
            _ => {}
        }
    }
    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// Replies the machine emits before Stopped are written out before run
// returns (for a client that reads), so requests that arrived before the stop
// are answered.
#[test]
fn replies_emitted_before_stopped_reach_the_client() {
    const N: u32 = 100;
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let server = start(move || ReplyThenStop {
        requests: seen,
        held: Vec::new(),
    });
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..N).map(|i| get(i, b"k")).collect();
    client.send(&reqs);
    wait_until("every request", || {
        requests.load(Ordering::SeqCst) == N as usize
    });
    server.set_stop();
    let mut ids = BTreeSet::new();
    for _ in 0..N {
        ids.insert(check_big_reply(&client.recv()));
    }
    assert_eq!(ids, (0..N).collect());
    server.result().0.expect("run");
    client.expect_closed();
}

// A client that never reads cannot hold up the stop: run returns within a
// second of Stopped even with replies stuck in its buffers.
#[test]
fn stop_is_not_held_up_by_a_client_that_never_reads() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let server = start(move || ReplyThenStop {
        requests: seen,
        held: Vec::new(),
    });
    let mut client = Client::connect(server.addr);
    let reqs: Vec<RequestFrame> = (0..FLOOD).map(|i| get(i, b"k")).collect();
    client.send(&reqs);
    wait_until("the limit", || {
        requests.load(Ordering::SeqCst) == CONN_PENDING_MAX
    });
    let set = Instant::now();
    server.set_stop();
    let (result, returned) = server.result();
    result.expect("run");
    let took = returned.duration_since(set);
    assert!(took < Duration::from_secs(1), "run took {took:?}");
    drop(client);
}

/// Emits `Stopped` on its first request, without any `Shutdown`.
struct StopsByItself {
    events_after_stop: Arc<AtomicUsize>,
    stopped: bool,
}

impl Machine for StopsByItself {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if self.stopped {
            self.events_after_stop.fetch_add(1, Ordering::SeqCst);
            return;
        }
        if let Event::Request { conn, req_id, .. } = ev {
            out.push(Action::Reply {
                conn,
                req_id,
                resp: Response::Ok,
            });
            out.push(Action::Stopped);
            self.stopped = true;
        }
    }
    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// A machine that stops by itself, with the stop flag never set, has stopped:
// run sends out the replies before Stopped and returns Ok(()) without feeding
// it any further event.
#[test]
fn stopped_without_the_flag_ends_run() {
    let after = Arc::new(AtomicUsize::new(0));
    let count = after.clone();
    let server = start(move || StopsByItself {
        events_after_stop: count,
        stopped: false,
    });
    let mut client = Client::connect(server.addr);
    client.send(&[get(7, b"k")]);
    let resp = client.recv();
    assert_eq!((resp.req_id, resp.status), (7, Status::Ok));
    server.result().0.expect("run");
    client.expect_closed();
    assert_eq!(after.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Criterion 4: Action::Fatal
// ---------------------------------------------------------------------------

const FATAL_KEY: &[u8] = b"boom";
const FATAL_REASON: &str = "INV-7: segment table out of sync (test 0x5EED)";

/// Echoes `Ok`, except that a GET of `FATAL_KEY` emits `Fatal` and then a
/// reply that must never be sent.
struct Fatal;

impl Machine for Fatal {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if stop_at_once(&ev, out) {
            return;
        }
        if let Event::Request { conn, req_id, op } = ev {
            if matches!(&op, Op::Get { key, .. } if key == FATAL_KEY) {
                out.push(Action::Fatal {
                    reason: FATAL_REASON.to_string(),
                });
            }
            out.push(Action::Reply {
                conn,
                req_id,
                resp: Response::Ok,
            });
        }
    }
    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

// Criterion 4: Action::Fatal makes run return Err whose message holds the
// reason. Actions after it are not carried out.
#[test]
fn c4_fatal_makes_run_fail_with_the_reason() {
    let server = start(|| Fatal);
    let mut client = Client::connect(server.addr);
    client.send(&[get(1, b"fine")]);
    assert_eq!(client.recv().status, Status::Ok);
    client.send(&[get(2, FATAL_KEY)]);
    let (result, _) = server.result();
    let err = result.expect_err("run must fail");
    assert!(err.to_string().contains(FATAL_REASON), "{err}");
    client.expect_closed();
}

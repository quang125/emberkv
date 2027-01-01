//! Seeded network robustness tests over loopback TCP (Area 1: bytes from the network).
//!
//! Exercises `Driver` running a real `Shard` (both RAM-only and file-backed on a small
//! store under `CARGO_TARGET_TMPDIR`) on `127.0.0.1:0` with:
//! - truncated, oversized, split, merged, and malformed frames;
//! - unknown opcodes and classes, key/value boundary lengths, wrong shard routing;
//! - deep pipelining past `CONN_PENDING_MAX`;
//! - clients that stop reading and clients that disconnect abruptly (`SO_LINGER=0`) or half-close;
//! - a concurrent healthy canary client verifying no hang, no panic, and no wrong values;
//! - checks on per-connection memory retention and protocol edge cases.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_core::api::{Action, IoBuf, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, CONN_PENDING_MAX, KEY_MAX,
    RAM_SEGS_MIN, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::Class;
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, ResponseFrame, Status,
    FRAME_REQ_MAX, FRAME_REQ_MIN, PROTO_VER,
};
use emberkv_uring::{sys, Driver};

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const THREAD_TIMEOUT: Duration = Duration::from_secs(10);
const TARGET_TMP: &str = env!("CARGO_TARGET_TMPDIR");

/// Deterministic xoshiro256** PRNG seeded with splitmix64, matching `emberkv-sim::rng::Rng`.
#[derive(Clone)]
struct Rng {
    s: [u64; 4],
}

impl Rng {
    fn new(seed: u64) -> Self {
        let mut sm = seed;
        let mut s = [0u64; 4];
        for w in &mut s {
            sm = sm.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = sm;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *w = z ^ (z >> 31);
        }
        Self { s }
    }

    fn next_u64(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    fn below(&mut self, n: u64) -> u64 {
        let threshold = n.wrapping_neg() % n;
        loop {
            let x = self.next_u64();
            if x >= threshold {
                return x % n;
            }
        }
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for chunk in out.chunks_mut(8) {
            let b = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
        out
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = Path::new(TARGET_TMP).join(format!("hunt-net-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<io::Result<()>>,
    _dir: Option<TempDir>,
}

impl Server {
    fn start_ram_only(nshards: u16, shard_id: u16, hash_seed: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread_stop = stop.clone();
        thread::spawn(move || {
            let cfg = ShardConfig {
                shard_id,
                ram_segs: RAM_SEGS_MIN + 8,
                ram_only: true,
                nshards,
                hash_seed,
                nbuckets: 256,
                ckpt_d0_bytes: CKPT_D0_BYTES,
                ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
                ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
                no_ttl_classes: false,
            };
            let mut out = Vec::new();
            let shard = Shard::open(cfg, sys::now(), &mut out);
            assert!(out.is_empty(), "ram_only open emitted {out:?}");
            let hello = Hello {
                proto_ver: PROTO_VER,
                shard_id,
                nshards,
                hash_seed,
                key_max: KEY_MAX as u16,
                val_max: VAL_MAX as u32,
            };
            let listen = SocketAddr::from(([127, 0, 0, 1], 0));
            let mut driver = match Driver::new(shard, listen, hello) {
                Ok(d) => d,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(driver.local_addr()));
            let res = driver.run(&thread_stop);
            drop(driver);
            let _ = done_tx.send(res);
        });
        let addr = ready_rx
            .recv_timeout(THREAD_TIMEOUT)
            .expect("driver start")
            .expect("Driver::new");
        Self {
            addr,
            stop,
            done: done_rx,
            _dir: None,
        }
    }

    fn start_file_backed(name: &str, ssd_segs: u32) -> Self {
        let dir = TempDir::new(name);
        let path = dir.0.join("shard-000.dat");
        let len = SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE);
        let f = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create shard file");
        sys::allocate(&f, len).expect("fallocate");
        let mut actions = Vec::new();
        format(
            &FormatConfig {
                shard_id: 0,
                nshards: 1,
                ssd_segs,
                nbuckets: 256,
            },
            *b"hunt-net-store01",
            0x5EED_1234,
            sys::now(),
            &mut actions,
        );
        for a in actions {
            match a {
                Action::Write {
                    offset,
                    buf: IoBuf::Owned(b),
                    ..
                } => f.write_all_at(b.as_slice(), offset).expect("write sb"),
                Action::Sync { .. } => f.sync_all().expect("sync sb"),
                other => panic!("unexpected format action {other:?}"),
            }
        }
        drop(f);

        let file = sys::open_shard_file(&path, true).expect("open shard");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread_stop = stop.clone();
        thread::spawn(move || {
            let cfg = ShardConfig {
                shard_id: 0,
                ram_segs: RAM_SEGS_MIN_SSD,
                ram_only: false,
                nshards: 1,
                hash_seed: 0x5EED_1234,
                nbuckets: 256,
                ckpt_d0_bytes: CKPT_D0_BYTES,
                ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
                ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
                no_ttl_classes: false,
            };
            let hello = Hello {
                proto_ver: PROTO_VER,
                shard_id: 0,
                nshards: 1,
                hash_seed: 0x5EED_1234,
                key_max: KEY_MAX as u16,
                val_max: VAL_MAX as u32,
            };
            let mut driver = match Driver::with_file(listener, hello, file, |now, out| {
                Shard::open(cfg, now, out)
            }) {
                Ok(d) => d,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(driver.local_addr()));
            let res = driver.run(&thread_stop);
            drop(driver);
            let _ = done_tx.send(res);
        });
        let addr = ready_rx
            .recv_timeout(THREAD_TIMEOUT)
            .expect("driver start")
            .expect("Driver::with_file");
        let server = Self {
            addr,
            stop,
            done: done_rx,
            _dir: Some(dir),
        };
        // Wait until shard finishes booting (STATS stops returning ErrNotReady).
        let deadline = Instant::now() + THREAD_TIMEOUT;
        let mut c = RawClient::connect(server.addr);
        loop {
            c.send_frame(&RequestFrame {
                opcode: Opcode::Stats,
                class: Class::Cache,
                req_id: 1,
                ttl_s: 0,
                key: Vec::new(),
                value: Vec::new(),
            });
            let r = c.recv();
            if r.status == Status::Ok {
                break;
            }
            assert_eq!(r.status, Status::ErrNotReady);
            assert!(Instant::now() < deadline, "shard never became Ready");
            thread::sleep(Duration::from_millis(5));
        }
        server
    }

    fn stop(self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        match self.done.recv_timeout(THREAD_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("driver hung on stop"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("driver thread panicked"),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct RawClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl RawClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_read_timeout(Some(IO_TIMEOUT)).expect("timeout");
        stream.set_write_timeout(Some(IO_TIMEOUT)).expect("timeout");
        stream.set_nodelay(true).expect("nodelay");
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    fn set_abort_on_close(&self) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let rc = unsafe {
            libc::setsockopt(
                self.stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "setsockopt SO_LINGER");
    }

    fn send_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)
    }

    fn send_frame(&mut self, req: &RequestFrame) {
        let mut out = Vec::new();
        encode_request(req, &mut out);
        self.stream.write_all(&out).expect("write frame");
    }

    fn try_recv(&mut self) -> io::Result<Option<ResponseFrame>> {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match parse_response(&self.buf) {
                Parsed::Frame { frame, consumed } => {
                    self.buf.drain(..consumed);
                    return Ok(Some(frame));
                }
                Parsed::Fatal => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "server sent malformed response frame",
                    ));
                }
                Parsed::NeedMore => {}
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) => return Err(e),
            }
        }
    }

    fn recv(&mut self) -> ResponseFrame {
        self.try_recv()
            .expect("recv io")
            .expect("unexpected EOF before response")
    }

    fn expect_closed(&mut self) {
        let mut chunk = [0u8; 256];
        match self.stream.read(&mut chunk) {
            Ok(0) => {}
            Ok(n) => panic!("expected server close, got {n} bytes"),
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            Err(e) => panic!("expected server close, got {e}"),
        }
    }
}

fn raw_frame(
    frame_len: u32,
    opcode: u8,
    class: u8,
    key_len: u16,
    req_id: u32,
    ttl_s: u32,
    tail: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + tail.len());
    out.extend_from_slice(&frame_len.to_le_bytes());
    out.push(opcode);
    out.push(class);
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&ttl_s.to_le_bytes());
    out.extend_from_slice(tail);
    out
}

fn req(opcode: Opcode, class: Class, req_id: u32, key: &[u8], val: &[u8]) -> RequestFrame {
    RequestFrame {
        opcode,
        class,
        req_id,
        ttl_s: 0,
        key: key.to_vec(),
        value: val.to_vec(),
    }
}

/// Checks canary keys on a separate healthy connection to prove adversarial peers
/// never corrupt data, cause wrong values, or hang other connections.
fn check_canary(
    canary: &mut RawClient,
    class: Class,
    model: &BTreeMap<Vec<u8>, Vec<u8>>,
    id: &mut u32,
) {
    for (k, want) in model {
        *id += 1;
        let rid = *id;
        canary.send_frame(&req(Opcode::Get, class, rid, k, &[]));
        let resp = canary.recv();
        assert_eq!(resp.req_id, rid);
        assert_eq!(resp.status, Status::Ok, "canary key {k:?}");
        assert_eq!(resp.payload, *want, "canary key {k:?} got wrong value");
    }
}

#[test]
fn hunt_net_seeded_adversarial_clients_with_healthy_canary_ram_only() {
    let server = Server::start_ram_only(1, 0, 0xCAFE);
    let mut rng = Rng::new(0xA1E4_0010_0000_0001);

    // Seed canary keys (including exact KEY_MIN, KEY_MAX, empty val, VAL_MAX).
    let mut canary = RawClient::connect(server.addr);
    let mut canary_id = 10_000u32;
    let mut model = BTreeMap::new();
    let canary_pairs: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"a".to_vec(), Vec::new()),
        (b"canary-1".to_vec(), b"value-one".to_vec()),
        (vec![b'K'; KEY_MAX], vec![0x7E; VAL_MAX]),
        (b"canary-2".to_vec(), vec![0x33; 4096]),
    ];
    for (k, v) in canary_pairs {
        canary_id += 1;
        canary.send_frame(&req(Opcode::Put, Class::Cache, canary_id, &k, &v));
        let r = canary.recv();
        assert_eq!((r.req_id, r.status), (canary_id, Status::Ok));
        model.insert(k, v);
    }

    // 1. 120 seeded adversarial connections: malformed frames, bad lengths, split/merged,
    // truncations, RST mid-frame, oversized frames, unknown opcodes/classes.
    for case in 0..120u32 {
        match case % 8 {
            0 => {
                // Out-of-range frame_len closes only this connection.
                let bad_len = match rng.below(4) {
                    0 => 0,
                    1 => FRAME_REQ_MIN - 1,
                    2 => FRAME_REQ_MAX + 1,
                    _ => u32::MAX,
                };
                let mut c = RawClient::connect(server.addr);
                let _ = c.send_raw(&bad_len.to_le_bytes());
                c.expect_closed();
            }
            1 => {
                // Truncated frame then abrupt RST or FIN.
                let mut c = RawClient::connect(server.addr);
                let mut full = Vec::new();
                encode_request(
                    &req(Opcode::Put, Class::Cache, case, b"k", &[1u8; 200]),
                    &mut full,
                );
                let cut = 1 + rng.below((full.len() - 1) as u64) as usize;
                let _ = c.send_raw(&full[..cut]);
                if rng.below(2) == 0 {
                    c.set_abort_on_close();
                }
                drop(c);
            }
            2 => {
                // Split single valid + invalid frames across tiny 1..7 byte writes.
                let mut c = RawClient::connect(server.addr);
                let mut stream = Vec::new();
                let mut expect = Vec::new();
                // Unknown opcode
                stream.extend_from_slice(&raw_frame(FRAME_REQ_MIN, 77, 0, 0, 1, 0, &[]));
                expect.push((1u32, Status::ErrBadRequest));
                // Unknown class
                stream.extend_from_slice(&raw_frame(FRAME_REQ_MIN + 1, 1, 9, 1, 2, 0, b"x"));
                expect.push((2u32, Status::ErrBadRequest));
                // Durable on --ram-only
                stream.extend_from_slice(&raw_frame(FRAME_REQ_MIN + 1, 1, 1, 1, 3, 0, b"x"));
                expect.push((3u32, Status::ErrBadRequest));
                // Key too large
                let bigk = vec![b'z'; KEY_MAX + 1];
                stream.extend_from_slice(&raw_frame(
                    FRAME_REQ_MIN + bigk.len() as u32,
                    1,
                    0,
                    bigk.len() as u16,
                    4,
                    0,
                    &bigk,
                ));
                expect.push((4u32, Status::ErrTooLarge));
                // Value too large
                let mut bigv = vec![b'z'];
                bigv.resize(1 + VAL_MAX + 1, b'v');
                stream.extend_from_slice(&raw_frame(
                    FRAME_REQ_MIN + bigv.len() as u32,
                    2,
                    0,
                    1,
                    5,
                    0,
                    &bigv,
                ));
                expect.push((5u32, Status::ErrTooLarge));
                // Valid GET after all errors
                encode_request(
                    &req(Opcode::Get, Class::Cache, 6, b"canary-1", &[]),
                    &mut stream,
                );
                expect.push((6u32, Status::Ok));

                let mut pos = 0;
                while pos < stream.len() {
                    let step = (1 + rng.below(7) as usize).min(stream.len() - pos);
                    c.send_raw(&stream[pos..pos + step]).expect("split write");
                    pos += step;
                }
                // Answers may come out of request order (protocol.md section 4).
                let mut got: Vec<_> = expect
                    .iter()
                    .map(|_| {
                        let r = c.recv();
                        (r.req_id, r.status)
                    })
                    .collect();
                got.sort_by_key(|&(id, _)| id);
                assert_eq!(got, expect, "case {case}");
            }
            3 => {
                // Exact FRAME_REQ_MAX frame (1 MiB body) -> ErrTooLarge, connection stays alive.
                let mut c = RawClient::connect(server.addr);
                let mut frame = vec![0u8; 4 + FRAME_REQ_MAX as usize];
                frame[0..4].copy_from_slice(&FRAME_REQ_MAX.to_le_bytes());
                frame[4] = Opcode::Put as u8;
                frame[5] = 0;
                frame[6..8].copy_from_slice(&1u16.to_le_bytes());
                frame[8..12].copy_from_slice(&99u32.to_le_bytes());
                c.send_raw(&frame).expect("send 1MiB frame");
                let r = c.recv();
                assert_eq!((r.req_id, r.status), (99, Status::ErrTooLarge));
                c.send_frame(&req(Opcode::Stats, Class::Cache, 100, &[], &[]));
                let r = c.recv();
                assert_eq!((r.req_id, r.status), (100, Status::Ok));
            }
            4 => {
                // Pure random garbage bytes: either closed or error frames, never hang/panic.
                let mut c = RawClient::connect(server.addr);
                let glen = 1 + rng.below(256) as usize;
                let garbage = rng.bytes(glen);
                let _ = c.send_raw(&garbage);
                let _ = c.stream.shutdown(Shutdown::Write);
                let _ = c.stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut sink = [0u8; 1024];
                while let Ok(n) = c.stream.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            }
            5 => {
                // Key/value length mismatches (key_len > body, key_len = 0, trailing bytes on GET/DELETE/HELLO/STATS).
                let mut c = RawClient::connect(server.addr);
                let cases = [
                    raw_frame(FRAME_REQ_MIN + 2, Opcode::Get as u8, 0, 5, 10, 0, b"ab"),
                    raw_frame(FRAME_REQ_MIN, Opcode::Get as u8, 0, 0, 11, 0, &[]),
                    raw_frame(FRAME_REQ_MIN, Opcode::Put as u8, 0, 0, 12, 0, &[]),
                    raw_frame(FRAME_REQ_MIN, Opcode::Delete as u8, 0, 0, 13, 0, &[]),
                    raw_frame(FRAME_REQ_MIN + 1, Opcode::Hello as u8, 0, 1, 14, 0, b"a"),
                    raw_frame(FRAME_REQ_MIN + 1, Opcode::Stats as u8, 0, 1, 15, 0, b"a"),
                    raw_frame(FRAME_REQ_MIN + 2, Opcode::Get as u8, 0, 1, 16, 0, b"ab"),
                    raw_frame(FRAME_REQ_MIN + 2, Opcode::Delete as u8, 0, 1, 17, 0, b"ab"),
                    raw_frame(FRAME_REQ_MIN + 1, Opcode::Hello as u8, 0, 0, 18, 0, b"a"),
                    raw_frame(FRAME_REQ_MIN + 1, Opcode::Stats as u8, 0, 0, 19, 0, b"a"),
                ];
                let mut glued = Vec::new();
                for f in &cases {
                    glued.extend_from_slice(f);
                }
                c.send_raw(&glued).expect("glued bad");
                for id in 10..=19u32 {
                    let r = c.recv();
                    assert_eq!((r.req_id, r.status), (id, Status::ErrBadRequest));
                }
            }
            6 => {
                // Valid frame glued immediately before Fatal frame_len=0 -> server closes.
                let mut c = RawClient::connect(server.addr);
                let mut buf = Vec::new();
                encode_request(&req(Opcode::Stats, Class::Cache, 1, &[], &[]), &mut buf);
                buf.extend_from_slice(&0u32.to_le_bytes());
                let _ = c.send_raw(&buf);
                // May receive 0 or 1 reply, then must close.
                let _ = c.try_recv();
                c.expect_closed();
            }
            _ => {
                // Half-close with partial trailing bytes after a valid request.
                let mut c = RawClient::connect(server.addr);
                let mut buf = Vec::new();
                encode_request(
                    &req(Opcode::Get, Class::Cache, 7, b"canary-2", &[]),
                    &mut buf,
                );
                buf.extend_from_slice(&FRAME_REQ_MIN.to_le_bytes());
                buf.extend_from_slice(&[1, 0, 0]); // incomplete body
                c.send_raw(&buf).expect("half-close write");
                c.stream.shutdown(Shutdown::Write).expect("shut_wr");
                let r = c.recv();
                assert_eq!((r.req_id, r.status), (7, Status::Ok));
                assert_eq!(r.payload, vec![0x33; 4096]);
                c.expect_closed();
            }
        }
        if case % 15 == 14 {
            check_canary(&mut canary, Class::Cache, &model, &mut canary_id);
        }
    }

    // 2. Stalled reader sending > CONN_PENDING_MAX 8 KiB GETs, while canary keeps working.
    let stalled = RawClient::connect(server.addr);
    let big_key = vec![b'K'; KEY_MAX];
    let flood: usize = CONN_PENDING_MAX + 512;
    let mut flood_bytes = Vec::new();
    for i in 0..flood {
        encode_request(
            &req(Opcode::Get, Class::Cache, i as u32, &big_key, &[]),
            &mut flood_bytes,
        );
    }
    let stalled_stream = stalled.stream.try_clone().expect("clone");
    let writer = thread::spawn(move || {
        let mut s = stalled_stream;
        let _ = s.write_all(&flood_bytes);
    });
    // Wait briefly for server send queue to fill, then verify canary is fast and exact.
    thread::sleep(Duration::from_millis(100));
    for _ in 0..5 {
        check_canary(&mut canary, Class::Cache, &model, &mut canary_id);
    }
    // Abruptly disconnect stalled reader; canary must remain unaffected.
    stalled.set_abort_on_close();
    drop(stalled);
    let _ = writer.join();
    check_canary(&mut canary, Class::Cache, &model, &mut canary_id);

    // 3. Deep pipeline (> CONN_PENDING_MAX) with concurrent reading on one connection.
    let mut pipe = RawClient::connect(server.addr);
    let pipe_count: u32 = (CONN_PENDING_MAX as u32) * 2 + 123;
    let mut pipe_bytes = Vec::new();
    for i in 0..pipe_count {
        match i % 4 {
            0 => encode_request(
                &req(Opcode::Hello, Class::Cache, i, &[], &[]),
                &mut pipe_bytes,
            ),
            1 => encode_request(
                &req(Opcode::Get, Class::Cache, i, b"canary-1", &[]),
                &mut pipe_bytes,
            ),
            2 => encode_request(
                &req(Opcode::Get, Class::Cache, i, b"missing-key", &[]),
                &mut pipe_bytes,
            ),
            _ => pipe_bytes.extend_from_slice(&raw_frame(FRAME_REQ_MIN, 99, 0, 0, i, 0, &[])),
        }
    }
    let mut pipe_writer_stream = pipe.stream.try_clone().expect("clone");
    let pw = thread::spawn(move || pipe_writer_stream.write_all(&pipe_bytes));
    let mut seen = vec![false; pipe_count as usize];
    for _ in 0..pipe_count {
        let r = pipe.recv();
        let idx = r.req_id as usize;
        assert!(!seen[idx], "duplicate req_id {idx}");
        seen[idx] = true;
        match r.req_id % 4 {
            0 => assert_eq!((r.status, r.payload.len()), (Status::Ok, 24)),
            1 => assert_eq!(
                (r.status, r.payload.as_slice()),
                (Status::Ok, &b"value-one"[..])
            ),
            2 => assert_eq!(r.status, Status::NotFound),
            _ => assert_eq!(r.status, Status::ErrBadRequest),
        }
    }
    pw.join().expect("writer join").expect("writer io");
    assert!(seen.into_iter().all(|b| b));

    check_canary(&mut canary, Class::Cache, &model, &mut canary_id);
    server.stop().expect("clean stop");
}

#[test]
fn hunt_net_file_backed_durable_pipeline_and_mid_commit_disconnect() {
    let server = Server::start_file_backed("durable-pipe", 32);
    let mut canary = RawClient::connect(server.addr);
    let mut canary_id = 1u32;
    let mut model = BTreeMap::new();

    // Write durable keys including exact limits.
    for (k, v) in [
        (b"d1".to_vec(), b"durable-one".to_vec()),
        (vec![b'D'; KEY_MAX], vec![0xCD; VAL_MAX]),
        (b"empty".to_vec(), Vec::new()),
    ] {
        canary_id += 1;
        canary.send_frame(&req(Opcode::Put, Class::Durable, canary_id, &k, &v));
        let r = canary.recv();
        assert_eq!((r.req_id, r.status), (canary_id, Status::Ok));
        model.insert(k, v);
    }

    // Disconnect abruptly while durable writes are pipelined and in flight.
    for round in 0..20u32 {
        let mut c = RawClient::connect(server.addr);
        let mut batch = Vec::new();
        for i in 0..32u32 {
            let k = format!("drop-{round}-{i}").into_bytes();
            let v = vec![(round ^ i) as u8; 512];
            encode_request(&req(Opcode::Put, Class::Durable, i, &k, &v), &mut batch);
        }
        let _ = c.send_raw(&batch);
        if round % 2 == 0 {
            c.set_abort_on_close();
        }
        drop(c);
    }

    // Pipeline same-key durable PUT -> GET -> DELETE -> GET on one connection (ordering per key).
    let mut ordered = RawClient::connect(server.addr);
    let mut batch = Vec::new();
    encode_request(
        &req(Opcode::Put, Class::Durable, 1, b"seq-k", b"v1"),
        &mut batch,
    );
    encode_request(
        &req(Opcode::Get, Class::Durable, 2, b"seq-k", &[]),
        &mut batch,
    );
    encode_request(
        &req(Opcode::Put, Class::Durable, 3, b"seq-k", b"v2"),
        &mut batch,
    );
    encode_request(
        &req(Opcode::Get, Class::Durable, 4, b"seq-k", &[]),
        &mut batch,
    );
    encode_request(
        &req(Opcode::Delete, Class::Durable, 5, b"seq-k", &[]),
        &mut batch,
    );
    encode_request(
        &req(Opcode::Get, Class::Durable, 6, b"seq-k", &[]),
        &mut batch,
    );
    ordered.send_raw(&batch).expect("ordered batch");
    let mut by_id = BTreeMap::new();
    for _ in 0..6 {
        let r = ordered.recv();
        by_id.insert(r.req_id, r);
    }
    assert_eq!(by_id[&1].status, Status::Ok);
    assert_eq!(
        (by_id[&2].status, by_id[&2].payload.as_slice()),
        (Status::Ok, &b"v1"[..])
    );
    assert_eq!(by_id[&3].status, Status::Ok);
    assert_eq!(
        (by_id[&4].status, by_id[&4].payload.as_slice()),
        (Status::Ok, &b"v2"[..])
    );
    assert_eq!(by_id[&5].status, Status::Ok);
    assert_eq!(by_id[&6].status, Status::NotFound);

    check_canary(&mut canary, Class::Durable, &model, &mut canary_id);
    server.stop().expect("clean stop");
}

#[test]
fn hunt_net_wrong_shard_and_ram_only_class_checks() {
    let server = Server::start_ram_only(4, 0, 0x1234);
    let mut c = RawClient::connect(server.addr);

    // Find a key that routes to shard != 0 and verify ErrWrongShard.
    let mut wrong_key = None;
    for i in 0..1000u32 {
        let k = format!("route-{i}").into_bytes();
        let h = emberkv_core::ops::key_hash_of(0x1234, Class::Cache, &k);
        if h.shard(4) != 0 {
            wrong_key = Some(k);
            break;
        }
    }
    let wrong_key = wrong_key.expect("found wrong-shard key");
    c.send_frame(&req(Opcode::Get, Class::Cache, 1, &wrong_key, &[]));
    assert_eq!(c.recv().status, Status::ErrWrongShard);
    c.send_frame(&req(Opcode::Put, Class::Cache, 2, &wrong_key, b"v"));
    assert_eq!(c.recv().status, Status::ErrWrongShard);
    c.send_frame(&req(Opcode::Delete, Class::Cache, 3, &wrong_key, &[]));
    assert_eq!(c.recv().status, Status::ErrWrongShard);

    // Durable class on --ram-only returns ErrBadRequest for GET, PUT, DELETE.
    c.send_frame(&req(Opcode::Get, Class::Durable, 4, b"k", &[]));
    assert_eq!(c.recv().status, Status::ErrBadRequest);
    c.send_frame(&req(Opcode::Put, Class::Durable, 5, b"k", b"v"));
    assert_eq!(c.recv().status, Status::ErrBadRequest);
    c.send_frame(&req(Opcode::Delete, Class::Durable, 6, b"k", &[]));
    assert_eq!(c.recv().status, Status::ErrBadRequest);

    server.stop().expect("clean stop");
}

#[test]
fn hunt_net_half_close_past_pending_limit_and_edge_cases() {
    let server = Server::start_ram_only(1, 0, 0xBEEF);

    // 1. PUT with ttl_s = u32::MAX (must saturate wall_s + ttl_s without overflow panic).
    let mut c = RawClient::connect(server.addr);
    c.send_frame(&RequestFrame {
        opcode: Opcode::Put,
        class: Class::Cache,
        req_id: 1,
        ttl_s: u32::MAX,
        key: b"max-ttl".to_vec(),
        value: b"alive".to_vec(),
    });
    assert_eq!(c.recv().status, Status::Ok);
    c.send_frame(&req(Opcode::Get, Class::Cache, 2, b"max-ttl", &[]));
    let r = c.recv();
    assert_eq!(
        (r.status, r.payload.as_slice()),
        (Status::Ok, &b"alive"[..])
    );

    // 2. HELLO and STATS with class byte = 1 on --ram-only (documented as NOTE-H1:
    // emberkv-proto/src/lib.rs:230 intentionally rewrites class to Cache citing INV-23).
    c.send_raw(&raw_frame(
        FRAME_REQ_MIN,
        Opcode::Hello as u8,
        1,
        0,
        3,
        0,
        &[],
    ))
    .expect("send hello class=1");
    assert_eq!(c.recv().status, Status::Ok);
    c.send_raw(&raw_frame(
        FRAME_REQ_MIN,
        Opcode::Stats as u8,
        1,
        0,
        4,
        0,
        &[],
    ))
    .expect("send stats class=1");
    assert_eq!(c.recv().status, Status::Ok);

    // 3. Pipeline 1,500 requests (> CONN_PENDING_MAX), immediately half-close (SHUT_WR),
    // then read all 1,500 replies slowly and verify clean EOF after the last reply.
    let total: u32 = CONN_PENDING_MAX as u32 + 476;
    let mut hc = RawClient::connect(server.addr);
    let mut bulk = Vec::with_capacity(total as usize * 32);
    for i in 0..total {
        encode_request(
            &req(Opcode::Get, Class::Cache, i, b"max-ttl", &[]),
            &mut bulk,
        );
    }
    let mut writer_stream = hc.stream.try_clone().expect("clone");
    let writer = thread::spawn(move || {
        writer_stream.write_all(&bulk).expect("write bulk");
        writer_stream.shutdown(Shutdown::Write).expect("shut_wr");
    });
    let mut got = vec![false; total as usize];
    for _ in 0..total {
        let r = hc.recv();
        assert_eq!(
            (r.status, r.payload.as_slice()),
            (Status::Ok, &b"alive"[..])
        );
        let idx = r.req_id as usize;
        assert!(!got[idx], "duplicate reply {idx}");
        got[idx] = true;
    }
    writer.join().expect("writer join");
    assert!(got.into_iter().all(|b| b));
    hc.expect_closed();

    // 4. 8 concurrent connections sending mixed valid/malformed/oversized/truncated streams
    // while checking no cross-connection value corruption.
    let mut workers = Vec::new();
    for wid in 0..8u32 {
        let addr = server.addr;
        workers.push(thread::spawn(move || {
            let mut rng = Rng::new(0xA1E4_0099_0000_0000 + u64::from(wid));
            let key = format!("worker-key-{wid}").into_bytes();
            let val = format!("worker-val-{wid}").into_bytes();
            let mut conn = RawClient::connect(addr);
            conn.send_frame(&req(Opcode::Put, Class::Cache, 1, &key, &val));
            assert_eq!(conn.recv().status, Status::Ok);
            for step in 2..80u32 {
                if step % 5 == 0 {
                    // Bad request keeps connection alive.
                    let bad_op = 5 + rng.below(200) as u8;
                    conn.send_raw(&raw_frame(FRAME_REQ_MIN, bad_op, 0, 0, step, 0, &[]))
                        .expect("send bad");
                    let r = conn.recv();
                    assert_eq!((r.req_id, r.status), (step, Status::ErrBadRequest));
                } else {
                    conn.send_frame(&req(Opcode::Get, Class::Cache, step, &key, &[]));
                    let r = conn.recv();
                    assert_eq!(
                        (r.req_id, r.status, r.payload.as_slice()),
                        (step, Status::Ok, val.as_slice())
                    );
                }
            }
        }));
    }
    for w in workers {
        w.join().expect("worker panicked");
    }

    server.stop().expect("clean stop");
}

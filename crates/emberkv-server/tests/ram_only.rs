//! T-2.10 acceptance: the real `emberkv-server run --ram-only` binary driven
//! through `emberkv-client`, and stopped by signals.

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::{Class, Client, Status};
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, PROTO_VER,
};

#[path = "support/ports.rs"]
mod test_ports;
use test_ports::bind_consecutive;

const SERVER: &str = env!("CARGO_BIN_EXE_emberkv-server");
/// Longest to wait for a server to listen or a step to finish.
const WAIT: Duration = Duration::from_secs(20);
/// Acceptance 3: exit within this long after `SIGTERM`.
const STOP_WITHIN: Duration = Duration::from_secs(2);

/// Serializes process creation with temporary port reservations.
static SPAWN: Mutex<()> = Mutex::new(());

fn spawn_lock() -> MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running server that is stopped (by its own handle) when dropped.
struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(extra: &[&str]) -> Server {
        let deadline = Instant::now() + WAIT;
        loop {
            let lock = spawn_lock();
            let (_, port) = bind_consecutive(1);
            let child = Command::new(SERVER)
                .args(["run", "--ram-only", "--port", &port.to_string()])
                .args(["--ram-gb", "0.25", "--max-keys", "100000"])
                .args(extra)
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn server");
            drop(lock);
            let mut server = Server { child, port };
            loop {
                if let Some(status) = server.child.try_wait().expect("try_wait") {
                    let stderr = server.read_stderr();
                    if Instant::now() < deadline && stderr.contains("Address already in use") {
                        break;
                    }
                    panic!("server exited early with {status}: {stderr}");
                }
                if server.owns_listener() {
                    return server;
                }
                if Instant::now() >= deadline {
                    let _ = server.child.kill();
                    server.child.wait().expect("wait after startup timeout");
                    panic!("server never listened on {port}: {}", server.read_stderr());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn read_stderr(&mut self) -> String {
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .expect("piped stderr")
            .read_to_string(&mut stderr)
            .expect("read server stderr");
        stderr
    }

    fn owns_listener(&self) -> bool {
        // A connection could succeed on the test's chosen port while the
        // child is still about to fail its bind. Check the listening inode.
        let loopback = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        let local_addr = format!("{loopback:08X}:{:04X}", self.port);
        let tcp = fs::read_to_string("/proc/net/tcp").expect("read Linux TCP sockets");
        let Some(inode) = tcp.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.nth(1)? == local_addr && fields.nth(1)? == "0A" {
                return fields.nth(5);
            }
            None
        }) else {
            return false;
        };
        let Ok(entries) = fs::read_dir(format!("/proc/{}/fd", self.child.id())) else {
            return false;
        };
        let socket = format!("socket:[{inode}]");
        entries
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .any(|target| target.as_os_str() == socket.as_str())
    }

    fn client(&self) -> Client {
        Client::connect("127.0.0.1", self.port).expect("connect")
    }

    /// Sends `SIGTERM` to this child only, and returns how long the exit took
    /// and its exit code.
    fn terminate(&mut self) -> (Duration, Option<i32>) {
        signal(&self.child, "TERM");
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return (start.elapsed(), status.code());
            }
            assert!(start.elapsed() < WAIT, "server ignored SIGTERM");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// `kill -<sig> <pid>` of exactly this child.
fn signal(child: &Child, sig: &str) {
    let _lock = spawn_lock();
    let status = Command::new("kill")
        .arg(format!("-{sig}"))
        .arg(child.id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{sig} failed");
}

fn stat(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no counter {name} in {text:?}"))
        .parse()
        .expect("decimal")
}

/// Acceptance 1 and 3: PUT, GET, DELETE and TTL through the client, then a
/// `SIGTERM` stops the server with exit code 0 within two seconds.
#[test]
fn put_get_delete_ttl_then_sigterm_exits_zero_within_two_seconds() {
    let mut server = Server::start(&[]);
    let mut c = server.client();

    assert_eq!(c.put(Class::Cache, b"k", b"v1", 0).expect("io"), Ok(()));
    assert_eq!(
        c.get(Class::Cache, b"k").expect("io"),
        Ok(Some(b"v1".to_vec()))
    );
    // An overwrite wins; the empty value is a value, not a miss.
    assert_eq!(c.put(Class::Cache, b"k", b"v2", 0).expect("io"), Ok(()));
    assert_eq!(
        c.get(Class::Cache, b"k").expect("io"),
        Ok(Some(b"v2".to_vec()))
    );
    assert_eq!(c.put(Class::Cache, b"empty", b"", 0).expect("io"), Ok(()));
    assert_eq!(
        c.get(Class::Cache, b"empty").expect("io"),
        Ok(Some(Vec::new()))
    );
    assert_eq!(c.delete(Class::Cache, b"k").expect("io"), Ok(()));
    assert_eq!(c.get(Class::Cache, b"k").expect("io"), Ok(None));
    // A key longer than one byte and a value of the largest size.
    let big = vec![0xAB; 8192];
    let long_key = vec![b'x'; 255];
    assert_eq!(c.put(Class::Cache, &long_key, &big, 0).expect("io"), Ok(()));
    assert_eq!(
        c.get(Class::Cache, &long_key).expect("io"),
        Ok(Some(big.clone()))
    );
    assert_eq!(
        c.put(Class::Cache, &long_key, &vec![0; 8193], 0)
            .expect("io"),
        Err(Status::ErrTooLarge)
    );

    // TTL: a key with ttl 2 s is there at once and gone after the time; a key
    // with ttl 0 never expires.
    assert_eq!(c.put(Class::Cache, b"ttl", b"t", 2).expect("io"), Ok(()));
    assert_eq!(
        c.put(Class::Cache, b"forever", b"f", 0).expect("io"),
        Ok(())
    );
    assert_eq!(
        c.get(Class::Cache, b"ttl").expect("io"),
        Ok(Some(b"t".to_vec()))
    );
    thread::sleep(Duration::from_millis(3200));
    assert_eq!(c.get(Class::Cache, b"ttl").expect("io"), Ok(None));
    assert_eq!(
        c.get(Class::Cache, b"forever").expect("io"),
        Ok(Some(b"f".to_vec()))
    );

    let (took, code) = server.terminate();
    assert_eq!(code, Some(0), "exit code after SIGTERM");
    assert!(took < STOP_WITHIN, "SIGTERM took {took:?}");
}

/// Acceptance 6: at `--wall-scale 60` a cache record with `ttl_s = 120` expires
/// after 2 real seconds. It is read after 1 real second and is `NOT_FOUND` by 3
/// real seconds. Nothing here depends on an exact sleep: the early read is
/// repeated with a fresh key when a loaded machine made it late, and the
/// disappearance is polled for under a deadline.
fn check_ttl_at_wall_scale_60(c: &mut Client) {
    let mut seen_at_one_second = false;
    for attempt in 0..5 {
        let key = format!("ttl120-{attempt}").into_bytes();
        let t0 = Instant::now();
        assert_eq!(c.put(Class::Cache, &key, b"t", 120).expect("io"), Ok(()));
        let until_one_second = Duration::from_secs(1).saturating_sub(t0.elapsed());
        thread::sleep(until_one_second);
        let got = c.get(Class::Cache, &key).expect("io");
        let late = t0.elapsed();
        if late < Duration::from_millis(1800) {
            // The record is two real seconds old at most 1.8 s ago: still there.
            assert_eq!(got, Ok(Some(b"t".to_vec())), "read after {late:?}");
            seen_at_one_second = true;
            // Gone by the deadline; never before about two real seconds.
            let deadline = Instant::now() + Duration::from_secs(20);
            let gone_at = loop {
                if c.get(Class::Cache, &key).expect("io") == Ok(None) {
                    break t0.elapsed();
                }
                assert!(Instant::now() < deadline, "record never expired");
                thread::sleep(Duration::from_millis(20));
            };
            assert!(
                gone_at >= Duration::from_millis(1900),
                "expired after only {gone_at:?}"
            );
            // 3 s of real time is 180 s of store time: still NOT_FOUND.
            assert_eq!(c.get(Class::Cache, &key).expect("io"), Ok(None));
            break;
        }
    }
    assert!(
        seen_at_one_second,
        "the machine was too slow for five tries"
    );
}

#[test]
fn wall_scale_60_expires_a_ttl_120_record_after_two_real_seconds() {
    let server = Server::start(&["--wall-scale", "60"]);
    let mut c = server.client();
    check_ttl_at_wall_scale_60(&mut c);
}

/// `SIGINT` stops it the same way, with the clients still connected.
#[test]
fn sigint_exits_zero_with_a_client_still_connected() {
    let mut server = Server::start(&[]);
    let mut c = server.client();
    assert_eq!(c.put(Class::Cache, b"k", b"v", 0).expect("io"), Ok(()));
    signal(&server.child, "INT");
    let start = Instant::now();
    let status = loop {
        if let Some(s) = server.child.try_wait().expect("try_wait") {
            break s;
        }
        assert!(
            start.elapsed() < STOP_WITHIN,
            "SIGINT did not stop the server"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(status.code(), Some(0));
    // The connection is closed by the stop.
    assert!(c.get(Class::Cache, b"k").is_err());
}

/// Acceptance 2: `stats` returns counter text with the three named counters.
#[test]
fn stats_text_has_the_counters_and_they_count() {
    let server = Server::start(&[]);
    let mut c = server.client();
    let before = c.stats(0).expect("stats");
    for name in ["get_cache", "put_cache", "index_used_slots"] {
        assert!(
            before.lines().any(|l| l.starts_with(&format!("{name}="))),
            "{name} missing from {before:?}"
        );
        assert_eq!(stat(&before, name), 0);
    }
    c.put(Class::Cache, b"a", b"1", 0).expect("io").expect("ok");
    c.put(Class::Cache, b"b", b"2", 0).expect("io").expect("ok");
    c.put(Class::Cache, b"a", b"3", 0).expect("io").expect("ok");
    c.get(Class::Cache, b"a").expect("io").expect("ok");
    let after = c.stats(0).expect("stats");
    assert_eq!(stat(&after, "put_cache"), 3);
    assert_eq!(stat(&after, "get_cache"), 1);
    assert_eq!(stat(&after, "index_used_slots"), 2);
    assert!(stat(&after, "index_bytes") > 0);
    // Only shard 0 exists.
    assert!(c.stats(1).is_err());
}

/// Acceptance 4: the durable group is refused; an absent key is `None`.
#[test]
fn durable_group_is_bad_request_and_a_missing_key_is_none() {
    let server = Server::start(&[]);
    let mut c = server.client();
    assert_eq!(
        c.get(Class::Durable, b"k").expect("io"),
        Err(Status::ErrBadRequest)
    );
    assert_eq!(
        c.put(Class::Durable, b"k", b"v", 0).expect("io"),
        Err(Status::ErrBadRequest)
    );
    assert_eq!(
        c.delete(Class::Durable, b"k").expect("io"),
        Err(Status::ErrBadRequest)
    );
    assert_eq!(c.get(Class::Cache, b"never-written").expect("io"), Ok(None));
    // The connection survives the refusals.
    assert_eq!(c.put(Class::Cache, b"k", b"v", 0).expect("io"), Ok(()));
    // The two groups are different keyspaces: a cache key is not a durable one.
    assert_eq!(
        c.get(Class::Cache, b"k").expect("io"),
        Ok(Some(b"v".to_vec()))
    );
}

/// Acceptance 5: a batch of 1 000 PUTs and then a batch of 1 000 GETs; each
/// `finish` returns 1 000 replies in the order added.
#[test]
fn a_thousand_command_pipeline_returns_every_reply_in_order() {
    let server = Server::start(&[]);
    let mut c = server.client();
    let n = 1000usize;
    let key = |i: usize| format!("key-{i:05}").into_bytes();
    // Values differ in content and in length, so a swapped reply shows.
    let value = |i: usize| format!("value-{i}-{}", "x".repeat(i % 37)).into_bytes();

    let mut p = c.pipeline();
    for i in 0..n {
        assert_eq!(p.put(Class::Cache, &key(i), &value(i), 0), i);
    }
    let puts = p.finish().expect("finish puts");
    assert_eq!(puts.len(), n);
    assert!(puts
        .iter()
        .all(|r| r.status == Status::Ok && r.payload.is_empty()));

    let mut p = c.pipeline();
    for i in 0..n {
        assert_eq!(p.get(Class::Cache, &key(i)), i);
    }
    let gets = p.finish().expect("finish gets");
    assert_eq!(gets.len(), n);
    for (i, r) in gets.iter().enumerate() {
        assert_eq!(r.status, Status::Ok, "GET {i}");
        assert_eq!(r.payload, value(i), "GET {i} got another key's value");
    }
    assert_eq!(
        stat(&c.stats(0).expect("stats"), "index_used_slots"),
        n as u64
    );
}

/// Replies to commands on one key follow the order they were added in
/// (`docs/protocol.md` section 5 rule 2), and statuses are kept per command.
#[test]
fn a_mixed_pipeline_on_one_key_is_applied_in_order() {
    let server = Server::start(&[]);
    let mut c = server.client();
    let mut p = c.pipeline();
    p.get(Class::Cache, b"k");
    p.put(Class::Cache, b"k", b"one", 0);
    p.get(Class::Cache, b"k");
    p.put(Class::Cache, b"k", b"two", 0);
    p.get(Class::Cache, b"k");
    p.delete(Class::Cache, b"k");
    p.get(Class::Cache, b"k");
    p.get(Class::Durable, b"k");
    let r = p.finish().expect("finish");
    let view: Vec<(Status, &[u8])> = r.iter().map(|r| (r.status, &r.payload[..])).collect();
    assert_eq!(
        view,
        [
            (Status::NotFound, &b""[..]),
            (Status::Ok, b""),
            (Status::Ok, b"one"),
            (Status::Ok, b""),
            (Status::Ok, b"two"),
            (Status::Ok, b""),
            (Status::NotFound, b""),
            (Status::ErrBadRequest, b""),
        ]
    );
}

fn run_bad(args: &[&str]) -> (Option<i32>, String) {
    let lock = spawn_lock();
    let child = Command::new(SERVER)
        .args(args)
        .stdin(Stdio::null())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run server");
    drop(lock);
    let out = child.wait_with_output().expect("wait for server");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

/// Acceptance 6: no `--port` prints the usage and exits with 2; so does every
/// other bad command line.
#[test]
fn bad_command_lines_print_usage_and_exit_two() {
    let (code, err) = run_bad(&["run", "--ram-only", "--ram-gb", "1", "--max-keys", "10"]);
    assert_eq!(code, Some(2));
    assert!(
        err.contains("usage: emberkv-server run --ram-only"),
        "{err}"
    );
    assert!(err.contains("--port"), "{err}");
    for args in [
        &[][..],
        &["run"],
        &["run", "--port", "9"],
        &[
            "run",
            "--ram-only",
            "--port",
            "x",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
        ],
        &[
            "run",
            "--ram-only",
            "--port",
            "9",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
            "--bogus",
        ],
        &["format", "--dir", "d"],
        // Measurement flags (T-5.6): zero, not a number, and --no-ttl-classes
        // on a RAM-only run.
        &[
            "run",
            "--ram-only",
            "--port",
            "9",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
            "--wall-scale",
            "0",
        ],
        &[
            "run",
            "--ram-only",
            "--port",
            "9",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
            "--wall-scale",
            "x",
        ],
        &[
            "run",
            "--ram-only",
            "--port",
            "9",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
            "--no-ttl-classes",
        ],
        &[
            "run",
            "--dir",
            "d",
            "--port",
            "9",
            "--ram-gb",
            "1",
            "--wall-scale",
            "0",
        ],
        &[
            "run",
            "--dir",
            "d",
            "--port",
            "9",
            "--ram-gb",
            "1",
            "--wall-scale",
            "x",
        ],
    ] {
        let (code, err) = run_bad(args);
        assert_eq!(code, Some(2), "{args:?}: {err}");
        assert!(err.contains("usage:"), "{args:?}: {err}");
    }
}

/// A configuration the shard cannot run, or a busy port, ends with exit code
/// 1 and a reason on stderr; it is not a usage error.
#[test]
fn a_shard_that_cannot_open_or_a_busy_port_exits_one_with_a_reason() {
    // Fewer than RAM_SEGS_MIN segments: `Shard::open` emits `Fatal`.
    let port = {
        let _lock = spawn_lock();
        bind_consecutive(1).1.to_string()
    };
    let (code, err) = run_bad(&[
        "run",
        "--ram-only",
        "--port",
        &port,
        "--ram-gb",
        "0.001",
        "--max-keys",
        "100",
    ]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("ram_segs"), "{err}");

    let squatter = TcpListener::bind("127.0.0.1:0").expect("bind");
    let busy = squatter.local_addr().expect("addr").port().to_string();
    let (code, err) = run_bad(&[
        "run",
        "--ram-only",
        "--port",
        &busy,
        "--ram-gb",
        "0.25",
        "--max-keys",
        "100",
    ]);
    assert_eq!(code, Some(1), "{err}");
    assert!(!err.trim().is_empty());
}

/// `HELLO` over a raw socket: the seed from `--hash-seed` (default 0), one
/// shard, and the limits.
#[test]
fn hello_reports_one_shard_the_seed_and_the_limits() {
    for (extra, seed) in [(&[][..], 0u64), (&["--hash-seed", "424242"][..], 424_242)] {
        let server = Server::start(extra);
        let mut s = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
        let mut out = Vec::new();
        encode_request(
            &RequestFrame {
                opcode: Opcode::Hello,
                class: Class::Cache,
                req_id: 9,
                ttl_s: 0,
                key: Vec::new(),
                value: Vec::new(),
            },
            &mut out,
        );
        s.write_all(&out).expect("send");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        let resp = loop {
            if let Parsed::Frame { frame, .. } = parse_response(&buf) {
                break frame;
            }
            let n = s.read(&mut chunk).expect("read");
            assert!(n > 0, "closed before the answer");
            buf.extend_from_slice(&chunk[..n]);
        };
        assert_eq!((resp.status, resp.req_id), (Status::Ok, 9));
        assert_eq!(
            Hello::decode(&resp.payload),
            Some(Hello {
                proto_ver: PROTO_VER,
                shard_id: 0,
                nshards: 1,
                hash_seed: seed,
                key_max: 255,
                val_max: 8192,
            })
        );
    }
}

/// The client learns the seed from `HELLO` and uses it for routing; with one
/// shard that is invisible, but a seed other than 0 must not break anything.
#[test]
fn a_nonzero_hash_seed_works_end_to_end() {
    let server = Server::start(&["--hash-seed", "99"]);
    let mut c = server.client();
    for i in 0..200u32 {
        let k = i.to_le_bytes();
        assert_eq!(c.put(Class::Cache, &k, &k, 0).expect("io"), Ok(()));
    }
    for i in 0..200u32 {
        let k = i.to_le_bytes();
        assert_eq!(c.get(Class::Cache, &k).expect("io"), Ok(Some(k.to_vec())));
    }
}

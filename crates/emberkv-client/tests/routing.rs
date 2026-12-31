//! T-8.3 tests against an in-process fake multi-shard server: N listeners on
//! consecutive ports of `127.0.0.1`, each speaking `emberkv-proto` and
//! returning `ERR_WRONG_SHARD` for any key that does not belong to it.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use emberkv_client::{Class, Client, Status};
use emberkv_hash::{key_hash, KeyHash, KEY_MAX, VAL_MAX};
use emberkv_proto::{
    encode_request, encode_response, parse_request, parse_response, Hello, Opcode, Parsed,
    RequestFrame, ResponseFrame, PROTO_VER,
};

/// Deterministic SplitMix64 generator for reproducible random keys.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn bind_consecutive(count: u16) -> (Vec<TcpListener>, u16) {
    for _ in 0..200 {
        let first = TcpListener::bind("127.0.0.1:0").expect("bind base");
        let base = first.local_addr().expect("addr").port();
        if base.checked_add(count - 1).is_none() {
            continue;
        }
        let mut listeners = vec![first];
        let mut ok = true;
        for i in 1..count {
            match TcpListener::bind(("127.0.0.1", base + i)) {
                Ok(l) => listeners.push(l),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return (listeners, base);
        }
    }
    panic!("could not bind {count} consecutive loopback ports");
}

#[derive(Clone)]
struct HelloSpec {
    status: Status,
    raw_payload: Option<Vec<u8>>,
    proto_ver: u32,
    shard_id: u16,
    nshards: u16,
    hash_seed: u64,
}

impl HelloSpec {
    fn normal(shard_id: u16, nshards: u16, hash_seed: u64) -> HelloSpec {
        HelloSpec {
            status: Status::Ok,
            raw_payload: None,
            proto_ver: PROTO_VER,
            shard_id,
            nshards,
            hash_seed,
        }
    }

    fn payload(&self) -> Vec<u8> {
        if let Some(raw) = &self.raw_payload {
            return raw.clone();
        }
        let mut v = Vec::new();
        Hello {
            proto_ver: self.proto_ver,
            shard_id: self.shard_id,
            nshards: self.nshards,
            hash_seed: self.hash_seed,
            key_max: KEY_MAX as u16,
            val_max: VAL_MAX as u32,
        }
        .encode(&mut v);
        v
    }
}

#[derive(Clone, Copy)]
enum ShardMode {
    /// Answer each request right away. `GET` echoes the key if absent? No:
    /// returns stored value if present, else `key` (for routing checks) or
    /// `NotFound` depending on `echo_miss`.
    Normal { echo_miss: bool },
    /// Reverse each batch of `batch_size` non-HELLO replies after waiting `delay`.
    ReverseBatch { batch_size: usize, delay: Duration },
    /// Close the connection after answering `HELLO` and `allow` commands.
    CloseAfter(usize),
}

struct StreamGuard {
    streams: Arc<Mutex<BTreeMap<usize, TcpStream>>>,
    id: usize,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.streams.lock().expect("streams lock").remove(&self.id);
    }
}

struct FakeShard {
    hello_count: Arc<AtomicUsize>,
    wrong_shard_count: Arc<AtomicUsize>,
    routed_count: Arc<AtomicUsize>,
    store: Arc<Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    active_streams: Arc<Mutex<BTreeMap<usize, TcpStream>>>,
    handle: Option<JoinHandle<()>>,
}

struct FakeCluster {
    base: u16,
    shards: Vec<FakeShard>,
}

impl FakeCluster {
    fn start(nshards: u16, seed: u64, mode: ShardMode) -> FakeCluster {
        let hellos: Vec<HelloSpec> = (0..nshards)
            .map(|i| HelloSpec::normal(i, nshards, seed))
            .collect();
        let modes = vec![mode; usize::from(nshards)];
        FakeCluster::start_custom(hellos, seed, modes)
    }

    fn start_custom(hellos: Vec<HelloSpec>, seed: u64, modes: Vec<ShardMode>) -> FakeCluster {
        let nshards = u16::try_from(hellos.len()).expect("nshards fits u16");
        assert_eq!(hellos.len(), modes.len());
        let (listeners, base) = bind_consecutive(nshards);
        let mut shards = Vec::with_capacity(hellos.len());
        for ((shard_idx, listener), (hello, mode)) in listeners
            .into_iter()
            .enumerate()
            .zip(hellos.into_iter().zip(modes))
        {
            let real_shard_id = u16::try_from(shard_idx).expect("shard id fits u16");
            let hello_count = Arc::new(AtomicUsize::new(0));
            let wrong_shard_count = Arc::new(AtomicUsize::new(0));
            let routed_count = Arc::new(AtomicUsize::new(0));
            let store = Arc::new(Mutex::new(BTreeMap::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let active_streams = Arc::new(Mutex::new(BTreeMap::new()));
            let hc = Arc::clone(&hello_count);
            let wc = Arc::clone(&wrong_shard_count);
            let rc = Arc::clone(&routed_count);
            let st = Arc::clone(&store);
            let sf = Arc::clone(&stop);
            let streams = Arc::clone(&active_streams);
            listener.set_nonblocking(false).expect("blocking");
            let handle = thread::spawn(move || {
                serve_shard(
                    listener,
                    real_shard_id,
                    nshards,
                    seed,
                    hello,
                    mode,
                    hc,
                    wc,
                    rc,
                    st,
                    sf,
                    streams,
                );
            });
            shards.push(FakeShard {
                hello_count,
                wrong_shard_count,
                routed_count,
                store,
                stop,
                active_streams,
                handle: Some(handle),
            });
        }
        FakeCluster { base, shards }
    }
}

impl Drop for FakeCluster {
    fn drop(&mut self) {
        for s in &mut self.shards {
            s.stop.store(true, Ordering::SeqCst);
            for stream in s.active_streams.lock().expect("streams lock").values() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        // Wake each blocking accept if it has not seen a connection yet.
        for i in 0..self.shards.len() {
            let port = self.base + u16::try_from(i).expect("idx fits u16");
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
        }
        for s in &mut self.shards {
            if let Some(h) = s.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_shard(
    listener: TcpListener,
    shard_id: u16,
    nshards: u16,
    seed: u64,
    hello: HelloSpec,
    mode: ShardMode,
    hello_count: Arc<AtomicUsize>,
    wrong_shard_count: Arc<AtomicUsize>,
    routed_count: Arc<AtomicUsize>,
    store: Arc<Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    active_streams: Arc<Mutex<BTreeMap<usize, TcpStream>>>,
) {
    let mut workers = Vec::new();
    let mut next_id = 0usize;
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut s) = stream else { break };
        let _ = s.set_nodelay(true);
        let stream_guard = s.try_clone().ok().map(|dup| {
            let id = next_id;
            next_id += 1;
            active_streams.lock().expect("streams lock").insert(id, dup);
            StreamGuard {
                streams: Arc::clone(&active_streams),
                id,
            }
        });
        let hello = hello.clone();
        let hc = Arc::clone(&hello_count);
        let wc = Arc::clone(&wrong_shard_count);
        let rc = Arc::clone(&routed_count);
        let st = Arc::clone(&store);
        let worker_stop = Arc::clone(&stop);
        let h = thread::spawn(move || {
            let _stream_guard = stream_guard;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            let mut out = Vec::new();
            let mut held: Vec<ResponseFrame> = Vec::new();
            let mut cmds_seen = 0usize;
            loop {
                if worker_stop.load(Ordering::SeqCst) {
                    return;
                }
                while let Parsed::Frame { frame, consumed } = parse_request(&buf) {
                    if worker_stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let req = frame.expect("well-formed request");
                    let mut resp = ResponseFrame {
                        status: Status::Ok,
                        req_id: req.req_id,
                        payload: Vec::new(),
                    };
                    if req.opcode == Opcode::Hello {
                        hc.fetch_add(1, Ordering::SeqCst);
                        resp.status = hello.status;
                        if hello.status == Status::Ok {
                            resp.payload = hello.payload();
                        }
                        out.clear();
                        encode_response(&resp, &mut out);
                        if s.write_all(&out).is_err() {
                            return;
                        }
                        buf.drain(..consumed);
                        continue;
                    }
                    buf.drain(..consumed);
                    cmds_seen += 1;
                    if let ShardMode::CloseAfter(allow) = mode {
                        if cmds_seen > allow {
                            return;
                        }
                    }
                    if req.opcode == Opcode::Stats {
                        resp.payload = format!("shard_id={shard_id}\n").into_bytes();
                    } else {
                        let owner =
                            KeyHash(key_hash(seed, req.class.code(), &req.key)).shard(nshards);
                        if owner != shard_id {
                            wc.fetch_add(1, Ordering::SeqCst);
                            resp.status = Status::ErrWrongShard;
                        } else {
                            rc.fetch_add(1, Ordering::SeqCst);
                            match req.opcode {
                                Opcode::Get => {
                                    let guard = st.lock().expect("store lock");
                                    if let Some(v) = guard.get(&req.key) {
                                        resp.payload = v.clone();
                                    } else if matches!(
                                        mode,
                                        ShardMode::Normal { echo_miss: true }
                                            | ShardMode::ReverseBatch { .. }
                                            | ShardMode::CloseAfter(_)
                                    ) {
                                        resp.payload = req.key.clone();
                                    } else {
                                        resp.status = Status::NotFound;
                                    }
                                }
                                Opcode::Put => {
                                    if matches!(
                                        mode,
                                        ShardMode::Normal { echo_miss: true }
                                            | ShardMode::CloseAfter(_)
                                    ) {
                                        resp.payload = req.value.clone();
                                    } else if matches!(mode, ShardMode::ReverseBatch { .. }) {
                                        resp.payload = req.key.clone();
                                    } else {
                                        st.lock().expect("store lock").insert(req.key, req.value);
                                    }
                                }
                                Opcode::Delete => {
                                    if matches!(mode, ShardMode::ReverseBatch { .. }) {
                                        resp.payload = req.key.clone();
                                    } else {
                                        st.lock().expect("store lock").remove(&req.key);
                                    }
                                }
                                Opcode::Hello | Opcode::Stats => unreachable!(),
                            }
                        }
                    }
                    if let ShardMode::ReverseBatch { batch_size, delay } = mode {
                        held.push(resp);
                        if held.len() == batch_size {
                            thread::sleep(delay);
                            out.clear();
                            for r in held.drain(..).rev() {
                                encode_response(&r, &mut out);
                            }
                            if s.write_all(&out).is_err() {
                                return;
                            }
                        }
                        continue;
                    }
                    out.clear();
                    encode_response(&resp, &mut out);
                    if s.write_all(&out).is_err() {
                        return;
                    }
                }
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        });
        workers.push(h);
    }
    for stream in active_streams.lock().expect("streams lock").values() {
        let _ = stream.shutdown(Shutdown::Both);
    }
    for w in workers {
        let _ = w.join();
    }
}

fn find_key_for_shard(seed: u64, class: Class, nshards: u16, target: u16) -> Vec<u8> {
    for i in 0u64.. {
        let k = format!("key-{i}").into_bytes();
        if KeyHash(key_hash(seed, class.code(), &k)).shard(nshards) == target {
            return k;
        }
    }
    unreachable!()
}

// ---------------------------------------------------------------------------
// Criteria 1 and 4: HELLO handshake across all shards
// ---------------------------------------------------------------------------

#[test]
fn connect_sends_hello_to_every_shard() {
    let cluster = FakeCluster::start(
        4,
        0xCAFE_BABE_1234_5678,
        ShardMode::Normal { echo_miss: true },
    );
    let mut client = Client::connect("127.0.0.1", cluster.base).expect("connect");
    for (i, shard) in cluster.shards.iter().enumerate() {
        assert_eq!(
            shard.hello_count.load(Ordering::SeqCst),
            1,
            "shard {i} should receive exactly one HELLO"
        );
    }
    assert_eq!(client.stats(3).expect("stats"), "shard_id=3\n");
}

#[test]
fn connect_single_shard_costs_nothing_extra() {
    let cluster = FakeCluster::start(1, 0x42, ShardMode::Normal { echo_miss: true });
    let mut client = Client::connect("127.0.0.1", cluster.base).expect("connect");
    assert_eq!(cluster.shards[0].hello_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        client.get(Class::Cache, b"solo").expect("io"),
        Ok(Some(b"solo".to_vec()))
    );
}

#[test]
fn connect_refuses_disagreeing_nshards() {
    let seed = 0x1111;
    let hellos = vec![
        HelloSpec::normal(0, 3, seed),
        HelloSpec::normal(1, 2, seed),
        HelloSpec::normal(2, 3, seed),
    ];
    let cluster =
        FakeCluster::start_custom(hellos, seed, vec![ShardMode::Normal { echo_miss: true }; 3]);
    let err = Client::connect("127.0.0.1", cluster.base)
        .err()
        .expect("must refuse disagreeing nshards");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("shard 1"), "{err}");
}

#[test]
fn connect_refuses_disagreeing_hash_seed() {
    let seed = 0x2222;
    let hellos = vec![
        HelloSpec::normal(0, 3, seed),
        HelloSpec::normal(1, 3, seed),
        HelloSpec::normal(2, 3, seed ^ 1),
    ];
    let cluster =
        FakeCluster::start_custom(hellos, seed, vec![ShardMode::Normal { echo_miss: true }; 3]);
    let err = Client::connect("127.0.0.1", cluster.base)
        .err()
        .expect("must refuse disagreeing hash_seed");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("shard 2"), "{err}");
    assert!(err.to_string().contains("hash_seed"), "{err}");
}

#[test]
fn connect_refuses_mismatched_shard_id() {
    let seed = 0x3333;
    // Shard 1 claims to be shard 2.
    let hellos = vec![
        HelloSpec::normal(0, 3, seed),
        HelloSpec::normal(2, 3, seed),
        HelloSpec::normal(2, 3, seed),
    ];
    let cluster =
        FakeCluster::start_custom(hellos, seed, vec![ShardMode::Normal { echo_miss: true }; 3]);
    let err = Client::connect("127.0.0.1", cluster.base)
        .err()
        .expect("must refuse mismatched shard_id");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("shard 1"), "{err}");

    // Base port claims to be shard 1.
    let hellos = vec![HelloSpec::normal(1, 2, seed), HelloSpec::normal(1, 2, seed)];
    let cluster =
        FakeCluster::start_custom(hellos, seed, vec![ShardMode::Normal { echo_miss: true }; 2]);
    let err = Client::connect("127.0.0.1", cluster.base)
        .err()
        .expect("must refuse base shard_id != 0");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("base port"), "{err}");
    assert!(err.to_string().contains("shard 1"), "{err}");
}

#[test]
fn connect_refuses_port_above_65535() {
    // Bind near the top of the port space and report enough shards to overflow u16.
    let (listener, port) = (0..=10u16)
        .rev()
        .find_map(|offset| {
            let p = u16::MAX - offset;
            TcpListener::bind(("127.0.0.1", p)).ok().map(|l| (l, p))
        })
        .expect("bind a port near 65535");
    let nshards = (u16::MAX - port) + 2;
    let hello = HelloSpec::normal(0, nshards, 7);
    let stop = Arc::new(AtomicBool::new(false));
    let sf = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            if sf.load(Ordering::SeqCst) {
                return;
            }
            let mut buf = [0u8; 256];
            if let Ok(n) = s.read(&mut buf) {
                if let Parsed::Frame { frame: Ok(req), .. } = parse_request(&buf[..n]) {
                    let mut out = Vec::new();
                    encode_response(
                        &ResponseFrame {
                            status: Status::Ok,
                            req_id: req.req_id,
                            payload: hello.payload(),
                        },
                        &mut out,
                    );
                    let _ = s.write_all(&out);
                }
            }
        }
    });
    let err = Client::connect("127.0.0.1", port)
        .err()
        .expect("must refuse port above 65535");
    stop.store(true, Ordering::SeqCst);
    let _ = handle.join();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("65535"), "{err}");
}

#[test]
fn connect_refuses_zero_shards_and_bad_secondary_hello() {
    let cluster = FakeCluster::start_custom(
        vec![HelloSpec::normal(0, 0, 1)],
        1,
        vec![ShardMode::Normal { echo_miss: true }],
    );
    let err = Client::connect("127.0.0.1", cluster.base)
        .err()
        .expect("must refuse zero shards");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

    let seed = 9;
    let mut bad_proto = HelloSpec::normal(1, 2, seed);
    bad_proto.proto_ver = PROTO_VER + 1;
    let cluster = FakeCluster::start_custom(
        vec![HelloSpec::normal(0, 2, seed), bad_proto],
        seed,
        vec![ShardMode::Normal { echo_miss: true }; 2],
    );
    let err = Client::connect("127.0.0.1", cluster.base)
        .err()
        .expect("must refuse wrong proto_ver on secondary shard");
    assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");

    let mut not_ok = HelloSpec::normal(1, 2, seed);
    not_ok.status = Status::ErrNotReady;
    let cluster = FakeCluster::start_custom(
        vec![HelloSpec::normal(0, 2, seed), not_ok],
        seed,
        vec![ShardMode::Normal { echo_miss: true }; 2],
    );
    assert!(Client::connect("127.0.0.1", cluster.base).is_err());

    let mut short = HelloSpec::normal(1, 2, seed);
    short.raw_payload = Some(b"short".to_vec());
    let cluster = FakeCluster::start_custom(
        vec![HelloSpec::normal(0, 2, seed), short],
        seed,
        vec![ShardMode::Normal { echo_miss: true }; 2],
    );
    assert_eq!(
        Client::connect("127.0.0.1", cluster.base)
            .err()
            .expect("must refuse short payload on secondary shard")
            .kind(),
        io::ErrorKind::InvalidData
    );
}

// ---------------------------------------------------------------------------
// Criterion 2 & 6: fixed values table + 1M random keys
// ---------------------------------------------------------------------------

#[test]
fn key_hash_shard_fixed_values_table() {
    // Hand-computed from `shard = (hs * nshards) >> 16`, where `hs = h >> 48`.
    let cases: &[(u16, u16, u16)] = &[
        (0x0000, 1, 0),
        (0xFFFF, 1, 0),
        (0x7FFF, 2, 0),
        (0x8000, 2, 1),
        (0x5555, 3, 0),
        (0x5556, 3, 1),
        (0xAAAA, 3, 1),
        (0xAAAB, 3, 2),
        (0xFFFF, 3, 2),
        (0x0000, 8, 0),
        (0x1FFF, 8, 0),
        (0x2000, 8, 1),
        (0x7FFF, 8, 3),
        (0x8000, 8, 4),
        (0xFFFF, 8, 7),
        (0x4063, 8, 2),
        (0x60CD, 8, 3),
        (0xFFFF, 256, 255),
        (0xFFFF, 65535, 65534),
    ];
    for &(hs, nshards, want) in cases {
        let h = KeyHash(u64::from(hs) << 48);
        assert_eq!(h.shard(nshards), want, "hs={hs:#x} nshards={nshards}");
    }
    // Check known key_hash vectors from docs/formats.md section 2.
    assert_eq!(KeyHash(key_hash(0x1234, 0, b"k1")).shard(8), 2);
    assert_eq!(KeyHash(key_hash(0x1234, 1, b"k1")).shard(8), 3);
}

#[test]
fn million_random_keys_route_without_wrong_shard_and_distribute_evenly() {
    const NSHARDS: u16 = 8;
    const TOTAL: usize = 1_000_000;
    const BATCH: usize = 4096;

    let cluster = FakeCluster::start(
        NSHARDS,
        0x5EED_8000_0008_0003,
        ShardMode::Normal { echo_miss: true },
    );
    let mut client = Client::connect("127.0.0.1", cluster.base).expect("connect");
    let mut rng = Rng(0xA1B2_C3D4_E5F6_0718);
    let mut sent = 0usize;
    let mut keys = Vec::with_capacity(BATCH);
    while sent < TOTAL {
        let n = BATCH.min(TOTAL - sent);
        keys.clear();
        let mut p = client.pipeline();
        for _ in 0..n {
            let k = rng.next().to_le_bytes();
            p.get(Class::Cache, &k);
            keys.push(k);
        }
        let replies = p.finish().expect("pipeline");
        assert_eq!(replies.len(), n);
        for (r, k) in replies.iter().zip(&keys) {
            assert_eq!(r.status, Status::Ok, "unexpected status for key {k:?}");
            assert_eq!(&r.payload[..], &k[..]);
        }
        sent += n;
    }

    let avg = TOTAL as f64 / f64::from(NSHARDS);
    for (i, shard) in cluster.shards.iter().enumerate() {
        assert_eq!(
            shard.wrong_shard_count.load(Ordering::SeqCst),
            0,
            "shard {i} saw ERR_WRONG_SHARD"
        );
        let count = shard.routed_count.load(Ordering::SeqCst);
        let dev = (count as f64 - avg).abs() / avg;
        assert!(
            dev <= 0.01,
            "shard {i} got {count} keys (avg {avg:.1}, deviation {:.3}%)",
            dev * 100.0
        );
    }
    let total_routed: usize = cluster
        .shards
        .iter()
        .map(|s| s.routed_count.load(Ordering::SeqCst))
        .sum();
    assert_eq!(total_routed, TOTAL);
}

// ---------------------------------------------------------------------------
// Criterion 3: deliberate wrong-shard request
// ---------------------------------------------------------------------------

#[test]
fn wrong_shard_returns_err_wrong_shard_without_storing() {
    let seed = 0x7777;
    let cluster = FakeCluster::start(4, seed, ShardMode::Normal { echo_miss: false });
    let key = find_key_for_shard(seed, Class::Cache, 4, 0);
    let wrong_port = cluster.base + 1;
    let mut s = TcpStream::connect(("127.0.0.1", wrong_port)).expect("connect wrong shard");
    let mut out = Vec::new();
    encode_request(
        &RequestFrame {
            opcode: Opcode::Put,
            class: Class::Cache,
            req_id: 99,
            ttl_s: 0,
            key: key.clone(),
            value: b"nope".to_vec(),
        },
        &mut out,
    );
    s.write_all(&out).expect("write");
    let mut rbuf = Vec::new();
    let mut chunk = [0u8; 256];
    let resp = loop {
        let n = s.read(&mut chunk).expect("read");
        assert!(n > 0, "unexpected eof");
        rbuf.extend_from_slice(&chunk[..n]);
        if let Parsed::Frame { frame, .. } = parse_response(&rbuf) {
            break frame;
        }
    };
    assert_eq!(resp.status, Status::ErrWrongShard);
    assert_eq!(resp.req_id, 99);
    assert!(cluster.shards[1].store.lock().expect("lock").is_empty());
    assert_eq!(
        cluster.shards[1].wrong_shard_count.load(Ordering::SeqCst),
        1
    );
}

// ---------------------------------------------------------------------------
// Criterion 5: multi-shard Pipeline, ordering, large batches, errors
// ---------------------------------------------------------------------------

#[test]
fn pipeline_multi_shard_out_of_order_returns_queued_order() {
    let seed = 0x4444;
    let modes = vec![
        ShardMode::ReverseBatch {
            batch_size: 4,
            delay: Duration::from_millis(25),
        },
        ShardMode::ReverseBatch {
            batch_size: 4,
            delay: Duration::from_millis(0),
        },
        ShardMode::ReverseBatch {
            batch_size: 4,
            delay: Duration::from_millis(10),
        },
        ShardMode::ReverseBatch {
            batch_size: 4,
            delay: Duration::from_millis(5),
        },
    ];
    let hellos = (0..4).map(|i| HelloSpec::normal(i, 4, seed)).collect();
    let cluster = FakeCluster::start_custom(hellos, seed, modes);
    let mut client = Client::connect("127.0.0.1", cluster.base).expect("connect");

    // Pick exactly 4 keys per shard, interleaved across shards.
    let mut keys: Vec<(Class, Vec<u8>)> = Vec::new();
    let mut per_shard = [0usize; 4];
    for i in 0u64.. {
        let k = format!("mix-{i}").into_bytes();
        let class = if i % 2 == 0 {
            Class::Cache
        } else {
            Class::Durable
        };
        let s = usize::from(KeyHash(key_hash(seed, class.code(), &k)).shard(4));
        if per_shard[s] < 4 {
            per_shard[s] += 1;
            keys.push((class, k));
        }
        if per_shard.iter().all(|&c| c == 4) {
            break;
        }
    }

    let mut p = client.pipeline();
    for (idx, (class, k)) in keys.iter().enumerate() {
        let pos = match idx % 3 {
            0 => p.get(*class, k),
            1 => p.put(*class, k, b"v", 10),
            _ => p.delete(*class, k),
        };
        assert_eq!(pos, idx);
    }
    let replies = p.finish().expect("finish");
    assert_eq!(replies.len(), keys.len());
    for (r, (_, k)) in replies.iter().zip(&keys) {
        assert_eq!(r.status, Status::Ok);
        assert_eq!(&r.payload, k);
    }
}

#[test]
fn pipeline_large_batch_does_not_deadlock() {
    // 2048 valid PUTs with 8 KiB values (~16 MiB each way) exceeds typical
    // loopback TCP send+receive buffers; write-all-before-read deadlocks here.
    let cluster = FakeCluster::start(1, 0x9999, ShardMode::Normal { echo_miss: true });
    let port = cluster.base;
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut client = Client::connect("127.0.0.1", port).expect("connect");
        let count = 2048usize;
        let mut p = client.pipeline();
        for i in 0..count {
            let key = format!("big-{i:04}").into_bytes();
            let val = vec![(i & 0xFF) as u8; VAL_MAX];
            p.put(Class::Cache, &key, &val, 0);
        }
        let replies = p.finish().expect("large batch should not deadlock");
        assert_eq!(replies.len(), count);
        for (i, r) in replies.iter().enumerate() {
            assert_eq!(r.status, Status::Ok);
            assert_eq!(r.payload.len(), VAL_MAX);
            assert_eq!(r.payload[0], (i & 0xFF) as u8);
            assert_eq!(r.payload[VAL_MAX - 1], (i & 0xFF) as u8);
        }
        tx.send(()).expect("notify");
    });
    rx.recv_timeout(Duration::from_secs(15))
        .expect("pipeline_large_batch_does_not_deadlock timed out (deadlock)");
    handle.join().expect("worker joined");
}

#[test]
fn pipeline_closed_shard_errors_without_wrong_pairing() {
    let seed = 0x5555;
    let modes = vec![
        ShardMode::Normal { echo_miss: true },
        ShardMode::Normal { echo_miss: true },
        ShardMode::CloseAfter(0),
        ShardMode::Normal { echo_miss: true },
    ];
    let hellos = (0..4).map(|i| HelloSpec::normal(i, 4, seed)).collect();
    let cluster = FakeCluster::start_custom(hellos, seed, modes);
    let mut client = Client::connect("127.0.0.1", cluster.base).expect("connect");

    let k0 = find_key_for_shard(seed, Class::Cache, 4, 0);
    let k1 = find_key_for_shard(seed, Class::Cache, 4, 1);
    let k2 = find_key_for_shard(seed, Class::Cache, 4, 2);
    let k3 = find_key_for_shard(seed, Class::Cache, 4, 3);

    let mut p = client.pipeline();
    p.get(Class::Cache, &k0);
    p.get(Class::Cache, &k2);
    p.get(Class::Cache, &k3);
    let err = p.finish().expect_err("closed shard must error");
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
        ),
        "{err:?}"
    );

    // Shard 2 stays poisoned.
    assert_eq!(
        client
            .get(Class::Cache, &k2)
            .expect_err("shard 2 broken")
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    // Healthy shards still return exact replies.
    assert_eq!(
        client.get(Class::Cache, &k0).expect("k0"),
        Ok(Some(k0.clone()))
    );
    assert_eq!(
        client.get(Class::Cache, &k1).expect("k1"),
        Ok(Some(k1.clone()))
    );
    assert_eq!(
        client.get(Class::Cache, &k3).expect("k3"),
        Ok(Some(k3.clone()))
    );
}

#[test]
fn pipeline_second_round_error_leaves_the_healthy_shard_in_step() {
    const LIMIT: usize = 1024;
    let seed = 0x4567;
    let cluster = FakeCluster::start_custom(
        (0..2).map(|i| HelloSpec::normal(i, 2, seed)).collect(),
        seed,
        vec![
            ShardMode::Normal { echo_miss: true },
            ShardMode::CloseAfter(LIMIT),
        ],
    );
    let port = cluster.base;
    let (done, completed) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut client = Client::connect("127.0.0.1", port).unwrap();
        let keys = [0, 1].map(|shard| find_key_for_shard(seed, Class::Cache, 2, shard));
        let value = vec![7; VAL_MAX];
        let mut batch = client.pipeline();
        for i in 0..=2 * LIMIT {
            // Large groups on both shards in round one. Both peers echo each
            // large value as it reads, exercising simultaneous reads and writes.
            if i < LIMIT {
                batch.put(Class::Cache, &keys[0], &value, 0);
                batch.put(Class::Cache, &keys[1], &value, 0);
            } else {
                batch.get(Class::Cache, &keys[0]);
                batch.get(Class::Cache, &keys[1]);
            }
        }
        let mut seen = Vec::new();
        let err = batch.finish_with(|pos| seen.push(pos)).unwrap_err();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
        ));
        seen.sort_unstable();
        let expected: Vec<_> = (0..2 * LIMIT)
            .chain((2 * LIMIT..4 * LIMIT).step_by(2))
            .collect();
        assert_eq!(
            seen, expected,
            "both first groups and the healthy second group"
        );
        assert_eq!(
            client.get(Class::Cache, &keys[0]).unwrap(),
            Ok(Some(keys[0].clone()))
        );
        assert_eq!(
            client.get(Class::Cache, &keys[1]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        done.send(()).unwrap();
    });
    completed
        .recv_timeout(Duration::from_secs(20))
        .expect("pipeline did not finish both rounds");
    worker.join().unwrap();
    assert_eq!(
        cluster.shards[0].routed_count.load(Ordering::SeqCst),
        2 * LIMIT + 1
    );
    assert_eq!(cluster.shards[1].routed_count.load(Ordering::SeqCst), LIMIT);
}

#[test]
fn pipeline_broken_shard_refuses_batch_without_touching_healthy_shards() {
    let seed = 0x6666;
    let modes = vec![
        ShardMode::Normal { echo_miss: true },
        ShardMode::CloseAfter(0),
    ];
    let hellos = (0..2).map(|i| HelloSpec::normal(i, 2, seed)).collect();
    let cluster = FakeCluster::start_custom(hellos, seed, modes);
    let mut client = Client::connect("127.0.0.1", cluster.base).expect("connect");

    let k0 = find_key_for_shard(seed, Class::Cache, 2, 0);
    let k1 = find_key_for_shard(seed, Class::Cache, 2, 1);

    // Break shard 1 first.
    assert!(client.get(Class::Cache, &k1).is_err());
    let before = cluster.shards[0].routed_count.load(Ordering::SeqCst);

    // A batch touching both shard 0 and broken shard 1 fails without sending to shard 0.
    let mut p = client.pipeline();
    p.get(Class::Cache, &k0);
    p.get(Class::Cache, &k1);
    assert_eq!(
        p.finish().expect_err("broken shard 1").kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        cluster.shards[0].routed_count.load(Ordering::SeqCst),
        before,
        "shard 0 must not receive requests from a batch that fails upfront"
    );

    // Shard 0 alone still works accurately.
    assert_eq!(client.get(Class::Cache, &k0).expect("k0"), Ok(Some(k0)));
}

#[test]
fn fake_cluster_drop_unblocks_blocked_worker() {
    let cluster = FakeCluster::start(1, 0x1234, ShardMode::Normal { echo_miss: true });
    let mut s = TcpStream::connect(("127.0.0.1", cluster.base)).expect("connect");
    let mut out = Vec::new();
    let val = vec![0xAB; VAL_MAX];
    for i in 0..2048u32 {
        encode_request(
            &RequestFrame {
                opcode: Opcode::Put,
                class: Class::Cache,
                req_id: i + 1,
                ttl_s: 0,
                key: b"k".to_vec(),
                value: val.clone(),
            },
            &mut out,
        );
    }
    // Fill the server's send buffer by writing while never reading.
    s.set_nonblocking(true).expect("nonblocking");
    let mut written = 0usize;
    while written < out.len() {
        match s.write(&out[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
    // Give the worker a moment to block inside write_all while `s` is never read.
    thread::sleep(Duration::from_millis(100));
    let (tx, rx) = mpsc::channel();
    let dropper = thread::spawn(move || {
        drop(cluster);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("FakeCluster::drop hung while worker was blocked writing");
    dropper.join().expect("dropper joined");
    drop(s);
}

/// A shard of two that answers `HELLO` at once and every other request only
/// after `gate` has let it through.
fn gated_shard(
    listener: TcpListener,
    shard_id: u16,
    arrived: std::sync::mpsc::Sender<()>,
    gate: Option<std::sync::mpsc::Receiver<()>>,
) {
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            while let Parsed::Frame { frame, consumed } = parse_request(&buf) {
                buf.drain(..consumed);
                let req = frame.expect("well-formed request");
                let mut resp = ResponseFrame {
                    status: Status::NotFound,
                    req_id: req.req_id,
                    payload: Vec::new(),
                };
                if req.opcode == Opcode::Hello {
                    resp.status = Status::Ok;
                    resp.payload = HelloSpec::normal(shard_id, 2, 0x77).payload();
                } else {
                    let _ = arrived.send(());
                    if let Some(gate) = &gate {
                        gate.recv_timeout(Duration::from_secs(15))
                            .expect("shard 1 must receive its request before shard 0 replies");
                    }
                }
                let mut out = Vec::new();
                encode_response(&resp, &mut out);
                if s.write_all(&out).is_err() {
                    return;
                }
            }
            match s.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    });
}

#[test]
fn pipeline_writes_every_shard_before_reading_and_reports_each_reply() {
    let (mut listeners, base) = bind_consecutive(2);
    let (arrived_0, _keep) = std::sync::mpsc::channel();
    let (arrived_1, got_1) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let one = listeners.pop().expect("shard 1");
    let zero = listeners.pop().expect("shard 0");
    // Shard 0, read first, answers only once shard 1 has its request.
    gated_shard(zero, 0, arrived_0, Some(gate));
    gated_shard(one, 1, arrived_1, None);
    std::thread::spawn(move || {
        if got_1.recv().is_ok() {
            let _ = release.send(());
        }
    });
    let mut client = Client::connect("127.0.0.1", base).expect("connect");
    let k0 = find_key_for_shard(0x77, Class::Cache, 2, 0);
    let k1 = find_key_for_shard(0x77, Class::Cache, 2, 1);

    let mut p = client.pipeline();
    p.get(Class::Cache, &k1);
    p.get(Class::Cache, &k0);
    let mut read = Vec::new();
    let replies = p.finish_with(|i| read.push(i)).expect("finish");
    assert_eq!(replies.len(), 2);
    assert_eq!(read, [1, 0], "positions in the order read: shard 0 first");
}

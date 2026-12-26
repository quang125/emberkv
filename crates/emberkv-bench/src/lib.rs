//! Load generator (`docs/architecture.md` section 17): `fill` loads keys,
//! `mix` runs a closed-loop GET/PUT mix and prints throughput and latency
//! percentiles. Every command talks to the server through `emberkv-client`.

pub mod hist;

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::Client;
use emberkv_hash::{Class, KEY_MAX, VAL_MAX};
use emberkv_proto::Status;

use crate::hist::Histogram;

// The proto edge is fixed by docs/architecture.md section 3; the status type
// comes through the client.
use emberkv_proto as _;

/// Exit code of a bad command line.
pub const EXIT_USAGE: i32 = 2;
/// Exit code of a run that failed.
pub const EXIT_FAILURE: i32 = 1;

/// How to run the program, printed on a bad command line.
pub const USAGE: &str = "usage:
  emberkv-bench fill --port <base port> [--host <host>] --keys <n> --key-size <bytes> --value-size <bytes> [--class cache|durable]
  emberkv-bench stats --port <base port> [--host <host>]     (prints the STATS text of shard 0)
  emberkv-bench mix  --port <base port> [--host <host>] --keys <n> --get-pct <0..100> --seconds <s> --conns <c> --zipf <theta>
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>] [--class cache|durable]";

/// Default host.
const DEFAULT_HOST: &str = "127.0.0.1";
/// Default key and value size of `mix`, the same as the `fill` of `bench.sh`.
const DEFAULT_KEY_SIZE: usize = 16;
const DEFAULT_VALUE_SIZE: usize = 16;
/// Requests of one `fill` batch. Below the 1 024 unanswered requests a
/// connection allows (`docs/protocol.md` section 5), so client and server
/// never wait for each other.
const FILL_BATCH: usize = 512;
/// Seed of the per-thread generators; the same run draws the same keys.
const SEED: u64 = 0x00E4_BE12_5EED;

/// Why a run did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchError {
    /// The command line is wrong; the exit code is 2.
    Usage(String),
    /// The run failed; the exit code is 1.
    Failed(String),
}

impl fmt::Display for BenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BenchError::Usage(m) | BenchError::Failed(m) => f.write_str(m),
        }
    }
}

impl BenchError {
    /// Process exit code for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            BenchError::Usage(_) => EXIT_USAGE,
            BenchError::Failed(_) => EXIT_FAILURE,
        }
    }
}

fn usage<T>(msg: impl Into<String>) -> Result<T, BenchError> {
    Err(BenchError::Usage(msg.into()))
}

fn failed<T>(msg: impl Into<String>) -> Result<T, BenchError> {
    Err(BenchError::Failed(msg.into()))
}

/// Runs the command line `args` (without the program name), writing its
/// result lines to `out`.
pub fn run(args: &[String], out: &mut dyn Write) -> Result<(), BenchError> {
    let Some((command, rest)) = args.split_first() else {
        return usage("missing command");
    };
    match command.as_str() {
        "fill" => {
            let cfg = FillCfg::parse(rest)?;
            let done = fill(&cfg)?;
            write_lines(out, &[("filled", done.to_string())])
        }
        "stats" => {
            let flags = Flags::parse(rest, &["host", "port"])?;
            let text = match Target::from(&flags)?.connect()?.stats(0) {
                Ok(t) => t,
                Err(e) => return failed(format!("STATS: {e}")),
            };
            out.write_all(text.as_bytes())
                .or_else(|e| failed(format!("cannot write the result: {e}")))
        }
        "mix" => {
            let cfg = MixCfg::parse(rest)?;
            let r = mix(&cfg)?;
            write_lines(
                out,
                &[
                    ("ops_per_s", format!("{:.0}", r.ops_per_s)),
                    ("p50_us", format!("{:.1}", r.p50_us)),
                    ("p99_us", format!("{:.1}", r.p99_us)),
                    ("p999_us", format!("{:.1}", r.p999_us)),
                ],
            )
        }
        other => usage(format!("unknown command `{other}`")),
    }
}

fn write_lines(out: &mut dyn Write, lines: &[(&str, String)]) -> Result<(), BenchError> {
    for (name, value) in lines {
        if let Err(e) = writeln!(out, "{name}={value}") {
            return failed(format!("cannot write the result: {e}"));
        }
    }
    out.flush()
        .or_else(|e| failed(format!("cannot write the result: {e}")))
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// `--name value` pairs of one command, checked against the allowed names.
struct Flags(BTreeMap<String, String>);

impl Flags {
    fn parse(args: &[String], allowed: &[&str]) -> Result<Flags, BenchError> {
        let mut map = BTreeMap::new();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let Some(name) = flag.strip_prefix("--") else {
                return usage(format!("unexpected argument `{flag}`"));
            };
            if !allowed.contains(&name) {
                return usage(format!("unknown flag `{flag}`"));
            }
            let Some(value) = it.next() else {
                return usage(format!("{flag} needs a value"));
            };
            if map.insert(name.to_string(), value.clone()).is_some() {
                return usage(format!("{flag} given twice"));
            }
        }
        Ok(Flags(map))
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    fn require<T: std::str::FromStr>(&self, name: &str) -> Result<T, BenchError> {
        match self.optional(name)? {
            Some(v) => Ok(v),
            None => usage(format!("missing --{name}")),
        }
    }

    fn optional<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>, BenchError> {
        match self.text(name) {
            None => Ok(None),
            Some(t) => match t.parse() {
                Ok(v) => Ok(Some(v)),
                Err(_) => usage(format!("--{name}: `{t}` is not a valid value")),
            },
        }
    }
}

/// Where the server is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    host: String,
    port: u16,
}

impl Target {
    fn from(flags: &Flags) -> Result<Target, BenchError> {
        let port: u16 = flags.require("port")?;
        if port == 0 {
            return usage("--port must not be 0");
        }
        Ok(Target {
            host: flags.text("host").unwrap_or(DEFAULT_HOST).to_string(),
            port,
        })
    }

    fn connect(&self) -> Result<Client, BenchError> {
        match Client::connect(&self.host, self.port) {
            Ok(c) => Ok(c),
            Err(e) => failed(format!(
                "cannot connect to {}:{}: {e}",
                self.host, self.port
            )),
        }
    }
}

/// Checks key and value sizes against the protocol limits and that `keys`
/// distinct keys fit in `key_size` digits.
fn check_sizes(keys: u64, key_size: usize, value_size: usize) -> Result<(), BenchError> {
    if keys == 0 {
        return usage("--keys must be at least 1");
    }
    if key_size == 0 || key_size > KEY_MAX {
        return usage(format!("--key-size must be 1..={KEY_MAX}"));
    }
    if value_size > VAL_MAX {
        return usage(format!("--value-size must be at most {VAL_MAX}"));
    }
    if (key_size as u32) < digits(keys - 1) {
        return usage(format!(
            "--key-size {key_size} is too short to name {keys} different keys"
        ));
    }
    Ok(())
}

/// Decimal digits of `n` (1 for 0).
fn digits(n: u64) -> u32 {
    n.checked_ilog10().map_or(1, |d| d + 1)
}

/// Key number `i` as `size` bytes: the decimal number, zero padded on the
/// left. `fill` and `mix` use the same names, so `mix` reads what `fill`
/// wrote.
fn key_for(i: u64, size: usize) -> Vec<u8> {
    let mut key = vec![b'0'; size];
    let mut rest = i;
    for byte in key.iter_mut().rev() {
        *byte = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    key
}

/// The value of key number `i`: `size` bytes that depend on `i`.
fn value_for(i: u64, size: usize) -> Vec<u8> {
    (0..size as u64)
        .map(|j| (i.wrapping_mul(31).wrapping_add(j) % 251) as u8)
        .collect()
}

fn class_of(flags: &Flags) -> Result<Class, BenchError> {
    match flags.text("class").unwrap_or("cache") {
        "cache" => Ok(Class::Cache),
        "durable" => Ok(Class::Durable),
        other => usage(format!("--class: `{other}` is neither cache nor durable")),
    }
}

// ---------------------------------------------------------------------------
// fill
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct FillCfg {
    target: Target,
    keys: u64,
    key_size: usize,
    value_size: usize,
    class: Class,
}

impl FillCfg {
    fn parse(args: &[String]) -> Result<FillCfg, BenchError> {
        let flags = Flags::parse(
            args,
            &["host", "port", "keys", "key-size", "value-size", "class"],
        )?;
        let cfg = FillCfg {
            target: Target::from(&flags)?,
            keys: flags.require("keys")?,
            key_size: flags.require("key-size")?,
            value_size: flags.require("value-size")?,
            class: class_of(&flags)?,
        };
        check_sizes(cfg.keys, cfg.key_size, cfg.value_size)?;
        Ok(cfg)
    }
}

/// PUTs keys `0..keys` in batches; returns how many were stored. Any reply
/// that is not `OK` fails the run.
fn fill(cfg: &FillCfg) -> Result<u64, BenchError> {
    let mut client = cfg.target.connect()?;
    let mut next = 0u64;
    while next < cfg.keys {
        let end = cfg.keys.min(next + FILL_BATCH as u64);
        let mut pipe = client.pipeline();
        for i in next..end {
            pipe.put(
                cfg.class,
                &key_for(i, cfg.key_size),
                &value_for(i, cfg.value_size),
                0,
            );
        }
        let replies = match pipe.finish() {
            Ok(r) => r,
            Err(e) => return failed(format!("batch at key {next}: {e}")),
        };
        for (i, r) in (next..end).zip(&replies) {
            if r.status != Status::Ok {
                return failed(format!("PUT of key {i} answered {:?}", r.status));
            }
        }
        next = end;
    }
    Ok(next)
}

// ---------------------------------------------------------------------------
// mix
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct MixCfg {
    target: Target,
    keys: u64,
    get_pct: u8,
    seconds: f64,
    conns: usize,
    zipf: f64,
    key_size: usize,
    value_size: usize,
    class: Class,
}

impl MixCfg {
    fn parse(args: &[String]) -> Result<MixCfg, BenchError> {
        let flags = Flags::parse(
            args,
            &[
                "host",
                "port",
                "keys",
                "get-pct",
                "seconds",
                "conns",
                "zipf",
                "key-size",
                "value-size",
                "class",
            ],
        )?;
        let cfg = MixCfg {
            target: Target::from(&flags)?,
            keys: flags.require("keys")?,
            get_pct: flags.require("get-pct")?,
            seconds: flags.require("seconds")?,
            conns: flags.require("conns")?,
            zipf: flags.require("zipf")?,
            key_size: flags.optional("key-size")?.unwrap_or(DEFAULT_KEY_SIZE),
            value_size: flags.optional("value-size")?.unwrap_or(DEFAULT_VALUE_SIZE),
            class: class_of(&flags)?,
        };
        check_sizes(cfg.keys, cfg.key_size, cfg.value_size)?;
        if cfg.get_pct > 100 {
            return usage("--get-pct must be 0..=100");
        }
        if !(cfg.seconds.is_finite() && cfg.seconds > 0.0 && cfg.seconds <= 1e6) {
            return usage("--seconds must be a positive number");
        }
        if cfg.conns == 0 || cfg.conns > 4096 {
            return usage("--conns must be 1..=4096");
        }
        if !(cfg.zipf.is_finite() && cfg.zipf >= 0.0) {
            return usage("--zipf must be 0 or more");
        }
        Ok(cfg)
    }
}

/// Splitmix64: a fixed, seedable generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in `0..n` (`n > 0`), without modulo bias to speak of.
    fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.next()) * u128::from(n)) >> 64) as u64
    }
}

/// Key ranks drawn with probability proportional to `1 / (rank + 1)^theta`.
/// Rank 0 is the hottest. `theta = 0` is the uniform draw.
struct Zipf {
    n: u64,
    /// Cumulative probabilities; empty for the uniform draw.
    cdf: Vec<f64>,
}

impl Zipf {
    fn new(n: u64, theta: f64) -> Zipf {
        if theta == 0.0 {
            return Zipf { n, cdf: Vec::new() };
        }
        let mut cdf = Vec::with_capacity(n as usize);
        let mut sum = 0.0;
        for rank in 0..n {
            sum += ((rank + 1) as f64).powf(-theta);
            cdf.push(sum);
        }
        for c in &mut cdf {
            *c /= sum;
        }
        Zipf { n, cdf }
    }

    fn sample(&self, rng: &mut Rng) -> u64 {
        if self.cdf.is_empty() {
            return rng.below(self.n);
        }
        let u = rng.unit();
        let rank = self.cdf.partition_point(|&c| c <= u);
        (rank as u64).min(self.n - 1)
    }
}

/// What one connection saw.
struct WorkerResult {
    hist: Histogram,
    elapsed: Duration,
    errors: Vec<String>,
}

/// Throughput and latency of a `mix` run.
#[derive(Debug, Clone, PartialEq)]
struct MixResult {
    ops_per_s: f64,
    p50_us: f64,
    p99_us: f64,
    p999_us: f64,
}

/// Runs the closed loop on `conns` connections, one thread each, for
/// `seconds`. Any I/O error, any status other than `OK` (`NOT_FOUND` for a
/// GET is a miss, not an error) and any value that is not the one `fill`
/// stores, fails the run.
fn mix(cfg: &MixCfg) -> Result<MixResult, BenchError> {
    let mut clients = Vec::with_capacity(cfg.conns);
    for _ in 0..cfg.conns {
        clients.push(cfg.target.connect()?);
    }
    let zipf = Zipf::new(cfg.keys, cfg.zipf);
    let start_line = Barrier::new(cfg.conns);
    let duration = Duration::from_secs_f64(cfg.seconds);
    let results: Vec<WorkerResult> = thread::scope(|scope| {
        let handles: Vec<_> = clients
            .into_iter()
            .enumerate()
            .map(|(n, client)| {
                let (zipf, start_line) = (&zipf, &start_line);
                scope.spawn(move || worker(cfg, client, n as u64, zipf, start_line, duration))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread panicked"))
            .collect()
    });
    let mut hist = Histogram::new();
    let mut errors = Vec::new();
    let mut elapsed = Duration::ZERO;
    for r in &results {
        hist.merge(&r.hist);
        errors.extend(r.errors.iter().cloned());
        elapsed = elapsed.max(r.elapsed);
    }
    if !errors.is_empty() {
        let shown: Vec<&str> = errors.iter().take(5).map(String::as_str).collect();
        return failed(format!(
            "{} error(s) during the run, first: {}",
            errors.len(),
            shown.join("; ")
        ));
    }
    let us = |p: f64| hist.percentile(p) as f64 / 1000.0;
    Ok(MixResult {
        ops_per_s: hist.count() as f64 / elapsed.as_secs_f64(),
        p50_us: us(50.0),
        p99_us: us(99.0),
        p999_us: us(99.9),
    })
}

fn worker(
    cfg: &MixCfg,
    mut client: Client,
    n: u64,
    zipf: &Zipf,
    start_line: &Barrier,
    duration: Duration,
) -> WorkerResult {
    let mut rng = Rng(SEED ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut hist = Histogram::new();
    let mut errors = Vec::new();
    start_line.wait();
    let begin = Instant::now();
    let mut last = begin;
    loop {
        let i = zipf.sample(&mut rng);
        let key = key_for(i, cfg.key_size);
        let is_get = rng.below(100) < u64::from(cfg.get_pct);
        let outcome = if is_get {
            match client.get(cfg.class, &key) {
                Ok(Ok(Some(v))) if v != value_for(i, cfg.value_size) => {
                    Err(format!("GET of key {i} returned a wrong value"))
                }
                Ok(Ok(_)) => Ok(()),
                Ok(Err(status)) => Err(format!("GET of key {i} answered {status:?}")),
                Err(e) => Err(format!("GET of key {i}: {e}")),
            }
        } else {
            match client.put(cfg.class, &key, &value_for(i, cfg.value_size), 0) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(status)) => Err(format!("PUT of key {i} answered {status:?}")),
                Err(e) => Err(format!("PUT of key {i}: {e}")),
            }
        };
        let now = Instant::now();
        match outcome {
            Ok(()) => hist.record(u64::try_from((now - last).as_nanos()).unwrap_or(u64::MAX)),
            Err(msg) => {
                errors.push(msg);
                // The stream may be out of step after an error; stop here.
                last = now;
                break;
            }
        }
        last = now;
        if now - begin >= duration {
            break;
        }
    }
    WorkerResult {
        hist,
        elapsed: last - begin,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_proto::{
        encode_response, parse_request, Hello, Opcode, Parsed, ResponseFrame, PROTO_VER,
    };
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // ----- a small in-process server -----

    #[derive(Default)]
    struct Fake {
        store: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
        gets: AtomicU64,
        puts: AtomicU64,
        get_cache: AtomicU64,
        get_durable: AtomicU64,
        put_cache: AtomicU64,
        put_durable: AtomicU64,
        /// Every PUT answers this instead of `OK`, when set.
        put_status: Mutex<Option<Status>>,
        /// Every GET hit returns this value instead of the stored one.
        wrong_value: Mutex<Option<Vec<u8>>>,
        /// Largest request count between two reads that found a whole batch.
        biggest_burst: AtomicU64,
    }

    fn start_fake(fake: &Arc<Fake>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let fake = Arc::clone(fake);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                let fake = Arc::clone(&fake);
                thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    loop {
                        let mut burst = 0u64;
                        while let Parsed::Frame { frame, consumed } = parse_request(&buf) {
                            buf.drain(..consumed);
                            burst += 1;
                            let req = frame.expect("well-formed");
                            let mut resp = ResponseFrame {
                                status: Status::Ok,
                                req_id: req.req_id,
                                payload: Vec::new(),
                            };
                            match req.opcode {
                                Opcode::Hello => {
                                    Hello {
                                        proto_ver: PROTO_VER,
                                        shard_id: 0,
                                        nshards: 1,
                                        hash_seed: 0,
                                        key_max: 255,
                                        val_max: 8192,
                                    }
                                    .encode(&mut resp.payload);
                                }
                                Opcode::Get => {
                                    fake.gets.fetch_add(1, Ordering::SeqCst);
                                    match req.class {
                                        Class::Cache => {
                                            fake.get_cache.fetch_add(1, Ordering::SeqCst)
                                        }
                                        Class::Durable => {
                                            fake.get_durable.fetch_add(1, Ordering::SeqCst)
                                        }
                                    };
                                    match fake.store.lock().expect("lock").get(&req.key) {
                                        Some(v) => {
                                            resp.payload = fake
                                                .wrong_value
                                                .lock()
                                                .expect("lock")
                                                .clone()
                                                .unwrap_or_else(|| v.clone());
                                        }
                                        None => resp.status = Status::NotFound,
                                    }
                                }
                                Opcode::Put => {
                                    fake.puts.fetch_add(1, Ordering::SeqCst);
                                    match req.class {
                                        Class::Cache => {
                                            fake.put_cache.fetch_add(1, Ordering::SeqCst)
                                        }
                                        Class::Durable => {
                                            fake.put_durable.fetch_add(1, Ordering::SeqCst)
                                        }
                                    };
                                    if let Some(st) = *fake.put_status.lock().expect("lock") {
                                        resp.status = st;
                                    } else {
                                        fake.store.lock().expect("lock").insert(req.key, req.value);
                                    }
                                }
                                Opcode::Delete => {}
                                Opcode::Stats => {
                                    resp.payload = b"get_cache=7\nput_cache=3\n".to_vec()
                                }
                            }
                            let mut out = Vec::new();
                            encode_response(&resp, &mut out);
                            use std::io::Write as _;
                            if s.write_all(&out).is_err() {
                                return;
                            }
                        }
                        fake.biggest_burst.fetch_max(burst, Ordering::SeqCst);
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                });
            }
        });
        port
    }

    fn lines(out: &[u8]) -> Vec<(String, f64)> {
        String::from_utf8(out.to_vec())
            .expect("utf8")
            .lines()
            .map(|l| {
                let (n, v) = l.split_once('=').expect("name=value");
                (n.to_string(), v.parse().expect("number"))
            })
            .collect()
    }

    // ----- fill -----

    #[test]
    fn fill_stores_every_key_with_the_asked_sizes_in_small_batches() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        run(
            &args(&[
                "fill",
                "--port",
                &port,
                "--keys",
                "1300",
                "--key-size",
                "12",
                "--value-size",
                "20",
                "--class",
                "cache",
            ]),
            &mut out,
        )
        .expect("fill");
        assert_eq!(lines(&out), [("filled".to_string(), 1300.0)]);
        let store = fake.store.lock().expect("lock");
        assert_eq!(store.len(), 1300);
        for k in &[0u64, 1, 777, 1299] {
            let key = key_for(*k, 12);
            assert_eq!(key.len(), 12);
            assert_eq!(store.get(&key), Some(&value_for(*k, 20)));
        }
        assert!(store.keys().all(|k| k.len() == 12));
        // One batch is far below the 1 024 unanswered requests a connection
        // allows, and the 1 300 keys needed three batches.
        const { assert!(FILL_BATCH < 1024) };
        let burst = fake.biggest_burst.load(Ordering::SeqCst);
        assert!(burst <= FILL_BATCH as u64, "burst {burst}");
    }

    #[test]
    fn fill_fails_on_any_status_but_ok_and_on_no_server() {
        let fake = Arc::new(Fake::default());
        *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
        let port = start_fake(&fake).to_string();
        let a = args(&[
            "fill",
            "--port",
            &port,
            "--keys",
            "10",
            "--key-size",
            "4",
            "--value-size",
            "4",
        ]);
        let err = run(&a, &mut Vec::new()).expect_err("ErrFull");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("ErrFull")),
            "{err}"
        );
        // Nobody listens there.
        let dead = TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port()
            .to_string();
        let a = args(&[
            "fill",
            "--port",
            &dead,
            "--keys",
            "10",
            "--key-size",
            "4",
            "--value-size",
            "4",
        ]);
        assert!(matches!(
            run(&a, &mut Vec::new()),
            Err(BenchError::Failed(_))
        ));
    }

    // ----- mix -----

    fn mix_args<'a>(port: &'a str, get_pct: &'a str, extra: &[&'a str]) -> Vec<String> {
        let mut v = args(&[
            "mix",
            "--port",
            port,
            "--keys",
            "200",
            "--get-pct",
            get_pct,
            "--seconds",
            "0.3",
            "--conns",
            "4",
            "--zipf",
            "0.9",
        ]);
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    }

    #[test]
    fn stats_prints_the_counter_text_of_shard_zero() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        run(&args(&["stats", "--port", &port]), &mut out).expect("stats");
        assert_eq!(out, b"get_cache=7\nput_cache=3\n");
        let bad = run(&args(&["stats"]), &mut Vec::new());
        assert!(matches!(bad, Err(BenchError::Usage(_))));
    }

    #[test]
    fn mix_prints_the_four_lines_in_order_and_the_mix_follows_get_pct() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        run(&mix_args(&port, "50", &[]), &mut out).expect("mix");
        let names: Vec<String> = lines(&out).into_iter().map(|l| l.0).collect();
        assert_eq!(names, ["ops_per_s", "p50_us", "p99_us", "p999_us"]);
        let l = lines(&out);
        assert!(l[0].1 > 100.0, "ops_per_s {}", l[0].1);
        assert!(
            l[1].1 > 0.0 && l[1].1 <= l[2].1 && l[2].1 <= l[3].1,
            "{l:?}"
        );
        let (g, p) = (
            fake.gets.load(Ordering::SeqCst),
            fake.puts.load(Ordering::SeqCst),
        );
        let share = g as f64 / (g + p) as f64;
        assert!(
            (0.4..0.6).contains(&share),
            "get share {share} of {}",
            g + p
        );

        let (g0, p0) = (g, p);
        run(&mix_args(&port, "100", &[]), &mut Vec::new()).expect("all gets");
        assert_eq!(
            fake.puts.load(Ordering::SeqCst),
            p0,
            "get-pct 100 sent a PUT"
        );
        assert!(fake.gets.load(Ordering::SeqCst) > g0);
        let g1 = fake.gets.load(Ordering::SeqCst);
        run(&mix_args(&port, "0", &[]), &mut Vec::new()).expect("all puts");
        assert_eq!(fake.gets.load(Ordering::SeqCst), g1, "get-pct 0 sent a GET");
        assert!(fake.puts.load(Ordering::SeqCst) > p0);
        // Keys stay inside 0..keys.
        let store = fake.store.lock().expect("lock");
        assert!(store.len() <= 200 && !store.is_empty());
        assert!(store
            .keys()
            .all(|k| k.len() == 16 && k.as_slice() <= &key_for(199, 16)[..]));
    }

    #[test]
    fn mix_runs_for_about_the_asked_time() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let t = Instant::now();
        run(&mix_args(&port, "50", &[]), &mut Vec::new()).expect("mix");
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    #[test]
    fn mix_fails_on_an_error_status_or_a_wrong_value() {
        let fake = Arc::new(Fake::default());
        *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
        let port = start_fake(&fake).to_string();
        let err = run(&mix_args(&port, "0", &[]), &mut Vec::new()).expect_err("ErrFull");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("error")),
            "{err}"
        );

        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(&mix_args(&port, "0", &[]), &mut Vec::new()).expect("seed the store");
        *fake.wrong_value.lock().expect("lock") = Some(b"nope".to_vec());
        let err = run(&mix_args(&port, "100", &[]), &mut Vec::new()).expect_err("wrong value");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("wrong value")),
            "{err}"
        );
    }

    #[test]
    fn mix_sends_requested_class_for_get_and_put() {
        // Default class is cache for both GET and PUT.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(&mix_args(&port, "50", &[]), &mut Vec::new()).expect("default class");
        assert!(fake.get_cache.load(Ordering::SeqCst) > 0);
        assert!(fake.put_cache.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.get_durable.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), 0);

        // Durable GETs must carry Class::Durable.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(
            &mix_args(&port, "100", &["--class", "durable"]),
            &mut Vec::new(),
        )
        .expect("durable gets");
        assert!(fake.get_durable.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.get_cache.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_cache.load(Ordering::SeqCst), 0);

        // Durable PUTs must carry Class::Durable.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(
            &mix_args(&port, "0", &["--class", "durable"]),
            &mut Vec::new(),
        )
        .expect("durable puts");
        assert!(fake.put_durable.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.put_cache.load(Ordering::SeqCst), 0);
        assert_eq!(fake.get_durable.load(Ordering::SeqCst), 0);
        assert_eq!(fake.get_cache.load(Ordering::SeqCst), 0);

        // Explicit --class cache carries Class::Cache.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(
            &mix_args(&port, "50", &["--class", "cache"]),
            &mut Vec::new(),
        )
        .expect("explicit cache");
        assert!(fake.get_cache.load(Ordering::SeqCst) > 0);
        assert!(fake.put_cache.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.get_durable.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn mix_class_flag_is_parsed_and_bad_value_is_usage_error() {
        let base = [
            "--port",
            "7000",
            "--keys",
            "10",
            "--get-pct",
            "50",
            "--seconds",
            "1",
            "--conns",
            "1",
            "--zipf",
            "0",
        ];
        assert_eq!(
            MixCfg::parse(&args(&base)).expect("default").class,
            Class::Cache
        );

        let mut with_cache = args(&base);
        with_cache.extend(args(&["--class", "cache"]));
        assert_eq!(
            MixCfg::parse(&with_cache).expect("cache").class,
            Class::Cache
        );

        let mut with_durable = args(&base);
        with_durable.extend(args(&["--class", "durable"]));
        assert_eq!(
            MixCfg::parse(&with_durable).expect("durable").class,
            Class::Durable
        );

        let mut bad = args(&["mix"]);
        bad.extend(args(&base));
        bad.extend(args(&["--class", "invalid"]));
        assert!(matches!(
            run(&bad, &mut Vec::new()),
            Err(BenchError::Usage(_))
        ));
    }

    // ----- helpers -----

    #[test]
    fn key_names_are_fixed_width_decimal_and_distinct() {
        assert_eq!(key_for(0, 4), b"0000");
        assert_eq!(key_for(42, 4), b"0042");
        assert_eq!(key_for(9999, 4), b"9999");
        assert_eq!(key_for(7, 1), b"7");
        assert_eq!(key_for(u64::MAX, 20), b"18446744073709551615");
        assert_eq!(key_for(5, 16).len(), 16);
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(9_999_999), 7);
        assert_eq!(value_for(3, 0), Vec::<u8>::new());
        assert_eq!(value_for(3, 40).len(), 40);
        assert_ne!(value_for(3, 16), value_for(4, 16));
        assert_eq!(value_for(3, 16), value_for(3, 16));
    }

    #[test]
    fn zipf_is_skewed_toward_low_ranks_and_zero_theta_is_uniform() {
        let mut rng = Rng(1);
        let n = 1000u64;
        let draws = 200_000;
        let count = |theta: f64, rng: &mut Rng| {
            let z = Zipf::new(n, theta);
            let mut c = vec![0u64; n as usize];
            for _ in 0..draws {
                c[z.sample(rng) as usize] += 1;
            }
            c
        };
        let skew = count(0.99, &mut rng);
        // Expected share of rank 0 is 1 / H(1000, 0.99), about 13 %.
        let share0 = skew[0] as f64 / draws as f64;
        assert!((0.11..0.15).contains(&share0), "rank 0 share {share0}");
        assert!(skew[0] > skew[1] && skew[1] > skew[9] && skew[9] > skew[99]);
        assert!(skew[0] > 50 * skew[999].max(1));
        let flat = count(0.0, &mut rng);
        let expected = draws as f64 / n as f64;
        assert!(flat
            .iter()
            .all(|&c| (c as f64 - expected).abs() < expected * 0.5));
        // Theta 1 and more are fine too, and a single key is always rank 0.
        let one = Zipf::new(1, 1.5);
        assert!((0..100).all(|_| one.sample(&mut rng) == 0));
    }

    #[test]
    fn the_same_seed_draws_the_same_keys() {
        let z = Zipf::new(10_000, 0.9);
        let draw = |seed| {
            let mut r = Rng(seed);
            (0..50).map(|_| z.sample(&mut r)).collect::<Vec<_>>()
        };
        assert_eq!(draw(5), draw(5));
        assert_ne!(draw(5), draw(6));
    }

    #[test]
    fn command_lines_are_checked() {
        let ok_fill = args(&[
            "fill",
            "--port",
            "7000",
            "--keys",
            "10",
            "--key-size",
            "8",
            "--value-size",
            "16",
        ]);
        let cfg = FillCfg::parse(&ok_fill[1..]).expect("valid");
        assert_eq!(cfg.target.host, "127.0.0.1");
        assert_eq!(
            (cfg.target.port, cfg.keys, cfg.key_size, cfg.value_size),
            (7000, 10, 8, 16)
        );
        assert_eq!(cfg.class, Class::Cache);
        let mut with_host = ok_fill.clone();
        with_host.extend(args(&["--host", "10.1.2.3", "--class", "durable"]));
        let cfg = FillCfg::parse(&with_host[1..]).expect("valid");
        assert_eq!(
            (cfg.target.host.as_str(), cfg.class),
            ("10.1.2.3", Class::Durable)
        );

        // 1000 keys are numbered 0..=999: exactly three digits.
        assert!(check_sizes(1000, 3, 0).is_ok());
        assert!(check_sizes(1001, 3, 0).is_err());
        assert!(check_sizes(1, 1, 8192).is_ok());
        let bad: [&[&str]; 14] = [
            &[],
            &["nope"],
            &["fill"],
            &[
                "fill",
                "--keys",
                "10",
                "--key-size",
                "8",
                "--value-size",
                "16",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--keys",
                "0",
                "--key-size",
                "8",
                "--value-size",
                "16",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--keys",
                "1001",
                "--key-size",
                "3",
                "--value-size",
                "16",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--keys",
                "10",
                "--key-size",
                "256",
                "--value-size",
                "16",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--keys",
                "10",
                "--key-size",
                "8",
                "--value-size",
                "8193",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--keys",
                "10",
                "--key-size",
                "8",
                "--value-size",
                "1",
                "--class",
                "x",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--keys",
                "10",
                "--key-size",
                "8",
                "--value-size",
                "1",
                "--bogus",
                "1",
            ],
            &[
                "fill",
                "--port",
                "0",
                "--keys",
                "10",
                "--key-size",
                "8",
                "--value-size",
                "1",
            ],
            &[
                "fill",
                "--port",
                "7000",
                "--port",
                "7001",
                "--keys",
                "10",
                "--key-size",
                "8",
                "--value-size",
                "1",
            ],
            &["fill", "--port", "7000", "--keys"],
            &[
                "mix",
                "--port",
                "7000",
                "--keys",
                "10",
                "--get-pct",
                "101",
                "--seconds",
                "1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ],
        ];
        for case in bad {
            let r = run(&args(case), &mut Vec::new());
            assert!(matches!(r, Err(BenchError::Usage(_))), "{case:?}: {r:?}");
        }
        let mix_base = [
            "--port",
            "7000",
            "--keys",
            "10",
            "--get-pct",
            "50",
            "--seconds",
            "1",
            "--conns",
            "2",
            "--zipf",
            "0.99",
        ];
        let cfg = MixCfg::parse(&args(&mix_base)).expect("valid");
        assert_eq!(
            (cfg.key_size, cfg.value_size, cfg.get_pct, cfg.conns),
            (16, 16, 50, 2)
        );
        for (flag, value) in [
            ("--seconds", "0"),
            ("--seconds", "nan"),
            ("--conns", "0"),
            ("--zipf", "-1"),
            ("--zipf", "inf"),
            ("--get-pct", "-1"),
            ("--keys", "0"),
        ] {
            let mut a = args(&mix_base);
            let at = a.iter().position(|x| x == flag).expect("flag");
            a[at + 1] = value.to_string();
            assert!(MixCfg::parse(&a).is_err(), "{flag} {value}");
        }
        assert_eq!(BenchError::Usage("x".into()).exit_code(), 2);
        assert_eq!(BenchError::Failed("x".into()).exit_code(), 1);
    }
}

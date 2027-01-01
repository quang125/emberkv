//! Load generator (`docs/architecture.md` section 17, `docs/stages/stage-9.md`
//! T-9.1, `docs/stages/stage-5.md` T-5.6): `fill` loads keys, `stats` prints
//! shard counters, `mix` runs a configurable GET/PUT mix, `ycsb` runs YCSB
//! workloads A, B, C, D, and F, and `trace` replays Twitter cache-trace CSV
//! files. Supports closed-loop and open-loop pacing, mixed durable/cache
//! classes with configurable TTL distributions, optional result files with full
//! `STATS` snapshots, and an in-process embedded mode backed by `emberkv-core`
//! and `emberkv-uring` without TCP.

#![forbid(unsafe_code)]

pub mod embedded;
pub mod fsync_floor;
pub mod hist;
pub mod report;
pub mod trace;
pub mod workload;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::Client;
use emberkv_hash::{Class, KEY_MAX, VAL_MAX};
use emberkv_proto::Status;

use emberkv_proto as _;

use crate::embedded::{EmbeddedCfg, EmbeddedSession, EmbeddedStore, DEFAULT_RAM_GB_PER_SHARD};
use crate::fsync_floor::{
    run_fsync_floor, FloorMode, FsyncFloorCfg, DEFAULT_BLOCK_SIZE, DEFAULT_ITERS,
};
use crate::hist::Histogram;
use crate::report::{collect_tcp_stats, format_hit_rate, RunReport, StatsSnapshot};
use crate::trace::{replay_trace, TraceCfg, DEFAULT_MAX_SECONDS, DEFAULT_SPEED};
use crate::workload::{
    choose_class, digits, key_for, value_for, Mode, Rng, TtlDist, Workload, Zipf, SEED,
};

/// Exit code of a bad command line.
pub const EXIT_USAGE: i32 = 2;
/// Exit code of a run that failed.
pub const EXIT_FAILURE: i32 = 1;

/// How to run the program, printed on a bad command line.
pub const USAGE: &str = "usage:
  emberkv-bench fill --port <base port> [--host <host>] --keys <n> --key-size <bytes> --value-size <bytes> [--class cache|durable]
  emberkv-bench stats --port <base port> [--host <host>]     (prints the STATS text of shard 0)
  emberkv-bench mix  (--port <base port> [--host <host>] | --embedded [--ram-gb <gib>] [--shards <n>] [--max-keys <n>] [--hash-seed <s>] [--ram-only | --dir <path>] [--no-prefill])
                     --keys <n> --get-pct <0..100> --seconds <s> --conns <c> --zipf <theta>
                     [--warmup-seconds <s, default 0>] [--warmup-max-seconds <s, default 20 * warmup-seconds>]
                     [--drive-stat <path>] [--allow-misses]
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>]
                     [--class cache|durable | --durable-pct <0..100>]
                     [--ttl <0|none|s|min..max|t:w,...>]
                     [--mode closed|open] [--rate <ops/s>]
                     [--seed <u64>] [--out <path>]
  emberkv-bench ycsb --workload <a|b|c|d|f>
                     (--port <base port> [--host <host>] | --embedded [--ram-gb <gib>] [--shards <n>] [--max-keys <n>] [--hash-seed <s>] [--ram-only | --dir <path>] [--no-prefill])
                     --keys <n> --seconds <s> --conns <c> [--zipf <theta, default 0.99>]
                     [--warmup-seconds <s, default 0>] [--warmup-max-seconds <s, default 20 * warmup-seconds>]
                     [--drive-stat <path>] [--allow-misses]
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>]
                     [--class cache|durable | --durable-pct <0..100>]
                     [--ttl <0|none|s|min..max|t:w,...>]
                     [--mode closed|open] [--rate <ops/s>]
                     [--seed <u64>] [--out <path>]
  emberkv-bench trace --file <path> --port <base port> [--host <host>]
                      [--speed <factor, default 1.0>] [--max-seconds <s, default 86400; 0=all>]
  emberkv-bench fsync-floor --file <path> [--mode both|fallocate|overwrite, default both]
                            [--iters <n, default 100000>] [--block-size <bytes, default 4096>]
                            [--allow-buffered] [--keep-file] [--out <path>]";

/// Default host.
const DEFAULT_HOST: &str = "127.0.0.1";
/// Default key and value size of `mix` and `ycsb`, matching `fill` in `bench.sh`.
const DEFAULT_KEY_SIZE: usize = 16;
const DEFAULT_VALUE_SIZE: usize = 16;
/// Requests of one `fill` batch. Below the 1 024 unanswered requests a
/// connection allows (`docs/protocol.md` section 5), so client and server
/// never wait for each other.
const FILL_BATCH: usize = 512;

/// Flags shared by `mix` and `ycsb` (value flags).
const RUN_VALUE_FLAGS: &[&str] = &[
    "host",
    "port",
    "keys",
    "warmup-seconds",
    "warmup-max-seconds",
    "drive-stat",
    "seconds",
    "conns",
    "zipf",
    "key-size",
    "value-size",
    "class",
    "durable-pct",
    "ttl",
    "mode",
    "rate",
    "seed",
    "out",
    "ram-gb",
    "shards",
    "max-keys",
    "hash-seed",
    "dir",
];

/// Seed salt XORed with `spec.seed` during the optional in-process warm-up
/// phase so warm-up draws from the same distribution without replaying the
/// exact sequence of the measured window.
const WARMUP_SEED_SALT: u64 = 0x5741_524D_5550_5345;
/// Consecutive warm-up windows required to declare steady state (T-9.2 item 3).
const WARMUP_STABLE_WINDOWS: usize = 3;
/// Maximum allowed relative spread `((max - min) / mean) * 100` across the
/// consecutive warm-up windows (T-9.2 item 3).
const WARMUP_STABLE_SPREAD_PCT: f64 = 5.0;
/// Default multiplier from `--warmup-seconds` to `--warmup-max-seconds`.
const WARMUP_DEFAULT_MAX_MULTIPLIER: f64 = 20.0;
/// Linux `/sys/block/<dev>/stat` sector unit in bytes.
const SECTOR_BYTES: u64 = 512;

/// Boolean flags shared by `mix` and `ycsb`.
const RUN_BOOL_FLAGS: &[&str] = &["embedded", "ram-only", "no-prefill", "allow-misses"];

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
            let flags = Flags::parse(rest, &["host", "port"], &[])?;
            let text = match Target::from(&flags)?.connect()?.stats(0) {
                Ok(t) => t,
                Err(e) => return failed(format!("STATS: {e}")),
            };
            out.write_all(text.as_bytes())
                .or_else(|e| failed(format!("cannot write the result: {e}")))
        }
        "mix" => {
            let spec = RunSpec::parse_mix(rest)?;
            let r = execute_run(&spec)?;
            write_run_output(&spec, &r, out)
        }
        "ycsb" => {
            let spec = RunSpec::parse_ycsb(rest)?;
            let r = execute_run(&spec)?;
            write_run_output(&spec, &r, out)
        }
        "trace" => {
            let cfg = parse_trace_cfg(rest)?;
            let s = replay_trace(&cfg)?;
            write_lines(
                out,
                &[
                    ("total", s.total.to_string()),
                    ("sent", s.sent.to_string()),
                    ("skipped", s.skipped.to_string()),
                    ("skipped_pct", format!("{:.2}", s.skipped_pct())),
                    ("err_full", s.err_full.to_string()),
                ],
            )?;
            if s.sent == 0 {
                return failed(format!(
                    "trace replay sent 0 operations (total={}, skipped={})",
                    s.total, s.skipped
                ));
            }
            if s.err_full > 0 {
                return failed(format!(
                    "trace replay had {} ErrFull response(s) out of {} sent",
                    s.err_full, s.sent
                ));
            }
            Ok(())
        }
        "fsync-floor" => {
            let cfg = parse_fsync_floor_cfg(rest)?;
            let r = run_fsync_floor(&cfg)?;
            write_lines(out, &r.lines())
        }
        other => usage(format!("unknown command `{other}`")),
    }
}

fn write_run_output(spec: &RunSpec, r: &MixResult, out: &mut dyn Write) -> Result<(), BenchError> {
    if let Some(path) = &spec.out_path {
        let report = RunReport {
            params: spec.params(),
            ops: r.ops,
            requests: r.requests,
            elapsed_s: r.elapsed_s,
            ops_per_s: r.ops_per_s,
            p50_us: r.p50_us,
            p99_us: r.p99_us,
            p999_us: r.p999_us,
            hit_cache: r.hit_cache,
            miss_cache: r.miss_cache,
            hit_durable: r.hit_durable,
            miss_durable: r.miss_durable,
            warmup_windows: r.warmup_windows.clone(),
            warmup_elapsed_s: r.warmup_elapsed_s,
            warmup_stable_spread_pct: r.warmup_stable_spread_pct,
            warmup_ssd_bytes_written: r.warmup_ssd_bytes_written,
            measure_ssd_bytes_written: r.measure_ssd_bytes_written,
            warmup_device_bytes_written: r.warmup_device_bytes_written,
            measure_device_bytes_written: r.measure_device_bytes_written,
            shutdown_device_bytes_written: r.shutdown_device_bytes_written,
            stats_before: r.stats_before.clone(),
            stats_after: r.stats_after.clone(),
        };
        if let Err(e) = report.write_to(path) {
            return failed(e);
        }
    }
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

/// `--name value` pairs and boolean `--flag` switches of one command, checked
/// against the allowed names.
struct Flags {
    values: BTreeMap<String, String>,
    bools: BTreeMap<String, bool>,
}

impl Flags {
    fn parse(
        args: &[String],
        allowed_values: &[&str],
        allowed_bools: &[&str],
    ) -> Result<Flags, BenchError> {
        let mut values = BTreeMap::new();
        let mut bools = BTreeMap::new();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let Some(name) = flag.strip_prefix("--") else {
                return usage(format!("unexpected argument `{flag}`"));
            };
            if allowed_bools.contains(&name) {
                if bools.insert(name.to_string(), true).is_some() {
                    return usage(format!("{flag} given twice"));
                }
                continue;
            }
            if !allowed_values.contains(&name) {
                return usage(format!("unknown flag `{flag}`"));
            }
            let Some(value) = it.next() else {
                return usage(format!("{flag} needs a value"));
            };
            if values.insert(name.to_string(), value.clone()).is_some() {
                return usage(format!("{flag} given twice"));
            }
        }
        Ok(Flags { values, bools })
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    fn flag(&self, name: &str) -> bool {
        self.bools.get(name).copied().unwrap_or(false)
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

/// Where a TCP server is.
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

/// Where `mix` and `ycsb` send requests.
#[derive(Debug, Clone, PartialEq)]
enum TargetCfg {
    Tcp(Target),
    Embedded(EmbeddedCfg),
}

impl TargetCfg {
    fn from_flags(flags: &Flags, keys: u64, durable_pct: u8) -> Result<TargetCfg, BenchError> {
        if !flags.flag("embedded") {
            for f in ["ram-gb", "shards", "max-keys", "hash-seed", "dir"] {
                if flags.text(f).is_some() {
                    return usage(format!("--{f} requires --embedded"));
                }
            }
            for f in ["ram-only", "no-prefill"] {
                if flags.flag(f) {
                    return usage(format!("--{f} requires --embedded"));
                }
            }
            return Ok(TargetCfg::Tcp(Target::from(flags)?));
        }

        if flags.text("host").is_some() || flags.text("port").is_some() {
            return usage("--embedded cannot be used with --host or --port");
        }
        let dir = flags.text("dir").map(PathBuf::from);
        if flags.flag("ram-only") && dir.is_some() {
            return usage("--ram-only cannot be used with --dir");
        }
        if dir.is_some() {
            for f in ["shards", "max-keys", "hash-seed"] {
                if flags.text(f).is_some() {
                    return usage(format!(
                        "--{f} cannot be used with --dir: the store keeps it in its superblock"
                    ));
                }
            }
        }
        let shards: u16 = flags.optional("shards")?.unwrap_or(1);
        if shards == 0 {
            return usage("--shards must be at least 1");
        }
        let ram_gb: f64 = flags
            .optional("ram-gb")?
            .unwrap_or(DEFAULT_RAM_GB_PER_SHARD * f64::from(shards));
        if !(ram_gb.is_finite() && ram_gb > 0.0) {
            return usage("--ram-gb must be a positive number");
        }
        let max_keys: u64 = if dir.is_some() {
            0
        } else {
            let mk = flags.optional("max-keys")?.unwrap_or(keys);
            if mk == 0 {
                return usage("--max-keys must be at least 1");
            }
            mk
        };
        let hash_seed: u64 = flags.optional("hash-seed")?.unwrap_or(0);
        if dir.is_none() && durable_pct > 0 {
            return usage(
                "embedded --ram-only supports only the cache class; durable requires --dir",
            );
        }
        Ok(TargetCfg::Embedded(EmbeddedCfg {
            ram_gb,
            shards,
            max_keys,
            hash_seed,
            prefill: !flags.flag("no-prefill"),
            dir,
        }))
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

fn class_of(flags: &Flags) -> Result<Class, BenchError> {
    match flags.text("class").unwrap_or("cache") {
        "cache" => Ok(Class::Cache),
        "durable" => Ok(Class::Durable),
        other => usage(format!("--class: `{other}` is neither cache nor durable")),
    }
}

fn durable_pct_of(flags: &Flags) -> Result<u8, BenchError> {
    let has_class = flags.text("class").is_some();
    let has_pct = flags.text("durable-pct").is_some();
    if has_class && has_pct {
        return usage("--class and --durable-pct cannot be used together");
    }
    if let Some(pct) = flags.optional::<u8>("durable-pct")? {
        if pct > 100 {
            return usage("--durable-pct must be 0..=100");
        }
        Ok(pct)
    } else {
        Ok(match class_of(flags)? {
            Class::Cache => 0,
            Class::Durable => 100,
        })
    }
}

fn mode_of(flags: &Flags) -> Result<Mode, BenchError> {
    let rate: Option<f64> = flags.optional("rate")?;
    let mode_text = flags.text("mode");
    match (mode_text, rate) {
        (Some("closed"), Some(_)) => usage("--mode closed cannot be used with --rate"),
        (Some("closed"), None) | (None, None) => Ok(Mode::Closed),
        (Some("open") | None, Some(r)) => {
            if !(r.is_finite() && (1e-6..=1e9).contains(&r)) {
                return usage("--rate must be between 1e-6 and 1e9");
            }
            Ok(Mode::Open { rate: r })
        }
        (Some("open"), None) => usage("--mode open requires --rate"),
        (Some(other), _) => usage(format!("--mode: `{other}` is neither closed nor open")),
    }
}

fn parse_trace_cfg(args: &[String]) -> Result<TraceCfg, BenchError> {
    let flags = Flags::parse(args, &["host", "port", "file", "speed", "max-seconds"], &[])?;
    let target = Target::from(&flags)?;
    let file_text = flags
        .text("file")
        .ok_or_else(|| BenchError::Usage("missing --file".into()))?;
    if file_text.is_empty() {
        return usage("--file must not be empty");
    }
    let speed: f64 = flags.optional("speed")?.unwrap_or(DEFAULT_SPEED);
    if !(speed.is_finite() && speed > 0.0) {
        return usage("--speed must be a finite positive number");
    }
    let max_seconds: u64 = flags
        .optional("max-seconds")?
        .unwrap_or(DEFAULT_MAX_SECONDS);
    Ok(TraceCfg {
        host: target.host,
        port: target.port,
        file: PathBuf::from(file_text),
        speed,
        max_seconds,
    })
}

fn parse_fsync_floor_cfg(args: &[String]) -> Result<FsyncFloorCfg, BenchError> {
    let flags = Flags::parse(
        args,
        &["file", "mode", "iters", "block-size", "out"],
        &["allow-buffered", "keep-file"],
    )?;
    let file_text = flags
        .text("file")
        .ok_or_else(|| BenchError::Usage("missing --file".into()))?;
    if file_text.is_empty() {
        return usage("--file must not be empty");
    }
    let mode = match flags.text("mode") {
        Some(m) => FloorMode::parse(m).map_err(BenchError::Usage)?,
        None => FloorMode::Both,
    };
    let iters: u64 = flags.optional("iters")?.unwrap_or(DEFAULT_ITERS);
    let block_size: usize = flags.optional("block-size")?.unwrap_or(DEFAULT_BLOCK_SIZE);
    let cfg = FsyncFloorCfg {
        file: PathBuf::from(file_text),
        mode,
        iters,
        block_size,
        allow_buffered: flags.flag("allow-buffered"),
        keep_file: flags.flag("keep-file"),
        out_path: flags.text("out").map(PathBuf::from),
    };
    crate::fsync_floor::validate_cfg(&cfg)?;
    Ok(cfg)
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
            &[],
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
// mix and ycsb
// ---------------------------------------------------------------------------

/// Configuration shared by `mix` and `ycsb`.
#[derive(Debug, Clone, PartialEq)]
struct RunSpec {
    command: &'static str,
    workload: Option<Workload>,
    target: TargetCfg,
    keys: u64,
    get_pct: u8,
    durable_pct: u8,
    ttl: TtlDist,
    warmup_seconds: f64,
    warmup_max_seconds: f64,
    drive_stat: Option<PathBuf>,
    allow_misses: bool,
    seconds: f64,
    conns: usize,
    mode: Mode,
    zipf: f64,
    key_size: usize,
    value_size: usize,
    seed: u64,
    out_path: Option<PathBuf>,
}

impl RunSpec {
    fn parse_mix(args: &[String]) -> Result<RunSpec, BenchError> {
        let mut allowed = RUN_VALUE_FLAGS.to_vec();
        allowed.push("get-pct");
        let flags = Flags::parse(args, &allowed, RUN_BOOL_FLAGS)?;
        let get_pct: u8 = flags.require("get-pct")?;
        if get_pct > 100 {
            return usage("--get-pct must be 0..=100");
        }
        let zipf: f64 = flags.require("zipf")?;
        Self::finish("mix", None, get_pct, zipf, &flags)
    }

    fn parse_ycsb(args: &[String]) -> Result<RunSpec, BenchError> {
        let mut allowed = RUN_VALUE_FLAGS.to_vec();
        allowed.push("workload");
        let flags = Flags::parse(args, &allowed, RUN_BOOL_FLAGS)?;
        let wl_text = flags
            .text("workload")
            .ok_or_else(|| BenchError::Usage("missing --workload".into()))?;
        let workload = Workload::parse(wl_text).map_err(BenchError::Usage)?;
        let zipf: f64 = flags.optional("zipf")?.unwrap_or(Workload::DEFAULT_ZIPF);
        Self::finish("ycsb", Some(workload), workload.get_pct(), zipf, &flags)
    }

    fn finish(
        command: &'static str,
        workload: Option<Workload>,
        get_pct: u8,
        zipf: f64,
        flags: &Flags,
    ) -> Result<RunSpec, BenchError> {
        let keys: u64 = flags.require("keys")?;
        let key_size: usize = flags.optional("key-size")?.unwrap_or(DEFAULT_KEY_SIZE);
        let value_size: usize = flags.optional("value-size")?.unwrap_or(DEFAULT_VALUE_SIZE);
        check_sizes(keys, key_size, value_size)?;
        let warmup_seconds: f64 = flags.optional("warmup-seconds")?.unwrap_or(0.0);
        if !(warmup_seconds.is_finite() && (0.0..=1e6).contains(&warmup_seconds)) {
            return usage("--warmup-seconds must be 0 or a positive number");
        }
        let warmup_max_seconds: f64 = match flags.optional::<f64>("warmup-max-seconds")? {
            Some(v) => {
                if warmup_seconds == 0.0 {
                    return usage("--warmup-max-seconds requires --warmup-seconds > 0");
                }
                if !(v.is_finite() && v > 0.0 && v <= 1e6) {
                    return usage("--warmup-max-seconds must be a positive number");
                }
                if v < warmup_seconds {
                    return usage("--warmup-max-seconds must be at least --warmup-seconds");
                }
                v
            }
            None => {
                if warmup_seconds > 0.0 {
                    (warmup_seconds * WARMUP_DEFAULT_MAX_MULTIPLIER).min(1e6)
                } else {
                    0.0
                }
            }
        };
        let drive_stat = match flags.text("drive-stat") {
            Some("") => return usage("--drive-stat must not be empty"),
            Some(p) => Some(PathBuf::from(p)),
            None => None,
        };
        let allow_misses = flags.flag("allow-misses");
        let seconds: f64 = flags.require("seconds")?;
        if !(seconds.is_finite() && seconds > 0.0 && seconds <= 1e6) {
            return usage("--seconds must be a positive number");
        }
        let conns: usize = flags.require("conns")?;
        if conns == 0 || conns > 4096 {
            return usage("--conns must be 1..=4096");
        }
        if !(zipf.is_finite() && zipf >= 0.0) {
            return usage("--zipf must be 0 or more");
        }
        let durable_pct = durable_pct_of(flags)?;
        let ttl = match flags.text("ttl") {
            Some(t) => TtlDist::parse(t).map_err(BenchError::Usage)?,
            None => TtlDist::None,
        };
        let mode = mode_of(flags)?;
        let seed: u64 = flags.optional("seed")?.unwrap_or(SEED);
        let out_path = flags.text("out").map(PathBuf::from);
        let target = TargetCfg::from_flags(flags, keys, durable_pct)?;
        Ok(RunSpec {
            command,
            workload,
            target,
            keys,
            get_pct,
            durable_pct,
            ttl,
            warmup_seconds,
            warmup_max_seconds,
            drive_stat,
            allow_misses,
            seconds,
            conns,
            mode,
            zipf,
            key_size,
            value_size,
            seed,
            out_path,
        })
    }

    fn params(&self) -> Vec<(String, String)> {
        let mut p = vec![("command".into(), self.command.into())];
        if let Some(w) = self.workload {
            p.push(("workload".into(), w.name().into()));
        }
        match &self.target {
            TargetCfg::Tcp(t) => {
                p.push(("transport".into(), "tcp".into()));
                p.push(("host".into(), t.host.clone()));
                p.push(("port".into(), t.port.to_string()));
            }
            TargetCfg::Embedded(e) => {
                p.push(("transport".into(), "embedded".into()));
                if let Some(dir) = &e.dir {
                    p.push(("dir".into(), dir.display().to_string()));
                }
                p.push(("shards".into(), e.shards.to_string()));
                p.push(("ram_gb".into(), format!("{}", e.ram_gb)));
                if e.dir.is_none() {
                    p.push(("max_keys".into(), e.max_keys.to_string()));
                    p.push(("hash_seed".into(), e.hash_seed.to_string()));
                }
                p.push(("prefill".into(), e.prefill.to_string()));
            }
        }
        p.push(("keys".into(), self.keys.to_string()));
        p.push(("get_pct".into(), self.get_pct.to_string()));
        p.push(("durable_pct".into(), self.durable_pct.to_string()));
        p.push(("ttl".into(), self.ttl.to_string()));
        p.push(("warmup_seconds".into(), format!("{}", self.warmup_seconds)));
        if self.warmup_seconds > 0.0 {
            p.push((
                "warmup_max_seconds".into(),
                format!("{}", self.warmup_max_seconds),
            ));
        }
        if let Some(ds) = &self.drive_stat {
            p.push(("drive_stat".into(), ds.display().to_string()));
        }
        p.push(("allow_misses".into(), self.allow_misses.to_string()));
        p.push(("seconds".into(), format!("{}", self.seconds)));
        p.push(("conns".into(), self.conns.to_string()));
        p.push(("mode".into(), self.mode.name().into()));
        if let Mode::Open { rate } = self.mode {
            p.push(("rate".into(), format!("{rate}")));
        }
        p.push(("zipf".into(), format!("{}", self.zipf)));
        p.push(("key_size".into(), self.key_size.to_string()));
        p.push(("value_size".into(), self.value_size.to_string()));
        p.push(("seed".into(), self.seed.to_string()));
        p
    }
}

/// Connection handle for either TCP or embedded mode.
enum Session {
    Tcp(Client),
    Embedded(EmbeddedSession),
}

impl Session {
    fn get(&mut self, class: Class, key: &[u8]) -> Result<Result<Option<Vec<u8>>, Status>, String> {
        match self {
            Session::Tcp(c) => c.get(class, key).map_err(|e| e.to_string()),
            Session::Embedded(s) => s.get(class, key),
        }
    }

    fn put(
        &mut self,
        class: Class,
        key: &[u8],
        value: &[u8],
        ttl_s: u32,
    ) -> Result<Result<(), Status>, String> {
        match self {
            Session::Tcp(c) => c.put(class, key, value, ttl_s).map_err(|e| e.to_string()),
            Session::Embedded(s) => s.put(class, key, value, ttl_s),
        }
    }
}

/// What one worker saw. Kept extensible for per-shard metrics (T-8.5).
struct WorkerResult {
    hist: Histogram,
    ops: u64,
    requests: u64,
    hit_cache: u64,
    miss_cache: u64,
    hit_durable: u64,
    miss_durable: u64,
    elapsed: Duration,
    errors: Vec<String>,
}

/// Throughput, latency percentiles, hit/miss counts, and `STATS` snapshots of a run.
#[derive(Debug, Clone)]
struct MixResult {
    ops: u64,
    requests: u64,
    elapsed_s: f64,
    ops_per_s: f64,
    p50_us: f64,
    p99_us: f64,
    p999_us: f64,
    hit_cache: u64,
    miss_cache: u64,
    hit_durable: u64,
    miss_durable: u64,
    warmup_windows: Vec<f64>,
    warmup_elapsed_s: f64,
    warmup_stable_spread_pct: Option<f64>,
    warmup_ssd_bytes_written: Option<u64>,
    measure_ssd_bytes_written: Option<u64>,
    warmup_device_bytes_written: Option<u64>,
    measure_device_bytes_written: Option<u64>,
    shutdown_device_bytes_written: Option<u64>,
    stats_before: StatsSnapshot,
    stats_after: StatsSnapshot,
}

fn prefill_classes(durable_pct: u8) -> Vec<Class> {
    let mut classes = Vec::with_capacity(2);
    if durable_pct < 100 {
        classes.push(Class::Cache);
    }
    if durable_pct > 0 {
        classes.push(Class::Durable);
    }
    classes
}

fn prefill_store(store: &EmbeddedStore, spec: &RunSpec) -> Result<(), BenchError> {
    for class in prefill_classes(spec.durable_pct) {
        let mut next = 0u64;
        while next < spec.keys {
            let end = spec.keys.min(next + FILL_BATCH as u64);
            let mut ops = Vec::with_capacity((end - next) as usize);
            for i in next..end {
                let key = key_for(i, spec.key_size);
                let value = value_for(i, spec.value_size);
                ops.push((
                    class,
                    key.clone(),
                    emberkv_core::api::Op::Put {
                        class,
                        key,
                        value,
                        ttl_s: 0,
                    },
                ));
            }
            let replies = store.call_batch(ops).map_err(BenchError::Failed)?;
            for (i, resp) in (next..end).zip(replies) {
                if resp != emberkv_core::api::Response::Ok {
                    return failed(format!(
                        "embedded prefill of {class:?} key {i} answered {resp:?}"
                    ));
                }
            }
            next = end;
        }
    }
    Ok(())
}

fn sum_stat_opt(stats: &StatsSnapshot, name: &str) -> Option<u64> {
    let prefix = format!("{name}=");
    let mut found = false;
    let mut total = 0u64;
    for (_, text) in stats {
        if let Some(v) = text
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .and_then(|v| v.parse::<u64>().ok())
        {
            found = true;
            total = total.saturating_add(v);
        }
    }
    found.then_some(total)
}

fn total_ssd_bytes_written(stats: &StatsSnapshot) -> Option<u64> {
    let mut found = false;
    let mut total = 0u64;
    for name in ["ssd_bytes_d0", "ssd_bytes_c", "ssd_bytes_ckpt"] {
        if let Some(v) = sum_stat_opt(stats, name) {
            found = true;
            total = total.saturating_add(v);
        }
    }
    found.then_some(total)
}

fn ssd_bytes_delta(before: &StatsSnapshot, after: &StatsSnapshot) -> Option<u64> {
    let b = total_ssd_bytes_written(before)?;
    let a = total_ssd_bytes_written(after)?;
    a.checked_sub(b)
}

fn read_drive_sectors(path: &Path) -> Result<u64, BenchError> {
    let text = fs::read_to_string(path)
        .map_err(|e| BenchError::Failed(format!("cannot read {}: {e}", path.display())))?;
    let field = text.split_whitespace().nth(6).ok_or_else(|| {
        BenchError::Failed(format!(
            "invalid drive stat {}: expected at least 7 fields",
            path.display()
        ))
    })?;
    field.parse::<u64>().map_err(|_| {
        BenchError::Failed(format!(
            "invalid sector counter `{field}` in {}",
            path.display()
        ))
    })
}

fn sector_delta_bytes(before: u64, after: u64) -> Result<u64, BenchError> {
    if after < before {
        return failed(format!(
            "drive sector counter decreased ({before} -> {after})"
        ));
    }
    (after - before)
        .checked_mul(SECTOR_BYTES)
        .ok_or_else(|| BenchError::Failed("drive bytes written overflow".into()))
}

fn window_spread_pct(window: &[f64]) -> Option<f64> {
    if window.len() != WARMUP_STABLE_WINDOWS {
        return None;
    }
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut sum = 0.0;
    for &v in window {
        if !(v.is_finite() && v > 0.0) {
            return None;
        }
        min = min.min(v);
        max = max.max(v);
        sum += v;
    }
    let mean = sum / window.len() as f64;
    if !(mean.is_finite() && mean > 0.0) {
        return None;
    }
    Some((max - min) * 100.0 / mean)
}

fn is_stable_window(window: &[f64]) -> bool {
    window_spread_pct(window).is_some_and(|sp| sp <= stable_spread_pct() + 1e-12)
}

#[cfg(not(test))]
fn stable_spread_pct() -> f64 {
    WARMUP_STABLE_SPREAD_PCT
}

#[cfg(test)]
thread_local! {
    /// The spread a test accepts in the runs it starts on its own thread. A
    /// busy machine cannot hold 5% over windows of a tenth of a second.
    static TEST_SPREAD_PCT: std::cell::Cell<f64> =
        const { std::cell::Cell::new(WARMUP_STABLE_SPREAD_PCT) };
}

#[cfg(test)]
fn stable_spread_pct() -> f64 {
    TEST_SPREAD_PCT.with(std::cell::Cell::get)
}

fn check_read_only_misses(
    hit_cache: u64,
    miss_cache: u64,
    hit_durable: u64,
    miss_durable: u64,
) -> Result<(), BenchError> {
    let hr_cache = format_hit_rate(hit_cache, miss_cache);
    let hr_durable = format_hit_rate(hit_durable, miss_durable);
    if miss_durable > 0 {
        return failed(format!(
            "read-only run had {miss_durable}/{} durable GET miss(es) \
             (hit_rate_durable={hr_durable}, hit_rate_cache={hr_cache}; \
             pass --allow-misses to permit misses)",
            hit_durable + miss_durable
        ));
    }
    if miss_cache > 0 {
        return failed(format!(
            "read-only run had {miss_cache}/{} cache GET miss(es) \
             (hit_rate_cache={hr_cache}, hit_rate_durable={hr_durable}; \
             pass --allow-misses to permit misses)",
            hit_cache + miss_cache
        ));
    }
    Ok(())
}

/// `(p50, p99, p99.9)` of the latency histogram, in microseconds.
fn latency_percentiles_us(hist: &Histogram) -> (f64, f64, f64) {
    let us = |p: f64| hist.percentile(p) as f64 / 1000.0;
    (us(50.0), us(99.0), us(99.9))
}

fn execute_run(spec: &RunSpec) -> Result<MixResult, BenchError> {
    execute_run_with(spec, &|_| Ok(()))
}

/// `execute_run` with a hook that sees the embedded store right after the
/// prefill (tests use it to damage the prefilled data).
fn execute_run_with(
    spec: &RunSpec,
    after_prefill: &dyn Fn(&EmbeddedStore) -> Result<(), BenchError>,
) -> Result<MixResult, BenchError> {
    if let Some(ds) = &spec.drive_stat {
        read_drive_sectors(ds)?;
    }

    let want_stats = spec.out_path.is_some();
    let (mut sessions, mut embedded_store, mut stats_client) = match &spec.target {
        TargetCfg::Tcp(target) => {
            let mut sessions = Vec::with_capacity(spec.conns);
            for _ in 0..spec.conns {
                sessions.push(Session::Tcp(target.connect()?));
            }
            let stats_client = if want_stats {
                Some(target.connect()?)
            } else {
                None
            };
            (sessions, None, stats_client)
        }
        TargetCfg::Embedded(ecfg) => {
            let mut store = EmbeddedStore::open(ecfg, spec.conns).map_err(BenchError::Failed)?;
            if ecfg.prefill {
                prefill_store(&store, spec)?;
                after_prefill(&store)?;
            }
            let sessions = (0..spec.conns)
                .map(|i| Session::Embedded(store.take_session(i)))
                .collect();
            (sessions, Some(store), None)
        }
    };

    let capture_stats = |sc: &mut Option<Client>,
                         es: &Option<EmbeddedStore>|
     -> Result<StatsSnapshot, BenchError> {
        match (sc, es) {
            (Some(c), _) => collect_tcp_stats(c).map_err(BenchError::Failed),
            (None, Some(store)) => store.stats_all().map_err(BenchError::Failed),
            _ => Ok(Vec::new()),
        }
    };

    let zipf = Zipf::new(spec.keys, spec.zipf);
    let next_key = AtomicU64::new(spec.keys);

    let mut warmup_windows = Vec::new();
    let mut warmup_elapsed_s = 0.0;
    let mut warmup_stable_spread_pct = None;
    let mut stats_before_warmup = Vec::new();
    let mut sectors_before_warmup = None;

    if spec.warmup_seconds > 0.0 {
        if want_stats {
            stats_before_warmup = capture_stats(&mut stats_client, &embedded_store)?;
        }
        if let Some(ds) = &spec.drive_stat {
            sectors_before_warmup = Some(read_drive_sectors(ds)?);
        }

        let warmup_start = Instant::now();
        let window_dur = Duration::from_secs_f64(spec.warmup_seconds);
        let max_dur = Duration::from_secs_f64(spec.warmup_max_seconds);
        let max_windows = ((spec.warmup_max_seconds / spec.warmup_seconds) + 1e-9)
            .floor()
            .max(1.0) as usize;
        let mut stabilized = false;

        for w_idx in 0u64.. {
            let w_seed = spec.seed ^ WARMUP_SEED_SALT ^ w_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let w_results = run_phase(spec, &mut sessions, w_seed, &zipf, &next_key, window_dur);

            let mut w_errors = Vec::new();
            let mut w_ops = 0u64;
            let mut w_elapsed = Duration::ZERO;
            let mut w_hit_cache = 0u64;
            let mut w_miss_cache = 0u64;
            let mut w_hit_durable = 0u64;
            let mut w_miss_durable = 0u64;
            for r in w_results {
                w_ops += r.ops;
                w_elapsed = w_elapsed.max(r.elapsed);
                w_hit_cache += r.hit_cache;
                w_miss_cache += r.miss_cache;
                w_hit_durable += r.hit_durable;
                w_miss_durable += r.miss_durable;
                w_errors.extend(r.errors);
            }
            if !w_errors.is_empty() {
                if let Some(store) = embedded_store.as_mut() {
                    let _ = store.shutdown();
                }
                let shown: Vec<&str> = w_errors.iter().take(5).map(String::as_str).collect();
                return failed(format!(
                    "{} error(s) during warm-up, first: {}",
                    w_errors.len(),
                    shown.join("; ")
                ));
            }
            if spec.get_pct == 100 && !spec.allow_misses {
                if let Err(e) =
                    check_read_only_misses(w_hit_cache, w_miss_cache, w_hit_durable, w_miss_durable)
                {
                    if let Some(store) = embedded_store.as_mut() {
                        let _ = store.shutdown();
                    }
                    return Err(e);
                }
            }

            let w_elapsed_s = match spec.mode {
                Mode::Open { .. } => w_elapsed.as_secs_f64().max(spec.warmup_seconds),
                Mode::Closed => w_elapsed.as_secs_f64(),
            };
            let w_ops_per_s = if w_elapsed_s > 0.0 {
                w_ops as f64 / w_elapsed_s
            } else {
                0.0
            };
            warmup_windows.push(w_ops_per_s);

            if warmup_windows.len() >= WARMUP_STABLE_WINDOWS {
                let tail = &warmup_windows[warmup_windows.len() - WARMUP_STABLE_WINDOWS..];
                if is_stable_window(tail) {
                    warmup_stable_spread_pct = window_spread_pct(tail);
                    stabilized = true;
                    break;
                }
            }
            if warmup_windows.len() >= max_windows || warmup_start.elapsed() >= max_dur {
                break;
            }
        }
        warmup_elapsed_s = warmup_start.elapsed().as_secs_f64();

        if !stabilized {
            if let Some(store) = embedded_store.as_mut() {
                let _ = store.shutdown();
            }
            let fmt_win: Vec<String> = warmup_windows.iter().map(|v| format!("{v:.1}")).collect();
            return failed(format!(
                "in-process warm-up did not stabilize over {} consecutive windows within {:.0}% spread in {:.2}s (max {:.2}s, windows=[{}])",
                WARMUP_STABLE_WINDOWS,
                WARMUP_STABLE_SPREAD_PCT,
                warmup_elapsed_s,
                spec.warmup_max_seconds,
                fmt_win.join(", ")
            ));
        }
    }

    let stats_before = if want_stats {
        capture_stats(&mut stats_client, &embedded_store)?
    } else {
        Vec::new()
    };
    let sectors_before_measure = match &spec.drive_stat {
        Some(ds) => Some(read_drive_sectors(ds)?),
        None => None,
    };
    let warmup_device_bytes_written = match (sectors_before_warmup, sectors_before_measure) {
        (Some(b), Some(a)) => Some(sector_delta_bytes(b, a)?),
        _ => None,
    };
    let warmup_ssd_bytes_written = if spec.warmup_seconds > 0.0 && want_stats {
        ssd_bytes_delta(&stats_before_warmup, &stats_before)
    } else {
        None
    };

    let duration = Duration::from_secs_f64(spec.seconds);
    let results = run_phase(spec, &mut sessions, spec.seed, &zipf, &next_key, duration);

    let mut hist = Histogram::new();
    let mut errors = Vec::new();
    let mut elapsed = Duration::ZERO;
    let mut ops = 0u64;
    let mut requests = 0u64;
    let mut hit_cache = 0u64;
    let mut miss_cache = 0u64;
    let mut hit_durable = 0u64;
    let mut miss_durable = 0u64;
    for r in &results {
        hist.merge(&r.hist);
        ops += r.ops;
        requests += r.requests;
        hit_cache += r.hit_cache;
        miss_cache += r.miss_cache;
        hit_durable += r.hit_durable;
        miss_durable += r.miss_durable;
        errors.extend(r.errors.iter().cloned());
        elapsed = elapsed.max(r.elapsed);
    }

    let stats_after = if want_stats {
        capture_stats(&mut stats_client, &embedded_store)?
    } else {
        Vec::new()
    };
    let sectors_after_measure = match &spec.drive_stat {
        Some(ds) => Some(read_drive_sectors(ds)?),
        None => None,
    };
    let measure_device_bytes_written = match (sectors_before_measure, sectors_after_measure) {
        (Some(b), Some(a)) => Some(sector_delta_bytes(b, a)?),
        _ => None,
    };
    let measure_ssd_bytes_written = if want_stats {
        ssd_bytes_delta(&stats_before, &stats_after)
    } else {
        None
    };

    let had_embedded = embedded_store.is_some();
    if let Some(store) = embedded_store.as_mut() {
        store.shutdown().map_err(BenchError::Failed)?;
    }
    let shutdown_device_bytes_written =
        match (had_embedded, &spec.drive_stat, sectors_after_measure) {
            (true, Some(ds), Some(b)) => Some(sector_delta_bytes(b, read_drive_sectors(ds)?)?),
            _ => None,
        };

    if !errors.is_empty() {
        let shown: Vec<&str> = errors.iter().take(5).map(String::as_str).collect();
        return failed(format!(
            "{} error(s) during the run, first: {}",
            errors.len(),
            shown.join("; ")
        ));
    }
    if spec.get_pct == 100 && !spec.allow_misses {
        check_read_only_misses(hit_cache, miss_cache, hit_durable, miss_durable)?;
    }
    let elapsed_s = match spec.mode {
        Mode::Open { .. } => elapsed.as_secs_f64().max(spec.seconds),
        Mode::Closed => elapsed.as_secs_f64(),
    };
    let (p50_us, p99_us, p999_us) = latency_percentiles_us(&hist);
    Ok(MixResult {
        ops,
        requests,
        elapsed_s,
        ops_per_s: if elapsed_s > 0.0 {
            ops as f64 / elapsed_s
        } else {
            0.0
        },
        p50_us,
        p99_us,
        p999_us,
        hit_cache,
        miss_cache,
        hit_durable,
        miss_durable,
        warmup_windows,
        warmup_elapsed_s,
        warmup_stable_spread_pct,
        warmup_ssd_bytes_written,
        measure_ssd_bytes_written,
        warmup_device_bytes_written,
        measure_device_bytes_written,
        shutdown_device_bytes_written,
        stats_before,
        stats_after,
    })
}

fn do_get(
    session: &mut Session,
    class: Class,
    key_id: u64,
    key: &[u8],
    value_size: usize,
) -> Result<bool, String> {
    match session.get(class, key) {
        Ok(Ok(Some(v))) if v != value_for(key_id, value_size) => {
            Err(format!("GET of key {key_id} returned a wrong value"))
        }
        Ok(Ok(Some(_))) => Ok(true),
        Ok(Ok(None)) => Ok(false),
        Ok(Err(status)) => Err(format!("GET of key {key_id} answered {status:?}")),
        Err(e) => Err(format!("GET of key {key_id}: {e}")),
    }
}

fn do_put(
    session: &mut Session,
    class: Class,
    key_id: u64,
    key: &[u8],
    value_size: usize,
    ttl_s: u32,
) -> Result<(), String> {
    match session.put(class, key, &value_for(key_id, value_size), ttl_s) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(status)) => Err(format!("PUT of key {key_id} answered {status:?}")),
        Err(e) => Err(format!("PUT of key {key_id}: {e}")),
    }
}

fn run_phase(
    spec: &RunSpec,
    sessions: &mut [Session],
    seed: u64,
    zipf: &Zipf,
    next_key: &AtomicU64,
    duration: Duration,
) -> Vec<WorkerResult> {
    let start_line = Barrier::new(sessions.len());
    thread::scope(|scope| {
        let handles: Vec<_> = sessions
            .iter_mut()
            .enumerate()
            .map(|(n, session)| {
                let start_line = &start_line;
                scope.spawn(move || {
                    worker(
                        spec, session, n as u64, seed, zipf, next_key, start_line, duration,
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread panicked"))
            .collect()
    })
}

#[allow(clippy::too_many_arguments)]
fn worker(
    spec: &RunSpec,
    session: &mut Session,
    n: u64,
    seed: u64,
    zipf: &Zipf,
    next_key: &AtomicU64,
    start_line: &Barrier,
    duration: Duration,
) -> WorkerResult {
    let mut rng = Rng(seed ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut hist = Histogram::new();
    let mut errors = Vec::new();
    let mut ops = 0u64;
    let mut requests = 0u64;
    let mut hit_cache = 0u64;
    let mut miss_cache = 0u64;
    let mut hit_durable = 0u64;
    let mut miss_durable = 0u64;
    let conns = spec.conns as u64;
    let is_latest = spec.workload == Some(Workload::D);
    let is_rmw = spec.workload == Some(Workload::F);

    let mut record_get = |class: Class, hit: bool| match (class, hit) {
        (Class::Cache, true) => hit_cache += 1,
        (Class::Cache, false) => miss_cache += 1,
        (Class::Durable, true) => hit_durable += 1,
        (Class::Durable, false) => miss_durable += 1,
    };

    start_line.wait();
    let begin = Instant::now();
    let mut last = begin;
    let mut step = 0u64;

    loop {
        let measure_from = match spec.mode {
            Mode::Closed => last,
            Mode::Open { rate } => {
                let offset = match Duration::try_from_secs_f64((n + step * conns) as f64 / rate) {
                    Ok(d) => d,
                    Err(_) => break,
                };
                if offset >= duration && !(n == 0 && step == 0) {
                    break;
                }
                let scheduled = begin + offset;
                let now = Instant::now();
                if now < scheduled {
                    thread::sleep(scheduled - now);
                }
                scheduled
            }
        };

        let class = choose_class(spec.durable_pct, &mut rng);
        let is_get = rng.below(100) < u64::from(spec.get_pct);
        let outcome = if is_latest {
            if is_get {
                let total = next_key.load(Ordering::Relaxed);
                let rank = zipf.sample(&mut rng);
                let key_id = total.saturating_sub(1).saturating_sub(rank);
                let key = key_for(key_id, spec.key_size);
                requests += 1;
                do_get(session, class, key_id, &key, spec.value_size).map(|hit| {
                    record_get(class, hit);
                })
            } else {
                let key_id = next_key.fetch_add(1, Ordering::Relaxed);
                if (spec.key_size as u32) < digits(key_id) {
                    Err(format!(
                        "new key id {key_id} does not fit in --key-size {}",
                        spec.key_size
                    ))
                } else {
                    let key = key_for(key_id, spec.key_size);
                    let ttl_s = spec.ttl.sample(&mut rng);
                    requests += 1;
                    do_put(session, class, key_id, &key, spec.value_size, ttl_s)
                }
            }
        } else {
            let key_id = zipf.sample(&mut rng);
            let key = key_for(key_id, spec.key_size);
            if is_get {
                requests += 1;
                do_get(session, class, key_id, &key, spec.value_size).map(|hit| {
                    record_get(class, hit);
                })
            } else if is_rmw {
                requests += 1;
                match do_get(session, class, key_id, &key, spec.value_size) {
                    Ok(hit) => {
                        record_get(class, hit);
                        let ttl_s = spec.ttl.sample(&mut rng);
                        requests += 1;
                        do_put(session, class, key_id, &key, spec.value_size, ttl_s)
                    }
                    Err(e) => Err(e),
                }
            } else {
                let ttl_s = spec.ttl.sample(&mut rng);
                requests += 1;
                do_put(session, class, key_id, &key, spec.value_size, ttl_s)
            }
        };

        let now = Instant::now();
        match outcome {
            Ok(()) => {
                let lat = now.saturating_duration_since(measure_from);
                hist.record(u64::try_from(lat.as_nanos()).unwrap_or(u64::MAX));
                ops += 1;
            }
            Err(msg) => {
                errors.push(msg);
                last = now;
                break;
            }
        }
        last = now;
        step += 1;
        if matches!(spec.mode, Mode::Closed) && now - begin >= duration {
            break;
        }
    }

    WorkerResult {
        hist,
        ops,
        requests,
        hit_cache,
        miss_cache,
        hit_durable,
        miss_durable,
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
        /// Sequence of `(opcode, key)` seen by the server.
        log: Mutex<Vec<(Opcode, Vec<u8>)>>,
        /// TTLs carried by accepted PUTs.
        ttls: Mutex<Vec<u32>>,
        /// One-shot delay applied to the first request when set.
        delay_first_ms: AtomicU64,
        /// Per-request incremental delay in microseconds (request k sleeps
        /// `k * delay_step_us` us) to produce deterministically unstable throughput.
        delay_step_us: AtomicU64,
        /// Request counter used with `delay_step_us`.
        delay_seq: AtomicU64,
        /// Optional fake `/sys/block/<dev>/stat` file incremented on each PUT.
        stat_file: Mutex<Option<PathBuf>>,
        /// Sector counter written to `stat_file` (starts at 1000).
        stat_sectors: AtomicU64,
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
                            if !matches!(req.opcode, Opcode::Hello | Opcode::Stats) {
                                let d = fake.delay_first_ms.swap(0, Ordering::SeqCst);
                                if d > 0 {
                                    thread::sleep(Duration::from_millis(d));
                                }
                                let step_us = fake.delay_step_us.load(Ordering::SeqCst);
                                if step_us > 0 {
                                    let seq = fake.delay_seq.fetch_add(1, Ordering::SeqCst) + 1;
                                    thread::sleep(Duration::from_micros(
                                        seq.saturating_mul(step_us),
                                    ));
                                }
                                fake.log
                                    .lock()
                                    .expect("lock")
                                    .push((req.opcode, req.key.clone()));
                            }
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
                                    fake.ttls.lock().expect("lock").push(req.ttl_s);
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
                                        if let Some(path) =
                                            fake.stat_file.lock().expect("lock").clone()
                                        {
                                            let sec =
                                                fake.stat_sectors.fetch_add(8, Ordering::SeqCst)
                                                    + 8;
                                            let _ = fs::write(
                                                &path,
                                                format!("0 0 0 0 0 0 {sec} 0 0 0 0\n"),
                                            );
                                        }
                                    }
                                }
                                Opcode::Delete => {}
                                Opcode::Stats => {
                                    let g = fake.gets.load(Ordering::SeqCst);
                                    let p = fake.puts.load(Ordering::SeqCst);
                                    resp.payload =
                                        format!("get_cache={g}\nput_cache={p}\n").into_bytes();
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

    // ----- fill & stats (existing) -----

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
        fake.gets.store(7, Ordering::SeqCst);
        fake.puts.store(3, Ordering::SeqCst);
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
        run(
            &mix_args(&port, "100", &["--allow-misses"]),
            &mut Vec::new(),
        )
        .expect("all gets");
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
        let err = run(
            &mix_args(&port, "100", &["--allow-misses"]),
            &mut Vec::new(),
        )
        .expect_err("wrong value");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("wrong value")),
            "{err}"
        );
    }

    #[test]
    fn mix_sends_requested_class_for_get_and_put() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(&mix_args(&port, "50", &[]), &mut Vec::new()).expect("default class");
        assert!(fake.get_cache.load(Ordering::SeqCst) > 0);
        assert!(fake.put_cache.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.get_durable.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), 0);

        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(
            &mix_args(&port, "100", &["--class", "durable", "--allow-misses"]),
            &mut Vec::new(),
        )
        .expect("durable gets");
        assert!(fake.get_durable.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.get_cache.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), 0);
        assert_eq!(fake.put_cache.load(Ordering::SeqCst), 0);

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
            RunSpec::parse_mix(&args(&base))
                .expect("default")
                .durable_pct,
            0
        );

        let mut with_cache = args(&base);
        with_cache.extend(args(&["--class", "cache"]));
        assert_eq!(
            RunSpec::parse_mix(&with_cache).expect("cache").durable_pct,
            0
        );

        let mut with_durable = args(&base);
        with_durable.extend(args(&["--class", "durable"]));
        assert_eq!(
            RunSpec::parse_mix(&with_durable)
                .expect("durable")
                .durable_pct,
            100
        );

        let mut bad = args(&["mix"]);
        bad.extend(args(&base));
        bad.extend(args(&["--class", "invalid"]));
        assert!(matches!(
            run(&bad, &mut Vec::new()),
            Err(BenchError::Usage(_))
        ));
    }

    // ----- T-9.1 criterion 1: YCSB A, B, C, D, F; no E -----

    #[test]
    fn ycsb_a_b_c_follow_ratios_and_reject_e() {
        for (wl, lo, hi) in [("a", 0.42, 0.58), ("b", 0.90, 0.99), ("c", 1.0, 1.0)] {
            let fake = Arc::new(Fake::default());
            let port = start_fake(&fake).to_string();
            let mut out = Vec::new();
            run(
                &args(&[
                    "ycsb",
                    "--workload",
                    wl,
                    "--port",
                    &port,
                    "--keys",
                    "100",
                    "--seconds",
                    "0.25",
                    "--conns",
                    "2",
                    "--allow-misses",
                ]),
                &mut out,
            )
            .expect("ycsb");
            let names: Vec<String> = lines(&out).into_iter().map(|l| l.0).collect();
            assert_eq!(names, ["ops_per_s", "p50_us", "p99_us", "p999_us"]);
            let g = fake.gets.load(Ordering::SeqCst);
            let p = fake.puts.load(Ordering::SeqCst);
            let share = g as f64 / (g + p) as f64;
            assert!(
                (lo..=hi).contains(&share),
                "workload {wl}: get share {share:.3} ({g}/{})",
                g + p
            );
        }

        let err = run(
            &args(&[
                "ycsb",
                "--workload",
                "e",
                "--port",
                "7000",
                "--keys",
                "100",
                "--seconds",
                "1",
                "--conns",
                "1",
            ]),
            &mut Vec::new(),
        )
        .expect_err("workload e");
        assert!(matches!(err, BenchError::Usage(_)), "{err:?}");
    }

    #[test]
    fn ycsb_d_inserts_new_keys_and_reads_skew_toward_latest() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(
            &args(&[
                "ycsb",
                "--workload",
                "d",
                "--port",
                &port,
                "--keys",
                "50",
                "--seconds",
                "0.3",
                "--conns",
                "1",
                "--zipf",
                "0.99",
                "--key-size",
                "16",
            ]),
            &mut Vec::new(),
        )
        .expect("ycsb d");

        let log = fake.log.lock().expect("lock");
        let put_keys: Vec<u64> = log
            .iter()
            .filter(|(op, _)| *op == Opcode::Put)
            .map(|(_, k)| std::str::from_utf8(k).unwrap().parse::<u64>().unwrap())
            .collect();
        assert!(!put_keys.is_empty(), "expected new inserts");
        assert_eq!(put_keys[0], 50, "first insert starts at keys");
        let max_inserted = *put_keys.last().unwrap();
        assert!(max_inserted >= 50);

        let mut max_seen = 49u64;
        let mut ages = Vec::new();
        for (op, k) in log.iter() {
            let id = std::str::from_utf8(k).unwrap().parse::<u64>().unwrap();
            match op {
                Opcode::Put => {
                    max_seen = max_seen.max(id);
                }
                Opcode::Get => {
                    assert!(id <= max_seen, "GET key {id} > max inserted {max_seen}");
                    ages.push(max_seen - id);
                }
                _ => {}
            }
        }
        assert!(!ages.is_empty());
        // With N=50 and theta=0.99, the 5 newest keys (age < 5) receive ~50%
        // of all GETs (uniform would be 10%).
        let hot_latest = ages.iter().filter(|&&age| age < 5).count();
        let share = hot_latest as f64 / ages.len() as f64;
        assert!(
            share > 0.35,
            "top-5 latest GET share {share:.3} ({hot_latest}/{})",
            ages.len()
        );
    }

    #[test]
    fn ycsb_f_performs_get_then_put_on_same_key_from_client() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "emberkv-bench-t91-ycsb-f-{}.txt",
                std::process::id()
            ));
        run(
            &args(&[
                "ycsb",
                "--workload",
                "f",
                "--port",
                &port,
                "--keys",
                "100",
                "--seconds",
                "0.25",
                "--conns",
                "1",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut Vec::new(),
        )
        .expect("ycsb f");

        let log = fake.log.lock().expect("lock");
        let mut rmws = 0u64;
        let mut plain_gets = 0u64;
        let mut i = 0;
        while i < log.len() {
            match log[i].0 {
                Opcode::Get => {
                    if i + 1 < log.len() && log[i + 1].0 == Opcode::Put {
                        assert_eq!(
                            log[i].1,
                            log[i + 1].1,
                            "RMW PUT must match preceding GET key"
                        );
                        rmws += 1;
                        i += 2;
                    } else {
                        plain_gets += 1;
                        i += 1;
                    }
                }
                Opcode::Put => panic!("standalone PUT seen in YCSB F at index {i}"),
                other => panic!("unexpected opcode {other:?}"),
            }
        }
        assert!(rmws > 0 && plain_gets > 0, "rmws={rmws} plain={plain_gets}");
        let share = rmws as f64 / (rmws + plain_gets) as f64;
        assert!((0.40..=0.60).contains(&share), "rmw share {share:.3}");

        // Finding 8 / P8: verify report counts 2 requests per RMW.
        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);
        let ops: u64 = text
            .lines()
            .find_map(|l| l.strip_prefix("ops="))
            .expect("ops=")
            .parse()
            .expect("ops num");
        let requests: u64 = text
            .lines()
            .find_map(|l| l.strip_prefix("requests="))
            .expect("requests=")
            .parse()
            .expect("requests num");
        assert_eq!(ops, rmws + plain_gets, "ops mismatch in YCSB F report");
        assert_eq!(
            requests,
            2 * rmws + plain_gets,
            "requests mismatch in YCSB F report (expected 2 per RMW)"
        );
    }

    // ----- T-9.1 criterion 2: mixed durable/cache, get/put, TTL -----

    #[test]
    fn mix_supports_durable_pct_and_ttl_distribution() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        run(
            &mix_args(
                &port,
                "40",
                &["--durable-pct", "30", "--ttl", "60:2,3600:5,0:3"],
            ),
            &mut Vec::new(),
        )
        .expect("mixed run");

        let dur = fake.get_durable.load(Ordering::SeqCst) + fake.put_durable.load(Ordering::SeqCst);
        let cache = fake.get_cache.load(Ordering::SeqCst) + fake.put_cache.load(Ordering::SeqCst);
        let dur_share = dur as f64 / (dur + cache) as f64;
        assert!(
            (0.20..=0.40).contains(&dur_share),
            "durable share {dur_share:.3} ({dur}/{})",
            dur + cache
        );

        let ttls = fake.ttls.lock().expect("lock");
        assert!(!ttls.is_empty());
        assert!(ttls.iter().all(|&t| matches!(t, 0 | 60 | 3600)));
        assert!(ttls.contains(&60) && ttls.contains(&3600) && ttls.contains(&0));
    }

    // ----- T-9.1 criterion 3: closed-loop and open-loop -----

    #[test]
    fn open_loop_paces_rate_and_measures_from_scheduled_send_time() {
        // 1. Paced at 100 ops/s for 0.3 s -> around 30 ops, not thousands.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "100",
                "--get-pct",
                "100",
                "--seconds",
                "0.3",
                "--conns",
                "2",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "100",
                "--allow-misses",
            ]),
            &mut out,
        )
        .expect("open paced");
        let ops = fake.gets.load(Ordering::SeqCst);
        assert!((20..=35).contains(&ops), "open-loop sent {ops} ops");

        // 2. Coordinated omission check (Finding 2 / P1): stall the first
        // request for 150 ms at 100 ops/s (10 ms spacing) on 1 connection over
        // 0.2 s (20 ops). Op 10 (p50) is scheduled at 100 ms and finishes at
        // ~150 ms, so p50 from scheduled time is ~50 ms while p50 from real
        // send time is < 1 ms.
        let fake = Arc::new(Fake::default());
        fake.delay_first_ms.store(150, Ordering::SeqCst);
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "100",
                "--get-pct",
                "100",
                "--seconds",
                "0.2",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "100",
                "--allow-misses",
            ]),
            &mut out,
        )
        .expect("open stalled");
        let parsed: BTreeMap<String, f64> = lines(&out).into_iter().collect();
        assert!(
            parsed["p50_us"] >= 30_000.0,
            "expected open-loop p50 >= 30ms from scheduled time, got {} us",
            parsed["p50_us"]
        );
        assert!(
            parsed["p99_us"] >= 100_000.0,
            "expected open-loop p99 >= 100ms from scheduled time, got {} us",
            parsed["p99_us"]
        );
    }

    // Finding 6: low-rate open-loop runs must divide by the run length, not
    // the completion time of the single early request.
    #[test]
    fn open_loop_low_rate_divides_throughput_by_run_duration() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "10",
                "--get-pct",
                "100",
                "--seconds",
                "1",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "1",
                "--allow-misses",
            ]),
            &mut out,
        )
        .expect("low rate open loop");
        let parsed: BTreeMap<String, f64> = lines(&out).into_iter().collect();
        assert!(
            parsed["ops_per_s"] <= 5.0,
            "expected ~1 ops/s for --rate 1 --seconds 1, got {}",
            parsed["ops_per_s"]
        );
    }

    // Finding 1 (BLOCKER): mixed-class embedded --dir prefill must load both
    // cache and durable classes so read-only YCSB C achieves 100% hit rate in
    // both classes, and unexplained misses after prefill must fail.
    #[test]
    fn embedded_dir_mixed_prefill_hits_both_classes_and_fails_unexplained_misses() {
        use emberkv_core::api::{Action, IoBuf};
        use emberkv_core::consts::{SEG_BASE, SEG_SIZE};
        use emberkv_core::superblock::{format, FormatConfig};
        use emberkv_core::types::Time;
        use std::fs::{self, OpenOptions};
        use std::os::unix::fs::FileExt;

        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "emberkv-bench-t91-mixed-dir-{}",
                std::process::id()
            ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");
        let out_path = dir.join("report.txt");

        let shard_path = emberkv_uring::store::shard_path(&dir, 0);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&shard_path)
            .expect("create shard file");
        let len = SEG_BASE + 64u64 * u64::from(SEG_SIZE);
        emberkv_uring::sys::allocate(&file, len).expect("allocate");
        let fcfg = FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: 64,
            nbuckets: 512,
        };
        let mut actions = Vec::new();
        format(
            &fcfg,
            [0u8; 16],
            0xBEEF_CAFE,
            Time {
                mono_ns: 0,
                wall_s: 1_700_000_000,
            },
            &mut actions,
        );
        for action in actions {
            match action {
                Action::Write {
                    offset,
                    buf: IoBuf::Owned(buf),
                    ..
                } => file.write_all_at(buf.as_slice(), offset).expect("write sb"),
                Action::Sync { .. } => file.sync_all().expect("sync sb"),
                other => panic!("unexpected format action: {other:?}"),
            }
        }
        file.sync_all().expect("final sync");
        drop(file);

        let res = run(
            &args(&[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--dir",
                dir.to_str().unwrap(),
                "--keys",
                "200",
                "--seconds",
                "0.25",
                "--conns",
                "2",
                "--durable-pct",
                "50",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut Vec::new(),
        );
        assert!(res.is_ok(), "mixed embedded YCSB C failed: {res:?}");

        let text = fs::read_to_string(&out_path).expect("read report");
        let _ = fs::remove_dir_all(&dir);
        assert!(
            text.contains("miss_cache=0\nhit_rate_cache=1.0000\n"),
            "unexpected cache hit rate in report:\n{text}"
        );
        assert!(
            text.contains("miss_durable=0\nhit_rate_durable=1.0000\n"),
            "unexpected durable hit rate in report:\n{text}"
        );
        let after = text.split("[stats_after:shard=0]\n").nth(1).unwrap();
        let miss_dur: u64 = after
            .lines()
            .find_map(|l| l.strip_prefix("miss_durable="))
            .unwrap()
            .parse()
            .unwrap();
        let miss_cache: u64 = after
            .lines()
            .find_map(|l| l.strip_prefix("miss_cache="))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(miss_dur, 0, "durable GETs missed after prefill");
        assert_eq!(miss_cache, 0, "cache GETs missed after prefill");

        // Verify read-only miss detection logic directly.
        assert_eq!(prefill_classes(0), vec![Class::Cache]);
        assert_eq!(prefill_classes(100), vec![Class::Durable]);
        assert_eq!(prefill_classes(50), vec![Class::Cache, Class::Durable]);

        assert!(check_read_only_misses(10, 0, 10, 0).is_ok());
        assert!(
            matches!(
                check_read_only_misses(10, 0, 5, 5),
                Err(BenchError::Failed(ref m)) if m.contains("durable") && m.contains("hit_rate_durable=0.5000")
            ),
            "durable miss must fail read-only run"
        );
        assert!(
            matches!(
                check_read_only_misses(5, 5, 10, 0),
                Err(BenchError::Failed(ref m)) if m.contains("cache") && m.contains("hit_rate_cache=0.5000")
            ),
            "cache miss must fail read-only run unless --allow-misses is passed"
        );
    }

    // ----- T-9.1 criterion 4: embedded mode (no TCP) -----

    #[test]
    fn embedded_mode_runs_ycsb_and_writes_report_without_tcp() {
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "emberkv-bench-t91-embedded-{}.txt",
                std::process::id()
            ));
        let mut stdout = Vec::new();
        run(
            &args(&[
                "ycsb",
                "--workload",
                "a",
                "--embedded",
                "--shards",
                "2",
                "--ram-gb",
                "0.032",
                "--keys",
                "200",
                "--seconds",
                "0.2",
                "--conns",
                "2",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut stdout,
        )
        .expect("embedded ycsb");
        let names: Vec<String> = lines(&stdout).into_iter().map(|l| l.0).collect();
        assert_eq!(names, ["ops_per_s", "p50_us", "p99_us", "p999_us"]);
        assert!(lines(&stdout)[0].1 > 0.0);

        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);
        assert!(text.contains("transport=embedded"));
        assert!(text.contains("shards=2"));
        assert!(text.contains("[stats_before:shard=0]"));
        assert!(text.contains("[stats_before:shard=1]"));
        assert!(text.contains("[stats_after:shard=0]"));
        assert!(text.contains("[stats_after:shard=1]"));
        assert!(text.contains("get_cache="));
        assert!(text.contains("put_cache="));
    }

    #[test]
    fn embedded_rejects_durable_class_on_ram_only_and_port_flags() {
        for bad in [
            &[
                "mix",
                "--embedded",
                "--port",
                "7000",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ][..],
            &[
                "mix",
                "--embedded",
                "--class",
                "durable",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ][..],
            &[
                "mix",
                "--embedded",
                "--durable-pct",
                "10",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ][..],
        ] {
            assert!(
                matches!(run(&args(bad), &mut Vec::new()), Err(BenchError::Usage(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn embedded_dir_option_parsing_rejects_contradicting_ram_only_flags() {
        let ok = RunSpec::parse_mix(&args(
            &[
                "mix",
                "--embedded",
                "--dir",
                "/tmp/store",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--class",
                "durable",
            ][1..],
        ))
        .expect("valid embedded --dir");
        assert_eq!(ok.durable_pct, 100);
        match ok.target {
            TargetCfg::Embedded(e) => {
                assert_eq!(e.dir, Some(PathBuf::from("/tmp/store")));
                assert_eq!(e.ram_gb, DEFAULT_RAM_GB_PER_SHARD);
            }
            other => panic!("expected Embedded target, got {other:?}"),
        }

        for extra in [
            &["--ram-only"][..],
            &["--shards", "2"][..],
            &["--max-keys", "100"][..],
            &["--hash-seed", "42"][..],
            &["--port", "7000"][..],
            &["--host", "127.0.0.1"][..],
        ] {
            let mut cmd = args(&[
                "mix",
                "--embedded",
                "--dir",
                "/tmp/store",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]);
            cmd.extend(args(extra));
            assert!(
                matches!(run(&cmd, &mut Vec::new()), Err(BenchError::Usage(_))),
                "expected Usage error for {extra:?}"
            );
        }
    }

    // ----- T-9.1 criterion 5: result file with params + STATS before/after -----

    #[test]
    fn tcp_out_file_contains_params_metrics_and_stats_before_and_after() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-t91-tcp-{}.txt", std::process::id()));
        let mut stdout = Vec::new();
        run(
            &mix_args(
                &port,
                "50",
                &["--mode", "closed", "--out", out_path.to_str().unwrap()],
            ),
            &mut stdout,
        )
        .expect("mix with out");

        let names: Vec<String> = lines(&stdout).into_iter().map(|l| l.0).collect();
        assert_eq!(names, ["ops_per_s", "p50_us", "p99_us", "p999_us"]);

        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);
        assert!(text.contains("[params]\n"));
        assert!(text.contains("command=mix\n"));
        assert!(text.contains("transport=tcp\n"));
        assert!(text.contains("mode=closed\n"));
        assert!(text.contains("[result]\n"));
        assert!(text.contains("ops_per_s="));
        assert!(text.contains("p50_us="));
        assert!(text.contains("p99_us="));
        assert!(text.contains("p999_us="));
        assert!(text.contains("[stats_before:shard=0]\nget_cache=0\nput_cache=0\n"));
        assert!(text.contains("[stats_after:shard=0]\n"));
        let after = text.split("[stats_after:shard=0]\n").nth(1).unwrap();
        let g: u64 = after
            .lines()
            .find_map(|l| l.strip_prefix("get_cache="))
            .unwrap()
            .parse()
            .unwrap();
        let p: u64 = after
            .lines()
            .find_map(|l| l.strip_prefix("put_cache="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(g > 0 && p > 0, "after stats g={g} p={p}");
    }

    // ----- command line checks (existing + new) -----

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

        assert!(check_sizes(1000, 3, 0).is_ok());
        assert!(check_sizes(1001, 3, 0).is_err());
        assert!(check_sizes(1, 1, 8192).is_ok());
        let bad: [&[&str]; 18] = [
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
            &[
                "mix",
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
                "--class",
                "cache",
                "--durable-pct",
                "50",
            ],
            &[
                "mix",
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
                "--mode",
                "open",
            ],
            &[
                "mix",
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
                "--mode",
                "closed",
                "--rate",
                "100",
            ],
            &[
                "mix",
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
                "--durable-pct",
                "101",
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
        let cfg = RunSpec::parse_mix(&args(&mix_base)).expect("valid");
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
            assert!(RunSpec::parse_mix(&a).is_err(), "{flag} {value}");
        }
        let mut bad_rate = args(&mix_base);
        bad_rate.extend(args(&["--rate", "0"]));
        assert!(RunSpec::parse_mix(&bad_rate).is_err(), "--rate 0");
        // Finding 7: very small --rate must return a usage error instead of panicking.
        let mut tiny_rate = args(&["mix"]);
        tiny_rate.extend(args(&mix_base));
        tiny_rate.extend(args(&["--mode", "open", "--rate", "1e-30"]));
        assert!(
            matches!(run(&tiny_rate, &mut Vec::new()), Err(BenchError::Usage(_))),
            "--rate 1e-30"
        );
        assert_eq!(BenchError::Usage("x".into()).exit_code(), 2);
        assert_eq!(BenchError::Failed("x".into()).exit_code(), 1);
    }

    #[test]
    fn trace_cli_parses_flags_and_prints_summary_lines() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        std::fs::create_dir_all(&dir).expect("target dir");
        let trace_path = dir.join(format!(
            "emberkv-bench-trace-cli-{}.csv",
            std::process::id()
        ));
        std::fs::write(
            &trace_path,
            b"1,k1,2,8,1,set,60\n1,k1,2,0,1,get,0\n1,k2,2,0,1,add,0\n1,k1,2,0,1,delete,0\n",
        )
        .expect("write trace");

        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        let result = run(
            &args(&[
                "trace",
                "--file",
                trace_path.to_str().unwrap(),
                "--port",
                &port,
                "--speed",
                "10",
                "--max-seconds",
                "60",
            ]),
            &mut out,
        );
        let _ = std::fs::remove_file(&trace_path);
        result.expect("trace cli");

        let parsed = lines(&out);
        let names: Vec<&str> = parsed.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            ["total", "sent", "skipped", "skipped_pct", "err_full"]
        );
        assert_eq!(parsed[0].1, 4.0);
        assert_eq!(parsed[1].1, 3.0);
        assert_eq!(parsed[2].1, 1.0);
        assert_eq!(parsed[3].1, 25.0);
        assert_eq!(parsed[4].1, 0.0);

        for bad in [
            &["trace"][..],
            &["trace", "--port", "7000"][..],
            &["trace", "--file", "a.csv"][..],
            &["trace", "--file", "", "--port", "7000"][..],
            &["trace", "--file", "a.csv", "--port", "0"][..],
            &["trace", "--file", "a.csv", "--port", "7000", "--speed", "0"][..],
            &[
                "trace", "--file", "a.csv", "--port", "7000", "--speed", "-2",
            ][..],
            &[
                "trace", "--file", "a.csv", "--port", "7000", "--speed", "nan",
            ][..],
            &[
                "trace", "--file", "a.csv", "--port", "7000", "--speed", "inf",
            ][..],
            &["trace", "--file", "a.csv", "--port", "7000", "--bogus", "1"][..],
        ] {
            assert!(
                matches!(run(&args(bad), &mut Vec::new()), Err(BenchError::Usage(_))),
                "{bad:?}"
            );
        }
    }

    // Review 2: every GET of a run is counted as a hit or a miss, also those of
    // a read-modify-write, and a miss is not counted as a hit.
    #[test]
    fn hits_and_misses_add_up_to_the_gets_of_the_run() {
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-rv2-hits-{}.txt", std::process::id()));
        run(
            &args(&[
                "ycsb",
                "--workload",
                "f",
                "--embedded",
                "--no-prefill",
                "--keys",
                "50",
                "--seconds",
                "0.2",
                "--conns",
                "2",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut Vec::new(),
        )
        .expect("embedded f without prefill");
        let text = std::fs::read_to_string(&out_path).expect("report");
        let _ = std::fs::remove_file(&out_path);
        let num = |name: &str| -> u64 {
            text.lines()
                .find_map(|l| l.strip_prefix(name))
                .expect(name)
                .parse()
                .expect("number")
        };
        // Workload F does exactly one GET per logical op.
        assert_eq!(num("hit_cache=") + num("miss_cache="), num("ops="));
        // Nothing was loaded: the first GET of every key misses.
        assert!(num("miss_cache=") > 0, "{text}");
        assert_eq!(num("hit_durable=") + num("miss_durable="), 0);
    }

    // Review 2: the same --seed gives the same key choices, another seed does not.
    #[test]
    fn seed_decides_the_keys_a_connection_asks_for() {
        fn keys_for(seed: &str) -> Vec<Vec<u8>> {
            let fake = Arc::new(Fake::default());
            let port = start_fake(&fake).to_string();
            run(
                &args(&[
                    "ycsb",
                    "--workload",
                    "c",
                    "--port",
                    &port,
                    "--keys",
                    "100000",
                    "--seconds",
                    "0.2",
                    "--conns",
                    "1",
                    "--seed",
                    seed,
                    "--mode",
                    "open",
                    "--rate",
                    "500",
                    "--allow-misses",
                ]),
                &mut Vec::new(),
            )
            .expect("run");
            let log = fake.log.lock().expect("lock");
            log.iter()
                .filter(|(op, _)| *op == Opcode::Get)
                .map(|(_, k)| k.clone())
                .take(20)
                .collect()
        }
        let a1 = keys_for("11");
        let a2 = keys_for("11");
        let b = keys_for("12");
        assert!(a1.len() >= 10);
        assert_eq!(a1, a2, "same seed must give the same keys");
        assert_ne!(a1, b, "another seed must give other keys");
    }

    // Review 2 finding 5: p99_us is the 99th and p999_us the 99.9th percentile.
    #[test]
    fn latency_percentiles_map_to_p50_p99_and_p999() {
        let mut h = Histogram::new();
        for _ in 0..980 {
            h.record(1_000); // 1 us
        }
        for _ in 0..10 {
            h.record(100_000); // 100 us: ranks 981..=990
        }
        for _ in 0..10 {
            h.record(10_000_000); // 10 ms: ranks 991..=1000
        }
        let (p50, p99, p999) = latency_percentiles_us(&h);
        assert!((0.5..2.0).contains(&p50), "p50 {p50}");
        assert!((50.0..200.0).contains(&p99), "p99 {p99}");
        assert!((5_000.0..20_000.0).contains(&p999), "p999 {p999}");
    }

    // Review 2 finding 3: `execute_run` calls `check_read_only_misses`. The
    // hook erases every prefilled key, so each GET really misses with no
    // eviction or expiry.
    fn read_only_embedded_spec(class_args: &[&str]) -> RunSpec {
        let mut a = vec![
            "--workload",
            "c",
            "--embedded",
            "--keys",
            "50",
            "--seconds",
            "0.1",
            "--conns",
            "1",
        ];
        a.extend_from_slice(class_args);
        RunSpec::parse_ycsb(&args(&a)).expect("parse")
    }

    fn erase_all(spec: &RunSpec, store: &EmbeddedStore) -> Result<(), BenchError> {
        for class in prefill_classes(spec.durable_pct) {
            for i in 0..spec.keys {
                let key = key_for(i, spec.key_size);
                let op = emberkv_core::api::Op::Delete {
                    class,
                    key: key.clone(),
                };
                store.call(class, &key, op).map_err(BenchError::Failed)?;
            }
        }
        Ok(())
    }

    #[test]
    fn read_only_run_after_prefill_fails_on_a_cache_miss_without_eviction() {
        let spec = read_only_embedded_spec(&["--durable-pct", "0"]);
        assert!(execute_run(&spec).is_ok(), "control: nothing is damaged");
        let err = execute_run_with(&spec, &|s| erase_all(&spec, s)).expect_err("must fail");
        assert!(err.to_string().contains("cache GET miss"), "{err:?}");
    }

    #[test]
    fn fsync_floor_cli_parses_defaults_and_rejects_bad_flags() {
        let cfg = parse_fsync_floor_cfg(&args(&["--file", "probe.bin"])).expect("defaults");
        assert_eq!(cfg.file, PathBuf::from("probe.bin"));
        assert_eq!(cfg.mode, FloorMode::Both);
        assert_eq!(cfg.iters, DEFAULT_ITERS);
        assert_eq!(cfg.block_size, DEFAULT_BLOCK_SIZE);
        assert!(!cfg.allow_buffered);
        assert!(!cfg.keep_file);
        assert!(cfg.out_path.is_none());

        for bad in [
            vec![],
            vec!["--file", ""],
            vec!["--file", "x", "--mode", "bogus"],
            vec!["--file", "x", "--iters", "0"],
            vec!["--file", "x", "--block-size", "100"],
            vec!["--file", "x", "--unknown", "1"],
        ] {
            let err = parse_fsync_floor_cfg(&args(&bad)).expect_err("must reject");
            assert!(matches!(err, BenchError::Usage(_)), "{bad:?} -> {err:?}");
        }
    }

    #[test]
    fn run_dispatches_fsync_floor_and_prints_percentiles() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-run-floor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("probe.bin");
        let file_s = file.to_string_lossy().into_owned();

        let mut out = Vec::new();
        run(
            &args(&[
                "fsync-floor",
                "--file",
                &file_s,
                "--mode",
                "both",
                "--iters",
                "8",
                "--allow-buffered",
            ]),
            &mut out,
        )
        .expect("run fsync-floor");
        let text = String::from_utf8(out).expect("utf8");
        for key in [
            "mode=both",
            "iters=8",
            "block_size=4096",
            "overwrite_p50_us=",
            "overwrite_p99_us=",
            "overwrite_p999_us=",
            "fallocate_p50_us=",
            "fallocate_p99_us=",
            "fallocate_p999_us=",
        ] {
            assert!(text.contains(key), "missing {key} in:\n{text}");
        }
        assert!(!file.exists(), "temp probe file should be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ----- Finding 3 (T-9.3 review): in-process warm-up -----

    fn parse_stat_section(report: &str, header: &str, name: &str) -> u64 {
        let after_header = report
            .split(header)
            .nth(1)
            .unwrap_or_else(|| panic!("missing section {header} in:\n{report}"));
        let section = after_header.split("\n[").next().unwrap_or(after_header);
        let prefix = format!("{name}=");
        section
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing {name} in {header}:\n{section}"))
            .parse()
            .expect("u64 counter")
    }

    #[test]
    fn warmup_seconds_cli_parses_defaults_and_rejects_bad_values() {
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
            "1",
            "--zipf",
            "0",
        ];
        assert_eq!(
            RunSpec::parse_mix(&args(&mix_base))
                .expect("default")
                .warmup_seconds,
            0.0
        );
        let mut with_warm = args(&mix_base);
        with_warm.extend(args(&["--warmup-seconds", "1.5"]));
        assert_eq!(
            RunSpec::parse_mix(&with_warm)
                .expect("mix warmup")
                .warmup_seconds,
            1.5
        );

        let ycsb_with_warm = args(&[
            "--workload",
            "a",
            "--port",
            "7000",
            "--keys",
            "10",
            "--warmup-seconds",
            "2.25",
            "--seconds",
            "1",
            "--conns",
            "1",
        ]);
        assert_eq!(
            RunSpec::parse_ycsb(&ycsb_with_warm)
                .expect("ycsb warmup")
                .warmup_seconds,
            2.25
        );

        for bad in ["-1", "-0.1", "nan", "inf", "1000001", "nope"] {
            let mut a = args(&["mix"]);
            a.extend(args(&mix_base));
            a.extend(args(&["--warmup-seconds", bad]));
            assert!(
                matches!(run(&a, &mut Vec::new()), Err(BenchError::Usage(_))),
                "expected Usage for --warmup-seconds {bad}"
            );
        }
    }

    #[test]
    fn mix_warmup_seconds_is_excluded_from_results_latency_and_stats_delta() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let fake = Arc::new(Fake::default());
        fake.delay_first_ms.store(1000, Ordering::SeqCst);
        let port = start_fake(&fake).to_string();
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "emberkv-bench-warmup-tcp-{}.txt",
                std::process::id()
            ));
        let mut stdout = Vec::new();
        let t0 = Instant::now();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "100",
                "--get-pct",
                "50",
                "--warmup-seconds",
                "1.2",
                "--seconds",
                "0.2",
                "--conns",
                "1",
                "--zipf",
                "0.99",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut stdout,
        )
        .expect("mix with warmup");
        let took = t0.elapsed();
        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);

        assert!(
            took >= Duration::from_millis(1400),
            "expected warmup + measure >= 1400ms, got {took:?}"
        );
        assert!(text.contains("warmup_seconds=1.2\n"), "{text}");

        let before_g = parse_stat_section(&text, "[stats_before:shard=0]\n", "get_cache");
        let before_p = parse_stat_section(&text, "[stats_before:shard=0]\n", "put_cache");
        let after_g = parse_stat_section(&text, "[stats_after:shard=0]\n", "get_cache");
        let after_p = parse_stat_section(&text, "[stats_after:shard=0]\n", "put_cache");
        assert!(
            before_g > 0 && before_p > 0,
            "warm-up should have run before stats_before: g={before_g} p={before_p}"
        );

        let ops = parse_stat_section(&text, "[result]\n", "ops");
        let requests = parse_stat_section(&text, "[result]\n", "requests");
        let hit_c = parse_stat_section(&text, "[result]\n", "hit_cache");
        let miss_c = parse_stat_section(&text, "[result]\n", "miss_cache");
        assert!(ops > 0);
        assert_eq!(ops, requests);
        assert_eq!(after_g - before_g, hit_c + miss_c);
        assert_eq!((after_g - before_g) + (after_p - before_p), ops);

        // The 1 s stall hit the very first request (during warm-up) and must not
        // pollute measured latency. The limit leaves room for a loaded machine.
        let parsed: BTreeMap<String, f64> = lines(&stdout).into_iter().collect();
        assert!(
            parsed["p999_us"] < 900_000.0,
            "warm-up stall leaked into measured p999_us: {}",
            parsed["p999_us"]
        );
    }

    #[test]
    fn mix_embedded_ram_warmup_excludes_warmup_from_results_and_stats_delta() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "emberkv-bench-warmup-ram-{}.txt",
                std::process::id()
            ));
        let mut stdout = Vec::new();
        run(
            &args(&[
                "mix",
                "--embedded",
                "--ram-only",
                "--ram-gb",
                "0.032",
                "--keys",
                "200",
                "--get-pct",
                "80",
                "--warmup-seconds",
                "0.15",
                "--seconds",
                "0.15",
                "--conns",
                "2",
                "--zipf",
                "0.99",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut stdout,
        )
        .expect("embedded ram mix with warmup");
        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);

        let before_g = parse_stat_section(&text, "[stats_before:shard=0]\n", "get_cache");
        let before_p = parse_stat_section(&text, "[stats_before:shard=0]\n", "put_cache");
        let after_g = parse_stat_section(&text, "[stats_after:shard=0]\n", "get_cache");
        let after_p = parse_stat_section(&text, "[stats_after:shard=0]\n", "put_cache");
        let ops = parse_stat_section(&text, "[result]\n", "ops");
        let hit_c = parse_stat_section(&text, "[result]\n", "hit_cache");
        let miss_c = parse_stat_section(&text, "[result]\n", "miss_cache");

        assert!(
            before_g > 0,
            "warm-up GETs must appear in stats_before (prefill only does PUTs)"
        );
        assert!(ops > 0);
        assert_eq!(after_g - before_g, hit_c + miss_c);
        assert_eq!((after_g - before_g) + (after_p - before_p), ops);
    }

    #[test]
    fn mix_embedded_dir_warmup_promotes_durable_keys_and_excludes_warmup_counters() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        use emberkv_core::api::{Action, IoBuf};
        use emberkv_core::consts::{SEG_BASE, SEG_SIZE};
        use emberkv_core::superblock::{format, FormatConfig};
        use emberkv_core::types::Time;
        use std::fs::{self, OpenOptions};
        use std::os::unix::fs::FileExt;

        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-warmup-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");
        let out_path = dir.join("report.txt");

        let shard_path = emberkv_uring::store::shard_path(&dir, 0);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&shard_path)
            .expect("create shard file");
        let len = SEG_BASE + 64u64 * u64::from(SEG_SIZE);
        emberkv_uring::sys::allocate(&file, len).expect("allocate");
        let fcfg = FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: 64,
            nbuckets: 512,
        };
        let mut actions = Vec::new();
        format(
            &fcfg,
            [0u8; 16],
            0xCAFE_BEEF,
            Time {
                mono_ns: 0,
                wall_s: 1_700_000_000,
            },
            &mut actions,
        );
        for action in actions {
            match action {
                Action::Write {
                    offset,
                    buf: IoBuf::Owned(buf),
                    ..
                } => file.write_all_at(buf.as_slice(), offset).expect("write sb"),
                Action::Sync { .. } => file.sync_all().expect("sync sb"),
                other => panic!("unexpected format action: {other:?}"),
            }
        }
        file.sync_all().expect("final sync");
        drop(file);

        // Step 1: populate durable keys in one process and close cleanly.
        run(
            &args(&[
                "mix",
                "--embedded",
                "--dir",
                dir.to_str().unwrap(),
                "--keys",
                "50",
                "--get-pct",
                "100",
                "--class",
                "durable",
                "--seconds",
                "0.05",
                "--conns",
                "1",
                "--zipf",
                "0.99",
            ]),
            &mut Vec::new(),
        )
        .expect("prefill durable dir");

        // Step 2: reopen with --no-prefill (cold RAM) and warm in-process before measuring.
        run(
            &args(&[
                "mix",
                "--embedded",
                "--dir",
                dir.to_str().unwrap(),
                "--no-prefill",
                "--keys",
                "50",
                "--get-pct",
                "100",
                "--class",
                "durable",
                "--warmup-seconds",
                "0.2",
                "--seconds",
                "0.15",
                "--conns",
                "2",
                "--zipf",
                "0.99",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut Vec::new(),
        )
        .expect("embedded dir warmup + measure");

        let text = fs::read_to_string(&out_path).expect("read report");
        let _ = fs::remove_dir_all(&dir);

        let before_g = parse_stat_section(&text, "[stats_before:shard=0]\n", "get_durable");
        let after_g = parse_stat_section(&text, "[stats_after:shard=0]\n", "get_durable");
        let before_ram_hit =
            parse_stat_section(&text, "[stats_before:shard=0]\n", "hit_ram_durable");
        let after_ram_hit = parse_stat_section(&text, "[stats_after:shard=0]\n", "hit_ram_durable");
        let ops = parse_stat_section(&text, "[result]\n", "ops");
        let hit_d = parse_stat_section(&text, "[result]\n", "hit_durable");
        let miss_d = parse_stat_section(&text, "[result]\n", "miss_durable");

        assert!(before_g > 0, "warm-up must run before stats_before");
        assert!(ops > 0);
        assert_eq!(miss_d, 0);
        assert_eq!(after_g - before_g, ops);
        assert_eq!(hit_d, ops);
        assert!(
            after_ram_hit > before_ram_hit,
            "in-process warm-up must keep promoted durable keys hot in RAM during measure"
        );
    }

    #[test]
    fn mix_warmup_error_fails_run_without_measuring() {
        let fake = Arc::new(Fake::default());
        *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
        let port = start_fake(&fake).to_string();
        let err = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "10",
                "--get-pct",
                "0",
                "--warmup-seconds",
                "0.1",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]),
            &mut Vec::new(),
        )
        .expect_err("warmup ErrFull");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("warm-up")),
            "{err:?}"
        );
    }

    // ----- Finding 4 (T-9.3 review 2): 3-window <=5% in-process warm-up & byte separation -----

    #[test]
    fn warmup_stability_window_math_matches_three_window_five_percent_rule() {
        assert!(is_stable_window(&[100.0, 101.0, 102.0]));
        assert!(is_stable_window(&[97.5, 100.0, 102.5]));
        assert!(!is_stable_window(&[97.0, 100.0, 103.0]));
        assert!(!is_stable_window(&[100.0, 104.0, 108.0]));
        assert!(!is_stable_window(&[0.0, 0.0, 0.0]));
        assert!(!is_stable_window(&[100.0, 100.0]));
        assert!(!is_stable_window(&[100.0, f64::NAN, 100.0]));
    }

    #[test]
    fn warmup_max_seconds_and_drive_stat_cli_validation() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let base = [
            "mix",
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
        // --warmup-max-seconds without --warmup-seconds > 0 is Usage error.
        let mut a = args(&base);
        a.extend(args(&["--warmup-max-seconds", "10"]));
        assert!(matches!(
            run(&a, &mut Vec::new()),
            Err(BenchError::Usage(_))
        ));

        // --warmup-max-seconds < --warmup-seconds is Usage error.
        let mut b = args(&base);
        b.extend(args(&[
            "--warmup-seconds",
            "5",
            "--warmup-max-seconds",
            "2",
        ]));
        assert!(matches!(
            run(&b, &mut Vec::new()),
            Err(BenchError::Usage(_))
        ));

        // Empty --drive-stat is Usage error.
        let mut c = args(&base);
        c.extend(args(&["--drive-stat", ""]));
        assert!(matches!(
            run(&c, &mut Vec::new()),
            Err(BenchError::Usage(_))
        ));

        // Valid parsing.
        let mut ok = args(&base[1..]);
        ok.extend(args(&[
            "--warmup-seconds",
            "2",
            "--warmup-max-seconds",
            "20",
            "--drive-stat",
            "/sys/block/nvme0n1/stat",
            "--allow-misses",
        ]));
        let spec = RunSpec::parse_mix(&ok).expect("valid");
        assert_eq!(spec.warmup_seconds, 2.0);
        assert_eq!(spec.warmup_max_seconds, 20.0);
        assert_eq!(
            spec.drive_stat,
            Some(PathBuf::from("/sys/block/nvme0n1/stat"))
        );
        assert!(spec.allow_misses);
    }

    #[test]
    fn warmup_unstable_throughput_fails_after_warmup_max_seconds() {
        let fake = Arc::new(Fake::default());
        // Each request sleeps 2 ms longer than the previous one, so throughput
        // drops steeply across windows and never stabilizes within 5%.
        fake.delay_step_us.store(2_000, Ordering::SeqCst);
        let port = start_fake(&fake).to_string();
        let err = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "20",
                "--get-pct",
                "0",
                "--warmup-seconds",
                "0.08",
                "--warmup-max-seconds",
                "0.32",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]),
            &mut Vec::new(),
        )
        .expect_err("unstable warm-up must fail");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("did not stabilize")),
            "{err:?}"
        );
    }

    #[test]
    fn warmup_report_prints_windows_and_separates_device_and_ssd_bytes() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        // Part 1: TCP with --drive-stat separates warm-up device bytes from measured bytes.
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-f4-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let stat_path = dir.join("fake-drive-stat");
        fs::write(&stat_path, "0 0 0 0 0 0 1000 0 0 0 0\n").expect("write stat");
        let report_path = dir.join("tcp-report.txt");

        let fake = Arc::new(Fake::default());
        fake.stat_sectors.store(1000, Ordering::SeqCst);
        *fake.stat_file.lock().expect("lock") = Some(stat_path.clone());
        let port = start_fake(&fake).to_string();

        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "50",
                "--get-pct",
                "0",
                "--warmup-seconds",
                "0.15",
                "--warmup-max-seconds",
                "3.0",
                "--seconds",
                "0.15",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "200",
                "--drive-stat",
                stat_path.to_str().unwrap(),
                "--out",
                report_path.to_str().unwrap(),
            ]),
            &mut Vec::new(),
        )
        .expect("tcp warmup + drive-stat");

        let text = fs::read_to_string(&report_path).expect("read tcp report");
        assert!(text.contains("[warmup]\n"), "{text}");
        let windows = parse_stat_section(&text, "[warmup]\n", "windows");
        assert!(windows >= 3, "expected >= 3 warm-up windows:\n{text}");
        assert!(text.contains("window_1_ops_per_s="), "{text}");
        assert!(text.contains("window_2_ops_per_s="), "{text}");
        assert!(text.contains("window_3_ops_per_s="), "{text}");
        assert!(text.contains("stable_spread_pct="), "{text}");
        let warm_dev = parse_stat_section(&text, "[warmup]\n", "warmup_device_bytes_written");
        let meas_dev = parse_stat_section(&text, "[result]\n", "measure_device_bytes_written");
        let before_p = parse_stat_section(&text, "[stats_before:shard=0]\n", "put_cache");
        let after_p = parse_stat_section(&text, "[stats_after:shard=0]\n", "put_cache");
        assert!(warm_dev > 0 && meas_dev > 0, "{text}");
        assert_eq!(warm_dev, before_p * 8 * 512, "{text}");
        assert_eq!(meas_dev, (after_p - before_p) * 8 * 512, "{text}");

        // Part 2: embedded --dir separates warmup_ssd_bytes_written from measure_ssd_bytes_written.
        use emberkv_core::api::{Action, IoBuf};
        use emberkv_core::consts::{SEG_BASE, SEG_SIZE};
        use emberkv_core::superblock::{format, FormatConfig};
        use emberkv_core::types::Time;
        use std::fs::OpenOptions;
        use std::os::unix::fs::FileExt;

        let store_dir = dir.join("store");
        fs::create_dir_all(&store_dir).expect("mkdir store");
        let shard_path = emberkv_uring::store::shard_path(&store_dir, 0);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&shard_path)
            .expect("create shard");
        let len = SEG_BASE + 64u64 * u64::from(SEG_SIZE);
        emberkv_uring::sys::allocate(&file, len).expect("allocate");
        let fcfg = FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: 64,
            nbuckets: 512,
        };
        let mut actions = Vec::new();
        format(
            &fcfg,
            [0u8; 16],
            0xABCD_1234,
            Time {
                mono_ns: 0,
                wall_s: 1_700_000_000,
            },
            &mut actions,
        );
        for action in actions {
            match action {
                Action::Write {
                    offset,
                    buf: IoBuf::Owned(buf),
                    ..
                } => file.write_all_at(buf.as_slice(), offset).expect("write sb"),
                Action::Sync { .. } => file.sync_all().expect("sync sb"),
                other => panic!("unexpected format action: {other:?}"),
            }
        }
        file.sync_all().expect("sync");
        drop(file);

        let emb_report = dir.join("emb-report.txt");
        run(
            &args(&[
                "mix",
                "--embedded",
                "--dir",
                store_dir.to_str().unwrap(),
                "--no-prefill",
                "--keys",
                "40",
                "--get-pct",
                "0",
                "--class",
                "durable",
                "--warmup-seconds",
                "0.15",
                "--warmup-max-seconds",
                "3.0",
                "--seconds",
                "0.15",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "100",
                "--out",
                emb_report.to_str().unwrap(),
            ]),
            &mut Vec::new(),
        )
        .expect("embedded dir warmup + ssd bytes");
        let etext = fs::read_to_string(&emb_report).expect("read emb report");
        let _ = fs::remove_dir_all(&dir);
        let warm_ssd = parse_stat_section(&etext, "[warmup]\n", "warmup_ssd_bytes_written");
        let meas_ssd = parse_stat_section(&etext, "[result]\n", "measure_ssd_bytes_written");
        assert!(
            warm_ssd > 0,
            "expected warmup_ssd_bytes_written > 0:\n{etext}"
        );
        assert!(
            meas_ssd > 0,
            "expected measure_ssd_bytes_written > 0:\n{etext}"
        );
    }

    // ----- Finding 5 (T-9.3 review 2): read-only misses and trace errors exit nonzero -----

    #[test]
    fn read_only_misses_fail_on_tcp_and_no_prefill_unless_allow_misses() {
        // 1. TCP read-only (cache and durable) against empty server must fail without --allow-misses.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        for extra in [&["--class", "cache"][..], &["--class", "durable"][..]] {
            let mut cmd = args(&[
                "ycsb",
                "--workload",
                "c",
                "--port",
                &port,
                "--keys",
                "20",
                "--seconds",
                "0.1",
                "--conns",
                "1",
            ]);
            cmd.extend(args(extra));
            let err = run(&cmd, &mut Vec::new()).expect_err("TCP read-only misses must fail");
            assert!(
                matches!(err, BenchError::Failed(ref m) if m.contains("miss") && m.contains("--allow-misses")),
                "{extra:?} -> {err:?}"
            );

            cmd.push("--allow-misses".to_string());
            run(&cmd, &mut Vec::new()).expect("--allow-misses permits TCP misses");
        }

        // 2. TCP read-only succeeds without --allow-misses when every key is populated.
        run(
            &args(&[
                "fill",
                "--port",
                &port,
                "--keys",
                "20",
                "--key-size",
                "16",
                "--value-size",
                "16",
                "--class",
                "durable",
            ]),
            &mut Vec::new(),
        )
        .expect("fill");
        run(
            &args(&[
                "ycsb",
                "--workload",
                "c",
                "--port",
                &port,
                "--keys",
                "20",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--class",
                "durable",
            ]),
            &mut Vec::new(),
        )
        .expect("populated TCP YCSB C succeeds with 0 misses");

        // 3. Embedded --no-prefill read-only fails on misses unless --allow-misses is given.
        let err = run(
            &args(&[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--no-prefill",
                "--keys",
                "20",
                "--seconds",
                "0.1",
                "--conns",
                "1",
            ]),
            &mut Vec::new(),
        )
        .expect_err("--no-prefill read-only misses must fail");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("miss")),
            "{err:?}"
        );
        run(
            &args(&[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--no-prefill",
                "--keys",
                "20",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--allow-misses",
            ]),
            &mut Vec::new(),
        )
        .expect("--no-prefill with --allow-misses succeeds");

        // 4. Undersized --ram-gb cache that evicts keys during prefill must STILL fail
        //    read-only without --allow-misses (Finding 5 point 2).
        let err = run(
            &args(&[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--ram-only",
                "--ram-gb",
                "0.008",
                "--keys",
                "3000",
                "--key-size",
                "16",
                "--value-size",
                "4096",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]),
            &mut Vec::new(),
        )
        .expect_err("undersized cache eviction must fail read-only without --allow-misses");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("cache GET miss")),
            "{err:?}"
        );
    }

    #[test]
    fn trace_cli_fails_nonzero_when_nothing_sent_or_err_full() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-f5-trace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        // 1. Empty trace file -> prints summary (sent=0) and exits Failed.
        let empty = dir.join("empty.csv");
        fs::write(&empty, b"").expect("write empty");
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        let err = run(
            &args(&["trace", "--file", empty.to_str().unwrap(), "--port", &port]),
            &mut out,
        )
        .expect_err("empty trace must fail");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("sent 0")),
            "{err:?}"
        );
        assert!(String::from_utf8(out).unwrap().contains("sent=0\n"));

        // 2. All-skipped trace file -> exits Failed.
        let skipped = dir.join("skipped.csv");
        fs::write(&skipped, b"1,k1,2,4,1,add,60\nbad,line\n").expect("write skipped");
        let err = run(
            &args(&[
                "trace",
                "--file",
                skipped.to_str().unwrap(),
                "--port",
                &port,
            ]),
            &mut Vec::new(),
        )
        .expect_err("all-skipped trace must fail");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("sent 0")),
            "{err:?}"
        );

        // 3. ErrFull on cache PUT -> prints summary (err_full=2) and exits Failed.
        let sets = dir.join("sets.csv");
        fs::write(&sets, b"1,k1,2,8,1,set,60\n1,k2,2,8,1,set,60\n").expect("write sets");
        *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
        let mut out = Vec::new();
        let err = run(
            &args(&["trace", "--file", sets.to_str().unwrap(), "--port", &port]),
            &mut out,
        )
        .expect_err("err_full trace must fail");
        let _ = fs::remove_dir_all(&dir);
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("ErrFull")),
            "{err:?}"
        );
        assert!(String::from_utf8(out).unwrap().contains("err_full=2\n"));
    }
}

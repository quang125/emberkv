//! Load generator (`docs/architecture.md` section 17, `docs/stages/stage-9.md`
//! T-9.1, `docs/stages/stage-5.md` T-5.6): `fill` loads keys, `stats` prints
//! shard counters, `mix` runs a configurable GET/PUT mix, `ycsb` runs YCSB
//! workloads A, B, C, D, and F, and `trace` replays Twitter cache-trace CSV
//! files. Supports closed-loop and open-loop pacing, mixed durable/cache
//! classes with configurable TTL distributions, optional result files with full
//! `STATS` snapshots, an in-process embedded mode backed by `emberkv-core` and
//! `emberkv-uring` without TCP, and `--proto <ember|resp>` (default `ember`)
//! for TCP `fill` and `mix` runs so one load generator can measure emberkv,
//! Redis, and Valkey.

#![forbid(unsafe_code)]

pub mod embedded;
pub mod fsync_floor;
pub mod hist;
pub mod record;
pub mod report;
pub mod resp;
pub mod trace;
pub mod workload;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Barrier, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::{Client, Reply};
use emberkv_hash::{Class, KEY_MAX, VAL_MAX};
use emberkv_proto::Status;
use emberkv_uring::sys::CpuTime;

use emberkv_proto as _;

use crate::embedded::{EmbeddedCfg, EmbeddedSession, EmbeddedStore, DEFAULT_RAM_GB_PER_SHARD};
use crate::fsync_floor::{
    run_fsync_floor, FloorMode, FsyncFloorCfg, DEFAULT_BLOCK_SIZE, DEFAULT_ITERS,
};
use crate::hist::Histogram;
use crate::record::{
    classify_value, versioned_value, RecordTable, VerifyOutcome, MIN_RECORD_VALUE_SIZE,
};
use crate::report::{collect_tcp_stats, format_hit_rate, format_us, RunReport, StatsSnapshot};
use crate::resp::{RespClient, RespReply};
use crate::trace::{replay_trace, TraceCfg, DEFAULT_MAX_SECONDS, DEFAULT_SPEED};
use crate::workload::{
    choose_class, digits, key_for, value_for, Mode, Rng, TtlDist, Workload, Zipf, SEED,
    WARMUP_SEED_SALT,
};

/// Exit code of a bad command line.
pub const EXIT_USAGE: i32 = 2;
/// Exit code of a run that failed.
pub const EXIT_FAILURE: i32 = 1;

/// How to run the program, printed on a bad command line.
pub const USAGE: &str = "usage:
  emberkv-bench fill --port <base port> [--host <host>] [--proto ember|resp] --keys <n> --key-size <bytes> --value-size <bytes> [--class cache|durable] [--record <path>] [--record-seed <u64>]
  emberkv-bench stats --port <base port> [--host <host>] [--shard <id|all>]
  emberkv-bench mix  (--port <base port> [--host <host>] | --embedded [--ram-gb <gib>] [--shards <n>] [--max-keys <n>] [--hash-seed <s>] [--ram-only | --dir <path>] [--no-prefill])
                     [--proto ember|resp]
                       resp is TCP only (single port); accepts --class cache (or --durable-pct 0)
                       and --class durable (plain SET; server durability config); --record and
                       --per-shard are usage errors and emberkv STATS are reported as absent
                     --keys <n> --get-pct <0..100> (--seconds <s> | --ops <n>) (--conns <c> | --threads <t>) --zipf <theta>
                     [--warmup-seconds <s, default 0>] [--warmup-min-seconds <s, default 0>]
                     [--warmup-max-seconds <s, default 20 * warmup-seconds>]
                       warm-up runs for at least the minimum in whole windows and needs 3 stable windows in a row
                     [--drive-stat <path>]
                     [--allow-misses]   read-only runs: permit GETs that miss, but not a run in which every
                                          GET misses (that is --allow-all-miss)
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>]
                     [--class cache|durable | --durable-pct <0..100>]
                     [--cache-keys <n>] [--ttl <0|none|s|min..max|t:w,...>]
                       ttl granularity: emberkv expires on whole wall-clock seconds, so an
                       entry lives between ttl-1 and ttl seconds; --proto resp sends PX ms
                       and keeps the full ttl. Do not compare hit_ratio across them with
                       TTLs of a few seconds
                     [--mode closed|open] [--rate <ops/s>]
                     [--pin-cores <c1,c2,...|a-b>] [--per-shard]
                     [--record <path>] [--allow-err-full] [--allow-all-miss]
                     [--seed <u64>] [--out <path>]
                       every run prints hit_ratio=<GET hits / GETs> (na without GETs); a miss
                       is a cheap operation, so compare throughput only at similar ratios
                     [--pipeline <1..=1023, default 1>]
                       above 1 (TCP, closed loop only) each thread sends that many requests as one
                       batch; the latency of a request is from right before batch encoding until
                       the client has read its own reply (on multi-shard emberkv, replies are
                       drained shard by shard, so higher-numbered shards wait behind earlier ones)
  emberkv-bench ycsb --workload <a|b|c|d|f>
                     (--port <base port> [--host <host>] | --embedded [--ram-gb <gib>] [--shards <n>] [--max-keys <n>] [--hash-seed <s>] [--ram-only | --dir <path>] [--no-prefill])
                     --keys <n> --seconds <s> (--conns <c> | --threads <t>) [--zipf <theta, default 0.99>]
                     [--warmup-seconds <s, default 0>] [--warmup-min-seconds <s, default 0>]
                     [--warmup-max-seconds <s, default 20 * warmup-seconds>]
                       warm-up runs for at least the minimum in whole windows and needs 3 stable windows in a row
                     [--fixed-warmup-seconds <s>]  fixed warm-up and 5-second throughput samples for H5
                     [--drive-stat <path>]
                     [--allow-misses]   read-only runs: permit GETs that miss, but not a run in which every
                                          GET misses (that is --allow-all-miss)
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>]
                     [--class cache|durable | --durable-pct <0..100>]
                     [--ttl <0|none|s|min..max|t:w,...>]
                       emberkv expires on whole seconds: an entry lives ttl-1 to ttl seconds
                     [--mode closed|open] [--rate <ops/s>]
                     [--pin-cores <c1,c2,...|a-b>] [--per-shard]
                     [--seed <u64>] [--out <path>]
  emberkv-bench trace --file <path> --port <base port> [--host <host>]
                      [--speed <factor, default 1.0>] [--max-seconds <s, default 86400; 0=all>]
  emberkv-bench verify --port <base port> [--host <host>] --record <path>
                       [--sample <n, default 0 (all)>] [--seed <u64>] [--batch <n, default 256>]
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
/// Default pipelined GET batch size for `verify`.
const VERIFY_BATCH_DEFAULT: usize = 256;
/// Periodic checkpoint interval (keys) while `fill --record` runs.
const RECORD_FILL_SAVE_EVERY: u64 = 100_000;
/// Largest `mix --pipeline`: a batch may go to one shard as a whole, and a
/// connection allows 1 024 unanswered requests (`docs/protocol.md` section 5).
const PIPELINE_MAX: usize = 1023;

/// Flags shared by `mix` and `ycsb` (value flags).
const RUN_VALUE_FLAGS: &[&str] = &[
    "host",
    "port",
    "keys",
    "cache-keys",
    "warmup-seconds",
    "warmup-min-seconds",
    "warmup-max-seconds",
    "drive-stat",
    "seconds",
    "ops",
    "conns",
    "threads",
    "zipf",
    "key-size",
    "value-size",
    "class",
    "durable-pct",
    "ttl",
    "mode",
    "rate",
    "pin-cores",
    "record",
    "seed",
    "out",
    "ram-gb",
    "shards",
    "max-keys",
    "hash-seed",
    "dir",
];

/// Consecutive warm-up windows required to declare steady state (T-9.2 item 3).
const WARMUP_STABLE_WINDOWS: usize = 3;
/// Maximum allowed relative spread `((max - min) / mean) * 100` across the
/// consecutive warm-up windows (T-9.2 item 3).
const WARMUP_STABLE_SPREAD_PCT: f64 = 5.0;
/// Default multiplier from `--warmup-seconds` to `--warmup-max-seconds`.
const WARMUP_DEFAULT_MAX_MULTIPLIER: f64 = 20.0;
/// Linux `/sys/block/<dev>/stat` sector unit in bytes.
const SECTOR_BYTES: u64 = 512;
/// Open-loop spin lead time before a scheduled send deadline (F1).
const OPEN_SPIN_LEAD: Duration = Duration::from_micros(300);
/// Open-loop pacing error threshold: sends starting later than this after
/// their schedule increment `late_starts` (F1).
const LATE_START_THRESHOLD: Duration = Duration::from_micros(20);

/// Boolean flags shared by `mix` and `ycsb`.
const RUN_BOOL_FLAGS: &[&str] = &[
    "embedded",
    "ram-only",
    "no-prefill",
    "per-shard",
    "allow-err-full",
    "allow-all-miss",
    "allow-misses",
];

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
            write_lines(out, &[("filled", done.to_string())])?;
            if cfg.proto == Proto::Resp && cfg.class == Class::Durable {
                if let Err(e) = writeln!(out, "resp_class=durable durability=server_config") {
                    return failed(format!("cannot write the result: {e}"));
                }
                out.flush()
                    .or_else(|e| failed(format!("cannot write the result: {e}")))?;
            }
            Ok(())
        }
        "stats" => {
            let flags = Flags::parse(rest, &["host", "port", "shard"], &[])?;
            let mut client = Target::from(&flags)?.connect()?;
            match flags.text("shard") {
                None => {
                    let text = match client.stats(0) {
                        Ok(t) => t,
                        Err(e) => return failed(format!("STATS: {e}")),
                    };
                    out.write_all(text.as_bytes())
                        .or_else(|e| failed(format!("cannot write the result: {e}")))
                }
                Some("all") => {
                    let all = collect_tcp_stats(&mut client).map_err(BenchError::Failed)?;
                    for (shard, text) in all {
                        if let Err(e) = writeln!(out, "[shard={shard}]") {
                            return failed(format!("cannot write the result: {e}"));
                        }
                        if let Err(e) = out.write_all(text.as_bytes()) {
                            return failed(format!("cannot write the result: {e}"));
                        }
                        if !text.ends_with('\n') {
                            if let Err(e) = writeln!(out) {
                                return failed(format!("cannot write the result: {e}"));
                            }
                        }
                    }
                    out.flush()
                        .or_else(|e| failed(format!("cannot write the result: {e}")))
                }
                Some(raw) => {
                    let shard: u16 = raw
                        .parse()
                        .map_err(|_| BenchError::Usage(format!("--shard: `{raw}` is invalid")))?;
                    let text = match client.stats(shard) {
                        Ok(t) => t,
                        Err(e) => return failed(format!("STATS shard {shard}: {e}")),
                    };
                    out.write_all(text.as_bytes())
                        .or_else(|e| failed(format!("cannot write the result: {e}")))
                }
            }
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
                    ("speed", format!("{}", cfg.speed)),
                    ("replayed_s", s.span_s.to_string()),
                    ("behind_s", format!("{:.3}", s.behind_s)),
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
        "verify" => {
            let cfg = VerifyCfg::parse(rest)?;
            let s = verify(&cfg)?;
            write_lines(
                out,
                &[
                    ("checked", s.checked.to_string()),
                    ("ok", s.ok.to_string()),
                    ("lost", s.lost.to_string()),
                    ("old", s.old.to_string()),
                    ("wrong", s.wrong.to_string()),
                    ("corrupt", s.corrupt.to_string()),
                    ("errors", s.errors.to_string()),
                ],
            )?;
            if s.has_failures() {
                let detail = if s.samples.is_empty() {
                    String::new()
                } else {
                    format!("; first: {}", s.samples.join("; "))
                };
                return failed(format!(
                    "verify found failures: lost={} old={} wrong={} corrupt={} errors={}{detail}",
                    s.lost, s.old, s.wrong, s.corrupt, s.errors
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
            params: spec.params(r.nshards, r.ram_gb),
            client_connections: r.client_connections,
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
            err_full: r.err_full,
            err_corrupt: r.err_corrupt,
            latency_over_100s: r.over_max,
            cpu_time: r.cpu_time,
            pacing: r.pacing,
            late_starts: r.late_starts,
            shard_ops: if spec.proto == Proto::Resp {
                Vec::new()
            } else {
                r.shard_ops.clone()
            },
            warmup_windows: r.warmup_windows.clone(),
            measure_windows: r.measure_windows.clone(),
            warmup_elapsed_s: r.warmup_elapsed_s,
            warmup_stable_spread_pct: r.warmup_stable_spread_pct,
            warmup_ssd_bytes_written: r.warmup_ssd_bytes_written,
            measure_ssd_bytes_written: r.measure_ssd_bytes_written,
            warmup_device_bytes_written: r.warmup_device_bytes_written,
            measure_device_bytes_written: r.measure_device_bytes_written,
            shutdown_device_bytes_written: r.shutdown_device_bytes_written,
            stats_before: r.stats_before.clone(),
            stats_after: r.stats_after.clone(),
            resp_durable: spec.proto == Proto::Resp && spec.durable_pct == 100,
            emberkv_stats_absent: spec.proto == Proto::Resp,
            info_before: r.info_before.clone(),
            info_after: r.info_after.clone(),
        };
        if let Err(e) = report.write_to(path) {
            return failed(e);
        }
    }
    let mut summary = vec![
        ("ops_per_s".to_string(), format!("{:.0}", r.ops_per_s)),
        ("p50_us".to_string(), format_us(r.p50_us)),
        ("p99_us".to_string(), format_us(r.p99_us)),
        ("p999_us".to_string(), format_us(r.p999_us)),
    ];
    if r.over_max > 0 {
        summary.push(("latency_over_100s".to_string(), r.over_max.to_string()));
    }
    if let Some(late) = r.late_starts {
        summary.push(("late_starts".to_string(), late.to_string()));
    }
    // A miss costs less than a hit, so the ratio stands next to the throughput.
    summary.push((
        "hit_ratio".to_string(),
        format_hit_rate(r.hit_cache + r.hit_durable, r.miss_cache + r.miss_durable),
    ));
    if spec.per_shard {
        for (shard, rate) in r.shard_ops_per_s.iter().enumerate() {
            summary.push((format!("shard_{shard}_ops_per_s"), format!("{rate:.0}")));
        }
    }
    if spec.allow_err_full {
        summary.push(("err_full".to_string(), r.err_full.to_string()));
        summary.push(("err_corrupt".to_string(), r.err_corrupt.to_string()));
    }
    for (name, value) in &summary {
        if let Err(e) = writeln!(out, "{name}={value}") {
            return failed(format!("cannot write the result: {e}"));
        }
    }
    if spec.proto == Proto::Resp && spec.durable_pct == 100 {
        if let Err(e) = writeln!(out, "resp_class=durable durability=server_config") {
            return failed(format!("cannot write the result: {e}"));
        }
    }
    out.flush()
        .or_else(|e| failed(format!("cannot write the result: {e}")))?;
    // Misses stay out of the result lines but must not stay unseen.
    if r.miss_cache + r.miss_durable > 0 {
        eprintln!(
            "emberkv-bench: GET misses: miss_cache={} of {} miss_durable={} of {}",
            r.miss_cache,
            r.hit_cache + r.miss_cache,
            r.miss_durable,
            r.hit_durable + r.miss_durable,
        );
    }
    Ok(())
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

/// Wire protocol spoken over TCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proto {
    Ember,
    Resp,
}

impl Proto {
    fn parse(text: &str) -> Result<Proto, BenchError> {
        match text {
            "ember" => Ok(Proto::Ember),
            "resp" => Ok(Proto::Resp),
            other => usage(format!("--proto: `{other}` is neither ember nor resp")),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Proto::Ember => "ember",
            Proto::Resp => "resp",
        }
    }
}

fn proto_of(flags: &Flags) -> Result<Proto, BenchError> {
    match flags.text("proto") {
        None => Ok(Proto::Ember),
        Some(t) => Proto::parse(t),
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

    fn connect_resp(&self) -> Result<RespClient, BenchError> {
        match RespClient::connect(&self.host, self.port) {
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
            for f in ["max-keys", "hash-seed"] {
                if flags.text(f).is_some() {
                    return usage(format!(
                        "--{f} cannot be used with --dir: the store keeps it in its superblock"
                    ));
                }
            }
        }
        let requested_shards: Option<u16> = flags.optional("shards")?;
        if requested_shards == Some(0) {
            return usage("--shards must be at least 1");
        }
        let shards: u16 = requested_shards.unwrap_or(1);
        let expected_shards = if dir.is_some() {
            requested_shards
        } else {
            None
        };
        let ram_gb_opt: Option<f64> = flags.optional("ram-gb")?;
        let ram_gb_explicit = ram_gb_opt.is_some();
        let ram_gb: f64 = ram_gb_opt.unwrap_or(DEFAULT_RAM_GB_PER_SHARD * f64::from(shards));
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
            ram_gb_explicit,
            shards,
            expected_shards,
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

fn threads_of(flags: &Flags) -> Result<usize, BenchError> {
    let has_conns = flags.text("conns").is_some();
    let has_threads = flags.text("threads").is_some();
    if has_conns && has_threads {
        return usage("--threads and --conns cannot be used together");
    }
    let (name, count): (&str, usize) = if has_threads {
        ("threads", flags.require("threads")?)
    } else if has_conns {
        ("conns", flags.require("conns")?)
    } else {
        return usage("missing --conns (or --threads)");
    };
    if count == 0 || count > 4096 {
        return usage(format!("--{name} must be 1..=4096"));
    }
    Ok(count)
}

/// Parses a comma-separated list of CPU core IDs and inclusive ranges (`a-b`),
/// e.g. `"8,9,10-15"`.
fn parse_core_list(text: &str) -> Result<Vec<usize>, BenchError> {
    if text.is_empty() {
        return usage("--pin-cores must not be empty");
    }
    let mut cores = Vec::new();
    for part in text.split(',') {
        if part.is_empty() {
            return usage(format!("--pin-cores: empty item in `{text}`"));
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            let start: usize = start_s
                .parse()
                .map_err(|_| BenchError::Usage(format!("--pin-cores: invalid core `{start_s}`")))?;
            let end: usize = end_s
                .parse()
                .map_err(|_| BenchError::Usage(format!("--pin-cores: invalid core `{end_s}`")))?;
            if start > end {
                return usage(format!("--pin-cores: range `{part}` has start > end"));
            }
            let len = end - start + 1;
            if cores.len().saturating_add(len) > 4096 {
                return usage("--pin-cores lists more than 4096 cores");
            }
            for c in start..=end {
                cores.push(c);
            }
        } else {
            let c: usize = part
                .parse()
                .map_err(|_| BenchError::Usage(format!("--pin-cores: invalid core `{part}`")))?;
            if cores.len() >= 4096 {
                return usage("--pin-cores lists more than 4096 cores");
            }
            cores.push(c);
        }
    }
    Ok(cores)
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
    proto: Proto,
    keys: u64,
    key_size: usize,
    value_size: usize,
    class: Class,
    record: Option<PathBuf>,
    record_seed: u64,
}

impl FillCfg {
    fn parse(args: &[String]) -> Result<FillCfg, BenchError> {
        let flags = Flags::parse(
            args,
            &[
                "host",
                "port",
                "proto",
                "keys",
                "key-size",
                "value-size",
                "class",
                "record",
                "record-seed",
            ],
            &[],
        )?;
        let proto = proto_of(&flags)?;
        let record = flags.text("record").map(PathBuf::from);
        let record_seed: u64 = flags.optional("record-seed")?.unwrap_or(SEED);
        let cfg = FillCfg {
            target: Target::from(&flags)?,
            proto,
            keys: flags.require("keys")?,
            key_size: flags.require("key-size")?,
            value_size: flags.require("value-size")?,
            class: class_of(&flags)?,
            record,
            record_seed,
        };
        check_sizes(cfg.keys, cfg.key_size, cfg.value_size)?;
        if cfg.proto == Proto::Resp {
            if cfg.record.is_some() {
                return usage("--record cannot be used with --proto resp");
            }
            if flags.text("record-seed").is_some() {
                return usage("--record-seed cannot be used with --proto resp");
            }
        }
        if cfg.record.is_some() {
            if cfg.class != Class::Durable {
                return usage("--record in fill requires --class durable");
            }
            if cfg.value_size < MIN_RECORD_VALUE_SIZE {
                return usage(format!(
                    "--record requires --value-size >= {MIN_RECORD_VALUE_SIZE}"
                ));
            }
        }
        Ok(cfg)
    }
}

/// PUTs keys `0..keys` in batches; returns how many were stored. Any reply
/// that is not `OK` fails the run. When `--record <path>` is given, writes
/// versioned values and persists confirmed keys atomically so an interrupted
/// fill can resume without losing progress.
fn fill(cfg: &FillCfg) -> Result<u64, BenchError> {
    let stop = if cfg.record.is_some() {
        emberkv_uring::sys::stop_flag().ok()
    } else {
        None
    };
    fill_stoppable(cfg, stop)
}

fn fill_stoppable(cfg: &FillCfg, stop: Option<&AtomicBool>) -> Result<u64, BenchError> {
    if cfg.proto == Proto::Resp {
        let mut client = cfg.target.connect_resp()?;
        let mut next = 0u64;
        while next < cfg.keys {
            if stop.is_some_and(|f| f.load(Ordering::Acquire)) {
                return failed("fill interrupted by signal");
            }
            let end = cfg.keys.min(next + FILL_BATCH as u64);
            let mut pipe = client.pipeline();
            for i in next..end {
                pipe.set(
                    &key_for(i, cfg.key_size),
                    &value_for(i, cfg.value_size),
                    None,
                );
            }
            let replies = match pipe.finish() {
                Ok(r) => r,
                Err(e) => return failed(format!("batch at key {next}: {e}")),
            };
            for (i, r) in (next..end).zip(&replies) {
                match r {
                    RespReply::Simple(s) if s.as_ref() == "OK" => {}
                    RespReply::Error(msg) => {
                        return failed(format!("PUT of key {i} answered -{msg}"));
                    }
                    other => {
                        return failed(format!(
                            "PUT of key {i} answered unexpected reply {other:?}"
                        ));
                    }
                }
            }
            next = end;
        }
        return Ok(next);
    }

    let mut client = cfg.target.connect()?;
    if let Some(path) = &cfg.record {
        let rec = if path.exists() {
            let loaded = RecordTable::load_complete(path).map_err(BenchError::Failed)?;
            if loaded.keys() != cfg.keys
                || loaded.key_size() != cfg.key_size
                || loaded.value_size() != cfg.value_size
            {
                return failed(format!(
                    "existing record {} has (keys={}, key_size={}, value_size={}), \
                     expected ({}, {}, {})",
                    path.display(),
                    loaded.keys(),
                    loaded.key_size(),
                    loaded.value_size(),
                    cfg.keys,
                    cfg.key_size,
                    cfg.value_size
                ));
            }
            loaded
        } else {
            RecordTable::new(cfg.keys, cfg.key_size, cfg.value_size, cfg.record_seed)
                .map_err(BenchError::Failed)?
        };
        let seed = rec.seed();
        let mut since_save = 0u64;
        let mut pending: Vec<u64> = Vec::with_capacity(FILL_BATCH);
        let mut i = 0u64;
        let mut fill_err: Option<BenchError> = None;

        rec.mark_open(path).map_err(BenchError::Failed)?;
        while i < cfg.keys {
            if stop.is_some_and(|f| f.load(Ordering::Acquire)) {
                fill_err = Some(BenchError::Failed("fill interrupted by signal".into()));
                break;
            }
            pending.clear();
            while i < cfg.keys && pending.len() < FILL_BATCH {
                let (confirmed, attempted) = rec.state(i);
                if confirmed == 0 {
                    // A write left in flight by an earlier run is classified
                    // before this run writes over it.
                    if attempted > 0 {
                        match resolve_by_get(&mut client, &rec, cfg, i) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(msg) => {
                                fill_err = Some(BenchError::Failed(msg));
                                break;
                            }
                        }
                    }
                    pending.push(i);
                }
                i += 1;
            }
            if fill_err.is_some() {
                break;
            }
            if pending.is_empty() {
                break;
            }
            let mut pipe = client.pipeline();
            for &k in &pending {
                let _ = rec.begin_put(k).map_err(BenchError::Failed)?;
                pipe.put(
                    cfg.class,
                    &key_for(k, cfg.key_size),
                    &versioned_value(seed, k, 1, cfg.value_size),
                    0,
                );
            }
            let replies = match pipe.finish() {
                Ok(r) => r,
                Err(e) => {
                    fill_err = Some(BenchError::Failed(format!(
                        "batch at key {}: {e}",
                        pending[0]
                    )));
                    break;
                }
            };
            for (&k, r) in pending.iter().zip(&replies) {
                if r.status != Status::Ok {
                    rec.abort_put_rejected(k, 0);
                    if fill_err.is_none() {
                        fill_err = Some(BenchError::Failed(format!(
                            "PUT of key {k} answered {:?}",
                            r.status
                        )));
                    }
                } else {
                    rec.commit_put(k, 1);
                    since_save += 1;
                }
            }
            if fill_err.is_some() {
                break;
            }
            if since_save >= RECORD_FILL_SAVE_EVERY {
                rec.save_atomic(path).map_err(BenchError::Failed)?;
                since_save = 0;
            }
        }
        rec.close();
        rec.save_atomic(path).map_err(BenchError::Failed)?;
        if fill_err.is_none() && stop.is_some_and(|f| f.load(Ordering::Acquire)) {
            fill_err = Some(BenchError::Failed("fill interrupted by signal".into()));
        }
        if let Some(err) = fill_err {
            return Err(err);
        }
        return Ok(rec.confirmed_key_count());
    }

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

/// Reads a key whose first write was in flight and settles it in the record.
/// `Ok(true)` if the write had landed.
fn resolve_by_get(
    client: &mut Client,
    rec: &RecordTable,
    cfg: &FillCfg,
    key_id: u64,
) -> Result<bool, String> {
    let got = client
        .get(cfg.class, &key_for(key_id, cfg.key_size))
        .map_err(|e| format!("GET (in-flight resolve) of key {key_id}: {e}"))?
        .map_err(|s| format!("GET (in-flight resolve) of key {key_id} answered {s:?}"))?;
    resolve_checked(rec, key_id, got.as_deref())
}

/// Settles the in-flight write of `key_id` from what the server holds, unless
/// that is neither of the two values the record allows. `Ok(true)` if the
/// write had landed. A bad value leaves the record as it is, as evidence.
fn resolve_checked(rec: &RecordTable, key_id: u64, got: Option<&[u8]>) -> Result<bool, String> {
    let (confirmed, attempted) = rec.state(key_id);
    let outcome = classify_value(
        rec.seed(),
        key_id,
        rec.value_size(),
        confirmed,
        attempted,
        got,
    );
    if let Some(what) = violation(outcome, confirmed) {
        return Err(format!(
            "durable key {key_id} with a write in flight {what}"
        ));
    }
    let want = versioned_value(rec.seed(), key_id, u64::from(attempted), rec.value_size());
    let landed = got == Some(want.as_slice());
    rec.resolve_in_flight(key_id, landed);
    Ok(landed)
}

/// What is wrong with a durable value, if anything.
fn violation(outcome: VerifyOutcome, confirmed: u32) -> Option<String> {
    match outcome {
        VerifyOutcome::Ok => None,
        VerifyOutcome::Lost => Some(format!("lost confirmed version {confirmed}")),
        VerifyOutcome::Old { got_ver, confirmed } => Some(format!(
            "returned old version {got_ver} < confirmed {confirmed}"
        )),
        VerifyOutcome::Wrong { got_ver } => {
            Some(format!("returned wrong value (got_ver={got_ver:?})"))
        }
    }
}

// ---------------------------------------------------------------------------
// verify
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifyCfg {
    target: Target,
    record: PathBuf,
    sample: u64,
    seed: u64,
    batch: usize,
}

impl VerifyCfg {
    fn parse(args: &[String]) -> Result<VerifyCfg, BenchError> {
        let flags = Flags::parse(
            args,
            &["host", "port", "record", "sample", "seed", "batch"],
            &[],
        )?;
        let record_text = flags
            .text("record")
            .ok_or_else(|| BenchError::Usage("missing --record".into()))?;
        if record_text.is_empty() {
            return usage("--record must not be empty");
        }
        let sample: u64 = flags.optional("sample")?.unwrap_or(0);
        let seed: u64 = flags.optional("seed")?.unwrap_or(SEED);
        let batch: usize = flags.optional("batch")?.unwrap_or(VERIFY_BATCH_DEFAULT);
        if batch == 0 || batch > FILL_BATCH {
            return usage(format!("--batch must be 1..={FILL_BATCH}"));
        }
        Ok(VerifyCfg {
            target: Target::from(&flags)?,
            record: PathBuf::from(record_text),
            sample,
            seed,
            batch,
        })
    }
}

/// Summary of verifying sampled durable keys against a [`RecordTable`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct VerifySummary {
    checked: u64,
    ok: u64,
    lost: u64,
    old: u64,
    wrong: u64,
    corrupt: u64,
    errors: u64,
    samples: Vec<String>,
}

impl VerifySummary {
    fn has_failures(&self) -> bool {
        self.lost > 0 || self.old > 0 || self.wrong > 0 || self.corrupt > 0 || self.errors > 0
    }

    fn note(&mut self, msg: String) {
        if self.samples.len() < 5 {
            self.samples.push(msg);
        }
    }
}

fn verify(cfg: &VerifyCfg) -> Result<VerifySummary, BenchError> {
    let rec = RecordTable::load_complete(&cfg.record).map_err(BenchError::Failed)?;
    let confirmed_total = rec.confirmed_key_count();
    if confirmed_total == 0 {
        return failed(format!(
            "record {} has 0 confirmed keys to verify",
            cfg.record.display()
        ));
    }
    let mut client = cfg.target.connect()?;
    let mut summary = VerifySummary::default();
    let mut batch_items: Vec<(u64, u32, u32)> = Vec::with_capacity(cfg.batch);
    let key_size = rec.key_size();
    let value_size = rec.value_size();
    let seed = rec.seed();

    let flush_batch = |client: &mut Client,
                       items: &mut Vec<(u64, u32, u32)>,
                       summary: &mut VerifySummary|
     -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }
        let mut pipe = client.pipeline();
        for &(key_id, _, _) in items.iter() {
            pipe.get(Class::Durable, &key_for(key_id, key_size));
        }
        let replies = pipe
            .finish()
            .map_err(|e| format!("verify batch at key {}: {e}", items[0].0))?;
        for (&(key_id, confirmed, attempted), reply) in items.iter().zip(&replies) {
            summary.checked += 1;
            match reply.status {
                Status::Ok => {
                    match classify_value(
                        seed,
                        key_id,
                        value_size,
                        confirmed,
                        attempted,
                        Some(&reply.payload),
                    ) {
                        VerifyOutcome::Ok => summary.ok += 1,
                        VerifyOutcome::Lost => {
                            summary.lost += 1;
                            summary.note(format!("key={key_id} kind=lost confirmed={confirmed}"));
                        }
                        VerifyOutcome::Old { got_ver, confirmed } => {
                            summary.old += 1;
                            summary.note(format!(
                                "key={key_id} kind=old got_ver={got_ver} confirmed={confirmed}"
                            ));
                        }
                        VerifyOutcome::Wrong { got_ver } => {
                            summary.wrong += 1;
                            summary.note(format!(
                                "key={key_id} kind=wrong got_ver={got_ver:?} confirmed={confirmed} attempted={attempted} len={}",
                                reply.payload.len()
                            ));
                        }
                    }
                }
                Status::NotFound => {
                    match classify_value(seed, key_id, value_size, confirmed, attempted, None) {
                        VerifyOutcome::Ok => summary.ok += 1,
                        VerifyOutcome::Lost => {
                            summary.lost += 1;
                            summary.note(format!("key={key_id} kind=lost confirmed={confirmed}"));
                        }
                        VerifyOutcome::Old { .. } | VerifyOutcome::Wrong { .. } => {
                            summary.wrong += 1;
                        }
                    }
                }
                Status::ErrCorrupt => {
                    summary.corrupt += 1;
                    summary.note(format!("key={key_id} kind=corrupt status=ErrCorrupt"));
                }
                other => {
                    summary.errors += 1;
                    summary.note(format!("key={key_id} kind=error status={other:?}"));
                }
            }
        }
        items.clear();
        Ok(())
    };

    rec.for_each_sampled_confirmed(cfg.sample, cfg.seed, |key_id, confirmed, attempted| {
        batch_items.push((key_id, confirmed, attempted));
        if batch_items.len() >= cfg.batch {
            flush_batch(&mut client, &mut batch_items, &mut summary)?;
        }
        Ok(())
    })
    .map_err(BenchError::Failed)?;

    flush_batch(&mut client, &mut batch_items, &mut summary).map_err(BenchError::Failed)?;
    Ok(summary)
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
    proto: Proto,
    keys: u64,
    cache_keys: u64,
    get_pct: u8,
    durable_pct: u8,
    ttl: TtlDist,
    warmup_seconds: f64,
    warmup_min_seconds: f64,
    fixed_warmup: Option<Duration>,
    seconds: Option<f64>,
    ops: Option<u64>,
    warmup_max_seconds: f64,
    drive_stat: Option<PathBuf>,
    allow_misses: bool,
    conns: usize,
    mode: Mode,
    zipf: f64,
    key_size: usize,
    value_size: usize,
    pin_cores: Vec<usize>,
    pin_cores_spec: Option<String>,
    per_shard: bool,
    record: Option<PathBuf>,
    allow_err_full: bool,
    /// A read-only run may miss every GET (protocol checks on an empty store).
    allow_all_miss: bool,
    seed: u64,
    out_path: Option<PathBuf>,
    /// Requests each thread sends as one batch; 1 is one request at a time.
    pipeline: usize,
}

impl RunSpec {
    fn parse_mix(args: &[String]) -> Result<RunSpec, BenchError> {
        let mut allowed = RUN_VALUE_FLAGS.to_vec();
        allowed.push("get-pct");
        allowed.push("pipeline");
        allowed.push("proto");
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
        allowed.push("fixed-warmup-seconds");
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
        let cache_keys: u64 = flags.optional("cache-keys")?.unwrap_or(keys);
        check_sizes(cache_keys, key_size, value_size)?;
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
        let warmup_min_seconds = flags.optional::<f64>("warmup-min-seconds")?.unwrap_or(0.0);
        if !(0.0..=warmup_max_seconds).contains(&warmup_min_seconds)
            || (warmup_min_seconds > 0.0
                && (warmup_min_seconds / warmup_seconds - 1e-9).ceil()
                    > (warmup_max_seconds / warmup_seconds + 1e-9).floor())
        {
            return usage("--warmup-min-seconds must fit in whole warm-up windows before --warmup-max-seconds");
        }
        let fixed_warmup = if let Some(s) = flags.optional::<f64>("fixed-warmup-seconds")? {
            if !(1e-6..=86400.0).contains(&s) {
                return usage("--fixed-warmup-seconds must be in 0.000001..=86400");
            }
            if ["warmup-seconds", "warmup-min-seconds", "warmup-max-seconds"]
                .iter()
                .any(|name| flags.text(name).is_some())
            {
                return usage(
                    "--fixed-warmup-seconds cannot be combined with stability warm-up flags",
                );
            }
            Some(Duration::from_secs_f64(s))
        } else {
            None
        };
        let drive_stat = match flags.text("drive-stat") {
            Some("") => return usage("--drive-stat must not be empty"),
            Some(p) => Some(PathBuf::from(p)),
            None => None,
        };
        let allow_misses = flags.flag("allow-misses");
        let seconds: Option<f64> = flags.optional("seconds")?;
        let ops: Option<u64> = flags.optional("ops")?;
        match (seconds, ops) {
            (Some(_), Some(_)) => return usage("--seconds and --ops cannot be used together"),
            (None, None) => return usage("missing --seconds (or --ops)"),
            (Some(s), None) => {
                if !(s.is_finite() && s > 0.0 && s <= 1e6) {
                    return usage("--seconds must be a positive number");
                }
            }
            (None, Some(n)) => {
                if n == 0 {
                    return usage("--ops must be at least 1");
                }
            }
        }
        let conns = threads_of(flags)?;
        if !(zipf.is_finite() && zipf >= 0.0) {
            return usage("--zipf must be 0 or more");
        }
        let durable_pct = durable_pct_of(flags)?;
        let ttl = match flags.text("ttl") {
            Some(t) => TtlDist::parse(t).map_err(BenchError::Usage)?,
            None => TtlDist::None,
        };
        let mode = mode_of(flags)?;
        if ops.is_some() && matches!(mode, Mode::Open { .. }) {
            return usage("--ops cannot be used with --mode open");
        }
        let (pin_cores, pin_cores_spec) = match flags.text("pin-cores") {
            Some(raw) => (parse_core_list(raw)?, Some(raw.to_string())),
            None => (Vec::new(), None),
        };
        let per_shard = flags.flag("per-shard");
        let allow_err_full = flags.flag("allow-err-full");
        let allow_all_miss = flags.flag("allow-all-miss");
        let proto = proto_of(flags)?;
        let record = flags.text("record").map(PathBuf::from);
        if proto == Proto::Resp {
            if flags.flag("embedded") {
                return usage("--proto resp requires TCP mode (--port), not --embedded");
            }
            if record.is_some() {
                return usage("--record cannot be used with --proto resp");
            }
            if per_shard {
                return usage("--per-shard cannot be used with --proto resp");
            }
            if flags.text("durable-pct").is_some() && durable_pct > 0 {
                return usage(
                    "--durable-pct > 0 cannot be used with --proto resp; use --class cache or --class durable",
                );
            }
        }
        if record.is_some() {
            if durable_pct == 0 {
                return usage(
                    "--record requires durable operations (--class durable or --durable-pct > 0)",
                );
            }
            if value_size < MIN_RECORD_VALUE_SIZE {
                return usage(format!(
                    "--record requires --value-size >= {MIN_RECORD_VALUE_SIZE}"
                ));
            }
            if workload == Some(Workload::D) {
                return usage("--record cannot be used with YCSB workload D");
            }
        }
        let seed: u64 = flags.optional("seed")?.unwrap_or(SEED);
        let out_path = flags.text("out").map(PathBuf::from);
        let target = TargetCfg::from_flags(flags, keys, durable_pct)?;
        if record.is_some() && matches!(&target, TargetCfg::Embedded(e) if e.prefill) {
            // The prefill writes unversioned values the record knows nothing of.
            return usage("--record with --embedded needs --no-prefill");
        }
        let pipeline: usize = flags.optional("pipeline")?.unwrap_or(1);
        if fixed_warmup.is_some()
            && (!seconds.is_some_and(|s| (1e-6..=86400.0).contains(&s))
                || !matches!(mode, Mode::Closed)
                || pipeline != 1)
        {
            return usage("--fixed-warmup-seconds requires --seconds in 0.000001..=86400, closed loop and pipeline depth 1");
        }
        if !(1..=PIPELINE_MAX).contains(&pipeline) {
            return usage(format!("--pipeline must be 1..={PIPELINE_MAX}"));
        }
        if pipeline > 1 {
            // The batched loop keeps no record and stops by time only.
            if record.is_some() {
                return usage("--pipeline cannot be used with --record");
            }
            if ops.is_some() {
                return usage("--pipeline cannot be used with --ops");
            }
            if !matches!(target, TargetCfg::Tcp(_)) {
                return usage("--pipeline needs a server (--port), not --embedded");
            }
            if !matches!(mode, Mode::Closed) {
                return usage("--pipeline cannot be used with --mode open");
            }
        }
        Ok(RunSpec {
            pipeline,
            command,
            workload,
            target,
            proto,
            keys,
            cache_keys,
            get_pct,
            durable_pct,
            ttl,
            warmup_seconds,
            warmup_min_seconds,
            fixed_warmup,
            warmup_max_seconds,
            drive_stat,
            allow_misses,
            seconds,
            ops,
            conns,
            mode,
            zipf,
            key_size,
            value_size,
            pin_cores,
            pin_cores_spec,
            per_shard,
            record,
            allow_err_full,
            allow_all_miss,
            seed,
            out_path,
        })
    }

    fn params(&self, actual_nshards: u16, actual_ram_gb: Option<f64>) -> Vec<(String, String)> {
        let mut p = vec![("command".into(), self.command.into())];
        if let Some(w) = self.workload {
            p.push(("workload".into(), w.name().into()));
        }
        match &self.target {
            TargetCfg::Tcp(t) => {
                p.push(("transport".into(), "tcp".into()));
                if self.proto == Proto::Resp {
                    p.push(("proto".into(), self.proto.name().into()));
                }
                p.push(("host".into(), t.host.clone()));
                p.push(("port".into(), t.port.to_string()));
            }
            TargetCfg::Embedded(e) => {
                p.push(("transport".into(), "embedded".into()));
                if let Some(dir) = &e.dir {
                    p.push(("dir".into(), dir.display().to_string()));
                }
                p.push(("shards".into(), actual_nshards.to_string()));
                p.push((
                    "ram_gb".into(),
                    format!("{}", actual_ram_gb.unwrap_or(e.ram_gb)),
                ));
                if e.dir.is_none() {
                    p.push(("max_keys".into(), e.max_keys.to_string()));
                    p.push(("hash_seed".into(), e.hash_seed.to_string()));
                }
                p.push(("prefill".into(), e.prefill.to_string()));
            }
        }
        p.push(("keys".into(), self.keys.to_string()));
        if self.cache_keys != self.keys {
            p.push(("cache_keys".into(), self.cache_keys.to_string()));
        }
        p.push(("get_pct".into(), self.get_pct.to_string()));
        p.push(("durable_pct".into(), self.durable_pct.to_string()));
        p.push(("ttl".into(), self.ttl.to_string()));
        p.push(("warmup_seconds".into(), format!("{}", self.warmup_seconds)));
        if let Some(warmup) = self.fixed_warmup {
            p.push((
                "fixed_warmup_seconds".into(),
                warmup.as_secs_f64().to_string(),
            ));
            p.push(("sample_seconds".into(), report::SAMPLE_SECONDS.to_string()));
        }
        if self.warmup_seconds > 0.0 {
            p.push((
                "warmup_min_seconds".into(),
                self.warmup_min_seconds.to_string(),
            ));
            p.push((
                "warmup_max_seconds".into(),
                format!("{}", self.warmup_max_seconds),
            ));
        }
        if let Some(ds) = &self.drive_stat {
            p.push(("drive_stat".into(), ds.display().to_string()));
        }
        p.push(("allow_misses".into(), self.allow_misses.to_string()));
        if let Some(s) = self.seconds {
            p.push(("seconds".into(), format!("{s}")));
        }
        if let Some(n) = self.ops {
            p.push(("ops".into(), n.to_string()));
        }
        p.push(("conns".into(), self.conns.to_string()));
        p.push(("threads".into(), self.conns.to_string()));
        if let Some(cores) = &self.pin_cores_spec {
            p.push(("pin_cores".into(), cores.clone()));
        }
        p.push(("mode".into(), self.mode.name().into()));
        if let Mode::Open { rate } = self.mode {
            p.push(("rate".into(), format!("{rate}")));
        }
        p.push(("zipf".into(), format!("{}", self.zipf)));
        p.push(("key_size".into(), self.key_size.to_string()));
        p.push(("value_size".into(), self.value_size.to_string()));
        p.push(("seed".into(), self.seed.to_string()));
        if self.pipeline > 1 {
            p.push(("pipeline".into(), self.pipeline.to_string()));
        }
        p
    }
}

/// True when a RESP2 error payload is an `-OOM` reply (`-OOM` or `-OOM ...`).
fn is_resp_oom(msg: &str) -> bool {
    msg == "OOM" || msg.starts_with("OOM ")
}

/// Connection handle for ember TCP, RESP2 TCP, or embedded mode.
enum Session {
    Tcp(Client),
    Resp(RespClient),
    Embedded(EmbeddedSession),
}

impl Session {
    fn nshards(&self) -> u16 {
        match self {
            Session::Tcp(c) => c.nshards(),
            Session::Resp(_) => 1,
            Session::Embedded(s) => s.nshards(),
        }
    }

    /// Number of TCP sockets opened by this worker session.
    fn tcp_connections(&self) -> usize {
        match self {
            Session::Tcp(c) => usize::from(c.nshards()),
            Session::Resp(_) => 1,
            Session::Embedded(_) => 0,
        }
    }

    /// Shard of the just-completed single keyed operation, avoiding a second
    /// key hash on the TCP Ember path.
    fn last_shard_for(&self, _class: Class, _key: &[u8]) -> u16 {
        match self {
            Session::Tcp(c) => c.last_shard(),
            Session::Resp(_) => 0,
            Session::Embedded(s) => s.last_shard(),
        }
    }

    fn get(&mut self, class: Class, key: &[u8]) -> Result<Result<Option<Vec<u8>>, Status>, String> {
        match self {
            Session::Tcp(c) => c.get(class, key).map_err(|e| e.to_string()),
            Session::Resp(c) => match c.get(key) {
                Ok(Ok(val)) => Ok(Ok(val)),
                Ok(Err(msg)) => Err(format!("answered -{msg}")),
                Err(e) => Err(e.to_string()),
            },
            Session::Embedded(s) => s.get(class, key),
        }
    }

    fn put(
        &mut self,
        class: Class,
        key: &[u8],
        value: &[u8],
        ttl_s: u32,
        allow_err_full: bool,
    ) -> Result<Result<(), Status>, String> {
        match self {
            Session::Tcp(c) => c.put(class, key, value, ttl_s).map_err(|e| e.to_string()),
            Session::Resp(c) => {
                let ttl_ms = if ttl_s == 0 {
                    None
                } else {
                    Some(u64::from(ttl_s) * 1000)
                };
                match c.set(key, value, ttl_ms) {
                    Ok(Ok(())) => Ok(Ok(())),
                    Ok(Err(msg)) if allow_err_full && is_resp_oom(&msg) => Ok(Err(Status::ErrFull)),
                    Ok(Err(msg)) => Err(format!("answered -{msg}")),
                    Err(e) => Err(e.to_string()),
                }
            }
            Session::Embedded(s) => s.put(class, key, value, ttl_s),
        }
    }
}

/// Separate connection used to capture server counters or `INFO` before and
/// after a measured run when `--out` is given.
enum StatsClient {
    Ember(Client),
    Resp(RespClient),
}

/// What one worker saw, including per-shard completed operations (T-8.5).
struct WorkerResult {
    hist: Histogram,
    ops: u64,
    requests: u64,
    hit_cache: u64,
    miss_cache: u64,
    hit_durable: u64,
    miss_durable: u64,
    err_full: u64,
    err_corrupt: u64,
    shard_ops: Vec<u64>,
    window_ops: Vec<u64>,
    elapsed: Duration,
    errors: Vec<String>,
}

/// Throughput, latency percentiles, per-shard throughput, hit/miss counts, and `STATS` snapshots of a run.
#[derive(Debug, Clone)]
struct MixResult {
    nshards: u16,
    ram_gb: Option<f64>,
    client_connections: usize,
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
    err_full: u64,
    err_corrupt: u64,
    /// Operations above the latency range of the histogram.
    over_max: u64,
    cpu_time: Option<CpuTime>,
    pacing: Option<&'static str>,
    late_starts: Option<u64>,
    shard_ops: Vec<u64>,
    shard_ops_per_s: Vec<f64>,
    warmup_windows: Vec<f64>,
    measure_windows: Vec<f64>,
    warmup_elapsed_s: f64,
    warmup_stable_spread_pct: Option<f64>,
    warmup_ssd_bytes_written: Option<u64>,
    measure_ssd_bytes_written: Option<u64>,
    warmup_device_bytes_written: Option<u64>,
    measure_device_bytes_written: Option<u64>,
    shutdown_device_bytes_written: Option<u64>,
    stats_before: StatsSnapshot,
    stats_after: StatsSnapshot,
    info_before: Option<String>,
    info_after: Option<String>,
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
        let keys = match class {
            Class::Cache => spec.cache_keys,
            Class::Durable => spec.keys,
        };
        while next < keys {
            let end = keys.min(next + FILL_BATCH as u64);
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
    for name in [
        "ssd_bytes_d0",
        "ssd_bytes_d1",
        "ssd_bytes_d2",
        "ssd_bytes_c",
        "ssd_bytes_ckpt",
    ] {
        if let Some(v) = sum_stat_opt(stats, name) {
            found = true;
            total = total.saturating_add(v);
        }
    }
    found.then_some(total)
}

fn available_generator_cores(spec: &RunSpec) -> usize {
    if !spec.pin_cores.is_empty() {
        return spec
            .pin_cores
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .len();
    }
    emberkv_uring::sys::allowed_cores()
        .map(|c| c.len())
        .or_else(|_| thread::available_parallelism().map(usize::from))
        .unwrap_or(1)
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

/// Collapses decimal numbers to `#` so distinct error kinds are not crowded
/// out by many identical connection-failure messages on different keys.
fn error_signature(msg: &str) -> String {
    let mut sig = String::with_capacity(msg.len());
    let mut in_digits = false;
    for ch in msg.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                sig.push('#');
                in_digits = true;
            }
        } else {
            in_digits = false;
            sig.push(ch);
        }
    }
    sig
}

/// Formats worker errors keeping the first occurrence of every distinct error
/// kind, so late corruption or status errors on high worker indices stay
/// visible alongside earlier connection failures.
fn format_worker_errors(errors: &[String], during: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut shown: Vec<&str> = Vec::new();
    for err in errors {
        let sig = error_signature(err);
        if !seen.contains(&sig) {
            seen.push(sig);
            shown.push(err.as_str());
        }
    }
    format!(
        "{} error(s) during {during}, first: {}",
        errors.len(),
        shown.join("; ")
    )
}

/// `(p50, p99, p99.9)` of the latency histogram, in microseconds; infinite for
/// a percentile above the measured range.
fn latency_percentiles_us(hist: &Histogram) -> (f64, f64, f64) {
    let us = |p: f64| {
        hist.known_percentile(p)
            .map_or(f64::INFINITY, |n| n as f64 / 1000.0)
    };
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
    // A recording run turns SIGINT and SIGTERM into a flag, so that it can
    // still save the record; other runs just die.
    let stop = if spec.record.is_some() {
        emberkv_uring::sys::stop_flag().ok()
    } else {
        None
    };
    execute_run_stoppable(spec, after_prefill, stop)
}

/// `execute_run_with` with the stop flag as an argument (tests set their own).
fn execute_run_stoppable(
    spec: &RunSpec,
    after_prefill: &dyn Fn(&EmbeddedStore) -> Result<(), BenchError>,
    stop_flag: Option<&AtomicBool>,
) -> Result<MixResult, BenchError> {
    if !spec.pin_cores.is_empty() {
        let allowed = emberkv_uring::sys::allowed_cores()
            .map_err(|e| BenchError::Failed(format!("cannot list allowed cores: {e}")))?;
        for &core in &spec.pin_cores {
            if allowed.binary_search(&core).is_err() {
                return failed(format!(
                    "--pin-cores: core {core} is not in the allowed cores for this process"
                ));
            }
        }
    }
    if let Some(ds) = &spec.drive_stat {
        read_drive_sectors(ds)?;
    }

    let want_stats = spec.out_path.is_some();
    let (mut sessions, mut embedded_store, mut stats_client) = match (&spec.target, spec.proto) {
        (TargetCfg::Tcp(target), Proto::Ember) => {
            let mut sessions = Vec::with_capacity(spec.conns);
            for _ in 0..spec.conns {
                sessions.push(Session::Tcp(target.connect()?));
            }
            let stats_client = if want_stats {
                Some(StatsClient::Ember(target.connect()?))
            } else {
                None
            };
            (sessions, None, stats_client)
        }
        (TargetCfg::Tcp(target), Proto::Resp) => {
            let mut sessions = Vec::with_capacity(spec.conns);
            for _ in 0..spec.conns {
                sessions.push(Session::Resp(target.connect_resp()?));
            }
            let stats_client = if want_stats {
                Some(StatsClient::Resp(target.connect_resp()?))
            } else {
                None
            };
            (sessions, None, stats_client)
        }
        (TargetCfg::Embedded(ecfg), Proto::Ember) => {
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
        (TargetCfg::Embedded(_), Proto::Resp) => {
            unreachable!("RunSpec rejects --proto resp with --embedded")
        }
    };

    let record = match &spec.record {
        None => None,
        Some(path) => {
            let rec = if path.exists() {
                let loaded = RecordTable::load_complete(path).map_err(BenchError::Failed)?;
                if loaded.keys() != spec.keys
                    || loaded.key_size() != spec.key_size
                    || loaded.value_size() != spec.value_size
                {
                    return failed(format!(
                        "existing record {} has (keys={}, key_size={}, value_size={}), \
                         expected ({}, {}, {})",
                        path.display(),
                        loaded.keys(),
                        loaded.key_size(),
                        loaded.value_size(),
                        spec.keys,
                        spec.key_size,
                        spec.value_size
                    ));
                }
                loaded
            } else {
                RecordTable::new(spec.keys, spec.key_size, spec.value_size, spec.seed)
                    .map_err(BenchError::Failed)?
            };
            Some(rec)
        }
    };
    let nshards = usize::from(sessions[0].nshards());
    let client_connections: usize = sessions.iter().map(Session::tcp_connections).sum();
    let zipf = Zipf::new(spec.keys, spec.zipf);
    let cache_zipf = if spec.cache_keys == spec.keys {
        None
    } else {
        Some(Zipf::new(spec.cache_keys, spec.zipf))
    };
    let next_key = AtomicU64::new(spec.keys);
    let inserted = Inserted::new(spec.keys);
    let remaining_ops = spec.ops.map(AtomicU64::new);
    let duration = spec.seconds.map(Duration::from_secs_f64);
    if let (Some(path), Some(rec)) = (&spec.record, &record) {
        rec.mark_open(path).map_err(BenchError::Failed)?;
    }
    let open_spin =
        matches!(spec.mode, Mode::Open { .. }) && spec.conns <= available_generator_cores(spec);
    let pacing =
        matches!(spec.mode, Mode::Open { .. }).then_some(if open_spin { "spin" } else { "sleep" });
    let late_starts_counter = AtomicU64::new(0);

    let phase = Phase {
        spec,
        zipf: &zipf,
        cache_zipf: cache_zipf.as_ref().unwrap_or(&zipf),
        next_key: &next_key,
        inserted: &inserted,
        record: record.as_ref(),
        stop_flag,
    };
    // Nothing below returns before the record is saved: failures are kept here.
    let interrupted = || stop_flag.is_some_and(|f| f.load(Ordering::Acquire));
    let capture = |sc: &mut Option<StatsClient>, es: &Option<EmbeddedStore>| match (sc, es) {
        (Some(StatsClient::Ember(c)), _) => collect_tcp_stats(c),
        (None, Some(store)) => store.stats_all(),
        _ => Ok(Vec::new()),
    };
    let capture_info = |sc: &mut Option<StatsClient>| match sc {
        Some(StatsClient::Resp(c)) => match c.info() {
            Ok(Ok(text)) => Ok(Some(text.replace("\r\n", "\n"))),
            Ok(Err(msg)) => Err(format!("INFO answered -{msg}")),
            Err(e) => Err(format!("INFO: {e}")),
        },
        _ => Ok(None),
    };
    let sectors = |ds: &Option<PathBuf>| {
        ds.as_deref()
            .map(read_drive_sectors)
            .transpose()
            .map_err(|e| e.to_string())
    };
    let mut warmup_errors: Vec<String> = Vec::new();
    let mut warmup_failure: Option<BenchError> = None;
    let mut stats_err: Option<String> = None;
    let mut warmup_windows = Vec::new();
    let mut warmup_elapsed_s = 0.0;
    let mut warmup_stable_spread_pct = None;
    let mut stats_before_warmup = Vec::new();
    let mut sectors_before_warmup = None;

    // The warm-up runs the same load on the same keys with other random numbers,
    // for a fixed duration or until the last windows are stable. Nothing
    // of it is measured. Its writes are recorded like any other.
    if (spec.fixed_warmup.is_some() || spec.warmup_seconds > 0.0) && !interrupted() {
        if want_stats {
            match capture(&mut stats_client, &embedded_store) {
                Ok(s) => stats_before_warmup = s,
                Err(e) => stats_err = Some(e),
            }
        }
        match sectors(&spec.drive_stat) {
            Ok(v) => sectors_before_warmup = v,
            Err(e) => stats_err = Some(e),
        }

        let warmup_start = Instant::now();
        let window_dur = spec
            .fixed_warmup
            .unwrap_or_else(|| Duration::from_secs_f64(spec.warmup_seconds));
        let max_dur = Duration::from_secs_f64(spec.warmup_max_seconds);
        let (min_windows, max_windows) = if spec.fixed_warmup.is_some() {
            (0, 0)
        } else {
            let min = (spec.warmup_min_seconds / spec.warmup_seconds - 1e-9).ceil() as usize;
            let max = ((spec.warmup_max_seconds / spec.warmup_seconds) + 1e-9).floor() as usize;
            (min, max)
        };

        for w_idx in 0u64.. {
            if stats_err.is_some() || interrupted() {
                break;
            }
            let w_seed = Rng::stream(spec.seed ^ WARMUP_SEED_SALT, w_idx).0;
            let w_results = phase.run(
                &mut sessions,
                w_seed,
                None,
                Some(window_dur),
                open_spin,
                None,
            );

            let mut w_ops = 0u64;
            let mut w_elapsed = Duration::ZERO;
            let mut w_hit_cache = 0u64;
            let mut w_miss_cache = 0u64;
            let mut w_hit_durable = 0u64;
            let mut w_miss_durable = 0u64;
            if spec.fixed_warmup.is_some() {
                warmup_windows = sampled_rates(&w_results, window_dur);
            }
            for r in w_results {
                w_ops += r.ops;
                w_elapsed = w_elapsed.max(r.elapsed);
                w_hit_cache += r.hit_cache;
                w_miss_cache += r.miss_cache;
                w_hit_durable += r.hit_durable;
                w_miss_durable += r.miss_durable;
                warmup_errors.extend(r.errors);
            }
            if !warmup_errors.is_empty() || interrupted() {
                break;
            }
            let all_missed = w_hit_cache + w_hit_durable == 0 && w_miss_cache + w_miss_durable > 0;
            if spec.get_pct == 100 && !spec.allow_misses && !(all_missed && spec.allow_all_miss) {
                if let Err(e) =
                    check_read_only_misses(w_hit_cache, w_miss_cache, w_hit_durable, w_miss_durable)
                {
                    warmup_failure = Some(e);
                    break;
                }
            }

            if spec.fixed_warmup.is_some() {
                break;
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

            if warmup_windows.len() >= WARMUP_STABLE_WINDOWS.max(min_windows) {
                let tail = &warmup_windows[warmup_windows.len() - WARMUP_STABLE_WINDOWS..];
                if is_stable_window(tail) {
                    warmup_stable_spread_pct = window_spread_pct(tail);
                    break;
                }
            }
            if warmup_windows.len() >= max_windows || warmup_start.elapsed() >= max_dur {
                break;
            }
        }
        warmup_elapsed_s = warmup_start.elapsed().as_secs_f64();

        if spec.fixed_warmup.is_none()
            && warmup_stable_spread_pct.is_none()
            && warmup_errors.is_empty()
            && warmup_failure.is_none()
            && stats_err.is_none()
            && !interrupted()
        {
            let fmt_win: Vec<String> = warmup_windows.iter().map(|v| format!("{v:.1}")).collect();
            warmup_failure = Some(BenchError::Failed(format!(
                "in-process warm-up did not stabilize over {} consecutive windows within {:.0}% spread in {:.2}s (max {:.2}s, windows=[{}])",
                WARMUP_STABLE_WINDOWS,
                WARMUP_STABLE_SPREAD_PCT,
                warmup_elapsed_s,
                spec.warmup_max_seconds,
                fmt_win.join(", ")
            )));
        }
    }

    // Taken after the warm-up, so that the counters cover the measured window.
    let warmed = warmup_errors.is_empty() && warmup_failure.is_none();
    let stats_before = if want_stats && warmed && stats_err.is_none() && !interrupted() {
        match capture(&mut stats_client, &embedded_store) {
            Ok(s) => s,
            Err(e) => {
                stats_err = Some(e);
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let info_before = if want_stats && warmed && stats_err.is_none() && !interrupted() {
        match capture_info(&mut stats_client) {
            Ok(i) => i,
            Err(e) => {
                stats_err = Some(e);
                None
            }
        }
    } else {
        None
    };
    let sectors_before_measure = if warmed && stats_err.is_none() && !interrupted() {
        sectors(&spec.drive_stat).unwrap_or_else(|e| {
            stats_err = Some(e);
            None
        })
    } else {
        None
    };
    let warmup_device_bytes_written = match (sectors_before_warmup, sectors_before_measure) {
        (Some(b), Some(a)) => match sector_delta_bytes(b, a) {
            Ok(n) => Some(n),
            Err(e) => {
                stats_err = Some(e.to_string());
                None
            }
        },
        _ => None,
    };
    let warmup_ssd_bytes_written =
        if (spec.fixed_warmup.is_some() || spec.warmup_seconds > 0.0) && want_stats {
            ssd_bytes_delta(&stats_before_warmup, &stats_before)
        } else {
            None
        };

    let cpu_before = if embedded_store.is_some() && warmed && stats_err.is_none() && !interrupted()
    {
        match emberkv_uring::sys::process_cpu_time() {
            Ok(t) => Some(t),
            Err(e) => {
                stats_err = Some(format!("cannot read process CPU time: {e}"));
                None
            }
        }
    } else {
        None
    };

    let results = if warmed && stats_err.is_none() && !interrupted() {
        let late_target = matches!(spec.mode, Mode::Open { .. }).then_some(&late_starts_counter);
        phase.run(
            &mut sessions,
            spec.seed,
            remaining_ops.as_ref(),
            duration,
            open_spin,
            late_target,
        )
    } else {
        Vec::new()
    };
    let cpu_time = match cpu_before {
        Some(before) if stats_err.is_none() && !interrupted() => {
            match emberkv_uring::sys::process_cpu_time() {
                Ok(after) => Some(after.saturating_sub(before)),
                Err(e) => {
                    stats_err = Some(format!("cannot read process CPU time: {e}"));
                    None
                }
            }
        }
        _ => None,
    };
    drop(sessions);

    // Always persist confirmed writes and any in-flight flags before checking
    // worker or STATS errors (e.g. a server killed with kill -9 mid-run).
    if let (Some(path), Some(rec)) = (&spec.record, &record) {
        rec.close();
        rec.save_atomic(path).map_err(BenchError::Failed)?;
    }

    let mut hist = Histogram::new();
    let during = if warmup_errors.is_empty() {
        "the run"
    } else {
        "warm-up"
    };
    let mut errors = warmup_errors;
    let mut elapsed = Duration::ZERO;
    let mut ops = 0u64;
    let mut requests = 0u64;
    let mut hit_cache = 0u64;
    let mut miss_cache = 0u64;
    let mut hit_durable = 0u64;
    let mut miss_durable = 0u64;
    let mut err_full = 0u64;
    let mut err_corrupt = 0u64;
    let mut shard_ops = vec![0u64; nshards];
    for r in &results {
        hist.merge(&r.hist);
        ops += r.ops;
        requests += r.requests;
        hit_cache += r.hit_cache;
        miss_cache += r.miss_cache;
        hit_durable += r.hit_durable;
        miss_durable += r.miss_durable;
        err_full += r.err_full;
        err_corrupt += r.err_corrupt;
        for (dst, &src) in shard_ops.iter_mut().zip(&r.shard_ops) {
            *dst += src;
        }
        errors.extend(r.errors.iter().cloned());
        elapsed = elapsed.max(r.elapsed);
    }

    // Report worker or pre-run STATS errors before querying post-run STATS, so
    // a post-crash STATS failure never masks a corruption or worker error.
    if !errors.is_empty() {
        if let Some(store) = embedded_store.as_mut() {
            let _ = store.shutdown();
        }
        return failed(format_worker_errors(&errors, during));
    }
    if let Some(e) = stats_err {
        if let Some(store) = embedded_store.as_mut() {
            let _ = store.shutdown();
        }
        return failed(e);
    }
    if let (Some(e), false) = (warmup_failure, interrupted()) {
        if let Some(store) = embedded_store.as_mut() {
            let _ = store.shutdown();
        }
        return Err(e);
    }
    if interrupted() {
        if let Some(store) = embedded_store.as_mut() {
            let _ = store.shutdown();
        }
        return failed("the run was interrupted by a signal; the record is saved, no result");
    }

    let stats_after = if want_stats {
        capture(&mut stats_client, &embedded_store).map_err(BenchError::Failed)?
    } else {
        Vec::new()
    };
    let info_after = if want_stats {
        capture_info(&mut stats_client).map_err(BenchError::Failed)?
    } else {
        None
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

    let actual_ram_gb = embedded_store.as_ref().map(EmbeddedStore::ram_gb);
    let had_embedded = embedded_store.is_some();
    if let Some(store) = embedded_store.as_mut() {
        store.shutdown().map_err(BenchError::Failed)?;
    }
    let shutdown_device_bytes_written =
        match (had_embedded, &spec.drive_stat, sectors_after_measure) {
            (true, Some(ds), Some(b)) => Some(sector_delta_bytes(b, read_drive_sectors(ds)?)?),
            _ => None,
        };

    if interrupted() {
        return failed("the run was interrupted by a signal; the record is saved, no result");
    }

    let (hits, misses) = (hit_cache + hit_durable, miss_cache + miss_durable);
    let all_missed = hits == 0 && misses > 0;
    let strict = spec.get_pct == 100 && !spec.allow_misses;
    if spec.get_pct == 100 && all_missed && !spec.allow_all_miss {
        let mut msg = format!(
            "every GET missed ({misses} of {misses}): the run did not read the data it \
             was meant to read (wrong store, --keys, --key-size or class?); a run that \
             means to read nothing needs --allow-all-miss"
        );
        if strict {
            if let Err(e) = check_read_only_misses(hit_cache, miss_cache, hit_durable, miss_durable)
            {
                msg = format!("{msg}; {e}");
            }
        } else if spec.get_pct == 100 {
            msg.push_str(" (--allow-misses alone does not permit this)");
        }
        return failed(msg);
    }
    if strict && !(all_missed && spec.allow_all_miss) {
        check_read_only_misses(hit_cache, miss_cache, hit_durable, miss_durable)?;
    }
    if ops == 0 {
        return failed(format!(
            "no operation succeeded (err_full={err_full}), so there is nothing to measure"
        ));
    }
    let elapsed_s = match spec.mode {
        Mode::Open { .. } => elapsed.as_secs_f64().max(spec.seconds.unwrap_or(0.0)),
        Mode::Closed => elapsed.as_secs_f64(),
    };
    let (p50_us, p99_us, p999_us) = latency_percentiles_us(&hist);
    let shard_ops_per_s = shard_ops
        .iter()
        .map(|&count| {
            if elapsed_s > 0.0 {
                count as f64 / elapsed_s
            } else {
                0.0
            }
        })
        .collect();
    Ok(MixResult {
        nshards: nshards as u16,
        ram_gb: actual_ram_gb,
        client_connections,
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
        err_full,
        err_corrupt,
        over_max: hist.over_max(),
        cpu_time,
        pacing,
        late_starts: matches!(spec.mode, Mode::Open { .. })
            .then(|| late_starts_counter.load(Ordering::Relaxed)),
        shard_ops,
        shard_ops_per_s,
        warmup_windows,
        measure_windows: spec.fixed_warmup.map_or_else(Vec::new, |_| {
            sampled_rates(
                &results,
                duration.expect("fixed warm-up requires a duration"),
            )
        }),
        warmup_elapsed_s,
        warmup_stable_spread_pct,
        warmup_ssd_bytes_written,
        measure_ssd_bytes_written,
        warmup_device_bytes_written,
        measure_device_bytes_written,
        shutdown_device_bytes_written,
        stats_before,
        stats_after,
        info_before,
        info_after,
    })
}

fn sample_count(duration: Duration) -> usize {
    duration
        .as_nanos()
        .div_ceil(Duration::from_secs(report::SAMPLE_SECONDS).as_nanos()) as usize
}

fn sampled_rates(workers: &[WorkerResult], duration: Duration) -> Vec<f64> {
    let mut counts = vec![0; sample_count(duration)];
    for worker in workers {
        for (total, count) in counts.iter_mut().zip(&worker.window_ops) {
            *total += count;
        }
    }
    let width = Duration::from_secs(report::SAMPLE_SECONDS);
    counts
        .into_iter()
        .enumerate()
        .map(|(i, count)| count as f64 / (duration - width * i as u32).min(width).as_secs_f64())
        .collect()
}

/// What the workers of one phase of a run (warm-up or measured) share.
struct Phase<'a> {
    spec: &'a RunSpec,
    zipf: &'a Zipf,
    cache_zipf: &'a Zipf,
    next_key: &'a AtomicU64,
    inserted: &'a Inserted,
    record: Option<&'a RecordTable>,
    stop_flag: Option<&'a AtomicBool>,
}

impl Phase<'_> {
    /// One worker per session until `duration` or `remaining_ops` runs out.
    fn run(
        &self,
        sessions: &mut [Session],
        seed: u64,
        remaining_ops: Option<&AtomicU64>,
        duration: Option<Duration>,
        open_spin: bool,
        late_starts: Option<&AtomicU64>,
    ) -> Vec<WorkerResult> {
        let start_line = Barrier::new(sessions.len());
        let start_time = OnceLock::new();
        thread::scope(|scope| {
            let handles: Vec<_> = sessions
                .iter_mut()
                .enumerate()
                .map(|(n, session)| {
                    let start_line = &start_line;
                    let start_time = &start_time;
                    scope.spawn(move || {
                        worker(WorkerCtx {
                            spec: self.spec,
                            session,
                            n: n as u64,
                            seed,
                            zipf: self.zipf,
                            cache_zipf: self.cache_zipf,
                            next_key: self.next_key,
                            inserted: self.inserted,
                            remaining_ops,
                            start_line,
                            start_time,
                            duration,
                            record: self.record,
                            stop_flag: self.stop_flag,
                            open_spin,
                            late_starts,
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("worker thread panicked"))
                .collect()
        })
    }
}

fn do_get(
    session: &mut Session,
    class: Class,
    key_id: u64,
    key: &[u8],
    value_size: usize,
    err_corrupt: &mut u64,
) -> Result<bool, String> {
    match session.get(class, key) {
        Ok(Ok(Some(v))) if !workload::matches_value(&v, key_id, value_size) => {
            Err(format!("GET of key {key_id} returned a wrong value"))
        }
        Ok(Ok(Some(_))) => Ok(true),
        Ok(Ok(None)) => Ok(false),
        Ok(Err(Status::ErrCorrupt)) => {
            *err_corrupt += 1;
            Err(format!("GET of key {key_id} answered ErrCorrupt"))
        }
        Ok(Err(status)) => Err(format!("GET of key {key_id} answered {status:?}")),
        Err(e) => Err(format!("GET of key {key_id}: {e}")),
    }
}

fn do_put(
    session: &mut Session,
    spec: &RunSpec,
    class: Class,
    key_id: u64,
    key: &[u8],
    ttl_s: u32,
    err_full: &mut u64,
) -> Result<bool, String> {
    match session.put(
        class,
        key,
        &value_for(key_id, spec.value_size),
        ttl_s,
        spec.allow_err_full,
    ) {
        Ok(Ok(())) => Ok(true),
        Ok(Err(Status::ErrFull)) if spec.allow_err_full => {
            *err_full += 1;
            Ok(false)
        }
        Ok(Err(status)) => Err(format!("PUT of key {key_id} answered {status:?}")),
        Err(e) => Err(format!("PUT of key {key_id}: {e}")),
    }
}

fn do_recorded_get(
    session: &mut Session,
    rec: &RecordTable,
    key_id: u64,
    key: &[u8],
    err_corrupt: &mut u64,
) -> Result<bool, String> {
    let _guard = rec.lock_key(key_id);
    let (confirmed, attempted) = rec.state(key_id);
    match session.get(Class::Durable, key) {
        Ok(Ok(opt)) => {
            let outcome = classify_value(
                rec.seed(),
                key_id,
                rec.value_size(),
                confirmed,
                attempted,
                opt.as_deref(),
            );
            match violation(outcome, confirmed) {
                None => {
                    if attempted > confirmed {
                        if let Some(bytes) = opt.as_deref() {
                            let got_ver =
                                u64::from_le_bytes(bytes[0..8].try_into().expect("8-byte version"));
                            if got_ver == u64::from(attempted) {
                                rec.resolve_in_flight(key_id, true);
                            }
                        }
                    }
                    Ok(opt.is_some())
                }
                Some(what) => Err(format!("durable GET of key {key_id} {what}")),
            }
        }
        Ok(Err(Status::ErrCorrupt)) => {
            *err_corrupt += 1;
            Err(format!("durable GET of key {key_id} answered ErrCorrupt"))
        }
        Ok(Err(status)) => Err(format!("durable GET of key {key_id} answered {status:?}")),
        Err(e) => Err(format!("durable GET of key {key_id}: {e}")),
    }
}

fn do_recorded_put(
    session: &mut Session,
    rec: &RecordTable,
    key_id: u64,
    key: &[u8],
    allow_err_full: bool,
    err_full: &mut u64,
    err_corrupt: &mut u64,
) -> Result<bool, String> {
    let _guard = rec.lock_key(key_id);
    let (confirmed, attempted) = rec.state(key_id);
    if attempted > confirmed {
        // Resolve an uncertain write from an earlier crashed run before picking
        // the next version so version numbers never collide.
        match session.get(Class::Durable, key) {
            Ok(Ok(got)) => {
                resolve_checked(rec, key_id, got.as_deref())?;
            }
            Ok(Err(Status::ErrCorrupt)) => {
                *err_corrupt += 1;
                return Err(format!(
                    "durable GET (in-flight resolve) of key {key_id} answered ErrCorrupt"
                ));
            }
            Ok(Err(status)) => {
                return Err(format!(
                    "durable GET (in-flight resolve) of key {key_id} answered {status:?}"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "durable GET (in-flight resolve) of key {key_id}: {e}"
                ))
            }
        }
    }
    let (prev_confirmed, next_ver) = rec.begin_put(key_id)?;
    let val = versioned_value(rec.seed(), key_id, u64::from(next_ver), rec.value_size());
    // Durable records tracked for soak verification never expire (ttl_s = 0).
    match session.put(Class::Durable, key, &val, 0, allow_err_full) {
        Ok(Ok(())) => {
            rec.commit_put(key_id, next_ver);
            Ok(true)
        }
        Ok(Err(Status::ErrFull)) if allow_err_full => {
            rec.abort_put_rejected(key_id, prev_confirmed);
            *err_full += 1;
            Ok(false)
        }
        Ok(Err(status)) => {
            rec.abort_put_rejected(key_id, prev_confirmed);
            Err(format!("PUT of key {key_id} answered {status:?}"))
        }
        Err(e) => {
            // Keep the in_flight bit set so post-crash verify accepts either
            // `prev_confirmed` or `next_ver`.
            Err(format!("PUT of key {key_id}: {e}"))
        }
    }
}

/// The keys workload D may read: all below `published`. A new key is written
/// before it is published, so a reader never asks for a key still on its way.
struct Inserted {
    published: AtomicU64,
    /// Written keys that wait for a lower one.
    ahead: Mutex<BTreeSet<u64>>,
}

impl Inserted {
    fn new(keys: u64) -> Inserted {
        Inserted {
            published: AtomicU64::new(keys),
            ahead: Mutex::new(BTreeSet::new()),
        }
    }

    fn publish(&self, key_id: u64) {
        let mut ahead = self.ahead.lock().unwrap_or_else(|p| p.into_inner());
        ahead.insert(key_id);
        let mut next = self.published.load(Ordering::Relaxed);
        while ahead.remove(&next) {
            next += 1;
        }
        self.published.store(next, Ordering::Release);
    }
}

/// Atomically claims one op from `remaining`; returns `false` when exhausted.
fn claim_op(remaining: &AtomicU64) -> bool {
    remaining
        .try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(1))
        .is_ok()
}

struct WorkerCtx<'a> {
    spec: &'a RunSpec,
    session: &'a mut Session,
    n: u64,
    seed: u64,
    zipf: &'a Zipf,
    cache_zipf: &'a Zipf,
    next_key: &'a AtomicU64,
    inserted: &'a Inserted,
    remaining_ops: Option<&'a AtomicU64>,
    start_line: &'a Barrier,
    start_time: &'a OnceLock<Instant>,
    duration: Option<Duration>,
    record: Option<&'a RecordTable>,
    stop_flag: Option<&'a AtomicBool>,
    open_spin: bool,
    late_starts: Option<&'a AtomicU64>,
}

/// Sleeps until `deadline`, waking periodically when `stop_flag` is present so
/// an interrupted open-loop worker exits promptly and lets the run save its
/// record. When `spin` is true, sleeps until `OPEN_SPIN_LEAD` before `deadline`
/// and then spins with a clock check to avoid Linux timer-slack overshoot.
/// Increments `late_starts` when the wait finishes more than
/// `LATE_START_THRESHOLD` past `deadline`. Returns `false` if `stop_flag` was
/// set before `deadline`.
fn sleep_until_stoppable(
    deadline: Instant,
    stop_flag: Option<&AtomicBool>,
    spin: bool,
    late_starts: &mut u64,
) -> bool {
    const POLL: Duration = Duration::from_millis(50);
    loop {
        if stop_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            if now.saturating_duration_since(deadline) > LATE_START_THRESHOLD {
                *late_starts += 1;
            }
            return true;
        }
        let remaining = deadline - now;
        if spin {
            if remaining <= OPEN_SPIN_LEAD {
                break;
            }
            let sleep_for = remaining - OPEN_SPIN_LEAD;
            let wait = if stop_flag.is_some() {
                sleep_for.min(POLL)
            } else {
                sleep_for
            };
            thread::sleep(wait);
        } else {
            let wait = if stop_flag.is_some() {
                remaining.min(POLL)
            } else {
                remaining
            };
            thread::sleep(wait);
        }
    }
    loop {
        if stop_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            if now.saturating_duration_since(deadline) > LATE_START_THRESHOLD {
                *late_starts += 1;
            }
            return true;
        }
        std::hint::spin_loop();
    }
}

fn worker(ctx: WorkerCtx<'_>) -> WorkerResult {
    let spec = ctx.spec;
    let mut rng = Rng::stream(ctx.seed, ctx.n);
    let mut hist = Histogram::new();
    let mut errors = Vec::new();
    let mut ops = 0u64;
    let mut requests = 0u64;
    let mut hit_cache = 0u64;
    let mut miss_cache = 0u64;
    let mut hit_durable = 0u64;
    let mut miss_durable = 0u64;
    let mut err_full = 0u64;
    let mut err_corrupt = 0u64;
    let mut shard_ops = vec![0u64; usize::from(ctx.session.nshards())];
    let conns = spec.conns as u64;
    let is_latest = spec.workload == Some(Workload::D);
    let is_rmw = spec.workload == Some(Workload::F);

    let mut record_get = |class: Class, hit: bool| match (class, hit) {
        (Class::Cache, true) => hit_cache += 1,
        (Class::Cache, false) => miss_cache += 1,
        (Class::Durable, true) => hit_durable += 1,
        (Class::Durable, false) => miss_durable += 1,
    };

    let pin_err = if !spec.pin_cores.is_empty() {
        let core = spec.pin_cores[(ctx.n as usize) % spec.pin_cores.len()];
        emberkv_uring::sys::pin_current_thread(core)
            .err()
            .map(|e| format!("worker {}: cannot pin to core {core}: {e}", ctx.n))
    } else {
        None
    };

    ctx.start_line.wait();
    if pin_err.is_none() && spec.pipeline > 1 {
        match (ctx.session, ctx.duration) {
            (Session::Tcp(client), Some(duration)) => {
                return pipeline_worker(spec, client, rng, ctx.zipf, ctx.cache_zipf, duration);
            }
            (Session::Resp(client), Some(duration)) => {
                return resp_pipeline_worker(spec, client, rng, ctx.zipf, ctx.cache_zipf, duration);
            }
            // `RunSpec` parsing refuses every other combination.
            _ => unreachable!("--pipeline needs a server and --seconds"),
        }
    }
    if let Some(msg) = pin_err {
        errors.push(msg);
        return WorkerResult {
            hist,
            ops,
            requests,
            hit_cache,
            miss_cache,
            hit_durable,
            miss_durable,
            err_full,
            err_corrupt,
            shard_ops,
            window_ops: Vec::new(),
            elapsed: Duration::ZERO,
            errors,
        };
    }
    let sampled_duration = spec.fixed_warmup.and(ctx.duration);
    let begin = if sampled_duration.is_some() {
        *ctx.start_time.get_or_init(Instant::now)
    } else {
        Instant::now()
    };
    let mut window_ops = vec![0; sampled_duration.map_or(0, sample_count)];
    let mut last = if sampled_duration.is_some() {
        Instant::now()
    } else {
        begin
    };
    let mut step = 0u64;
    let mut late_starts = 0u64;

    loop {
        if ctx.stop_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            break;
        }
        if let Some(rem) = ctx.remaining_ops {
            if !claim_op(rem) {
                break;
            }
        }
        let measure_from = match spec.mode {
            Mode::Closed => last,
            Mode::Open { rate } => {
                let offset = match Duration::try_from_secs_f64((ctx.n + step * conns) as f64 / rate)
                {
                    Ok(d) => d,
                    Err(_) => break,
                };
                if let Some(dur) = ctx.duration {
                    if offset >= dur && !(ctx.n == 0 && step == 0) {
                        break;
                    }
                }
                let scheduled = begin + offset;
                if !sleep_until_stoppable(scheduled, ctx.stop_flag, ctx.open_spin, &mut late_starts)
                {
                    break;
                }
                scheduled
            }
        };

        let class = choose_class(spec.durable_pct, &mut rng);
        let is_get = rng.below(100) < u64::from(spec.get_pct);
        let use_record = class == Class::Durable && ctx.record.is_some();
        let (shard, outcome) = if is_latest {
            if is_get {
                let total = ctx.inserted.published.load(Ordering::Acquire);
                let rank = ctx.zipf.sample(&mut rng);
                let key_id = total.saturating_sub(1).saturating_sub(rank);
                let key = key_for(key_id, spec.key_size);
                requests += 1;
                let res = do_get(
                    ctx.session,
                    class,
                    key_id,
                    &key,
                    spec.value_size,
                    &mut err_corrupt,
                )
                .map(|hit| {
                    record_get(class, hit);
                    true
                });
                let shard = usize::from(ctx.session.last_shard_for(class, &key));
                (shard, res)
            } else {
                let key_id = ctx.next_key.fetch_add(1, Ordering::Relaxed);
                if (spec.key_size as u32) < digits(key_id) {
                    (
                        0,
                        Err(format!(
                            "new key id {key_id} does not fit in --key-size {}",
                            spec.key_size
                        )),
                    )
                } else {
                    let key = key_for(key_id, spec.key_size);
                    let ttl_s = spec.ttl.sample(&mut rng);
                    requests += 1;
                    let res = do_put(ctx.session, spec, class, key_id, &key, ttl_s, &mut err_full);
                    // A rejected key is published too: its misses are counted.
                    if res.is_ok() {
                        ctx.inserted.publish(key_id);
                    }
                    let shard = usize::from(ctx.session.last_shard_for(class, &key));
                    (shard, res)
                }
            }
        } else {
            let key_id = match class {
                Class::Durable => ctx.zipf.sample_key(&mut rng),
                Class::Cache => ctx.cache_zipf.sample_key(&mut rng),
            };
            let key = key_for(key_id, spec.key_size);
            let res = if is_get {
                requests += 1;
                if use_record {
                    do_recorded_get(
                        ctx.session,
                        ctx.record.expect("record"),
                        key_id,
                        &key,
                        &mut err_corrupt,
                    )
                    .map(|hit| {
                        record_get(class, hit);
                        true
                    })
                } else {
                    do_get(
                        ctx.session,
                        class,
                        key_id,
                        &key,
                        spec.value_size,
                        &mut err_corrupt,
                    )
                    .map(|hit| {
                        record_get(class, hit);
                        true
                    })
                }
            } else if is_rmw {
                requests += 1;
                let get_res = if use_record {
                    do_recorded_get(
                        ctx.session,
                        ctx.record.expect("record"),
                        key_id,
                        &key,
                        &mut err_corrupt,
                    )
                } else {
                    do_get(
                        ctx.session,
                        class,
                        key_id,
                        &key,
                        spec.value_size,
                        &mut err_corrupt,
                    )
                };
                match get_res {
                    Ok(hit) => {
                        record_get(class, hit);
                        requests += 1;
                        if use_record {
                            do_recorded_put(
                                ctx.session,
                                ctx.record.expect("record"),
                                key_id,
                                &key,
                                spec.allow_err_full,
                                &mut err_full,
                                &mut err_corrupt,
                            )
                        } else {
                            let ttl_s = spec.ttl.sample(&mut rng);
                            do_put(ctx.session, spec, class, key_id, &key, ttl_s, &mut err_full)
                        }
                    }
                    Err(e) => Err(e),
                }
            } else {
                requests += 1;
                if use_record {
                    do_recorded_put(
                        ctx.session,
                        ctx.record.expect("record"),
                        key_id,
                        &key,
                        spec.allow_err_full,
                        &mut err_full,
                        &mut err_corrupt,
                    )
                } else {
                    let ttl_s = spec.ttl.sample(&mut rng);
                    do_put(ctx.session, spec, class, key_id, &key, ttl_s, &mut err_full)
                }
            };
            let shard = usize::from(ctx.session.last_shard_for(class, &key));
            (shard, res)
        };

        let now = Instant::now();
        match outcome {
            // Rejected: counted in `err_full`, not an operation.
            Ok(false) => {}
            Ok(true) => {
                let lat = now.saturating_duration_since(measure_from);
                hist.record(u64::try_from(lat.as_nanos()).unwrap_or(u64::MAX));
                ops += 1;
                shard_ops[shard] += 1;
                if sampled_duration.is_some_and(|d| now - begin < d) {
                    let i = (now - begin).as_secs() / report::SAMPLE_SECONDS;
                    window_ops[i as usize] += 1;
                }
            }
            Err(msg) => {
                errors.push(msg);
                last = now;
                break;
            }
        }
        last = now;
        step += 1;
        if let Some(dur) = ctx.duration {
            if matches!(spec.mode, Mode::Closed) && now - begin >= dur {
                break;
            }
        }
    }

    if late_starts > 0 {
        if let Some(total) = ctx.late_starts {
            total.fetch_add(late_starts, Ordering::Relaxed);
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
        err_full,
        err_corrupt,
        shard_ops,
        window_ops,
        elapsed: last - begin,
        errors,
    }
}

/// One generated request of a batch.
struct Planned {
    class: Class,
    is_get: bool,
    key_id: u64,
    key: Vec<u8>,
    shard: usize,
    ttl_s: u32,
}

/// The closed loop of `mix --pipeline <d>`, `d > 1`: batches of `d` requests
/// until the run time is over; a batch once sent is read to its end. The
/// random numbers are drawn in the same order as one request at a time, so a
/// seed gives the same requests at every depth.
///
/// The latency of a request runs from right before the batch is encoded until
/// the client has read its own reply (matching `resp_pipeline_worker`). On a
/// multi-shard store, `Client::pipeline` drains sockets in shard order
/// (`0..nshards`), so if a lower-numbered shard stalls, replies already ready
/// on a higher-numbered shard receive timestamps after the earlier shard
/// finishes draining; single-shard runs have no cross-shard waiting.
fn pipeline_worker(
    spec: &RunSpec,
    client: &mut Client,
    mut rng: Rng,
    zipf: &Zipf,
    cache_zipf: &Zipf,
    duration: Duration,
) -> WorkerResult {
    let depth = spec.pipeline;
    let mut done = WorkerResult {
        hist: Histogram::new(),
        ops: 0,
        requests: 0,
        hit_cache: 0,
        miss_cache: 0,
        hit_durable: 0,
        miss_durable: 0,
        err_full: 0,
        err_corrupt: 0,
        shard_ops: vec![0; usize::from(client.nshards())],
        window_ops: Vec::new(),
        elapsed: Duration::ZERO,
        errors: Vec::new(),
    };
    let mut batch = Vec::with_capacity(depth);
    let mut read_at = vec![None; depth];
    let begin = Instant::now();
    loop {
        batch.clear();
        for _ in 0..depth {
            let class = choose_class(spec.durable_pct, &mut rng);
            let is_get = rng.below(100) < u64::from(spec.get_pct);
            let key_id = match class {
                Class::Durable => zipf.sample_key(&mut rng),
                Class::Cache => cache_zipf.sample_key(&mut rng),
            };
            let key = key_for(key_id, spec.key_size);
            let ttl_s = if is_get { 0 } else { spec.ttl.sample(&mut rng) };
            batch.push(Planned {
                class,
                is_get,
                key_id,
                key,
                shard: 0,
                ttl_s,
            });
        }
        read_at.fill(None);
        let sent = Instant::now();
        let mut pipe = client.pipeline();
        for r in &mut batch {
            if r.is_get {
                pipe.get(r.class, &r.key);
            } else {
                let value = value_for(r.key_id, spec.value_size);
                pipe.put(r.class, &r.key, &value, r.ttl_s);
            }
            r.shard = usize::from(pipe.last_shard());
        }
        let replies = pipe.finish_with(|i| read_at[i] = Some(Instant::now()));
        let reply_end = Instant::now();
        done.requests += depth as u64;
        let replies = match replies {
            Ok(replies) => replies,
            Err(e) => {
                done.elapsed = reply_end - begin;
                done.errors.push(format!("batch of {depth} requests: {e}"));
                break;
            }
        };
        for ((r, reply), &at) in batch.iter().zip(replies).zip(&read_at) {
            if !r.is_get && reply.status == Status::ErrFull && spec.allow_err_full {
                done.err_full += 1;
                continue;
            }
            if reply.status == Status::ErrCorrupt {
                done.err_corrupt += 1;
            }
            if let Err(msg) = check_reply(r, &reply, spec.value_size) {
                done.errors.push(msg);
                continue;
            }
            if r.is_get {
                let hit = reply.status == Status::Ok;
                match (r.class, hit) {
                    (Class::Cache, true) => done.hit_cache += 1,
                    (Class::Cache, false) => done.miss_cache += 1,
                    (Class::Durable, true) => done.hit_durable += 1,
                    (Class::Durable, false) => done.miss_durable += 1,
                }
            }
            let lat = at.unwrap_or(reply_end).saturating_duration_since(sent);
            done.hist
                .record(u64::try_from(lat.as_nanos()).unwrap_or(u64::MAX));
            done.ops += 1;
            done.shard_ops[r.shard] += 1;
        }
        done.elapsed = Instant::now() - begin;
        if !done.errors.is_empty() || done.elapsed >= duration {
            break;
        }
    }
    done
}

/// What `do_get` and `do_put` check, for a reply of a batch.
fn check_reply(r: &Planned, reply: &Reply, value_size: usize) -> Result<(), String> {
    let key_id = r.key_id;
    match (r.is_get, reply.status) {
        (true, Status::Ok) if reply.payload != value_for(key_id, value_size) => {
            Err(format!("GET of key {key_id} returned a wrong value"))
        }
        (true, Status::Ok | Status::NotFound) | (false, Status::Ok) => Ok(()),
        (true, status) => Err(format!("GET of key {key_id} answered {status:?}")),
        (false, status) => Err(format!("PUT of key {key_id} answered {status:?}")),
    }
}

/// The closed loop of `mix --proto resp --pipeline <d>`, `d > 1`: sends
/// batches of `d` RESP2 requests on one connection until `duration` elapses,
/// drawing from the RNG in the same order as `pipeline_worker`.
///
/// The latency of a request runs from right before the batch is encoded until
/// the client has read its own reply (matching `pipeline_worker`).
fn resp_pipeline_worker(
    spec: &RunSpec,
    client: &mut RespClient,
    mut rng: Rng,
    zipf: &Zipf,
    cache_zipf: &Zipf,
    duration: Duration,
) -> WorkerResult {
    let depth = spec.pipeline;
    let mut done = WorkerResult {
        hist: Histogram::new(),
        ops: 0,
        requests: 0,
        hit_cache: 0,
        miss_cache: 0,
        hit_durable: 0,
        miss_durable: 0,
        err_full: 0,
        err_corrupt: 0,
        shard_ops: vec![0],
        window_ops: Vec::new(),
        elapsed: Duration::ZERO,
        errors: Vec::new(),
    };
    let mut batch = Vec::with_capacity(depth);
    let mut read_at = vec![None; depth];
    let begin = Instant::now();
    loop {
        batch.clear();
        for _ in 0..depth {
            let class = choose_class(spec.durable_pct, &mut rng);
            let is_get = rng.below(100) < u64::from(spec.get_pct);
            let key_id = match class {
                Class::Durable => zipf.sample_key(&mut rng),
                Class::Cache => cache_zipf.sample_key(&mut rng),
            };
            let key = key_for(key_id, spec.key_size);
            let ttl_s = if is_get { 0 } else { spec.ttl.sample(&mut rng) };
            batch.push(Planned {
                class,
                is_get,
                key_id,
                key,
                shard: 0,
                ttl_s,
            });
        }
        read_at.fill(None);
        let sent = Instant::now();
        let mut pipe = client.pipeline();
        for r in &batch {
            if r.is_get {
                pipe.get(&r.key);
            } else {
                let value = value_for(r.key_id, spec.value_size);
                let ttl_ms = if r.ttl_s == 0 {
                    None
                } else {
                    Some(u64::from(r.ttl_s) * 1000)
                };
                pipe.set(&r.key, &value, ttl_ms);
            }
        }
        let replies = pipe.finish_with(|i| read_at[i] = Some(Instant::now()));
        let reply_end = Instant::now();
        done.requests += depth as u64;
        let replies = match replies {
            Ok(replies) => replies,
            Err(e) => {
                done.elapsed = reply_end - begin;
                done.errors.push(format!("batch of {depth} requests: {e}"));
                break;
            }
        };
        for ((r, reply), &at) in batch.iter().zip(replies).zip(&read_at) {
            if !r.is_get
                && spec.allow_err_full
                && matches!(&reply, RespReply::Error(msg) if is_resp_oom(msg))
            {
                done.err_full += 1;
                continue;
            }
            let hit = match check_resp_reply(r, &reply, spec.value_size) {
                Ok(hit) => hit,
                Err(msg) => {
                    done.errors.push(msg);
                    continue;
                }
            };
            if r.is_get {
                match (r.class, hit) {
                    (Class::Cache, true) => done.hit_cache += 1,
                    (Class::Cache, false) => done.miss_cache += 1,
                    (Class::Durable, true) => done.hit_durable += 1,
                    (Class::Durable, false) => done.miss_durable += 1,
                }
            }
            let lat = at.unwrap_or(reply_end).saturating_duration_since(sent);
            done.hist
                .record(u64::try_from(lat.as_nanos()).unwrap_or(u64::MAX));
            done.ops += 1;
            done.shard_ops[0] += 1;
        }
        done.elapsed = Instant::now() - begin;
        if !done.errors.is_empty() || done.elapsed >= duration {
            break;
        }
    }
    done
}

/// Validates one pipelined RESP2 reply; returns `Ok(true)` for a GET hit or
/// SET OK, `Ok(false)` for a GET null-bulk miss, and `Err` for wrong values,
/// RESP error replies, or unexpected reply types.
fn check_resp_reply(r: &Planned, reply: &RespReply, value_size: usize) -> Result<bool, String> {
    let key_id = r.key_id;
    match (r.is_get, reply) {
        (true, RespReply::Bulk(payload)) => {
            if *payload != value_for(key_id, value_size) {
                Err(format!("GET of key {key_id} returned a wrong value"))
            } else {
                Ok(true)
            }
        }
        (true, RespReply::NullBulk) => Ok(false),
        (true, RespReply::Error(msg)) => Err(format!("GET of key {key_id} answered -{msg}")),
        (true, other) => Err(format!(
            "GET of key {key_id} answered unexpected reply {other:?}"
        )),
        (false, RespReply::Simple(s)) if s.as_ref() == "OK" => Ok(true),
        (false, RespReply::Error(msg)) => Err(format!("PUT of key {key_id} answered -{msg}")),
        (false, other) => Err(format!(
            "PUT of key {key_id} answered unexpected reply {other:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The counter summed over all shards; 0 when no shard reports it.
    fn sum_stat(stats: &StatsSnapshot, name: &str) -> u64 {
        sum_stat_opt(stats, name).unwrap_or(0)
    }
    use emberkv_proto::{
        encode_response, parse_request, Hello, Opcode, Parsed, ResponseFrame, PROTO_VER,
    };
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::Arc;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // ----- a small in-process server -----

    #[derive(Default)]
    struct Fake {
        store: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
        /// When set, `Class::Cache` uses this map so durable and cache classes
        /// keep separate namespaces (matching `docs/design.md` section 2).
        cache_store: Option<Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>,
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
        /// Keys that answer `ErrCorrupt` on GET.
        corrupt_keys: Mutex<Vec<Vec<u8>>>,
        /// Every GET hit returns this value instead of the stored one.
        wrong_value: Mutex<Option<Vec<u8>>>,
        /// Largest request count between two reads that found a whole batch.
        biggest_burst: AtomicU64,
        /// Every PUT waits this long before it is stored.
        put_delay_ms: AtomicU64,
        /// A record file looked at when the first PUT arrives, and whether it
        /// was refused as incomplete then.
        watch_record: Mutex<Option<std::path::PathBuf>>,
        refused_at_first_put: Mutex<Option<bool>>,
        close_first_workers: usize,
        close_stats_after_put: bool,
        signal_on_stats_after_put: Option<Arc<AtomicBool>>,
        signal_on_put: Option<Arc<AtomicBool>>,
    }

    fn start_fake(fake: &Arc<Fake>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let fake = Arc::clone(fake);
        thread::spawn(move || {
            for (connection, stream) in listener.incoming().enumerate() {
                let Ok(mut s) = stream else { return };
                let _ = s.set_nodelay(true);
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
                                    if fake.corrupt_keys.lock().expect("lock").contains(&req.key) {
                                        resp.status = Status::ErrCorrupt;
                                    } else {
                                        let map = match (req.class, &fake.cache_store) {
                                            (Class::Cache, Some(cs)) => cs,
                                            _ => &fake.store,
                                        };
                                        match map.lock().expect("lock").get(&req.key) {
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
                                }
                                Opcode::Put => {
                                    if connection < fake.close_first_workers {
                                        return;
                                    }
                                    if let Some(flag) = &fake.signal_on_put {
                                        flag.store(true, Ordering::Release);
                                    }
                                    fake.puts.fetch_add(1, Ordering::SeqCst);
                                    thread::sleep(Duration::from_millis(
                                        fake.put_delay_ms.load(Ordering::SeqCst),
                                    ));
                                    if let Some(path) =
                                        fake.watch_record.lock().expect("lock").take()
                                    {
                                        *fake.refused_at_first_put.lock().expect("lock") =
                                            Some(RecordTable::load_complete(&path).is_err());
                                    }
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
                                        let map = match (req.class, &fake.cache_store) {
                                            (Class::Cache, Some(cs)) => cs,
                                            _ => &fake.store,
                                        };
                                        map.lock().expect("lock").insert(req.key, req.value);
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
                                    if fake.close_stats_after_put && p > 0 {
                                        return;
                                    }
                                    if p > 0 {
                                        if let Some(flag) = &fake.signal_on_stats_after_put {
                                            flag.store(true, Ordering::Release);
                                        }
                                    }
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
                (
                    n.to_string(),
                    if v == "na" {
                        f64::NAN
                    } else {
                        v.parse().expect("number")
                    },
                )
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
            // The fake server starts empty and these tests look at the requests.
            "--allow-all-miss",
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
        assert_eq!(
            names,
            ["ops_per_s", "p50_us", "p99_us", "p999_us", "hit_ratio"]
        );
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
                    "--allow-all-miss",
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
            assert_eq!(
                names,
                ["ops_per_s", "p50_us", "p99_us", "p999_us", "hit_ratio"]
            );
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
                "--allow-all-miss",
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
                "--allow-all-miss",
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
                "--allow-all-miss",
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
        assert_eq!(
            names,
            ["ops_per_s", "p50_us", "p99_us", "p999_us", "hit_ratio"]
        );
        assert!(lines(&stdout)[0].1 > 0.0);

        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);
        assert!(text.contains("transport=embedded"));
        assert!(text.contains("shards=2"));
        assert!(text.contains("client_connections=0\n"));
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
                assert_eq!(e.expected_shards, None);
            }
            other => panic!("expected Embedded target, got {other:?}"),
        }

        let with_shards = RunSpec::parse_mix(&args(
            &[
                "mix",
                "--embedded",
                "--dir",
                "/tmp/store",
                "--shards",
                "4",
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
        .expect("valid embedded --dir --shards");
        match with_shards.target {
            TargetCfg::Embedded(e) => {
                assert_eq!(e.dir, Some(PathBuf::from("/tmp/store")));
                assert_eq!(e.shards, 4);
                assert_eq!(e.expected_shards, Some(4));
                assert_eq!(e.ram_gb, DEFAULT_RAM_GB_PER_SHARD * 4.0);
            }
            other => panic!("expected Embedded target, got {other:?}"),
        }

        for extra in [
            &["--ram-only"][..],
            &["--shards", "0"][..],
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
        assert_eq!(
            names,
            ["ops_per_s", "p50_us", "p99_us", "p999_us", "hit_ratio"]
        );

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
            [
                "total",
                "sent",
                "skipped",
                "skipped_pct",
                "err_full",
                "speed",
                "replayed_s",
                "behind_s"
            ]
        );
        assert_eq!(parsed[0].1, 4.0);
        assert_eq!(parsed[1].1, 3.0);
        assert_eq!(parsed[2].1, 1.0);
        assert_eq!(parsed[3].1, 25.0);
        assert_eq!(parsed[4].1, 0.0);
        assert_eq!(parsed[5].1, 10.0);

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
                    "--allow-all-miss",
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

    // ----- T-8.5: multi-shard --threads, --pin-cores, --per-shard, stats --shard -----

    #[derive(Default)]
    struct MultiShardFake {
        conns_accepted: AtomicU64,
        gets: AtomicU64,
        puts: AtomicU64,
        wrong_shard: AtomicU64,
        not_ready: std::sync::atomic::AtomicBool,
        /// Keyed requests in the order they arrived.
        log: Mutex<Vec<(Opcode, Vec<u8>)>>,
        /// Answer every keyed request with `ERR_WRONG_SHARD`.
        refuse: std::sync::atomic::AtomicBool,
        /// Close the connection instead of answering a keyed request.
        hang_up: std::sync::atomic::AtomicBool,
        /// Wait this long before handling the bytes of one read.
        delay_ms: AtomicU64,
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

    fn start_multi_fake(nshards: u16, hash_seed: u64) -> (u16, Vec<Arc<MultiShardFake>>) {
        let (listeners, base) = bind_consecutive(nshards);
        let mut shards = Vec::with_capacity(usize::from(nshards));
        for (idx, listener) in listeners.into_iter().enumerate() {
            let shard_id = idx as u16;
            let state = Arc::new(MultiShardFake::default());
            shards.push(Arc::clone(&state));
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut s) = stream else { return };
                    let _ = s.set_nodelay(true);
                    state.conns_accepted.fetch_add(1, Ordering::SeqCst);
                    let state = Arc::clone(&state);
                    thread::spawn(move || {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 65536];
                        loop {
                            while let Parsed::Frame { frame, consumed } = parse_request(&buf) {
                                buf.drain(..consumed);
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
                                            shard_id,
                                            nshards,
                                            hash_seed,
                                            key_max: 255,
                                            val_max: 8192,
                                        }
                                        .encode(&mut resp.payload);
                                    }
                                    Opcode::Stats => {
                                        if state.not_ready.load(Ordering::SeqCst) {
                                            resp.status = Status::ErrNotReady;
                                        } else {
                                            let g = state.gets.load(Ordering::SeqCst);
                                            let p = state.puts.load(Ordering::SeqCst);
                                            resp.payload = format!(
                                                "shard={shard_id}\nget_cache={g}\nput_cache={p}\n"
                                            )
                                            .into_bytes();
                                        }
                                    }
                                    Opcode::Get | Opcode::Put | Opcode::Delete => {
                                        if state.hang_up.load(Ordering::SeqCst) {
                                            return;
                                        }
                                        state
                                            .log
                                            .lock()
                                            .unwrap()
                                            .push((req.opcode, req.key.clone()));
                                        let h = emberkv_hash::KeyHash(emberkv_hash::key_hash(
                                            hash_seed,
                                            req.class.code(),
                                            &req.key,
                                        ));
                                        if h.shard(nshards) != shard_id {
                                            state.wrong_shard.fetch_add(1, Ordering::SeqCst);
                                            resp.status = Status::ErrWrongShard;
                                        } else if req.opcode == Opcode::Get {
                                            state.gets.fetch_add(1, Ordering::SeqCst);
                                            resp.status = Status::NotFound;
                                        } else if req.opcode == Opcode::Put {
                                            state.puts.fetch_add(1, Ordering::SeqCst);
                                        }
                                    }
                                }
                                if state.refuse.load(Ordering::SeqCst)
                                    && !matches!(req.opcode, Opcode::Hello | Opcode::Stats)
                                {
                                    resp.status = Status::ErrWrongShard;
                                }
                                let mut out = Vec::new();
                                encode_response(&resp, &mut out);
                                use std::io::Write as _;
                                if s.write_all(&out).is_err() {
                                    return;
                                }
                            }
                            match s.read(&mut chunk) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    let ms = state.delay_ms.load(Ordering::SeqCst);
                                    thread::sleep(Duration::from_millis(ms));
                                    buf.extend_from_slice(&chunk[..n]);
                                }
                            }
                        }
                    });
                }
            });
        }
        (base, shards)
    }

    #[test]
    fn mix_threads_flag_opens_per_thread_connections_to_every_shard() {
        let (base, shards) = start_multi_fake(4, 0x51A7_D00D);
        let port = base.to_string();
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "400",
                "--get-pct",
                "95",
                "--seconds",
                "0.25",
                "--threads",
                "3",
                "--zipf",
                "0",
                "--per-shard",
            ]),
            &mut out,
        )
        .expect("multi-shard mix with --threads");

        let parsed = lines(&out);
        let names: Vec<&str> = parsed.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "ops_per_s",
                "p50_us",
                "p99_us",
                "p999_us",
                "hit_ratio",
                "shard_0_ops_per_s",
                "shard_1_ops_per_s",
                "shard_2_ops_per_s",
                "shard_3_ops_per_s",
            ]
        );
        for (i, s) in shards.iter().enumerate() {
            assert_eq!(
                s.conns_accepted.load(Ordering::SeqCst),
                3,
                "shard {i} must receive one connection per generator thread"
            );
            assert_eq!(
                s.wrong_shard.load(Ordering::SeqCst),
                0,
                "shard {i} got misrouted key"
            );
            let handled = s.gets.load(Ordering::SeqCst) + s.puts.load(Ordering::SeqCst);
            assert!(handled > 0, "shard {i} handled 0 ops");
            assert!(parsed[5 + i].1 > 0.0, "shard {i} ops_per_s was 0");
        }
    }

    #[test]
    fn mix_zipf_per_shard_identifies_bottleneck_shard_and_records_report() {
        let seed = 0xCAFE_1234_5678_9ABC;
        let (base, shards) = start_multi_fake(4, seed);
        let port = base.to_string();
        let out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("emberkv-bench-t85-zipf-{}.txt", std::process::id()));
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "500",
                "--get-pct",
                "95",
                "--seconds",
                "0.3",
                "--threads",
                "2",
                "--zipf",
                "0.99",
                "--per-shard",
                "--out",
                out_path.to_str().unwrap(),
            ]),
            &mut out,
        )
        .expect("zipf mix");

        let parsed: BTreeMap<String, f64> = lines(&out).into_iter().collect();
        let hot_key = key_for(0, DEFAULT_KEY_SIZE);
        let hot_shard =
            emberkv_hash::KeyHash(emberkv_hash::key_hash(seed, Class::Cache.code(), &hot_key))
                .shard(4);
        let hot_rate = parsed[&format!("shard_{hot_shard}_ops_per_s")];
        for s in 0..4u16 {
            if s != hot_shard {
                let other_rate = parsed[&format!("shard_{s}_ops_per_s")];
                assert!(
                    hot_rate > other_rate,
                    "expected hot shard {hot_shard} ({hot_rate}) > shard {s} ({other_rate})"
                );
            }
        }

        let text = std::fs::read_to_string(&out_path).expect("read report");
        let _ = std::fs::remove_file(&out_path);
        assert!(text.contains("threads=2\n"));
        assert!(text.contains("client_connections=8\n"));
        assert!(text.contains("[per_shard]\n"));
        let total_ops: u64 = text
            .lines()
            .find_map(|l| l.strip_prefix("ops="))
            .unwrap()
            .parse()
            .unwrap();
        let mut sum_shard_ops = 0u64;
        for (i, s) in shards.iter().enumerate() {
            let reported: u64 = text
                .lines()
                .find_map(|l| l.strip_prefix(&format!("shard_{i}_ops=")))
                .unwrap()
                .parse()
                .unwrap();
            let server_saw = s.gets.load(Ordering::SeqCst) + s.puts.load(Ordering::SeqCst);
            assert_eq!(reported, server_saw, "shard {i} op count mismatch");
            sum_shard_ops += reported;
        }
        assert_eq!(sum_shard_ops, total_ops);
    }

    /// Runs `mix` against `port` and returns the printed lines and the
    /// `--out` report.
    fn mix_report(port: u16, tag: &str, extra: &[&str]) -> (Vec<(String, f64)>, String) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "emberkv-bench-t85-{tag}-{}.txt",
                std::process::id()
            ));
        let port = port.to_string();
        let mut argv = vec![
            "mix",
            "--port",
            &port,
            "--keys",
            "300",
            "--zipf",
            "0.99",
            "--per-shard",
            "--out",
            path.to_str().unwrap(),
        ];
        argv.extend_from_slice(extra);
        let mut out = Vec::new();
        run(&args(&argv), &mut out).expect("mix");
        let text = std::fs::read_to_string(&path).expect("read report");
        let _ = std::fs::remove_file(&path);
        (lines(&out), text)
    }

    fn report_value(text: &str, name: &str) -> u64 {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("no {name} in the report"))
            .parse()
            .expect("number")
    }

    #[test]
    fn mix_pipeline_counts_every_request_once_and_per_shard() {
        let (base, shards) = start_multi_fake(4, 0x0D07);
        let (printed, text) = mix_report(
            base,
            "count",
            &[
                "--get-pct",
                "80",
                "--seconds",
                "0.2",
                "--threads",
                "2",
                "--pipeline",
                "7",
            ],
        );
        assert_eq!(printed.len(), 9, "the same lines as one request at a time");
        assert!(text.contains("pipeline=7\n"));
        let ops = report_value(&text, "ops");
        assert!(ops > 0);
        assert_eq!(
            ops % 7,
            0,
            "a batch that was sent is read and counted whole"
        );
        let mut seen = 0;
        for (i, s) in shards.iter().enumerate() {
            let here = s.log.lock().unwrap().len() as u64;
            assert_eq!(report_value(&text, &format!("shard_{i}_ops")), here);
            assert_eq!(s.wrong_shard.load(Ordering::SeqCst), 0);
            seen += here;
        }
        assert_eq!(seen, ops);
    }

    #[test]
    fn mix_pipeline_sends_the_same_requests_as_one_at_a_time() {
        let sequences = |depth: &str, tag: &str, seconds: &str| {
            let (base, shards) = start_multi_fake(4, 0x5EED);
            mix_report(
                base,
                tag,
                &[
                    "--get-pct",
                    "70",
                    "--seconds",
                    seconds,
                    "--threads",
                    "1",
                    "--pipeline",
                    depth,
                ],
            );
            shards
                .iter()
                .map(|s| s.log.lock().unwrap().clone())
                .collect::<Vec<_>>()
        };
        // A busy machine sends little in a short time: then run longer.
        let (one, many) = ["0.2", "2", "10"]
            .iter()
            .map(|seconds| {
                (
                    sequences("1", "seq1", seconds),
                    sequences("9", "seq9", seconds),
                )
            })
            .find(|(one, many)| one.iter().chain(many).all(|log| log.len() > 20))
            .expect("enough requests to compare");
        for (shard, (a, b)) in one.iter().zip(&many).enumerate() {
            // The runs differ in length only.
            let n = a.len().min(b.len());
            assert_eq!(a[..n], b[..n], "shard {shard}");
        }
        let all: Vec<_> = many.iter().flatten().collect();
        let gets = all.iter().filter(|(op, _)| *op == Opcode::Get).count();
        let pct = 100 * gets / all.len();
        assert!((60..=80).contains(&pct), "GET share {pct}%");
    }

    #[test]
    fn mix_pipeline_latency_is_from_the_send_of_the_batch_to_the_own_reply() {
        let (base, shards) = start_multi_fake(4, 0x1A7E);
        // The last shard to be read answers late.
        shards[3].delay_ms.store(200, Ordering::SeqCst);
        let port = base.to_string();
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--allow-all-miss",
                "--port",
                &port,
                "--keys",
                "4000",
                "--get-pct",
                "100",
                "--seconds",
                "0.5",
                "--threads",
                "1",
                "--zipf",
                "0",
                "--pipeline",
                "64",
            ]),
            &mut out,
        )
        .expect("mix");
        let parsed: BTreeMap<String, f64> = lines(&out).into_iter().collect();
        // Replies of shards 0 to 2 are read before the slow one: their latency
        // is short. A batch time shared out over 64 requests would be 3 ms.
        assert!(parsed["p50_us"] < 150_000.0, "p50 {}", parsed["p50_us"]);
        // Replies of shard 3 waited for the whole delay.
        assert!(parsed["p99_us"] >= 190_000.0, "p99 {}", parsed["p99_us"]);
    }

    #[test]
    fn mix_pipeline_fails_on_an_error_status_or_a_closed_connection() {
        for (refuse, wanted) in [(true, "ErrWrongShard"), (false, "batch of 8 requests")] {
            let (base, shards) = start_multi_fake(2, 0xBAD);
            if refuse {
                shards[1].refuse.store(true, Ordering::SeqCst);
            } else {
                shards[1].hang_up.store(true, Ordering::SeqCst);
            }
            let port = base.to_string();
            let mut out = Vec::new();
            let err = run(
                &args(&[
                    "mix",
                    "--port",
                    &port,
                    "--keys",
                    "200",
                    "--get-pct",
                    "50",
                    "--seconds",
                    "5",
                    "--threads",
                    "2",
                    "--zipf",
                    "0",
                    "--pipeline",
                    "8",
                ]),
                &mut out,
            )
            .expect_err("the run must fail");
            let text = format!("{err:?}");
            assert!(text.contains(wanted), "{text}");
            assert!(out.is_empty(), "no numbers from a failed run");
        }
    }

    #[test]
    fn mix_pipeline_usage_errors() {
        let base = [
            "mix",
            "--keys",
            "10",
            "--get-pct",
            "50",
            "--seconds",
            "1",
            "--threads",
            "1",
            "--zipf",
            "0",
        ];
        let cases: [&[&str]; 4] = [
            &["--port", "7000", "--pipeline", "0"],
            &["--port", "7000", "--pipeline", "1024"],
            &[
                "--port",
                "7000",
                "--pipeline",
                "2",
                "--mode",
                "open",
                "--rate",
                "10",
            ],
            &["--embedded", "--ram-only", "--pipeline", "2"],
        ];
        for extra in cases {
            let mut argv = base.to_vec();
            argv.extend_from_slice(extra);
            let err = run(&args(&argv), &mut Vec::new()).expect_err("usage");
            assert!(matches!(err, BenchError::Usage(_)), "{extra:?}: {err:?}");
        }
    }

    #[test]
    fn mix_threads_and_pin_cores_validation_and_worker_pinning() {
        let base = [
            "mix",
            "--port",
            "7000",
            "--keys",
            "10",
            "--get-pct",
            "95",
            "--seconds",
            "0.1",
            "--zipf",
            "0",
        ];
        for extra in [
            &[][..],
            &["--threads", "2", "--conns", "2"][..],
            &["--threads", "0"][..],
            &["--threads", "4097"][..],
            &["--threads", "1", "--pin-cores", ""][..],
            &["--threads", "1", "--pin-cores", "3-1"][..],
            &["--threads", "1", "--pin-cores", "abc"][..],
            &["--threads", "1", "--pin-cores", "0,"][..],
        ] {
            let mut cmd = args(&base);
            cmd.extend(args(extra));
            assert!(
                matches!(run(&cmd, &mut Vec::new()), Err(BenchError::Usage(_))),
                "expected Usage error for {extra:?}"
            );
        }
        assert_eq!(parse_core_list("0").unwrap(), vec![0]);
        assert_eq!(parse_core_list("0,2-4,7").unwrap(), vec![0, 2, 3, 4, 7]);

        // Pinning to an impossible core fails cleanly before spawning workers.
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let err = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "10",
                "--get-pct",
                "95",
                "--seconds",
                "0.1",
                "--threads",
                "2",
                "--zipf",
                "0",
                "--pin-cores",
                "999999",
            ]),
            &mut Vec::new(),
        )
        .expect_err("disallowed core must fail");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("not in the allowed cores")),
            "{err}"
        );

        // Pinning workers to allowed cores succeeds and leaves the main thread unpinned.
        let allowed = emberkv_uring::sys::allowed_cores().expect("allowed cores");
        let core_arg = if allowed.len() >= 2 {
            format!("{},{}", allowed[0], allowed[1])
        } else {
            allowed[0].to_string()
        };
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "50",
                "--get-pct",
                "95",
                "--seconds",
                "0.15",
                "--threads",
                "2",
                "--zipf",
                "0",
                "--pin-cores",
                &core_arg,
            ]),
            &mut out,
        )
        .expect("pinned run");
        assert!(lines(&out)[0].1 > 0.0);
        assert_eq!(
            emberkv_uring::sys::allowed_cores().expect("allowed after"),
            allowed
        );
    }

    #[test]
    fn stats_shard_flag_reads_single_or_all_shards_and_rejects_not_ready() {
        let (base, shards) = start_multi_fake(4, 42);
        let port = base.to_string();

        let mut out0 = Vec::new();
        run(&args(&["stats", "--port", &port]), &mut out0).expect("default stats");
        assert!(String::from_utf8(out0).unwrap().starts_with("shard=0\n"));

        let mut out2 = Vec::new();
        run(
            &args(&["stats", "--port", &port, "--shard", "2"]),
            &mut out2,
        )
        .expect("shard 2 stats");
        assert!(String::from_utf8(out2).unwrap().starts_with("shard=2\n"));

        let mut out_all = Vec::new();
        run(
            &args(&["stats", "--port", &port, "--shard", "all"]),
            &mut out_all,
        )
        .expect("all shards stats");
        let all_text = String::from_utf8(out_all).unwrap();
        for s in 0..4 {
            assert!(all_text.contains(&format!("[shard={s}]\nshard={s}\n")));
        }

        shards[3].not_ready.store(true, Ordering::SeqCst);
        let err = run(
            &args(&["stats", "--port", &port, "--shard", "all"]),
            &mut Vec::new(),
        )
        .expect_err("shard 3 not ready");
        assert!(matches!(err, BenchError::Failed(_)), "{err:?}");

        let bad = run(
            &args(&["stats", "--port", &port, "--shard", "nope"]),
            &mut Vec::new(),
        );
        assert!(matches!(bad, Err(BenchError::Usage(_))), "{bad:?}");
    }

    // ----- T-7.6: --ops, --record, --cache-keys, --allow-err-full, verify -----

    #[test]
    fn mix_ops_executes_exact_operation_count_and_rejects_bad_combos() {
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
                "0",
                "--class",
                "durable",
                "--ops",
                "250",
                "--conns",
                "4",
                "--zipf",
                "0.99",
                "--key-size",
                "16",
                "--value-size",
                "32",
            ]),
            &mut out,
        )
        .expect("mix --ops");
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), 250);
        assert_eq!(fake.get_durable.load(Ordering::SeqCst), 0);

        // --ops and --seconds together is a usage error.
        let both = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "10",
                "--get-pct",
                "0",
                "--ops",
                "5",
                "--seconds",
                "1",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]),
            &mut Vec::new(),
        );
        assert!(matches!(both, Err(BenchError::Usage(_))));

        // --ops with --mode open is a usage error.
        let open_ops = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "10",
                "--get-pct",
                "0",
                "--ops",
                "5",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "100",
            ]),
            &mut Vec::new(),
        );
        assert!(matches!(open_ops, Err(BenchError::Usage(_))));
    }

    #[test]
    fn fill_and_mix_with_record_and_verify_reports_lost_old_wrong_separately() {
        let dir =
            std::env::temp_dir().join(format!("emberkv-bench-verify-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let rec_path = dir.join("durable.rec");
        let rec_str = rec_path.to_str().expect("utf8").to_string();

        let fake = Arc::new(Fake {
            cache_store: Some(Mutex::new(BTreeMap::new())),
            ..Fake::default()
        });
        let port = start_fake(&fake).to_string();

        // 1. Fill 40 durable keys with --record.
        let mut out = Vec::new();
        run(
            &args(&[
                "fill",
                "--port",
                &port,
                "--keys",
                "40",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--class",
                "durable",
                "--record",
                &rec_str,
                "--record-seed",
                "77",
            ]),
            &mut out,
        )
        .expect("recorded fill");
        assert_eq!(lines(&out), [("filled".to_string(), 40.0)]);

        // Re-running fill skips already-confirmed keys (0 extra PUTs).
        let puts_after_fill = fake.put_durable.load(Ordering::SeqCst);
        let mut out2 = Vec::new();
        run(
            &args(&[
                "fill",
                "--port",
                &port,
                "--keys",
                "40",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--class",
                "durable",
                "--record",
                &rec_str,
            ]),
            &mut out2,
        )
        .expect("resumed fill");
        assert_eq!(fake.put_durable.load(Ordering::SeqCst), puts_after_fill);

        // Save v1 of key 5 before overwrites so we can simulate an OLD value later.
        let key5 = key_for(5, 16);
        let key5_v1 = fake
            .store
            .lock()
            .expect("lock")
            .get(&key5)
            .expect("key 5 present")
            .clone();

        // 2. Run mixed durable + cache overwrites updating the record.
        let mut mix_out = Vec::new();
        run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "40",
                "--cache-keys",
                "80",
                "--get-pct",
                "20",
                "--durable-pct",
                "70",
                "--ttl",
                "1200",
                "--ops",
                "400",
                "--conns",
                "4",
                "--zipf",
                "0",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--record",
                &rec_str,
                "--allow-err-full",
                "--seed",
                "11",
            ]),
            &mut mix_out,
        )
        .expect("recorded mix");
        let mix_map: BTreeMap<String, f64> = lines(&mix_out).into_iter().collect();
        assert_eq!(mix_map.get("err_full"), Some(&0.0));
        assert_eq!(mix_map.get("err_corrupt"), Some(&0.0));

        // 3. Clean verify passes (both full and sampled).
        let mut v_ok = Vec::new();
        run(
            &args(&["verify", "--port", &port, "--record", &rec_str]),
            &mut v_ok,
        )
        .expect("clean verify");
        let v_map: BTreeMap<String, f64> = lines(&v_ok).into_iter().collect();
        assert_eq!(v_map["checked"], 40.0);
        assert_eq!(v_map["ok"], 40.0);
        assert_eq!(v_map["lost"], 0.0);
        assert_eq!(v_map["old"], 0.0);
        assert_eq!(v_map["wrong"], 0.0);

        let mut v_sample = Vec::new();
        run(
            &args(&[
                "verify", "--port", &port, "--record", &rec_str, "--sample", "15", "--seed", "9",
            ]),
            &mut v_sample,
        )
        .expect("sampled verify");
        let vs_map: BTreeMap<String, f64> = lines(&v_sample).into_iter().collect();
        assert_eq!(vs_map["checked"], 15.0);
        assert_eq!(vs_map["ok"], 15.0);

        // 4. Tamper with the store:
        //    - key 1: deleted -> LOST
        //    - key 5: ensure confirmed >= 2, then revert to v1 -> OLD
        //    - key 10: corrupt payload byte -> WRONG
        //    - key 11: copy key 12's value -> WRONG
        //    - key 13: server returns ErrCorrupt -> CORRUPT
        let rec_loaded = RecordTable::load(&rec_path).expect("load rec");
        // Guarantee key 5 has confirmed >= 2 by bumping it if uniform missed it.
        if rec_loaded.state(5).0 < 2 {
            let _g = rec_loaded.lock_key(5);
            let (_, v2) = rec_loaded.begin_put(5).expect("begin");
            rec_loaded.commit_put(5, v2);
            rec_loaded.save_atomic(&rec_path).expect("save");
        }
        {
            let mut store = fake.store.lock().expect("lock");
            store.remove(&key_for(1, 16));
            store.insert(key5, key5_v1);
            store.get_mut(&key_for(10, 16)).expect("k10")[20] ^= 0xAA;
            let k12_val = store.get(&key_for(12, 16)).expect("k12").clone();
            store.insert(key_for(11, 16), k12_val);
        }
        fake.corrupt_keys
            .lock()
            .expect("lock")
            .push(key_for(13, 16));

        let mut v_bad = Vec::new();
        let err = run(
            &args(&["verify", "--port", &port, "--record", &rec_str]),
            &mut v_bad,
        )
        .expect_err("tampered verify must fail");
        assert!(matches!(err, BenchError::Failed(_)), "{err:?}");
        let bad_map: BTreeMap<String, f64> = lines(&v_bad).into_iter().collect();
        assert_eq!(bad_map["checked"], 40.0);
        assert_eq!(bad_map["ok"], 35.0);
        assert_eq!(bad_map["lost"], 1.0);
        assert_eq!(bad_map["old"], 1.0);
        assert_eq!(bad_map["wrong"], 2.0);
        assert_eq!(bad_map["corrupt"], 1.0);
        assert_eq!(bad_map["errors"], 0.0);

        // 5. --allow-err-full lets mix keep running and does not advance confirmed versions.
        let before_total = RecordTable::load(&rec_path)
            .expect("load")
            .total_confirmed();
        *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
        let mut full_out = Vec::new();
        let err = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "40",
                "--get-pct",
                "0",
                "--class",
                "durable",
                "--ops",
                "10",
                "--conns",
                "2",
                "--zipf",
                "0",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--record",
                &rec_str,
                "--allow-err-full",
            ]),
            &mut full_out,
        )
        .expect_err("every PUT rejected: nothing to measure");
        assert!(
            err.to_string().contains("err_full=10"),
            "rejected PUTs are not operations: {err}"
        );
        assert!(full_out.is_empty());
        let after_rec = RecordTable::load(&rec_path).expect("load after");
        assert_eq!(after_rec.total_confirmed(), before_total);
        // No in-flight bit left behind after rejected ErrFull.
        for k in 0..40 {
            let (c, a) = after_rec.state(k);
            assert_eq!(c, a, "key {k} must not stay in_flight after ErrFull");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ----- measurement review -----

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("emberkv-bench-review-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// A record of one key with `confirmed = 5` and version 6 in flight.
    fn record_with_a_write_in_flight(path: &std::path::Path) -> u64 {
        let seed = 11;
        let rec = RecordTable::new(1, 16, 64, seed).expect("new");
        for _ in 0..5 {
            let (_, v) = rec.begin_put(0).expect("begin");
            rec.commit_put(0, v);
        }
        rec.begin_put(0).expect("in flight");
        rec.save_atomic(path).expect("save");
        seed
    }

    #[test]
    fn a_write_in_flight_is_classified_before_it_is_overwritten() {
        let dir = temp("in-flight");
        let path = dir.join("durable.rec");
        let key = key_for(0, 16);
        for (stored, what) in [
            (None, "lost"),
            (Some(3), "old version"),
            (Some(0), "wrong value"),
            (Some(5), ""),
            (Some(6), ""),
        ] {
            let seed = record_with_a_write_in_flight(&path);
            let fake = Arc::new(Fake::default());
            let port = start_fake(&fake).to_string();
            if let Some(ver) = stored {
                let value = match ver {
                    0 => vec![7u8; 64],
                    v => versioned_value(seed, 0, v, 64),
                };
                fake.store.lock().expect("lock").insert(key.clone(), value);
            }
            let mix = args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "1",
                "--get-pct",
                "0",
                "--class",
                "durable",
                "--ops",
                "1",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--value-size",
                "64",
                "--record",
                path.to_str().expect("utf8"),
            ]);
            let got = run(&mix, &mut Vec::new());
            let rec = RecordTable::load_complete(&path).expect("load");
            if what.is_empty() {
                got.unwrap_or_else(|e| panic!("stored {stored:?}: {e}"));
                assert_eq!(fake.puts.load(Ordering::SeqCst), 1);
            } else {
                let err = got.expect_err("bad value").to_string();
                assert!(err.contains(what), "{err}");
                assert_eq!(fake.puts.load(Ordering::SeqCst), 0, "overwritten");
                assert_eq!(rec.state(0), (5, 6), "evidence kept");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fill_classifies_a_first_write_in_flight_before_it_writes() {
        let dir = temp("fill-in-flight");
        let path = dir.join("durable.rec");
        let rec = RecordTable::new(1, 16, 64, 1).expect("new");
        rec.begin_put(0).expect("in flight");
        rec.save_atomic(&path).expect("save");
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        fake.store
            .lock()
            .expect("lock")
            .insert(key_for(0, 16), vec![7u8; 64]);
        let err = run(
            &args(&[
                "fill",
                "--port",
                &port,
                "--keys",
                "1",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--class",
                "durable",
                "--record",
                path.to_str().expect("utf8"),
            ]),
            &mut Vec::new(),
        )
        .expect_err("wrong value");
        assert!(err.to_string().contains("wrong value"), "{err}");
        assert_eq!(fake.puts.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_record_is_marked_incomplete_before_the_first_write() {
        let dir = temp("mark");
        let path = dir.join("durable.rec");
        let rec_str = path.to_str().expect("utf8").to_string();
        for command in [
            &[
                "fill",
                "--keys",
                "4",
                "--key-size",
                "16",
                "--value-size",
                "64",
            ][..],
            &[
                "mix",
                "--keys",
                "4",
                "--value-size",
                "64",
                "--get-pct",
                "0",
                "--ops",
                "3",
                "--conns",
                "1",
                "--zipf",
                "0",
            ][..],
        ] {
            let fake = Arc::new(Fake::default());
            let port = start_fake(&fake).to_string();
            *fake.watch_record.lock().expect("lock") = Some(path.clone());
            let mut line = args(command);
            line.extend(args(&[
                "--port", &port, "--class", "durable", "--record", &rec_str,
            ]));
            run(&line, &mut Vec::new()).expect("run");
            assert_eq!(
                *fake.refused_at_first_put.lock().expect("lock"),
                Some(true),
                "{command:?}"
            );
            RecordTable::load_complete(&path).expect("complete after the run");
        }
        // A record left open by a killed writer is not verified against.
        let rec = RecordTable::load(&path).expect("load");
        rec.mark_open(&path).expect("mark");
        let err = run(
            &args(&["verify", "--port", "1", "--record", &rec_str]),
            &mut Vec::new(),
        )
        .expect_err("stale");
        assert!(err.to_string().contains("stale"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_recording_run_is_an_error_and_keeps_the_record() {
        let dir = temp("interrupted");
        let path = dir.join("durable.rec");
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let spec = RunSpec::parse_mix(&args(&[
            "--port",
            &port,
            "--keys",
            "50",
            "--value-size",
            "64",
            "--get-pct",
            "0",
            "--class",
            "durable",
            "--seconds",
            "60",
            "--conns",
            "2",
            "--zipf",
            "0",
            "--record",
            path.to_str().expect("utf8"),
        ]))
        .expect("spec");
        let stop = AtomicBool::new(false);
        let got = thread::scope(|scope| {
            scope.spawn(|| {
                while fake.puts.load(Ordering::SeqCst) < 20 {
                    thread::yield_now();
                }
                stop.store(true, Ordering::SeqCst);
            });
            execute_run_stoppable(&spec, &|_| Ok(()), Some(&stop))
        });
        let err = got.expect_err("interrupted").to_string();
        assert!(err.contains("interrupted"), "{err}");
        let rec = RecordTable::load_complete(&path).expect("saved");
        assert!(rec.total_confirmed() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_later_worker_error_is_visible_after_connection_failures() {
        let fake = Arc::new(Fake {
            close_first_workers: 5,
            put_status: Mutex::new(Some(Status::ErrCorrupt)),
            ..Fake::default()
        });
        let port = start_fake(&fake).to_string();
        let err = run(
            &args(&[
                "mix",
                "--port",
                &port,
                "--keys",
                "100",
                "--class",
                "durable",
                "--get-pct",
                "0",
                "--seconds",
                "1",
                "--conns",
                "6",
                "--zipf",
                "0",
            ]),
            &mut Vec::new(),
        )
        .expect_err("failed load")
        .to_string();
        assert!(
            err.contains("6 error(s)") && err.contains("ErrCorrupt"),
            "{err}"
        );
    }

    #[test]
    fn failed_stats_preserves_the_record_and_the_worker_error() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let dir = temp("failed-stats");
        for (warmup, response) in [
            ("0.03", Some(Status::ErrCorrupt)),
            ("0", Some(Status::ErrCorrupt)),
            ("0.03", None),
        ] {
            let path = dir.join("durable.rec");
            let out = dir.join("report");
            let _ = std::fs::remove_file(&path);
            let fake = Arc::new(Fake {
                close_stats_after_put: true,
                put_status: Mutex::new(response),
                ..Fake::default()
            });
            let port = start_fake(&fake).to_string();
            let err = run(
                &args(&[
                    "mix",
                    "--port",
                    &port,
                    "--keys",
                    "1",
                    "--class",
                    "durable",
                    "--get-pct",
                    "0",
                    "--ops",
                    "1",
                    "--conns",
                    "1",
                    "--zipf",
                    "0",
                    "--warmup-seconds",
                    warmup,
                    "--record",
                    path.to_str().expect("path"),
                    "--out",
                    out.to_str().expect("path"),
                ]),
                &mut Vec::new(),
            )
            .expect_err("failed load")
            .to_string();
            let expected = if response.is_some() {
                "ErrCorrupt"
            } else {
                "STATS"
            };
            assert!(err.contains(expected), "{err}");
            let rec = RecordTable::load_complete(&path).expect("record saved");
            if response.is_none() {
                assert!(rec.total_confirmed() > 0);
            }
            assert!(!out.exists(), "no report for a failed run");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_observed_in_flight_write_cannot_roll_back() {
        let dir = temp("observed-write");
        let path = dir.join("durable.rec");
        let seed = record_with_a_write_in_flight(&path);
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let key = key_for(0, 16);
        let put_version = |ver| {
            fake.store
                .lock()
                .expect("lock")
                .insert(key.clone(), versioned_value(seed, 0, ver, 64));
        };
        let mix = args(&[
            "mix",
            "--port",
            &port,
            "--keys",
            "1",
            "--class",
            "durable",
            "--value-size",
            "64",
            "--get-pct",
            "100",
            "--ops",
            "1",
            "--conns",
            "1",
            "--zipf",
            "0",
            "--record",
            path.to_str().expect("path"),
        ]);
        put_version(5);
        run(&mix, &mut Vec::new()).expect("confirmed version is allowed");
        assert_eq!(
            RecordTable::load_complete(&path).expect("load").state(0),
            (5, 6)
        );
        put_version(6);
        run(&mix, &mut Vec::new()).expect("observed the attempted version");
        put_version(5);
        let err = run(
            &args(&[
                "verify",
                "--port",
                &port,
                "--record",
                path.to_str().expect("path"),
            ]),
            &mut Vec::new(),
        )
        .expect_err("rollback")
        .to_string();
        assert!(err.contains("old=1"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rejected_put_is_not_an_operation() {
        for pipeline in ["1", "8"] {
            let fake = Arc::new(Fake::default());
            let port = start_fake(&fake).to_string();
            *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
            let (lines, report) = mix_report(
                port.parse().expect("port"),
                &format!("rejected-{pipeline}"),
                &[
                    "--get-pct",
                    "50",
                    "--seconds",
                    "0.3",
                    "--conns",
                    "1",
                    "--allow-err-full",
                    "--pipeline",
                    pipeline,
                ],
            );
            let (gets, puts) = (
                fake.gets.load(Ordering::SeqCst),
                fake.puts.load(Ordering::SeqCst),
            );
            assert!(puts > 0);
            assert_eq!(report_value(&report, "err_full"), puts, "{report}");
            assert_eq!(report_value(&report, "ops"), gets, "{report}");
            assert!(lines
                .iter()
                .any(|(k, v)| k == "err_full" && *v == puts as f64));
        }
    }

    #[test]
    fn ycsb_d_reads_only_keys_already_written() {
        let dir = temp("ycsb-d");
        let out = dir.join("report.txt");
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        for i in 0..100 {
            fake.store
                .lock()
                .expect("lock")
                .insert(key_for(i, 16), value_for(i, 16));
        }
        fake.put_delay_ms.store(20, Ordering::SeqCst);
        run(
            &args(&[
                "ycsb",
                "--workload",
                "d",
                "--port",
                &port,
                "--keys",
                "100",
                "--seconds",
                "0.6",
                "--conns",
                "4",
                "--out",
                out.to_str().expect("utf8"),
            ]),
            &mut Vec::new(),
        )
        .expect("ycsb d");
        let report = std::fs::read_to_string(&out).expect("report");
        assert!(fake.puts.load(Ordering::SeqCst) > 0);
        assert_eq!(report_value(&report, "miss_cache"), 0, "{report}");
        assert_eq!(report_value(&report, "miss_durable"), 0, "{report}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_only_run_that_finds_nothing_fails() {
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut out = Vec::new();
        let err = run(
            &args(&[
                "ycsb",
                "--workload",
                "c",
                "--port",
                &port,
                "--keys",
                "100",
                "--seconds",
                "0.1",
                "--conns",
                "1",
            ]),
            &mut out,
        )
        .expect_err("all misses");
        assert!(err.to_string().contains("every GET missed"), "{err}");
        assert!(out.is_empty());
    }

    /// The hottest key of a skewed run is the scrambled rank 0, not key 0.
    #[test]
    fn skewed_runs_ask_for_scrambled_keys() {
        for pipeline in ["1", "8"] {
            let fake = Arc::new(Fake::default());
            let port = start_fake(&fake).to_string();
            run(
                &args(&[
                    "mix",
                    "--port",
                    &port,
                    "--keys",
                    "1000",
                    "--get-pct",
                    "100",
                    "--seconds",
                    "0.3",
                    "--conns",
                    "1",
                    "--zipf",
                    "1.2",
                    "--allow-all-miss",
                    "--pipeline",
                    pipeline,
                ]),
                &mut Vec::new(),
            )
            .expect("mix");
            let mut count = BTreeMap::new();
            for (_, key) in fake.log.lock().expect("lock").iter() {
                *count.entry(key.clone()).or_insert(0u64) += 1;
            }
            let hottest = count.iter().max_by_key(|(_, &n)| n).expect("keys").0;
            let want = crate::workload::Scramble::new(1000).key_of(0);
            assert_ne!(want, 0);
            assert_eq!(hottest, &key_for(want, 16), "pipeline {pipeline}");
        }
    }

    #[test]
    fn embedded_prefill_uses_cache_keys_and_refuses_a_record() {
        let spec = RunSpec::parse_mix(&args(&[
            "--embedded",
            "--ram-only",
            "--keys",
            "100",
            "--cache-keys",
            "10",
            "--durable-pct",
            "50",
            "--get-pct",
            "100",
            "--ops",
            "1",
            "--conns",
            "1",
            "--zipf",
            "0",
        ]));
        // A RAM-only store has no durable class, so use the cache class alone.
        assert!(spec.is_err());
        let spec = RunSpec::parse_mix(&args(&[
            "--embedded",
            "--ram-only",
            "--keys",
            "100",
            "--cache-keys",
            "10",
            "--get-pct",
            "100",
            "--ops",
            "1",
            "--conns",
            "1",
            "--zipf",
            "0",
        ]))
        .expect("spec");
        execute_run_with(&spec, &|store| {
            let stats = store.stats_all().map_err(BenchError::Failed)?;
            assert_eq!(sum_stat(&stats, "index_used_slots"), 10);
            Ok(())
        })
        .expect("run");
        let err = RunSpec::parse_mix(&args(&[
            "--embedded",
            "--dir",
            "/nonexistent",
            "--keys",
            "10",
            "--value-size",
            "64",
            "--class",
            "durable",
            "--get-pct",
            "0",
            "--ops",
            "1",
            "--conns",
            "1",
            "--zipf",
            "0",
            "--record",
            "r",
        ]))
        .expect_err("prefill with record");
        assert!(err.to_string().contains("--no-prefill"), "{err}");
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
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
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
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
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

    #[test]
    fn interruption_during_final_stats_fails_run_without_writing_result_file() {
        let dir = temp("interrupt-final-stats");
        let rec_path = dir.join("durable.rec");
        let out_path = dir.join("result.txt");
        let stop = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(Fake {
            signal_on_stats_after_put: Some(Arc::clone(&stop)),
            ..Fake::default()
        });
        let port = start_fake(&fake).to_string();
        let spec = RunSpec::parse_mix(&args(&[
            "--port",
            &port,
            "--keys",
            "1",
            "--class",
            "durable",
            "--value-size",
            "64",
            "--get-pct",
            "0",
            "--ops",
            "1",
            "--conns",
            "1",
            "--zipf",
            "0",
            "--record",
            rec_path.to_str().expect("rec"),
            "--out",
            out_path.to_str().expect("out"),
        ]))
        .expect("spec");

        let mut stdout = Vec::new();
        let res = execute_run_stoppable(&spec, &|_| Ok(()), Some(&stop))
            .and_then(|r| write_run_output(&spec, &r, &mut stdout));
        let err = res.expect_err("interruption during final STATS must fail");
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert!(
            !out_path.exists(),
            "no result file may be written on interruption"
        );
        assert!(stdout.is_empty(), "no result lines on stdout");
        let rec = RecordTable::load_complete(&rec_path).expect("record cleanly saved");
        assert_eq!(rec.total_confirmed(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interruption_during_final_fill_batch_fails_and_saves_record() {
        let dir = temp("interrupt-final-fill");
        let rec_path = dir.join("durable.rec");
        let stop = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(Fake {
            signal_on_put: Some(Arc::clone(&stop)),
            ..Fake::default()
        });
        let port = start_fake(&fake).to_string();
        let cfg = FillCfg::parse(&args(&[
            "--port",
            &port,
            "--keys",
            "1",
            "--key-size",
            "16",
            "--value-size",
            "64",
            "--class",
            "durable",
            "--record",
            rec_path.to_str().expect("rec"),
        ]))
        .expect("cfg");
        let err = fill_stoppable(&cfg, Some(&stop))
            .expect_err("interruption during final fill batch must fail");
        assert!(err.to_string().contains("interrupted"), "{err}");
        let rec = RecordTable::load_complete(&rec_path).expect("record cleanly saved");
        assert_eq!(rec.confirmed_key_count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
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
    fn ycsb_fixed_warmup_records_both_phases_without_a_stability_check() {
        let dir = temp("fixed-warmup");
        let report = dir.join("report.txt");
        let mut cmd = args(&[
            "ycsb",
            "--embedded",
            "--workload",
            "A",
            "--keys",
            "10",
            "--conns",
            "2",
            "--fixed-warmup-seconds",
            "0.03",
            "--seconds",
            "0.04",
            "--out",
            report.to_str().unwrap(),
        ]);
        run(&cmd, &mut Vec::new()).expect("fixed warm-up");
        let text = fs::read_to_string(report).expect("read report");
        assert!(text.contains("fixed_warmup_seconds=0.03\nsample_seconds=5\n"));
        assert!(text.contains("[warmup]\nwindows=1\n"));
        assert!(text.contains("[measurement_windows]\nwindows=1\nmin_ops_per_s="));
        assert!(!text.contains("stable_spread_pct"));
        cmd.extend(args(&["--warmup-seconds", "0.03"]));
        assert!(matches!(
            RunSpec::parse_ycsb(&cmd[1..]),
            Err(BenchError::Usage(_))
        ));
        fs::remove_dir_all(dir).expect("remove report directory");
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
            cmd.push("--allow-all-miss".to_string());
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
                "--allow-all-miss",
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

    #[test]
    fn warmup_until_stable_works_with_ops_threads_and_pipeline() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        for extra in [
            &["--ops", "40"][..],
            &["--seconds", "0.1", "--pipeline", "8"][..],
        ] {
            let mut cmd = args(&[
                "--port",
                &port,
                "--keys",
                "20",
                "--get-pct",
                "0",
                "--zipf",
                "0",
            ]);
            cmd.extend(args(&["--threads", "2", "--warmup-seconds", "0.05"]));
            cmd.extend(args(extra));
            let spec = RunSpec::parse_mix(&cmd).expect("spec");
            let r = execute_run(&spec).expect("run");
            assert_eq!(r.warmup_windows.len(), WARMUP_STABLE_WINDOWS, "{extra:?}");
            if let Some(ops) = spec.ops {
                assert_eq!(r.ops, ops, "warm-up requests are not counted");
            }
        }
    }

    #[test]
    fn warmup_waits_for_the_minimum_even_when_already_stable() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let mut cmd = args(&[
            "--port",
            &port,
            "--keys",
            "20",
            "--get-pct",
            "0",
            "--zipf",
            "0",
            "--ops",
            "20",
            "--conns",
            "1",
            "--warmup-seconds",
            "0.05",
            "--warmup-min-seconds",
            "0.21",
        ]);
        let spec = RunSpec::parse_mix(&cmd).expect("spec");
        let r = execute_run(&spec).expect("run");
        assert_eq!(r.warmup_windows.len(), 5);
        assert!(r.warmup_elapsed_s >= 0.21);

        cmd.extend(args(&["--warmup-max-seconds", "0.24"]));
        assert!(matches!(
            RunSpec::parse_mix(&cmd),
            Err(BenchError::Usage(_))
        ));
    }

    #[test]
    fn interruption_during_warmup_fails_the_run_without_a_result() {
        TEST_SPREAD_PCT.with(|pct| pct.set(f64::INFINITY));
        let dir = temp("interrupt-warmup");
        let rec_path = dir.join("durable.rec");
        let stop = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let spec = RunSpec::parse_mix(&args(&[
            "--port",
            &port,
            "--keys",
            "20",
            "--get-pct",
            "0",
            "--zipf",
            "0",
            "--conns",
            "1",
            "--ops",
            "40",
            "--class",
            "durable",
            "--value-size",
            "64",
            "--warmup-seconds",
            "0.5",
            "--record",
            rec_path.to_str().expect("rec"),
        ]))
        .expect("spec");
        let signal = Arc::clone(&stop);
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            signal.store(true, Ordering::Release);
        });
        let res = execute_run_stoppable(&spec, &|_| Ok(()), Some(&stop));
        sender.join().expect("sender");
        let err = res.expect_err("interrupted warm-up must fail");
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert!(rec_path.exists(), "the record is saved");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interruption_during_paced_recording_saves_record_promptly() {
        let dir = temp("interrupt-paced");
        let rec_path = dir.join("durable.rec");
        let stop = Arc::new(AtomicBool::new(false));
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();
        let spec = RunSpec::parse_mix(&args(&[
            "--port",
            &port,
            "--keys",
            "20",
            "--get-pct",
            "0",
            "--zipf",
            "0",
            "--threads",
            "2",
            "--rate",
            "0.01",
            "--seconds",
            "120",
            "--warmup-seconds",
            "120",
            "--class",
            "durable",
            "--value-size",
            "64",
            "--record",
            rec_path.to_str().expect("rec"),
        ]))
        .expect("spec");
        let signal = Arc::clone(&stop);
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            signal.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let res = execute_run_stoppable(&spec, &|_| Ok(()), Some(&stop));
        let took = started.elapsed();
        sender.join().expect("sender");
        let err = res.expect_err("interrupted paced run must fail");
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert!(
            took < Duration::from_secs(5),
            "paced worker should exit promptly on stop, took {took:?}"
        );
        let rec = RecordTable::load_complete(&rec_path).expect("record cleanly saved");
        assert_eq!(rec.keys(), 20);
        let _ = fs::remove_dir_all(&dir);
    }

    /// F2: `total_ssd_bytes_written` and `ssd_bytes_delta` include `ssd_bytes_d1`
    /// and `ssd_bytes_d2` alongside `d0`, `c`, and `ckpt`.
    #[test]
    fn f2_total_ssd_bytes_written_includes_d1_and_d2() {
        let before: StatsSnapshot = vec![
            (
                0,
                "ssd_bytes_d0=10\nssd_bytes_d1=20\nssd_bytes_d2=30\nssd_bytes_c=5\nssd_bytes_ckpt=15\n"
                    .into(),
            ),
            (
                1,
                "ssd_bytes_d0=100\nssd_bytes_d1=200\nssd_bytes_d2=300\nssd_bytes_c=0\nssd_bytes_ckpt=50\n"
                    .into(),
            ),
        ];
        let after: StatsSnapshot = vec![
            (
                0,
                "ssd_bytes_d0=110\nssd_bytes_d1=80\nssd_bytes_d2=70\nssd_bytes_c=5\nssd_bytes_ckpt=35\n"
                    .into(),
            ),
            (
                1,
                "ssd_bytes_d0=100\nssd_bytes_d1=240\nssd_bytes_d2=310\nssd_bytes_c=0\nssd_bytes_ckpt=50\n"
                    .into(),
            ),
        ];
        assert_eq!(total_ssd_bytes_written(&before), Some(730));
        assert_eq!(total_ssd_bytes_written(&after), Some(1000));
        assert_eq!(ssd_bytes_delta(&before, &after), Some(270));
        let only_cleaner: StatsSnapshot = vec![(0, "ssd_bytes_d1=60\nssd_bytes_d2=40\n".into())];
        assert_eq!(total_ssd_bytes_written(&only_cleaner), Some(100));
        let empty: StatsSnapshot = vec![(0, "get_cache=1\n".into())];
        assert_eq!(total_ssd_bytes_written(&empty), None);
    }

    /// F1: open-loop pacing selects spin when threads <= cores and sleep when
    /// threads > cores, and counts late starts (> 20 us past schedule) separately
    /// from scheduled latency.
    #[test]
    fn f1_open_loop_pacing_modes_and_late_starts() {
        let mut late = 0u64;
        let past = Instant::now();
        thread::sleep(Duration::from_micros(100));
        assert!(sleep_until_stoppable(past, None, true, &mut late));
        assert_eq!(late, 1);
        assert!(sleep_until_stoppable(past, None, false, &mut late));
        assert_eq!(late, 2);

        let stopped = AtomicBool::new(true);
        let future = Instant::now() + Duration::from_secs(10);
        assert!(!sleep_until_stoppable(
            future,
            Some(&stopped),
            true,
            &mut late
        ));
        assert_eq!(late, 2);

        let soon = Instant::now() + Duration::from_millis(1);
        assert!(sleep_until_stoppable(soon, None, true, &mut late));
        assert!(Instant::now() >= soon);

        let dir = temp("f1-open-pacing");
        let spin_report = dir.join("spin.txt");
        let sleep_report = dir.join("sleep.txt");
        let fake = Arc::new(Fake::default());
        let port = start_fake(&fake).to_string();

        // 1 thread <= available cores -> pacing=spin.
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--allow-all-miss",
                "--port",
                &port,
                "--keys",
                "16",
                "--get-pct",
                "100",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "100",
                "--allow-misses",
                "--out",
                spin_report.to_str().expect("spin report"),
            ]),
            &mut out,
        )
        .expect("spin open run");
        let spin_text = fs::read_to_string(&spin_report).expect("read spin report");
        assert!(spin_text.contains("\npacing=spin\n"), "{spin_text}");
        assert!(spin_text.contains("\nlate_starts="), "{spin_text}");

        // 2 threads on 1 pinned core -> pacing=sleep; stall triggers late_starts >= 1.
        let core = emberkv_uring::sys::allowed_cores().expect("allowed cores")[0].to_string();
        let fake_stalled = Arc::new(Fake::default());
        fake_stalled.delay_first_ms.store(80, Ordering::SeqCst);
        let port2 = start_fake(&fake_stalled).to_string();
        let mut out2 = Vec::new();
        run(
            &args(&[
                "mix",
                "--allow-all-miss",
                "--port",
                &port2,
                "--keys",
                "16",
                "--get-pct",
                "100",
                "--seconds",
                "0.15",
                "--conns",
                "2",
                "--pin-cores",
                &core,
                "--zipf",
                "0",
                "--mode",
                "open",
                "--rate",
                "100",
                "--allow-misses",
                "--out",
                sleep_report.to_str().expect("sleep report"),
            ]),
            &mut out2,
        )
        .expect("sleep open run");
        let sleep_text = fs::read_to_string(&sleep_report).expect("read sleep report");
        let _ = fs::remove_dir_all(&dir);
        assert!(sleep_text.contains("\npacing=sleep\n"), "{sleep_text}");
        assert!(
            report_value(&sleep_text, "late_starts") >= 1,
            "expected late_starts >= 1 on stalled sleep run:\n{sleep_text}"
        );
    }

    // ----- RESP2 mode tests (T-9.8) -----

    #[derive(Default)]
    struct FakeResp {
        store: Mutex<std::collections::HashMap<Vec<u8>, Vec<u8>>>,
        gets: AtomicU64,
        sets: AtomicU64,
        infos: AtomicU64,
        px_ms: Mutex<Vec<u64>>,
        force_err: Mutex<Option<String>>,
        set_err: Mutex<Option<String>>,
    }

    fn parse_resp_request(buf: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
        if buf.first() != Some(&b'*') {
            return None;
        }
        let crlf = buf.windows(2).position(|w| w == b"\r\n")?;
        let argc: usize = std::str::from_utf8(&buf[1..crlf]).ok()?.parse().ok()?;
        let mut pos = crlf + 2;
        let mut cmd = Vec::with_capacity(argc);
        for _ in 0..argc {
            if buf.get(pos) != Some(&b'$') {
                return None;
            }
            let rel = buf[pos + 1..].windows(2).position(|w| w == b"\r\n")?;
            let len: usize = std::str::from_utf8(&buf[pos + 1..pos + 1 + rel])
                .ok()?
                .parse()
                .ok()?;
            pos += 1 + rel + 2;
            if buf.len() < pos + len + 2 {
                return None;
            }
            cmd.push(buf[pos..pos + len].to_vec());
            pos += len + 2;
        }
        Some((cmd, pos))
    }

    fn start_fake_resp(fake: &Arc<FakeResp>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let fake = Arc::clone(fake);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                let _ = s.set_nodelay(true);
                let fake = Arc::clone(&fake);
                thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    loop {
                        while let Some((cmd, consumed)) = parse_resp_request(&buf) {
                            buf.drain(..consumed);
                            let mut out = Vec::new();
                            let forced = fake.force_err.lock().expect("lock").clone();
                            match cmd.first().map(Vec::as_slice) {
                                Some(b"GET") if cmd.len() == 2 => {
                                    if let Some(err) = forced {
                                        out.extend_from_slice(format!("-{err}\r\n").as_bytes());
                                    } else {
                                        fake.gets.fetch_add(1, Ordering::SeqCst);
                                        match fake.store.lock().expect("lock").get(&cmd[1]) {
                                            Some(v) => {
                                                out.extend_from_slice(
                                                    format!("${}\r\n", v.len()).as_bytes(),
                                                );
                                                out.extend_from_slice(v);
                                                out.extend_from_slice(b"\r\n");
                                            }
                                            None => out.extend_from_slice(b"$-1\r\n"),
                                        }
                                    }
                                }
                                Some(b"SET")
                                    if cmd.len() == 3
                                        || (cmd.len() == 5
                                            && cmd[3].eq_ignore_ascii_case(b"PX")) =>
                                {
                                    let set_err = forced
                                        .or_else(|| fake.set_err.lock().expect("lock").clone());
                                    if let Some(err) = set_err {
                                        fake.sets.fetch_add(1, Ordering::SeqCst);
                                        out.extend_from_slice(format!("-{err}\r\n").as_bytes());
                                    } else {
                                        fake.sets.fetch_add(1, Ordering::SeqCst);
                                        if cmd.len() == 5 {
                                            let ms: u64 = std::str::from_utf8(&cmd[4])
                                                .expect("px utf8")
                                                .parse()
                                                .expect("px u64");
                                            fake.px_ms.lock().expect("lock").push(ms);
                                        }
                                        fake.store
                                            .lock()
                                            .expect("lock")
                                            .insert(cmd[1].clone(), cmd[2].clone());
                                        out.extend_from_slice(b"+OK\r\n");
                                    }
                                }
                                Some(b"INFO") if cmd.len() == 1 => {
                                    fake.infos.fetch_add(1, Ordering::SeqCst);
                                    let body = b"# Server\r\nredis_version:fake-resp\r\n";
                                    out.extend_from_slice(
                                        format!("${}\r\n", body.len()).as_bytes(),
                                    );
                                    out.extend_from_slice(body);
                                    out.extend_from_slice(b"\r\n");
                                }
                                Some(b"DBSIZE") if cmd.len() == 1 => {
                                    let n = fake.store.lock().expect("lock").len();
                                    out.extend_from_slice(format!(":{n}\r\n").as_bytes());
                                }
                                _ => {
                                    out.extend_from_slice(b"-ERR unknown command\r\n");
                                }
                            }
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
        });
        port
    }

    #[test]
    fn resp_proto_usage_errors_and_class_rules() {
        let bad_cmds: &[&[&str]] = &[
            &[
                "fill",
                "--proto",
                "bogus",
                "--port",
                "6379",
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "16",
            ],
            &[
                "mix",
                "--proto",
                "bogus",
                "--port",
                "6379",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
            ],
            &[
                "mix",
                "--proto",
                "resp",
                "--embedded",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
            ],
            &[
                "fill",
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--class",
                "durable",
                "--record",
                "/tmp/rec",
            ],
            &[
                "fill",
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "16",
                "--record-seed",
                "42",
            ],
            &[
                "mix",
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--class",
                "durable",
                "--value-size",
                "64",
                "--record",
                "/tmp/rec",
            ],
            &[
                "mix",
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--per-shard",
            ],
            &[
                "mix",
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--durable-pct",
                "50",
            ],
            &[
                "mix",
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--durable-pct",
                "100",
            ],
            &["stats", "--proto", "resp", "--port", "6379"],
            &[
                "trace",
                "--proto",
                "resp",
                "--file",
                "/tmp/t.csv",
                "--port",
                "6379",
            ],
            &[
                "verify", "--proto", "resp", "--port", "6379", "--record", "/tmp/r",
            ],
            &[
                "ycsb",
                "--proto",
                "resp",
                "--workload",
                "a",
                "--port",
                "6379",
                "--keys",
                "10",
                "--seconds",
                "1",
                "--conns",
                "1",
            ],
        ];
        for cmd in bad_cmds {
            let err = run(&args(cmd), &mut Vec::new()).expect_err("must be usage error");
            assert!(
                matches!(err, BenchError::Usage(_)),
                "expected Usage for {cmd:?}, got {err:?}"
            );
        }

        // Valid RESP configurations.
        let fill_default = FillCfg::parse(&args(&[
            "--port",
            "6379",
            "--keys",
            "10",
            "--key-size",
            "16",
            "--value-size",
            "16",
        ]))
        .expect("default fill");
        assert_eq!(fill_default.proto, Proto::Ember);

        let fill_resp_dur = FillCfg::parse(&args(&[
            "--proto",
            "resp",
            "--port",
            "6379",
            "--keys",
            "10",
            "--key-size",
            "16",
            "--value-size",
            "16",
            "--class",
            "durable",
        ]))
        .expect("resp fill durable");
        assert_eq!(fill_resp_dur.proto, Proto::Resp);
        assert_eq!(fill_resp_dur.class, Class::Durable);

        for (extra, want_dpct) in [
            (&[] as &[&str], 0u8),
            (&["--class", "cache"][..], 0u8),
            (&["--durable-pct", "0"][..], 0u8),
            (&["--class", "durable"][..], 100u8),
        ] {
            let mut cmd = args(&[
                "--proto",
                "resp",
                "--port",
                "6379",
                "--keys",
                "10",
                "--get-pct",
                "50",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]);
            cmd.extend(args(extra));
            let spec = RunSpec::parse_mix(&cmd).expect("valid resp mix");
            assert_eq!(spec.proto, Proto::Resp);
            assert_eq!(spec.durable_pct, want_dpct);
        }
    }

    #[test]
    fn resp_end_to_end_fill_mix_depth1_pipeline8_durable_null_and_errors() {
        let dir = temp("resp-e2e");
        let fake = Arc::new(FakeResp::default());
        let port = start_fake_resp(&fake).to_string();

        // 1. fill over RESP2.
        let mut out = Vec::new();
        run(
            &args(&[
                "fill",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "32",
                "--key-size",
                "16",
                "--value-size",
                "24",
            ]),
            &mut out,
        )
        .expect("resp fill");
        assert_eq!(out, b"filled=32\n");
        {
            let map = fake.store.lock().expect("lock");
            assert_eq!(map.len(), 32);
            assert_eq!(map.get(&key_for(0, 16)), Some(&value_for(0, 24)));
            assert_eq!(map.get(&key_for(31, 16)), Some(&value_for(31, 24)));
        }
        let mut direct = RespClient::connect("127.0.0.1", port.parse().expect("port"))
            .expect("direct resp connect");
        assert_eq!(direct.dbsize().expect("dbsize io"), Ok(32));

        // 2. mix depth 1 with --ops, --ttl, and --out.
        let out_file = dir.join("resp_depth1.txt");
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "32",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "50",
                "--ops",
                "64",
                "--conns",
                "2",
                "--zipf",
                "0",
                "--ttl",
                "5",
                "--out",
                out_file.to_str().expect("out_file"),
            ]),
            &mut out,
        )
        .expect("resp mix depth 1");
        let depth1_stdout = String::from_utf8(out).expect("utf8");
        assert!(depth1_stdout.contains("ops_per_s="), "{depth1_stdout}");
        assert!(depth1_stdout.contains("p50_us="), "{depth1_stdout}");
        assert!(depth1_stdout.contains("p99_us="), "{depth1_stdout}");
        assert!(depth1_stdout.contains("p999_us="), "{depth1_stdout}");
        assert!(
            !depth1_stdout.contains("resp_class=durable"),
            "{depth1_stdout}"
        );
        assert!(fake.gets.load(Ordering::SeqCst) > 0);
        assert!(fake.sets.load(Ordering::SeqCst) > 32);
        assert!(fake.infos.load(Ordering::SeqCst) >= 2);
        assert!(fake
            .px_ms
            .lock()
            .expect("lock")
            .iter()
            .all(|&ms| ms == 5000));
        assert!(!fake.px_ms.lock().expect("lock").is_empty());

        let report_text = fs::read_to_string(&out_file).expect("read report");
        assert!(report_text.contains("proto=resp\n"), "{report_text}");
        assert!(
            report_text.contains("client_connections=2\n"),
            "{report_text}"
        );
        assert!(
            report_text.contains("emberkv_stats=absent\n"),
            "{report_text}"
        );
        assert!(
            report_text.contains("[info_before]\n# Server\nredis_version:fake-resp\n"),
            "{report_text}"
        );
        assert!(
            report_text.contains("[info_after]\n# Server\nredis_version:fake-resp\n"),
            "{report_text}"
        );
        assert!(!report_text.contains("[stats_before:"), "{report_text}");
        assert!(!report_text.contains("[per_shard]"), "{report_text}");

        // 3. mix with --pipeline 8.
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "32",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "50",
                "--seconds",
                "0.15",
                "--conns",
                "2",
                "--zipf",
                "0",
                "--pipeline",
                "8",
            ]),
            &mut out,
        )
        .expect("resp mix pipeline 8");
        let parsed = lines(&out);
        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[0].0, "ops_per_s");
        assert_eq!(parsed[4], ("hit_ratio".to_string(), 1.0));
        assert!(parsed[0].1 > 0.0);

        // 4. mix with --class durable prints resp_class=durable durability=server_config.
        let dur_file = dir.join("resp_durable.txt");
        let mut out = Vec::new();
        run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "32",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "50",
                "--ops",
                "20",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--class",
                "durable",
                "--out",
                dur_file.to_str().expect("dur_file"),
            ]),
            &mut out,
        )
        .expect("resp mix durable");
        let dur_stdout = String::from_utf8(out).expect("utf8");
        assert!(
            dur_stdout.contains("resp_class=durable durability=server_config\n"),
            "{dur_stdout}"
        );
        let dur_report = fs::read_to_string(&dur_file).expect("read dur report");
        assert!(
            dur_report.contains("resp_class=durable durability=server_config\n"),
            "{dur_report}"
        );

        // 5. RESP null bulk counts as a miss.
        fake.store.lock().expect("lock").clear();
        let miss_err = run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "100",
                "--ops",
                "10",
                "--conns",
                "1",
                "--zipf",
                "0",
            ]),
            &mut Vec::new(),
        )
        .expect_err("all-miss read-only run must fail");
        assert!(
            matches!(miss_err, BenchError::Failed(ref m) if m.contains("every GET missed")),
            "{miss_err:?}"
        );
        let miss_spec = RunSpec::parse_mix(&args(&[
            "--proto",
            "resp",
            "--port",
            &port,
            "--keys",
            "10",
            "--key-size",
            "16",
            "--value-size",
            "24",
            "--get-pct",
            "100",
            "--ops",
            "10",
            "--conns",
            "1",
            "--zipf",
            "0",
            "--allow-all-miss",
        ]))
        .expect("miss spec");
        let miss_res = execute_run(&miss_spec).expect("allow-all-miss run");
        assert_eq!(miss_res.hit_cache, 0);
        assert_eq!(miss_res.miss_cache, 10);

        // 6. -ERR, -OOM, -LOADING count as errors at depth 1 and --pipeline 8.
        for reply in ["ERR simulated", "OOM maxmemory", "LOADING busy"] {
            *fake.force_err.lock().expect("lock") = Some(reply.to_string());
            let err = run(
                &args(&[
                    "mix",
                    "--proto",
                    "resp",
                    "--port",
                    &port,
                    "--keys",
                    "10",
                    "--key-size",
                    "16",
                    "--value-size",
                    "24",
                    "--get-pct",
                    "50",
                    "--ops",
                    "4",
                    "--conns",
                    "1",
                    "--zipf",
                    "0",
                ]),
                &mut Vec::new(),
            )
            .expect_err("RESP error reply must fail mix");
            assert!(
                matches!(err, BenchError::Failed(ref m) if m.contains(&format!("-{reply}"))),
                "expected -{reply} in {err:?}"
            );
        }
        *fake.force_err.lock().expect("lock") = Some("OOM maxmemory".to_string());
        let pipe_err = run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "50",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--pipeline",
                "8",
            ]),
            &mut Vec::new(),
        )
        .expect_err("RESP error reply must fail pipelined mix");
        assert!(
            matches!(pipe_err, BenchError::Failed(ref m) if m.contains("-OOM maxmemory")),
            "{pipe_err:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resp_allow_err_full_counts_oom_like_err_full() {
        let dir = temp("resp-oom");
        for pipeline in ["1", "8"] {
            let fake = Arc::new(FakeResp::default());
            let port = start_fake_resp(&fake).to_string();
            run(
                &args(&[
                    "fill",
                    "--proto",
                    "resp",
                    "--port",
                    &port,
                    "--keys",
                    "32",
                    "--key-size",
                    "16",
                    "--value-size",
                    "24",
                ]),
                &mut Vec::new(),
            )
            .expect("resp fill");
            fake.sets.store(0, Ordering::SeqCst);
            *fake.set_err.lock().expect("lock") =
                Some("OOM command not allowed when used memory > 'maxmemory'.".to_string());

            let report_path = dir.join(format!("oom-p{pipeline}.txt"));
            let mut out = Vec::new();
            run(
                &args(&[
                    "mix",
                    "--proto",
                    "resp",
                    "--port",
                    &port,
                    "--keys",
                    "32",
                    "--key-size",
                    "16",
                    "--value-size",
                    "24",
                    "--get-pct",
                    "50",
                    "--seconds",
                    "0.2",
                    "--conns",
                    "1",
                    "--zipf",
                    "0",
                    "--allow-err-full",
                    "--pipeline",
                    pipeline,
                    "--out",
                    report_path.to_str().expect("report path"),
                ]),
                &mut out,
            )
            .expect("resp mix with --allow-err-full");

            let gets = fake.gets.load(Ordering::SeqCst);
            let oom_sets = fake.sets.load(Ordering::SeqCst);
            assert!(gets > 0 && oom_sets > 0, "pipeline={pipeline}");
            let report = fs::read_to_string(&report_path).expect("read report");
            assert_eq!(report_value(&report, "err_full"), oom_sets, "{report}");
            assert_eq!(report_value(&report, "ops"), gets, "{report}");
            assert_eq!(
                report_value(&report, "requests"),
                gets + oom_sets,
                "{report}"
            );
            let printed = lines(&out);
            assert!(
                printed
                    .iter()
                    .any(|(k, v)| k == "err_full" && *v == oom_sets as f64),
                "{printed:?}"
            );
        }

        // All-SET OOM with --allow-err-full leaves 0 ops to measure and fails.
        let fake = Arc::new(FakeResp::default());
        let port = start_fake_resp(&fake).to_string();
        *fake.set_err.lock().expect("lock") = Some("OOM".to_string());
        let err = run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "0",
                "--ops",
                "5",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--allow-err-full",
            ]),
            &mut Vec::new(),
        )
        .expect_err("all-OOM run has nothing to measure");
        assert!(err.to_string().contains("err_full=5"), "{err}");

        // Non-OOM RESP errors still fail even with --allow-err-full.
        *fake.set_err.lock().expect("lock") = Some("ERR simulated".to_string());
        let err = run(
            &args(&[
                "mix",
                "--proto",
                "resp",
                "--port",
                &port,
                "--keys",
                "10",
                "--key-size",
                "16",
                "--value-size",
                "24",
                "--get-pct",
                "0",
                "--ops",
                "5",
                "--conns",
                "1",
                "--zipf",
                "0",
                "--allow-err-full",
            ]),
            &mut Vec::new(),
        )
        .expect_err("non-OOM error must still fail");
        assert!(err.to_string().contains("-ERR simulated"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }
}

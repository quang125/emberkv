//! Server program: parses the command line and runs one RAM-only shard on one
//! io_uring (`docs/architecture.md` section 17).

#![forbid(unsafe_code)]

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use emberkv_core::api::{Action, Machine, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, KEY_MAX, SEG_SIZE, SLOTS_PER_BUCKET,
    VAL_MAX,
};
use emberkv_core::shard::Shard;
use emberkv_proto::{Hello, PROTO_VER};
use emberkv_uring::{sys, Driver};

// The server only talks to the buffer crate through the core and the ring;
// the edge is fixed by docs/architecture.md section 3.
use emberkv_buf as _;

/// Exit code of a clean stop.
pub const EXIT_OK: i32 = 0;
/// Exit code of a failure while running (`Fatal`, a busy port, no io_uring).
pub const EXIT_FAILURE: i32 = 1;
/// Exit code of a bad command line.
pub const EXIT_USAGE: i32 = 2;

/// Bytes in one GiB.
const GIB: f64 = 1_073_741_824.0;

/// How to run the program, printed on a bad command line.
pub const USAGE: &str = "usage: emberkv-server run --ram-only --port <base port> --ram-gb <gib> \
--max-keys <keys> [--hash-seed <seed>]";

/// Arguments of `emberkv-server run --ram-only`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunArgs {
    /// Port of shard 0 (`--port`).
    pub port: u16,
    /// RAM for record images in GiB (`--ram-gb`); may be fractional.
    pub ram_gb: f64,
    /// Number of keys the index is sized for (`--max-keys`).
    pub max_keys: u64,
    /// Key hash seed (`--hash-seed`), 0 when absent.
    pub hash_seed: u64,
}

/// A bad command line; the text says what is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn usage_err<T>(msg: impl Into<String>) -> Result<T, UsageError> {
    Err(UsageError(msg.into()))
}

/// Parses the arguments after the program name. Only the RAM-only form of
/// `run` exists before stage 4; anything else is a usage error.
pub fn parse_args(args: &[String]) -> Result<RunArgs, UsageError> {
    let mut it = args.iter();
    match it.next().map(String::as_str) {
        Some("run") => {}
        Some(other) => return usage_err(format!("unknown command `{other}`")),
        None => return usage_err("missing command"),
    }
    let mut ram_only = false;
    let mut port = None;
    let mut ram_gb = None;
    let mut max_keys = None;
    let mut hash_seed = None;
    while let Some(flag) = it.next() {
        if flag == "--ram-only" {
            if ram_only {
                return usage_err("--ram-only given twice");
            }
            ram_only = true;
            continue;
        }
        let slot = match flag.as_str() {
            "--port" | "--ram-gb" | "--max-keys" | "--hash-seed" => flag.as_str(),
            other => return usage_err(format!("unknown argument `{other}`")),
        };
        let Some(text) = it.next() else {
            return usage_err(format!("{slot} needs a value"));
        };
        let seen = match slot {
            "--port" => put_once(&mut port, parse_num::<u16>(slot, text)?),
            "--ram-gb" => put_once(&mut ram_gb, parse_gib(text)?),
            "--max-keys" => put_once(&mut max_keys, parse_num::<u64>(slot, text)?),
            _ => put_once(&mut hash_seed, parse_num::<u64>(slot, text)?),
        };
        if seen {
            return usage_err(format!("{slot} given twice"));
        }
    }
    if !ram_only {
        return usage_err("only --ram-only is supported");
    }
    let Some(port) = port else {
        return usage_err("missing --port");
    };
    if port == 0 {
        return usage_err("--port must not be 0");
    }
    let Some(ram_gb) = ram_gb else {
        return usage_err("missing --ram-gb");
    };
    let Some(max_keys) = max_keys else {
        return usage_err("missing --max-keys");
    };
    if max_keys == 0 {
        return usage_err("--max-keys must be at least 1");
    }
    Ok(RunArgs {
        port,
        ram_gb,
        max_keys,
        hash_seed: hash_seed.unwrap_or(0),
    })
}

/// Stores `value` in `slot`; true when the slot was already filled.
fn put_once<T>(slot: &mut Option<T>, value: T) -> bool {
    slot.replace(value).is_some()
}

fn parse_num<T: std::str::FromStr>(flag: &str, text: &str) -> Result<T, UsageError> {
    match text.parse() {
        Ok(v) => Ok(v),
        Err(_) => usage_err(format!("{flag}: `{text}` is not a valid number")),
    }
}

fn parse_gib(text: &str) -> Result<f64, UsageError> {
    match text.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => usage_err(format!("--ram-gb: `{text}` is not a positive number")),
    }
}

/// The `ShardConfig` of a RAM-only run: one shard, `nbuckets` from `max_keys`,
/// as many whole segments as fit in `ram_gb`. Counts too large for `u32` are
/// clamped, and `Shard::open` then refuses them with a reason.
pub fn shard_config(args: &RunArgs) -> ShardConfig {
    let per_bucket = SLOTS_PER_BUCKET as u64;
    let nbuckets = args.max_keys.div_ceil(per_bucket);
    let ram_segs = (args.ram_gb * GIB / f64::from(SEG_SIZE)).floor();
    ShardConfig {
        shard_id: 0,
        // `as` saturates for a float, and NaN cannot get here.
        ram_segs: ram_segs as u32,
        ram_only: true,
        nshards: 1,
        hash_seed: args.hash_seed,
        nbuckets: u32::try_from(nbuckets).unwrap_or(u32::MAX),
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
    }
}

/// The `HELLO` answer of a RAM-only run.
pub fn hello(args: &RunArgs) -> Hello {
    Hello {
        proto_ver: PROTO_VER,
        shard_id: 0,
        nshards: 1,
        hash_seed: args.hash_seed,
        key_max: KEY_MAX as u16,
        val_max: VAL_MAX as u32,
    }
}

/// Runs the server until a stop signal; returns the process exit code.
/// Failures are written to stderr.
pub fn run(args: &RunArgs) -> i32 {
    match run_inner(args) {
        Ok(()) => EXIT_OK,
        Err(reason) => {
            eprintln!("emberkv-server: {reason}");
            EXIT_FAILURE
        }
    }
}

fn run_inner(args: &RunArgs) -> Result<(), String> {
    let stop = sys::stop_flag().map_err(|e| format!("cannot install signal handlers: {e}"))?;
    let mut actions = Vec::new();
    let shard = Shard::open(shard_config(args), sys::now(), &mut actions);
    for action in actions {
        if let Action::Fatal { reason } = action {
            return Err(reason);
        }
    }
    run_machine(shard, args, stop)
}

/// `Driver::new` and `Driver::run` on this one thread.
fn run_machine<M: Machine>(
    machine: M,
    args: &RunArgs,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    let listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), args.port);
    let mut driver = Driver::new(machine, listen, hello(args))
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    driver.run(stop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const FULL: [&str; 8] = [
        "run",
        "--ram-only",
        "--port",
        "7000",
        "--ram-gb",
        "2",
        "--max-keys",
        "100",
    ];

    fn ok(extra: &[&str]) -> RunArgs {
        let mut v: Vec<&str> = FULL.to_vec();
        v.extend_from_slice(extra);
        parse_args(&args(&v)).expect("valid")
    }

    #[test]
    fn parses_a_full_command_line_and_defaults_the_seed_to_zero() {
        assert_eq!(
            ok(&[]),
            RunArgs {
                port: 7000,
                ram_gb: 2.0,
                max_keys: 100,
                hash_seed: 0
            }
        );
        assert_eq!(
            ok(&["--hash-seed", "18446744073709551615"]).hash_seed,
            u64::MAX
        );
    }

    #[test]
    fn flag_order_does_not_matter() {
        let a = parse_args(&args(&[
            "run",
            "--max-keys",
            "100",
            "--ram-gb",
            "2",
            "--port",
            "7000",
            "--ram-only",
        ]));
        assert_eq!(a, Ok(ok(&[])));
    }

    #[test]
    fn every_missing_or_bad_argument_is_a_usage_error() {
        let bad: [&[&str]; 14] = [
            &[],
            &["serve"],
            &["run"],
            &["run", "--ram-only", "--ram-gb", "1", "--max-keys", "5"],
            &["run", "--ram-only", "--port", "7000", "--max-keys", "5"],
            &["run", "--ram-only", "--port", "7000", "--ram-gb", "1"],
            &["run", "--port", "7000", "--ram-gb", "1", "--max-keys", "5"],
            &[
                "run",
                "--ram-only",
                "--port",
                "0",
                "--ram-gb",
                "1",
                "--max-keys",
                "5",
            ],
            &[
                "run",
                "--ram-only",
                "--port",
                "70000",
                "--ram-gb",
                "1",
                "--max-keys",
                "5",
            ],
            &[
                "run",
                "--ram-only",
                "--port",
                "7000",
                "--ram-gb",
                "0",
                "--max-keys",
                "5",
            ],
            &[
                "run",
                "--ram-only",
                "--port",
                "7000",
                "--ram-gb",
                "x",
                "--max-keys",
                "5",
            ],
            &[
                "run",
                "--ram-only",
                "--port",
                "7000",
                "--ram-gb",
                "1",
                "--max-keys",
                "0",
            ],
            &[
                "run",
                "--ram-only",
                "--port",
                "7000",
                "--ram-gb",
                "1",
                "--max-keys",
            ],
            &[
                "run",
                "--ram-only",
                "--port",
                "7000",
                "--ram-gb",
                "1",
                "--max-keys",
                "5",
                "--dir",
                "x",
            ],
        ];
        for case in bad {
            assert!(parse_args(&args(case)).is_err(), "accepted {case:?}");
        }
        for dup in [["--port", "1"], ["--hash-seed", "1"]] {
            let mut v: Vec<&str> = FULL.to_vec();
            v.extend_from_slice(&["--hash-seed", "1"]);
            v.extend_from_slice(&dup);
            assert!(parse_args(&args(&v)).is_err(), "accepted duplicate {dup:?}");
        }
        let mut v: Vec<&str> = FULL.to_vec();
        v.push("--ram-only");
        assert!(parse_args(&args(&v)).is_err());
        let mut v: Vec<&str> = FULL.to_vec();
        v.extend_from_slice(&["--hash-seed", "-1"]);
        assert!(parse_args(&args(&v)).is_err());
    }

    fn cfg(ram_gb: f64, max_keys: u64, seed: u64) -> ShardConfig {
        shard_config(&RunArgs {
            port: 1,
            ram_gb,
            max_keys,
            hash_seed: seed,
        })
    }

    #[test]
    fn nbuckets_is_max_keys_over_seven_rounded_up() {
        assert_eq!(cfg(1.0, 1, 0).nbuckets, 1);
        assert_eq!(cfg(1.0, 7, 0).nbuckets, 1);
        assert_eq!(cfg(1.0, 8, 0).nbuckets, 2);
        assert_eq!(cfg(1.0, 14, 0).nbuckets, 2);
        assert_eq!(cfg(1.0, 15, 0).nbuckets, 3);
        assert_eq!(cfg(1.0, 10_000_000, 0).nbuckets, 1_428_572);
        assert_eq!(cfg(1.0, u64::MAX, 0).nbuckets, u32::MAX);
    }

    #[test]
    fn ram_segs_are_the_whole_segments_that_fit() {
        assert_eq!(cfg(1.0, 7, 0).ram_segs, 1024);
        assert_eq!(cfg(2.0, 7, 0).ram_segs, 2048);
        assert_eq!(cfg(0.5, 7, 0).ram_segs, 512);
        assert_eq!(cfg(0.01, 7, 0).ram_segs, 10); // 10.24 segments
        assert_eq!(cfg(1e30, 7, 0).ram_segs, u32::MAX);
    }

    #[test]
    fn the_config_is_one_ram_only_shard_with_default_checkpoint_knobs() {
        let c = cfg(1.0, 7, 99);
        assert_eq!(c.shard_id, 0);
        assert!(c.ram_only);
        assert_eq!(c.nshards, 1);
        assert_eq!(c.hash_seed, 99);
        assert_eq!(c.ckpt_d0_bytes, CKPT_D0_BYTES);
        assert_eq!(c.ckpt_max_interval_s, CKPT_MAX_INTERVAL_S);
        assert_eq!(c.ckpt_pages_per_tick, CKPT_PAGES_PER_TICK);
    }

    #[test]
    fn hello_names_one_shard_and_the_seed() {
        let h = hello(&ok(&["--hash-seed", "5"]));
        assert_eq!(
            h,
            Hello {
                proto_ver: PROTO_VER,
                shard_id: 0,
                nshards: 1,
                hash_seed: 5,
                key_max: 255,
                val_max: 8192
            }
        );
    }
}

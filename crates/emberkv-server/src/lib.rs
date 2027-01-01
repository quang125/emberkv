//! Server program: parses the command line, creates stores (`format`) and
//! runs them: one thread and one io_uring per shard, on RAM only (one shard) or
//! on files (`docs/architecture.md` sections 16 and 17).

#![forbid(unsafe_code)]

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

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

pub mod store;

/// Exit code of a clean stop.
pub const EXIT_OK: i32 = 0;
/// Exit code of a failure while running (`Fatal`, a busy port, no io_uring).
pub const EXIT_FAILURE: i32 = 1;
/// Exit code of a bad command line.
pub const EXIT_USAGE: i32 = 2;

/// Bytes in one MiB.
pub(crate) const MIB: u64 = 1_048_576;

/// Bytes in one GiB.
pub(crate) const GIB: f64 = 1_073_741_824.0;

/// How to run the program, printed on a bad command line.
pub const USAGE: &str = "usage: emberkv-server run --ram-only --port <base port> --ram-gb <gib> \
--max-keys <keys> [--hash-seed <seed>] [--wall-scale <k>]
       emberkv-server run --dir <dir> --port <base port> --ram-gb <gib> [--pin] [--allow-buffered] \
[--wall-scale <k>] [--no-ttl-classes] [--ckpt-d0-mb <n>] [--ckpt-interval-s <n>]
       emberkv-server format --dir <dir> --shards <n> --shard-gb <gib> --max-keys <keys per shard> [--force]
       (shards bind 127.0.0.1 on ports <base port> + shard_id)";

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
    /// Store time runs this many times as fast as real time (`--wall-scale`),
    /// 1 when absent. For measurement only.
    pub wall_scale: u32,
}

/// Arguments of `emberkv-server run --dir`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreArgs {
    /// Directory of the shard files (`--dir`).
    pub dir: PathBuf,
    /// Port of shard 0 (`--port`); shard `i` listens on `port + i`.
    pub port: u16,
    /// RAM for record images of the whole store in GiB (`--ram-gb`); may be
    /// fractional.
    pub ram_gb: f64,
    /// Pin the thread of shard `i` to the `i`-th core the process may use
    /// (`--pin`).
    pub pin: bool,
    /// Open the file without `O_DIRECT` when the file system refuses the flag.
    pub allow_buffered: bool,
    /// Store time runs this many times as fast as real time (`--wall-scale`),
    /// 1 when absent. For measurement only: the store cannot be used again.
    pub wall_scale: u32,
    /// Every cache record goes to class C7 (`--no-ttl-classes`).
    pub no_ttl_classes: bool,
    /// `--ckpt-d0-mb <n>`, 1 or more. None: `CKPT_D0_BYTES` (D-34). For tests
    /// and measurements.
    pub ckpt_d0_mb: Option<u64>,
    /// `--ckpt-interval-s <n>`, 1 or more. None: `CKPT_MAX_INTERVAL_S` (D-34).
    /// For tests and measurements.
    pub ckpt_interval_s: Option<u32>,
}

/// Arguments of `emberkv-server format`.
#[derive(Debug, Clone, PartialEq)]
pub struct FormatArgs {
    /// Directory of the shard files (`--dir`); made when missing.
    pub dir: PathBuf,
    /// Number of shard files to create (`--shards`).
    pub shards: u16,
    /// Size of the file of each shard in GiB (`--shard-gb`).
    pub shard_gb: f64,
    /// Keys each shard's index is sized for (`--max-keys`).
    pub max_keys: u64,
    /// Replace a store that is already there (`--force`).
    pub force: bool,
}

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    RunRam(RunArgs),
    RunStore(StoreArgs),
    Format(FormatArgs),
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

/// Flags that take a value, and flags that stand alone, of one command.
struct Grammar {
    with_value: &'static [&'static str],
    alone: &'static [&'static str],
}

const RUN_GRAMMAR: Grammar = Grammar {
    with_value: &[
        "--dir",
        "--port",
        "--ram-gb",
        "--max-keys",
        "--hash-seed",
        "--wall-scale",
        "--ckpt-d0-mb",
        "--ckpt-interval-s",
    ],
    alone: &[
        "--ram-only",
        "--allow-buffered",
        "--pin",
        "--no-ttl-classes",
    ],
};

const FORMAT_GRAMMAR: Grammar = Grammar {
    with_value: &["--dir", "--shards", "--shard-gb", "--max-keys"],
    alone: &["--force"],
};

/// The flags of a command line, each at most once.
#[derive(Default)]
struct Flags {
    values: Vec<(&'static str, String)>,
    alone: Vec<&'static str>,
}

impl Flags {
    fn scan(grammar: &Grammar, args: &[String]) -> Result<Flags, UsageError> {
        let mut flags = Flags::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if let Some(&flag) = grammar.alone.iter().find(|f| **f == arg.as_str()) {
                if flags.alone.contains(&flag) {
                    return usage_err(format!("{flag} given twice"));
                }
                flags.alone.push(flag);
            } else if let Some(&flag) = grammar.with_value.iter().find(|f| **f == arg.as_str()) {
                let Some(text) = it.next() else {
                    return usage_err(format!("{flag} needs a value"));
                };
                if flags.values.iter().any(|(f, _)| *f == flag) {
                    return usage_err(format!("{flag} given twice"));
                }
                flags.values.push((flag, text.clone()));
            } else {
                return usage_err(format!("unknown argument `{arg}`"));
            }
        }
        Ok(flags)
    }

    fn has(&self, flag: &str) -> bool {
        self.alone.contains(&flag)
    }

    fn value(&self, flag: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(f, _)| *f == flag)
            .map(|(_, v)| v.as_str())
    }

    fn required(&self, flag: &str) -> Result<&str, UsageError> {
        match self.value(flag) {
            Some(v) => Ok(v),
            None => usage_err(format!("missing {flag}")),
        }
    }

    fn number<T: std::str::FromStr>(&self, flag: &str) -> Result<T, UsageError> {
        parse_num(flag, self.required(flag)?)
    }
}

/// Parses the arguments after the program name.
pub fn parse_args(args: &[String]) -> Result<Command, UsageError> {
    match args.first().map(String::as_str) {
        Some("run") => parse_run(&args[1..]),
        Some("format") => parse_format(&args[1..]),
        Some(other) => usage_err(format!("unknown command `{other}`")),
        None => usage_err("missing command"),
    }
}

fn parse_run(args: &[String]) -> Result<Command, UsageError> {
    let flags = Flags::scan(&RUN_GRAMMAR, args)?;
    let port: u16 = flags.number("--port")?;
    if port == 0 {
        return usage_err("--port must not be 0");
    }
    let ram_gb = parse_gib("--ram-gb", flags.required("--ram-gb")?)?;
    let wall_scale: u32 = match flags.value("--wall-scale") {
        Some(text) => {
            let k: u32 = parse_num("--wall-scale", text)?;
            if k == 0 {
                return usage_err("--wall-scale must be at least 1");
            }
            k
        }
        None => 1,
    };
    if flags.has("--ram-only") {
        if flags.has("--no-ttl-classes") {
            return usage_err("--no-ttl-classes does not go with --ram-only");
        }
        for flag in ["--ckpt-d0-mb", "--ckpt-interval-s"] {
            if flags.value(flag).is_some() {
                return usage_err(format!("{flag} does not go with --ram-only"));
            }
        }
        if flags.value("--dir").is_some() {
            return usage_err("--dir does not go with --ram-only");
        }
        for flag in ["--allow-buffered", "--pin"] {
            if flags.has(flag) {
                return usage_err(format!("{flag} does not go with --ram-only"));
            }
        }
        let max_keys: u64 = flags.number("--max-keys")?;
        if max_keys == 0 {
            return usage_err("--max-keys must be at least 1");
        }
        let hash_seed = match flags.value("--hash-seed") {
            Some(text) => parse_num("--hash-seed", text)?,
            None => 0,
        };
        return Ok(Command::RunRam(RunArgs {
            port,
            ram_gb,
            max_keys,
            hash_seed,
            wall_scale,
        }));
    }
    let Some(dir) = flags.value("--dir") else {
        return usage_err("missing --dir (or --ram-only)");
    };
    for flag in ["--max-keys", "--hash-seed"] {
        if flags.value(flag).is_some() {
            return usage_err(format!(
                "{flag} is not accepted with --dir: the store keeps it in its superblock"
            ));
        }
    }
    let ckpt_d0_mb: Option<u64> = match flags.value("--ckpt-d0-mb") {
        Some(text) => {
            let mb: u64 = parse_num("--ckpt-d0-mb", text)?;
            if mb == 0 {
                return usage_err("--ckpt-d0-mb must be at least 1");
            }
            if mb.checked_mul(MIB).is_none() {
                return usage_err(format!(
                    "--ckpt-d0-mb {mb} does not fit in 64 bits as bytes"
                ));
            }
            Some(mb)
        }
        None => None,
    };
    let ckpt_interval_s: Option<u32> = match flags.value("--ckpt-interval-s") {
        Some(text) => {
            let s: u32 = parse_num("--ckpt-interval-s", text)?;
            if s == 0 {
                return usage_err("--ckpt-interval-s must be at least 1");
            }
            Some(s)
        }
        None => None,
    };
    Ok(Command::RunStore(StoreArgs {
        dir: PathBuf::from(dir),
        port,
        ram_gb,
        pin: flags.has("--pin"),
        allow_buffered: flags.has("--allow-buffered"),
        wall_scale,
        no_ttl_classes: flags.has("--no-ttl-classes"),
        ckpt_d0_mb,
        ckpt_interval_s,
    }))
}

fn parse_format(args: &[String]) -> Result<Command, UsageError> {
    let flags = Flags::scan(&FORMAT_GRAMMAR, args)?;
    let dir = flags.required("--dir")?;
    let shards: u16 = flags.number("--shards")?;
    store::check_shard_count(shards).map_err(UsageError)?;
    let shard_gb = parse_gib("--shard-gb", flags.required("--shard-gb")?)?;
    let max_keys: u64 = flags.number("--max-keys")?;
    if max_keys == 0 {
        return usage_err("--max-keys must be at least 1");
    }
    Ok(Command::Format(FormatArgs {
        dir: PathBuf::from(dir),
        shards,
        shard_gb,
        max_keys,
        force: flags.has("--force"),
    }))
}

fn parse_num<T: std::str::FromStr>(flag: &str, text: &str) -> Result<T, UsageError> {
    match text.parse() {
        Ok(v) => Ok(v),
        Err(_) => usage_err(format!("{flag}: `{text}` is not a valid number")),
    }
}

fn parse_gib(flag: &str, text: &str) -> Result<f64, UsageError> {
    match text.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => usage_err(format!("{flag}: `{text}` is not a positive number")),
    }
}

/// Runs a command to its end and returns the process exit code. Failures are
/// written to stderr.
pub fn execute(cmd: &Command) -> i32 {
    match cmd {
        Command::RunRam(args) => run(args),
        Command::RunStore(args) => store::run_store(args),
        Command::Format(args) => match store::format_store(args) {
            Ok(()) => {
                // No `store_id`, ever (D-24).
                println!("emberkv-server: format done: {}", args.dir.display());
                EXIT_OK
            }
            Err(reason) => finish(Err(reason)),
        },
    }
}

fn finish(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => EXIT_OK,
        Err(reason) => {
            eprintln!("emberkv-server: {reason}");
            EXIT_FAILURE
        }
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
        no_ttl_classes: false,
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

/// Runs the RAM-only server until a stop signal; returns the process exit
/// code. Failures are written to stderr.
pub fn run(args: &RunArgs) -> i32 {
    finish(run_inner(args))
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
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?
        .with_wall_scale(args.wall_scale);
    driver.run(stop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn usage_of(list: &[&str]) -> String {
        match parse_args(&args(list)) {
            Err(e) => e.0,
            Ok(cmd) => panic!("accepted {list:?} as {cmd:?}"),
        }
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
        match parse_args(&args(&v)).expect("valid") {
            Command::RunRam(a) => a,
            other => panic!("not a RAM-only run: {other:?}"),
        }
    }

    #[test]
    fn parses_a_full_command_line_and_defaults_the_seed_to_zero() {
        assert_eq!(
            ok(&[]),
            RunArgs {
                port: 7000,
                ram_gb: 2.0,
                max_keys: 100,
                hash_seed: 0,
                wall_scale: 1,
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
        assert_eq!(a, Ok(Command::RunRam(ok(&[]))));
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
            wall_scale: 1,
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

    // --- stage 4: the store on files ----------------------------------------

    #[test]
    fn parses_run_on_a_directory() {
        let cmd = parse_args(&args(&[
            "run", "--dir", "/d", "--port", "7001", "--ram-gb", "0.5",
        ]));
        assert_eq!(
            cmd,
            Ok(Command::RunStore(StoreArgs {
                dir: PathBuf::from("/d"),
                port: 7001,
                ram_gb: 0.5,
                pin: false,
                allow_buffered: false,
                wall_scale: 1,
                no_ttl_classes: false,
                ckpt_d0_mb: None,
                ckpt_interval_s: None,
            }))
        );
        let cmd = parse_args(&args(&[
            "run",
            "--allow-buffered",
            "--ram-gb",
            "1",
            "--port",
            "7002",
            "--dir",
            "x",
        ]));
        let Ok(Command::RunStore(a)) = cmd else {
            panic!("not a store run: {cmd:?}");
        };
        assert!(a.allow_buffered);
        assert_eq!((a.port, a.dir), (7002, PathBuf::from("x")));
    }

    #[test]
    fn run_on_a_directory_refuses_what_the_superblock_decides() {
        let base = ["run", "--dir", "d", "--port", "7001", "--ram-gb", "1"];
        for extra in [["--max-keys", "5"], ["--hash-seed", "5"]] {
            let mut v = base.to_vec();
            v.extend_from_slice(&extra);
            let msg = usage_of(&v);
            assert!(
                msg.contains(extra[0]) && msg.contains("superblock"),
                "{msg}"
            );
        }
        for missing in 1..=3 {
            // Leaves out one flag with its value (positions 1, 3 and 5).
            let mut v = base.to_vec();
            v.drain(missing * 2 - 1..missing * 2 + 1);
            assert!(parse_args(&args(&v)).is_err(), "accepted {v:?}");
        }
        // `--dir` excludes `--ram-only`, and `--allow-buffered` needs a file.
        let msg = usage_of(&[
            "run",
            "--ram-only",
            "--dir",
            "d",
            "--port",
            "1",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
        ]);
        assert!(msg.contains("--dir"), "{msg}");
        let msg = usage_of(&[
            "run",
            "--ram-only",
            "--allow-buffered",
            "--port",
            "1",
            "--ram-gb",
            "1",
            "--max-keys",
            "1",
        ]);
        assert!(msg.contains("--allow-buffered"), "{msg}");
    }

    #[test]
    fn pin_goes_with_dir_only_and_is_off_by_default() {
        for (extra, want) in [(&[][..], false), (&["--pin"][..], true)] {
            let mut v = DIR_RUN.to_vec();
            v.extend_from_slice(extra);
            match parse_args(&args(&v)).expect("valid") {
                Command::RunStore(a) => assert_eq!(a.pin, want),
                other => panic!("not a run on files: {other:?}"),
            }
        }
        let mut v = FULL.to_vec();
        v.push("--pin");
        let msg = usage_of(&v);
        assert!(msg.contains("--pin") && msg.contains("--ram-only"), "{msg}");
    }

    const DIR_RUN: [&str; 7] = ["run", "--dir", "d", "--port", "1", "--ram-gb", "1"];

    #[test]
    fn wall_scale_is_a_whole_number_of_one_or_more_on_both_forms() {
        assert_eq!(ok(&[]).wall_scale, 1);
        assert_eq!(ok(&["--wall-scale", "60"]).wall_scale, 60);
        match parse_args(&args(&[&DIR_RUN[..], &["--wall-scale", "7"]].concat())) {
            Ok(Command::RunStore(a)) => assert_eq!(a.wall_scale, 7),
            other => panic!("{other:?}"),
        }
        for bad in ["0", "x", "-1", "1.5", "", "4294967296"] {
            let mut v = FULL.to_vec();
            v.extend_from_slice(&["--wall-scale", bad]);
            assert!(usage_of(&v).contains("--wall-scale"), "{bad}");
            let mut v = DIR_RUN.to_vec();
            v.extend_from_slice(&["--wall-scale", bad]);
            assert!(usage_of(&v).contains("--wall-scale"), "{bad}");
        }
    }

    #[test]
    fn no_ttl_classes_goes_with_dir_only() {
        match parse_args(&args(&[&DIR_RUN[..], &["--no-ttl-classes"]].concat())) {
            Ok(Command::RunStore(a)) => assert!(a.no_ttl_classes),
            other => panic!("{other:?}"),
        }
        let mut v = FULL.to_vec();
        v.push("--no-ttl-classes");
        assert!(usage_of(&v).contains("--no-ttl-classes"));
    }

    #[test]
    fn ckpt_flags_parse_and_go_with_dir_only() {
        let mut v = DIR_RUN.to_vec();
        v.extend_from_slice(&["--ckpt-d0-mb", "1", "--ckpt-interval-s", "7"]);
        match parse_args(&args(&v)) {
            Ok(Command::RunStore(a)) => {
                assert_eq!((a.ckpt_d0_mb, a.ckpt_interval_s), (Some(1), Some(7)));
            }
            other => panic!("{other:?}"),
        }
        match parse_args(&args(&DIR_RUN)) {
            Ok(Command::RunStore(a)) => {
                assert_eq!((a.ckpt_d0_mb, a.ckpt_interval_s), (None, None));
            }
            other => panic!("{other:?}"),
        }
        for flag in ["--ckpt-d0-mb", "--ckpt-interval-s"] {
            let mut v = FULL.to_vec();
            v.extend_from_slice(&[flag, "1"]);
            assert!(usage_of(&v).contains(flag), "{flag}");
        }
    }

    #[test]
    fn ckpt_flags_refuse_zero_garbage_and_overflow() {
        // 2^44 MiB is 2^64 bytes: one past u64.
        let too_big = (u64::MAX / MIB + 1).to_string();
        for (flag, bad) in [
            ("--ckpt-d0-mb", "0"),
            ("--ckpt-d0-mb", "x"),
            ("--ckpt-d0-mb", "-1"),
            ("--ckpt-d0-mb", too_big.as_str()),
            ("--ckpt-interval-s", "0"),
            ("--ckpt-interval-s", "x"),
            ("--ckpt-interval-s", "4294967296"),
        ] {
            let mut v = DIR_RUN.to_vec();
            v.extend_from_slice(&[flag, bad]);
            assert!(usage_of(&v).contains(flag), "{flag} {bad}");
        }
        // The largest value that still fits is accepted.
        let mut v = DIR_RUN.to_vec();
        let max = (u64::MAX / MIB).to_string();
        v.extend_from_slice(&["--ckpt-d0-mb", max.as_str()]);
        assert!(parse_args(&args(&v)).is_ok());
    }

    const FORMAT: [&str; 9] = [
        "format",
        "--dir",
        "/s",
        "--shards",
        "1",
        "--shard-gb",
        "0.5",
        "--max-keys",
        "100",
    ];

    #[test]
    fn parses_format_with_and_without_force() {
        let want = FormatArgs {
            dir: PathBuf::from("/s"),
            shards: 1,
            shard_gb: 0.5,
            max_keys: 100,
            force: false,
        };
        assert_eq!(
            parse_args(&args(&FORMAT)),
            Ok(Command::Format(want.clone()))
        );
        let mut v = FORMAT.to_vec();
        v.push("--force");
        assert_eq!(
            parse_args(&args(&v)),
            Ok(Command::Format(FormatArgs {
                force: true,
                ..want
            }))
        );
    }

    #[test]
    fn format_accepts_counts_that_fit_three_digit_shard_names() {
        let mut v = FORMAT;
        for count in ["2", "4", "1000"] {
            v[4] = count;
            let Ok(Command::Format(format)) = parse_args(&args(&v)) else {
                panic!("rejected {count} shards");
            };
            assert_eq!(format.shards.to_string(), count);
        }
        for bad in ["0", "1001", "65536"] {
            v[4] = bad;
            assert!(usage_of(&v).contains("--shards"));
        }
    }

    #[test]
    fn every_missing_or_bad_format_argument_is_a_usage_error() {
        for skip in 0..4 {
            // Leaves out one flag with its value.
            let mut v = FORMAT.to_vec();
            v.drain(1 + skip * 2..3 + skip * 2);
            assert!(parse_args(&args(&v)).is_err(), "accepted {v:?}");
        }
        for (at, bad) in [
            (6, "0"),
            (6, "-1"),
            (6, "x"),
            (6, "inf"),
            (8, "0"),
            (8, "x"),
        ] {
            let mut v = FORMAT.to_vec();
            v[at] = bad;
            assert!(parse_args(&args(&v)).is_err(), "accepted {v:?}");
        }
        for extra in [["--port", "1"], ["--ram-gb", "1"], ["--dir", "again"]] {
            let mut v = FORMAT.to_vec();
            v.extend_from_slice(&extra);
            assert!(parse_args(&args(&v)).is_err(), "accepted {v:?}");
        }
        for flag in ["--ram-only", "--allow-buffered", "--pin", "--hash-seed"] {
            let mut v = FORMAT.to_vec();
            v.push(flag);
            assert!(parse_args(&args(&v)).is_err(), "accepted {flag}");
        }
        let mut v = FORMAT.to_vec();
        v.extend_from_slice(&["--force", "--force"]);
        assert!(parse_args(&args(&v)).is_err());
    }
}

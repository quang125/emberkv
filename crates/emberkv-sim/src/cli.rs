//! Command line of the simulator (`docs/sim.md` section 7).
//!
//! ```text
//! emberkv-sim --seed <n> [--steps <steps>] [--scenario <name>]
//! emberkv-sim --seeds <a>..<b> [--scenario <name>] [--jobs <n>]
//! emberkv-sim --regressions
//! ```
//!
//! `--seed` and `--regressions` run every seed twice (`check_seed`); `--seeds`
//! runs the first `CHECKED_SEEDS` seeds of its range twice and the rest once
//! (`run_seed`). Every pass prints `durable puts ok: <a>, after a reopen: <b>`
//! and then `PASS <seeds>` with exit code 0. For `--seeds` of at least
//! `MIN_DURABLE_CHECK_SEEDS` seeds on a scenario that sends durable PUTs and
//! reopens the machine, either count being 0 fails with exit code 1 (a failing
//! seed is still reported first). A seed failure prints the report of the
//! smallest failing seed (a `FAIL ...` line, then the last events, one per
//! line) and exits with 1. Bad arguments print the usage and exit with 2; so
//! does an environment error (unreadable regression file, a worker process that
//! cannot be started).
//!
//! `--jobs <n>` (more than 1) splits the range between `n` worker processes of
//! this same program. Worker `k` runs the seeds `a + k`, `a + k + n`, ... in
//! increasing order and stops at its first failure, so the smallest failure
//! over all workers is the smallest failing seed of the range: the result does
//! not depend on `--jobs`. A worker is started as
//! `--worker <scenario> <first> <end> <stride> <check_end>` (internal, not in
//! the usage) and writes one line per seed on its stdout:
//! `ok <seed> <durable_puts_ok> <durable_puts_ok_after_reopen>`, or
//! `fail <seed> <n>` followed by the `n` lines of the report.
//!
//! A panic inside a run is caught with `std::panic::catch_unwind` and reported
//! as a failing seed with the label `PANIC`. To find the step and the last
//! events of the panic, the seed is run once more with the machine wrapped in
//! a guard that turns the panic into `Fatal`.
//!
//! Only this module reads the clock, for the average time per seed on the
//! progress lines; no result depends on it.

use std::cell::{Cell, RefCell};
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{self, AssertUnwindSafe};
use std::process::{Child, Command as Process, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::Once;
use std::time::Instant;

use emberkv_core::api::{Action, CleanView, DiskView, Event, Machine, Phase};
use emberkv_core::shard::Shard;
use emberkv_core::types::Time;

use crate::model::Violation;
use crate::runner::{
    check_seed, run_seed, Failure, RunCounts, Runner, SweepHits, SweepPoint, PANIC, SWEEP_HITS_LEN,
};
use crate::scenario::{scenario, scenario_names, Scenario, DEFAULT_SCENARIO};
use crate::toy::{ToyConfig, ToyStore};

/// Exit code when every seed passes.
pub const EXIT_PASS: i32 = 0;
/// Exit code when a seed fails.
pub const EXIT_FAIL: i32 = 1;
/// Exit code of bad arguments, an unknown scenario, or an environment error.
pub const EXIT_USAGE: i32 = 2;
/// `--seeds` runs this many seeds at the start of its range twice.
pub const CHECKED_SEEDS: u64 = 1_000;
/// `--seeds` prints a progress line after this many seeds.
pub const PROGRESS_EVERY: u64 = 1_000;
/// Minimum number of seeds in `--seeds` at which zero durable PUT counts fail
/// a scenario that sends durable PUTs and reopens the machine.
pub const MIN_DURABLE_CHECK_SEEDS: u64 = 100;
/// Every trace line of a report is shorter than this many characters.
pub const TRACE_LINE_MAX: usize = 300;
/// Marks a trace line cut to fit `TRACE_LINE_MAX`.
const CUT_MARK: &str = "...";
/// The internal flag that starts a worker process.
const WORKER_FLAG: &str = "--worker";

/// Usage text, printed on bad arguments.
pub const USAGE: &str = "\
usage: emberkv-sim --seed <n> [--steps <steps>] [--scenario <name>]
       emberkv-sim --seeds <a>..<b> [--scenario <name>] [--jobs <n>]
       emberkv-sim --regressions";

/// Reading `crates/emberkv-sim/regressions.txt` (`docs/sim.md` section 7).
///
/// Each line has the form `<seed> <scenario> # <BUG-n or note>`. Blank lines and
/// lines starting with `#` are skipped.
pub mod regressions {
    use std::fmt;
    use std::path::{Path, PathBuf};

    /// One seed pinned in the regression file.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Regression {
        pub seed: u64,
        pub scenario: String,
        /// 1-based line number in the file, for error messages.
        pub line: usize,
    }

    /// Why the regression file could not be used.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RegressionError {
        /// The file could not be read.
        Io(String),
        /// A line does not have the form `<seed> <scenario> # <note>`.
        BadLine { line: usize, text: String },
    }

    impl fmt::Display for RegressionError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                RegressionError::Io(msg) => write!(f, "cannot read regressions file: {msg}"),
                RegressionError::BadLine { line, text } => write!(
                    f,
                    "regressions.txt line {line}: expected `<seed> <scenario> # <note>`, got `{text}`"
                ),
            }
        }
    }

    /// Path of the regression file of this crate.
    pub fn default_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("regressions.txt")
    }

    /// Parse the contents of a regression file.
    pub fn parse(text: &str) -> Result<Vec<Regression>, RegressionError> {
        let mut out = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = idx + 1;
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let bad = || RegressionError::BadLine {
                line,
                text: raw.to_string(),
            };
            let body = match trimmed.split_once('#') {
                Some((before, _note)) => before,
                None => trimmed,
            };
            let mut fields = body.split_whitespace();
            let seed = fields
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(bad)?;
            let scenario = fields.next().ok_or_else(bad)?;
            let valid_name = scenario
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !valid_name || fields.next().is_some() {
                return Err(bad());
            }
            out.push(Regression {
                seed,
                scenario: scenario.to_string(),
                line,
            });
        }
        Ok(out)
    }

    /// Read and parse a regression file.
    pub fn load(path: &Path) -> Result<Vec<Regression>, RegressionError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| RegressionError::Io(format!("{}: {e}", path.display())))?;
        parse(&text)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn skips_blank_and_comment_lines() {
            let text = "# <seed> <scenario> # <BUG-n or note>\n\n   \n  # indented comment\n";
            assert_eq!(parse(text), Ok(vec![]));
        }

        #[test]
        fn reads_seed_scenario_and_note() {
            let text = "# header\n42 cache-ram # BUG-1\n7 durable-basic\n";
            let got = parse(text).unwrap();
            assert_eq!(
                got,
                vec![
                    Regression {
                        seed: 42,
                        scenario: "cache-ram".to_string(),
                        line: 2
                    },
                    Regression {
                        seed: 7,
                        scenario: "durable-basic".to_string(),
                        line: 3
                    },
                ]
            );
        }

        #[test]
        fn rejects_malformed_lines() {
            for bad in [
                "abc cache-ram # x",
                "42",
                "42 # only a note",
                "42 Cache-Ram # upper case",
                "42 cache-ram extra # x",
                "-1 cache-ram # negative",
            ] {
                assert!(
                    matches!(parse(bad), Err(RegressionError::BadLine { line: 1, .. })),
                    "accepted: {bad}"
                );
            }
        }

        #[test]
        fn shipped_file_parses() {
            assert!(load(&default_path()).is_ok());
        }
    }
}

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `--seed`: one seed, run twice. `scenario.steps` already holds `--steps`.
    Seed { scenario: Scenario, seed: u64 },
    /// `--seeds a..b`: the seeds `first..end`.
    Seeds {
        scenario: Scenario,
        first: u64,
        end: u64,
        jobs: usize,
    },
    /// `--regressions`: every seed of `regressions.txt`.
    Regressions,
    /// Internal: one worker of `--seeds --jobs`.
    Worker {
        scenario: Scenario,
        first: u64,
        end: u64,
        stride: u64,
        check_end: u64,
    },
}

/// Why the arguments were refused; printed above the usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

fn usage_err<T>(msg: impl Into<String>) -> Result<T, UsageError> {
    Err(UsageError(msg.into()))
}

/// Parses the arguments (without the program name).
pub fn parse_args(args: &[String]) -> Result<Command, UsageError> {
    if args.first().map(String::as_str) == Some(WORKER_FLAG) {
        return parse_worker(&args[1..]);
    }
    let mut seed: Option<u64> = None;
    let mut range: Option<(u64, u64)> = None;
    let mut steps: Option<u32> = None;
    let mut name: Option<&str> = None;
    let mut jobs: Option<usize> = None;
    let mut regressions = false;

    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let flag = flag.as_str();
        if flag == "--regressions" {
            if regressions {
                return usage_err("--regressions given twice");
            }
            regressions = true;
            continue;
        }
        let Some(value) = it.next() else {
            return match flag {
                "--seed" | "--seeds" | "--steps" | "--scenario" | "--jobs" => {
                    usage_err(format!("{flag} needs a value"))
                }
                _ => usage_err(format!("unknown argument `{flag}`")),
            };
        };
        let value = value.as_str();
        let twice = || UsageError(format!("{flag} given twice"));
        match flag {
            "--seed" => {
                if seed.replace(parse_u64(flag, value)?).is_some() {
                    return Err(twice());
                }
            }
            "--seeds" => {
                if range.replace(parse_range(value)?).is_some() {
                    return Err(twice());
                }
            }
            "--steps" => {
                let n = parse_positive(flag, value)?;
                let n = u32::try_from(n)
                    .map_err(|_| UsageError(format!("--steps `{value}` is too large")))?;
                if steps.replace(n).is_some() {
                    return Err(twice());
                }
            }
            "--scenario" => {
                if name.replace(value).is_some() {
                    return Err(twice());
                }
            }
            "--jobs" => {
                let n = parse_positive(flag, value)?;
                let n = usize::try_from(n)
                    .map_err(|_| UsageError(format!("--jobs `{value}` is too large")))?;
                if jobs.replace(n).is_some() {
                    return Err(twice());
                }
            }
            _ => return usage_err(format!("unknown argument `{flag}`")),
        }
    }

    if regressions {
        if seed.is_some() || range.is_some() || steps.is_some() || name.is_some() || jobs.is_some()
        {
            return usage_err("--regressions takes no other argument");
        }
        return Ok(Command::Regressions);
    }
    match (seed, range) {
        (Some(seed), None) => {
            if jobs.is_some() {
                return usage_err("--jobs goes with --seeds only");
            }
            let mut scenario = lookup(name.unwrap_or(DEFAULT_SCENARIO))?;
            if let Some(steps) = steps {
                scenario.steps = steps;
            }
            Ok(Command::Seed { scenario, seed })
        }
        (None, Some((first, end))) => {
            if steps.is_some() {
                return usage_err("--steps goes with --seed only");
            }
            Ok(Command::Seeds {
                scenario: lookup(name.unwrap_or(DEFAULT_SCENARIO))?,
                first,
                end,
                jobs: jobs.unwrap_or(1),
            })
        }
        (Some(_), Some(_)) => usage_err("give --seed or --seeds, not both"),
        (None, None) => usage_err("give --seed, --seeds or --regressions"),
    }
}

/// `--worker <scenario> <first> <end> <stride> <check_end>`.
fn parse_worker(args: &[String]) -> Result<Command, UsageError> {
    let [name, first, end, stride, check_end] = args else {
        return usage_err("bad worker arguments");
    };
    let first = parse_u64("first", first)?;
    let end = parse_u64("end", end)?;
    let stride = parse_positive("stride", stride)?;
    let check_end = parse_u64("check_end", check_end)?;
    if first > end {
        return usage_err("bad worker range");
    }
    Ok(Command::Worker {
        scenario: lookup(name)?,
        first,
        end,
        stride,
        check_end,
    })
}

fn lookup(name: &str) -> Result<Scenario, UsageError> {
    scenario(name).ok_or_else(|| {
        UsageError(format!(
            "unknown scenario `{name}`; known: {}",
            scenario_names().join(", ")
        ))
    })
}

/// A decimal number: digits only, no sign.
fn parse_u64(what: &str, value: &str) -> Result<u64, UsageError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return usage_err(format!("{what} `{value}` is not a number"));
    }
    value
        .parse::<u64>()
        .map_err(|_| UsageError(format!("{what} `{value}` is too large")))
}

fn parse_positive(what: &str, value: &str) -> Result<u64, UsageError> {
    match parse_u64(what, value)? {
        0 => usage_err(format!("{what} must be at least 1")),
        n => Ok(n),
    }
}

/// `<a>..<b>` with `a <= b`: the seeds `a` to `b - 1`.
fn parse_range(value: &str) -> Result<(u64, u64), UsageError> {
    let Some((a, b)) = value.split_once("..") else {
        return usage_err(format!("--seeds `{value}` is not of the form <a>..<b>"));
    };
    let a = parse_u64("--seeds start", a)?;
    let b = parse_u64("--seeds end", b)?;
    if a > b {
        return usage_err(format!("--seeds `{value}`: start after end"));
    }
    Ok((a, b))
}

/// Runs the command line `args` (without the program name) on the process's
/// stdout and stderr; returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let stdout = io::stdout();
    let stderr = io::stderr();
    run_with(args, &mut stdout.lock(), &mut stderr.lock())
}

/// `run`, writing results to `out` and usage and errors to `err`.
pub fn run_with(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let cmd = match parse_args(args) {
        Ok(cmd) => cmd,
        Err(UsageError(msg)) => {
            let _ = writeln!(err, "emberkv-sim: {msg}\n{USAGE}");
            return EXIT_USAGE;
        }
    };
    match execute(cmd, out, err) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err, "emberkv-sim: {e}");
            EXIT_USAGE
        }
    }
}

fn execute(cmd: Command, out: &mut dyn Write, err: &mut dyn Write) -> io::Result<i32> {
    match cmd {
        Command::Seed { scenario, seed } => {
            let result = run_one(&scenario, seed, true);
            finish(out, 1, result)
        }
        Command::Seeds {
            scenario,
            first,
            end,
            jobs,
        } => {
            let count = end - first;
            let workers = u64::try_from(jobs).unwrap_or(u64::MAX).min(count);
            if workers <= 1 {
                run_seeds_in_process(&scenario, first, end, out, |seed, double| {
                    run_one(&scenario, seed, double)
                })
            } else {
                let check_end = check_end(first, end);
                let result = run_workers(&scenario, first, end, check_end, workers, out)?;
                finish_seeds(out, &scenario, count, result)
            }
        }
        Command::Regressions => {
            let list = match regressions::load(&regressions::default_path()) {
                Ok(list) => list,
                Err(e) => {
                    writeln!(err, "emberkv-sim: {e}")?;
                    return Ok(EXIT_USAGE);
                }
            };
            let mut runs = Vec::with_capacity(list.len());
            for r in &list {
                match scenario(&r.scenario) {
                    Some(sc) => runs.push((sc, r.seed)),
                    None => {
                        writeln!(
                            err,
                            "emberkv-sim: regressions.txt line {}: unknown scenario `{}`\n{USAGE}",
                            r.line, r.scenario
                        )?;
                        return Ok(EXIT_USAGE);
                    }
                }
            }
            let result = run_list(&runs, |sc, seed| run_one(sc, seed, true));
            finish(out, runs.len() as u64, result)
        }
        Command::Worker {
            scenario,
            first,
            end,
            stride,
            check_end,
        } => run_worker(first, end, stride, check_end, out, |seed, double| {
            run_one(&scenario, seed, double)
        }),
    }
}

/// Runs `--seeds` in-process with `one` and finishes with `finish_seeds`.
fn run_seeds_in_process(
    sc: &Scenario,
    first: u64,
    end: u64,
    out: &mut dyn Write,
    one: impl FnMut(u64, bool) -> Result<RunCounts, Failure>,
) -> io::Result<i32> {
    let check_end = check_end(first, end);
    let count = end - first;
    let result = run_in_process(first, end, check_end, 1, out, one)?.map_err(|f| report_lines(&f));
    finish_seeds(out, sc, count, result)
}

/// End of the seeds `--seeds` runs twice.
fn check_end(first: u64, end: u64) -> u64 {
    first.saturating_add(CHECKED_SEEDS).min(end)
}

/// Summary line printed right before `PASS <count>`.
fn counts_line(counts: RunCounts) -> String {
    format!(
        "durable puts ok: {}, after a reopen: {}",
        counts.durable_puts_ok, counts.durable_puts_ok_after_reopen
    )
}

/// Where the crashes of a scenario with a sweep struck, printed before the
/// durable PUT counts: a point never reached shows as 0.
fn sweep_line(hits: SweepHits) -> String {
    let mut line = format!(
        "sweep: seeds {}, segments swept {}, returned {}, durable puts ERR_FULL {}, \
         rec_live forced {}, crashes aimed {} \
         (missed {}), forced before a sweep {}; reached/crashed",
        hits.seeds,
        hits.swept,
        hits.returned,
        hits.full_puts,
        hits.skews,
        hits.aimed,
        hits.missed,
        hits.forced
    );
    for point in SweepPoint::ALL {
        let i = point.index();
        line.push_str(&format!(
            " {}={}/{}",
            point.name(),
            hits.reached[i],
            hits.crashed[i]
        ));
    }
    line
}

fn finish(out: &mut dyn Write, count: u64, result: Result<RunCounts, Failure>) -> io::Result<i32> {
    finish_lines(out, count, result.map_err(|f| report_lines(&f)))
}

/// Prints the durable PUT counts and `PASS <count>`, or the report of the failure.
fn finish_lines(
    out: &mut dyn Write,
    count: u64,
    result: Result<RunCounts, Vec<String>>,
) -> io::Result<i32> {
    match result {
        Ok(counts) => {
            if counts.sweep.seeds > 0 {
                writeln!(out, "{}", sweep_line(counts.sweep))?;
            }
            writeln!(out, "{}", counts_line(counts))?;
            writeln!(out, "PASS {count}")?;
            Ok(EXIT_PASS)
        }
        Err(lines) => {
            for line in lines {
                writeln!(out, "{line}")?;
            }
            Ok(EXIT_FAIL)
        }
    }
}

/// Finishes a `--seeds` run: a seed failure is reported first; otherwise, on a
/// run of at least `MIN_DURABLE_CHECK_SEEDS` seeds of a scenario that sends
/// durable PUTs and reopens the machine, either count being 0 fails.
fn finish_seeds(
    out: &mut dyn Write,
    sc: &Scenario,
    count: u64,
    result: Result<RunCounts, Vec<String>>,
) -> io::Result<i32> {
    let checked = match result {
        Ok(counts)
            if count >= MIN_DURABLE_CHECK_SEEDS
                && sc.checks_durable_puts()
                && (counts.durable_puts_ok == 0 || counts.durable_puts_ok_after_reopen == 0) =>
        {
            Err(vec![format!(
                "FAIL scenario={} seeds={count}: {} (expected both > 0)",
                sc.name,
                counts_line(counts)
            )])
        }
        other => other,
    };
    finish_lines(out, count, checked)
}

/// The report of a failure: the `FAIL` line, then one line per traced event.
pub fn report_lines(f: &Failure) -> Vec<String> {
    let detail = one_line(&f.violation.detail);
    let mut fail = format!(
        "FAIL seed={} scenario={} step={} inv={}",
        f.seed, f.scenario, f.step, f.violation.inv
    );
    if !detail.is_empty() {
        fail.push(' ');
        fail.push_str(&detail);
    }
    let mut lines = vec![fail];
    lines.extend(f.trace.iter().map(|t| trace_line(t)));
    lines
}

/// `s` with its line breaks escaped, so that it prints as one line.
fn one_line(s: &str) -> String {
    s.replace('\r', "\\r").replace('\n', "\\n")
}

/// One trace event as a line shorter than `TRACE_LINE_MAX` characters.
fn trace_line(event: &str) -> String {
    let line = one_line(event);
    if line.chars().count() < TRACE_LINE_MAX {
        return line;
    }
    let keep = TRACE_LINE_MAX - 1 - CUT_MARK.len();
    let mut cut: String = line.chars().take(keep).collect();
    cut.push_str(CUT_MARK);
    cut
}

/// The progress line after `done` of `total` seeds.
fn progress_line(done: u64, total: u64, secs: f64, jobs: u64) -> String {
    let per_seed = if done == 0 {
        0.0
    } else {
        secs * jobs as f64 / done as f64
    };
    format!("progress {done}/{total} seeds, {per_seed:.3} s/seed")
}

/// Runs the seeds `first..end` in this process, in order, until the first
/// failure; `one(seed, double)` runs a seed, twice when `double`. Prints a
/// progress line every `PROGRESS_EVERY` seeds.
fn run_in_process(
    first: u64,
    end: u64,
    check_end: u64,
    jobs: u64,
    out: &mut dyn Write,
    mut one: impl FnMut(u64, bool) -> Result<RunCounts, Failure>,
) -> io::Result<Result<RunCounts, Failure>> {
    let started = Instant::now();
    let total = end - first;
    let mut counts = RunCounts::default();
    for seed in first..end {
        match one(seed, seed < check_end) {
            Ok(c) => counts.add(c),
            Err(f) => return Ok(Err(f)),
        }
        let done = seed - first + 1;
        if done.is_multiple_of(PROGRESS_EVERY) {
            let secs = started.elapsed().as_secs_f64();
            writeln!(out, "{}", progress_line(done, total, secs, jobs))?;
            out.flush()?;
        }
    }
    Ok(Ok(counts))
}

/// Runs every `(scenario, seed)`; returns the summed counts when all pass, or
/// the failure of the smallest failing seed (the earliest listed on a tie).
fn run_list(
    runs: &[(Scenario, u64)],
    mut one: impl FnMut(&Scenario, u64) -> Result<RunCounts, Failure>,
) -> Result<RunCounts, Failure> {
    let mut counts = RunCounts::default();
    let mut best: Option<Failure> = None;
    for (sc, seed) in runs {
        match one(sc, *seed) {
            Ok(c) => counts.add(c),
            Err(f) => {
                if best.as_ref().is_none_or(|b| f.seed < b.seed) {
                    best = Some(f);
                }
            }
        }
    }
    match best {
        None => Ok(counts),
        Some(f) => Err(f),
    }
}

/// One worker: the seeds `first, first + stride, ...` below `end`, in order,
/// until the first failure.
fn run_worker(
    first: u64,
    end: u64,
    stride: u64,
    check_end: u64,
    out: &mut dyn Write,
    mut one: impl FnMut(u64, bool) -> Result<RunCounts, Failure>,
) -> io::Result<i32> {
    let mut seed = first;
    while seed < end {
        match one(seed, seed < check_end) {
            Ok(c) => {
                write!(
                    out,
                    "ok {seed} {} {}",
                    c.durable_puts_ok, c.durable_puts_ok_after_reopen
                )?;
                if c.sweep != SweepHits::default() {
                    write!(out, " sweep")?;
                    for n in c.sweep.to_list() {
                        write!(out, " {n}")?;
                    }
                }
                writeln!(out)?;
            }
            Err(f) => {
                let lines = report_lines(&f);
                writeln!(out, "fail {seed} {}", lines.len())?;
                for line in lines {
                    writeln!(out, "{line}")?;
                }
                out.flush()?;
                return Ok(EXIT_FAIL);
            }
        }
        out.flush()?;
        let Some(next) = seed.checked_add(stride) else {
            break;
        };
        seed = next;
    }
    Ok(EXIT_PASS)
}

/// What a worker reported.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Msg {
    Ok(u64, RunCounts),
    Fail(u64, Vec<String>),
    /// Its stdout closed.
    Eof,
    /// A line that is not part of the protocol.
    Garbled(String),
}

/// Header line a worker writes for one seed.
// One value per seed, read and dropped at once: its size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerLine {
    Ok(u64, RunCounts),
    Fail(u64, usize),
}

/// Parses the line a worker writes for one seed:
/// `ok <seed> <durable_puts_ok> <durable_puts_ok_after_reopen>`,
/// or `fail <seed> <n>`.
fn parse_worker_line(line: &str) -> Option<WorkerLine> {
    let mut fields = line.split(' ');
    let kind = fields.next()?;
    let seed = fields.next()?.parse::<u64>().ok()?;
    let parsed = match kind {
        "ok" => {
            let durable_puts_ok = fields.next()?.parse::<u64>().ok()?;
            let durable_puts_ok_after_reopen = fields.next()?.parse::<u64>().ok()?;
            let sweep = match fields.next() {
                None => SweepHits::default(),
                Some("sweep") => {
                    let mut list = [0; SWEEP_HITS_LEN];
                    for n in &mut list {
                        *n = fields.next()?.parse::<u64>().ok()?;
                    }
                    SweepHits::from_list(list)
                }
                Some(_) => return None,
            };
            WorkerLine::Ok(
                seed,
                RunCounts {
                    durable_puts_ok,
                    durable_puts_ok_after_reopen,
                    sweep,
                },
            )
        }
        "fail" => WorkerLine::Fail(seed, fields.next()?.parse::<usize>().ok()?),
        _ => return None,
    };
    if fields.next().is_some() {
        return None;
    }
    Some(parsed)
}

/// Reads the messages of one worker until its stdout closes.
fn read_worker(stdout: impl io::Read, k: usize, tx: mpsc::Sender<(usize, Msg)>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(Ok(line)) = lines.next() {
        let msg = match parse_worker_line(&line) {
            Some(WorkerLine::Ok(seed, counts)) => Msg::Ok(seed, counts),
            Some(WorkerLine::Fail(seed, n)) => {
                let report: Vec<String> = lines.by_ref().take(n).map_while(Result::ok).collect();
                if report.len() == n {
                    Msg::Fail(seed, report)
                } else {
                    Msg::Garbled(line)
                }
            }
            None => Msg::Garbled(line),
        };
        if tx.send((k, msg)).is_err() {
            return;
        }
    }
    let _ = tx.send((k, Msg::Eof));
}

/// A worker process and the next seed it owes a report for.
struct Worker {
    child: Child,
    next: Option<u64>,
    /// Killed because every seed it still had is above a known failure.
    killed: bool,
    eof: bool,
}

/// Runs the seeds `first..end` on `workers` worker processes; returns the
/// summed counts when all pass, or the report of the smallest failing seed.
fn run_workers(
    sc: &Scenario,
    first: u64,
    end: u64,
    check_end: u64,
    workers: u64,
    out: &mut dyn Write,
) -> io::Result<Result<RunCounts, Vec<String>>> {
    let exe = std::env::current_exe()?;
    let started = Instant::now();
    let total = end - first;
    let (tx, rx) = mpsc::channel();
    let mut pool: Vec<Worker> = Vec::new();
    for k in 0..workers {
        let start = first + k;
        let spawned = Process::new(&exe)
            .args([
                WORKER_FLAG.to_string(),
                sc.name.to_string(),
                start.to_string(),
                end.to_string(),
                workers.to_string(),
                check_end.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                kill_all(&mut pool);
                return Err(e);
            }
        };
        let Some(stdout) = child.stdout.take() else {
            kill_all(&mut pool);
            return Err(io::Error::other("worker without stdout"));
        };
        let tx = tx.clone();
        let idx = pool.len();
        std::thread::spawn(move || read_worker(stdout, idx, tx));
        pool.push(Worker {
            child,
            next: Some(start),
            killed: false,
            eof: false,
        });
    }
    drop(tx);

    // (seed, report) of the smallest failure so far.
    let mut best: Option<(u64, Vec<String>)> = None;
    let mut counts = RunCounts::default();
    let mut done: u64 = 0;
    while pool.iter().any(|w| !w.eof) {
        let Ok((k, msg)) = rx.recv() else {
            break;
        };
        let w = &mut pool[k];
        if w.killed && msg != Msg::Eof {
            continue;
        }
        match msg {
            Msg::Ok(seed, _) | Msg::Fail(seed, _) if w.next != Some(seed) => {
                kill_all(&mut pool);
                return Err(io::Error::other(format!(
                    "worker {k} reported seed {seed}, expected {:?}",
                    pool[k].next
                )));
            }
            Msg::Ok(seed, seed_counts) => {
                counts.add(seed_counts);
                w.next = seed.checked_add(workers).filter(|&s| s < end);
                done += 1;
                if done.is_multiple_of(PROGRESS_EVERY) {
                    let secs = started.elapsed().as_secs_f64();
                    writeln!(out, "{}", progress_line(done, total, secs, workers))?;
                    out.flush()?;
                }
            }
            Msg::Fail(seed, report) => {
                w.next = None;
                offer(&mut best, seed, report);
            }
            Msg::Garbled(line) => {
                kill_all(&mut pool);
                return Err(io::Error::other(format!(
                    "worker {k} wrote `{line}` outside the protocol"
                )));
            }
            Msg::Eof => {
                w.eof = true;
                let status = w.child.wait()?;
                if let (Some(seed), false) = (w.next.take(), w.killed) {
                    // The worker died without a report for this seed.
                    let f = Failure {
                        seed,
                        scenario: sc.name.to_string(),
                        step: 0,
                        violation: Violation {
                            inv: PANIC,
                            detail: format!(
                                "worker process exited with {status} before finishing the seed"
                            ),
                        },
                        trace: Vec::new(),
                    };
                    offer(&mut best, seed, report_lines(&f));
                }
            }
        }
        // A worker whose next seed is above the smallest failure cannot
        // change the result.
        if let Some((b, _)) = &best {
            for w in pool.iter_mut() {
                if w.next.is_some_and(|n| n > *b) && !w.killed {
                    let _ = w.child.kill();
                    w.killed = true;
                    w.next = None;
                }
            }
        }
    }
    if best.is_none() && done != total {
        return Err(io::Error::other(format!(
            "workers reported {done} of {total} seeds"
        )));
    }
    Ok(match best {
        None => Ok(counts),
        Some((_, report)) => Err(report),
    })
}

fn offer(best: &mut Option<(u64, Vec<String>)>, seed: u64, report: Vec<String>) {
    if best.as_ref().is_none_or(|(b, _)| seed < *b) {
        *best = Some((seed, report));
    }
}

fn kill_all(pool: &mut [Worker]) {
    for w in pool.iter_mut() {
        let _ = w.child.kill();
        let _ = w.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Panics.

thread_local! {
    /// Nesting depth of `catch` on this thread; the hook stays quiet above 0.
    static CATCHING: Cell<u32> = const { Cell::new(0) };
    /// Message and location of the last panic caught on this thread.
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

static HOOK: Once = Once::new();

/// Installs, once per process, a panic hook that records the message and the
/// location of a panic inside `catch` instead of printing it. Panics outside
/// `catch` go to the previous hook.
fn install_hook() {
    HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if CATCHING.with(Cell::get) == 0 {
                previous(info);
                return;
            }
            let payload = info.payload();
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_string());
            let text = match info.location() {
                Some(loc) => format!("panicked at {}:{}: {msg}", loc.file(), loc.line()),
                None => format!("panicked: {msg}"),
            };
            LAST_PANIC.with(|last| *last.borrow_mut() = Some(text));
        }));
    });
}

/// Runs `f`; a panic inside it becomes `Err` with its message and location.
fn catch<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    install_hook();
    CATCHING.with(|c| c.set(c.get() + 1));
    let result = panic::catch_unwind(AssertUnwindSafe(f));
    CATCHING.with(|c| c.set(c.get() - 1));
    result.map_err(|_| {
        LAST_PANIC
            .with(|last| last.borrow_mut().take())
            .unwrap_or_else(|| "panicked".to_string())
    })
}

/// Runs one seed, twice when `double`; a panic is a failure with `PANIC`.
fn run_one(sc: &Scenario, seed: u64, double: bool) -> Result<RunCounts, Failure> {
    run_guarded(
        sc,
        seed,
        || {
            if double {
                check_seed(sc, seed)
            } else {
                run_seed(sc, seed).map(|(_, counts)| counts)
            }
        },
        |msg| locate_panic(sc, seed, msg),
    )
}

/// Runs `f`; on a panic, `locate` builds the failure from the panic message.
fn run_guarded<T>(
    sc: &Scenario,
    seed: u64,
    f: impl FnOnce() -> Result<T, Failure>,
    locate: impl FnOnce(String) -> Option<Failure>,
) -> Result<T, Failure> {
    match catch(f) {
        Ok(result) => result,
        Err(msg) => {
            let located = catch(|| locate(msg.clone())).ok().flatten();
            Err(located.unwrap_or_else(|| unlocated_panic(sc, seed, msg)))
        }
    }
}

/// A panic whose step is unknown.
fn unlocated_panic(sc: &Scenario, seed: u64, msg: String) -> Failure {
    Failure {
        seed,
        scenario: sc.name.to_string(),
        step: 0,
        violation: Violation {
            inv: PANIC,
            detail: format!("{msg} (step unknown: the panic did not recur inside the machine)"),
        },
        trace: Vec::new(),
    }
}

/// Runs the seed once more with the scenario's machine behind a `PanicGuard`,
/// to find the step and the last events of the panic. `None` when the panic
/// does not recur inside the machine.
fn locate_panic(sc: &Scenario, seed: u64, _msg: String) -> Option<Failure> {
    // The same machine as `run_seed` builds: the real shard for a scenario
    // with a shard configuration, the toy store otherwise.
    if let Some(cfg) = sc.shard_config() {
        return locate_with(sc, seed, move |now, out| Shard::open(cfg.clone(), now, out));
    }
    let cfg = ToyConfig {
        bug: sc.toy_bug,
        seed,
        disk_bytes: sc.disk_bytes,
    };
    locate_with(sc, seed, move |now, out| ToyStore::open(cfg, now, out))
}

/// Runs the seed once with each machine `open` builds behind a `PanicGuard`.
/// When a machine panics, the run fails at that step; the failure is returned
/// with the label `PANIC` and the panic message.
fn locate_with<M: Machine + 'static>(
    sc: &Scenario,
    seed: u64,
    mut open: impl FnMut(Time, &mut Vec<Action>) -> M + 'static,
) -> Option<Failure> {
    let panicked: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let record = panicked.clone();
    let mut runner = Runner::new(sc, seed, move |now, out| {
        PanicGuard::open(record.clone(), now, out, &mut open)
    });
    let result = runner.run();
    let msg = panicked.borrow_mut().take()?;
    let f = result.err()?;
    Some(Failure {
        violation: Violation {
            inv: PANIC,
            detail: msg,
        },
        ..f
    })
}

/// A machine that turns a panic of the machine inside into `Fatal`, and stays
/// stopped afterwards. The first panic message goes to `panicked`.
struct PanicGuard<M> {
    inner: Option<M>,
    dead: Cell<bool>,
    panicked: Rc<RefCell<Option<String>>>,
}

impl<M: Machine> PanicGuard<M> {
    fn open(
        panicked: Rc<RefCell<Option<String>>>,
        now: Time,
        out: &mut Vec<Action>,
        open: &mut impl FnMut(Time, &mut Vec<Action>) -> M,
    ) -> Self {
        let len = out.len();
        let mut guard = PanicGuard {
            inner: None,
            dead: Cell::new(false),
            panicked,
        };
        match catch(|| open(now, out)) {
            Ok(m) => guard.inner = Some(m),
            Err(msg) => guard.die(msg, len, out),
        }
        guard
    }

    /// Records the panic, drops what the machine emitted in the call that
    /// panicked, and emits `Fatal`.
    fn die(&self, msg: String, len: usize, out: &mut Vec<Action>) {
        out.truncate(len);
        out.push(Action::Fatal {
            reason: format!("{PANIC}: {msg}"),
        });
        self.record(msg);
    }

    fn record(&self, msg: String) {
        self.dead.set(true);
        let mut p = self.panicked.borrow_mut();
        if p.is_none() {
            *p = Some(msg);
        }
    }

    fn live(&mut self) -> Option<&mut M> {
        if self.dead.get() {
            None
        } else {
            self.inner.as_mut()
        }
    }
}

impl<M: Machine> Machine for PanicGuard<M> {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        let len = out.len();
        let Some(m) = self.live() else {
            return;
        };
        if let Err(msg) = catch(|| m.handle(now, ev, out)) {
            self.die(msg, len, out);
        }
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        let len = out.len();
        let Some(m) = self.live() else {
            return;
        };
        if let Err(msg) = catch(|| m.tick(now, out)) {
            self.die(msg, len, out);
        }
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        let Some(m) = self.inner.as_ref().filter(|_| !self.dead.get()) else {
            return Ok(());
        };
        match catch(|| m.check_invariants(disk)) {
            Ok(result) => result,
            Err(msg) => {
                let reason = format!("{PANIC}: {msg}");
                self.record(msg);
                Err(reason)
            }
        }
    }

    fn clean_view(&self) -> CleanView {
        self.inner
            .as_ref()
            .filter(|_| !self.dead.get())
            .map_or_else(CleanView::default, Machine::clean_view)
    }

    fn check_key_locks(&self) -> Result<(), String> {
        self.inner
            .as_ref()
            .filter(|_| !self.dead.get())
            .map_or(Ok(()), |m| m.check_key_locks())
    }

    fn skew_rec_live(&mut self, draw: u64) -> bool {
        self.live().is_some_and(|m| m.skew_rec_live(draw))
    }

    fn mirrors_superblock(&self) -> bool {
        self.inner.as_ref().is_some_and(M::mirrors_superblock)
    }

    fn phase(&self) -> Phase {
        let Some(m) = self.inner.as_ref().filter(|_| !self.dead.get()) else {
            return Phase::Stopped;
        };
        match catch(|| m.phase()) {
            Ok(phase) => phase,
            Err(msg) => {
                self.record(msg);
                Phase::Stopped
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use emberkv_core::api::{Op, Response};
    use emberkv_core::types::Class;

    use super::*;
    use crate::runner::check_pair;
    use crate::scenario::Chance;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn toy() -> Scenario {
        scenario("toy").expect("toy exists")
    }

    /// The scenario the command line takes when it names none.
    fn default_scenario() -> Scenario {
        scenario(DEFAULT_SCENARIO).expect("the default scenario exists")
    }

    fn failure(seed: u64, inv: &'static str) -> Failure {
        Failure {
            seed,
            scenario: "toy".to_string(),
            step: 7,
            violation: Violation {
                inv,
                detail: format!("seed {seed}"),
            },
            trace: vec!["a".to_string(), "b".to_string()],
        }
    }

    // Acceptance 5: the forms of the command line.
    #[test]
    fn parses_the_three_forms() {
        assert_eq!(
            parse_args(&args("--seed 5")),
            Ok(Command::Seed {
                scenario: default_scenario(),
                seed: 5
            })
        );
        let mut short = scenario("toy-WrongKey").expect("exists");
        short.steps = 40;
        assert_eq!(
            parse_args(&args("--steps 40 --scenario toy-WrongKey --seed 9")),
            Ok(Command::Seed {
                scenario: short,
                seed: 9
            })
        );
        assert_eq!(
            parse_args(&args("--seeds 3..10")),
            Ok(Command::Seeds {
                scenario: default_scenario(),
                first: 3,
                end: 10,
                jobs: 1
            })
        );
        assert_eq!(
            parse_args(&args("--jobs 4 --seeds 0..0 --scenario toy-StaleRead")),
            Ok(Command::Seeds {
                scenario: scenario("toy-StaleRead").expect("exists"),
                first: 0,
                end: 0,
                jobs: 4
            })
        );
        assert_eq!(parse_args(&args("--regressions")), Ok(Command::Regressions));
        assert_eq!(
            parse_args(&args("--worker toy 2 100 4 50")),
            Ok(Command::Worker {
                scenario: toy(),
                first: 2,
                end: 100,
                stride: 4,
                check_end: 50
            })
        );
    }

    // Acceptance 5: bad arguments and unknown scenarios are refused.
    #[test]
    fn refuses_bad_arguments() {
        for bad in [
            "",
            "--seed",
            "--seed x",
            "--seed -1",
            "--seed +1",
            "--seed 1.5",
            "--seed 18446744073709551616",
            "--seed 1 --seed 2",
            "--seed 1 --seeds 0..2",
            "--seed 1 --jobs 2",
            "--seed 1 --steps 0",
            "--seed 1 --steps 4294967296",
            "--seed 1 --scenario",
            "--seed 1 --scenario khong-co",
            "--seed 1 --scenario TOY",
            "--seed 1 extra",
            "--seeds 5",
            "--seeds 5..",
            "--seeds ..5",
            "--seeds 5..3",
            "--seeds 0..10 --jobs 0",
            "--seeds 0..10 --jobs x",
            "--seeds 0..10 --steps 5",
            "--seeds 0..10 --scenario khong-co",
            "--seeds 0..10 --scenario toy --scenario toy",
            "--regressions --seed 1",
            "--regressions --scenario toy",
            "--regressions --regressions",
            "--regression",
            "--help",
            "--worker toy 0 10 0 5",
            "--worker toy 5 3 1 5",
            "--worker khong-co 0 10 1 5",
            "--worker toy 0 10 1",
        ] {
            assert!(parse_args(&args(bad)).is_err(), "accepted `{bad}`");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                run_with(&args(bad), &mut out, &mut err),
                EXIT_USAGE,
                "{bad}"
            );
            assert!(out.is_empty(), "{bad}");
            let err = String::from_utf8(err).expect("utf-8");
            assert!(err.contains(USAGE), "`{bad}` printed {err}");
        }
    }

    // Acceptance 3: the report is one FAIL line with seed, scenario, step and
    // invariant, then one line per event, each shorter than 300 characters.
    #[test]
    fn report_format() {
        let mut f = failure(12, "INV-3");
        f.violation.detail = "GET k\nreturned v".to_string();
        f.trace = vec!["step=1 t=0 x".to_string(), "é".repeat(400), "y".repeat(300)];
        let lines = report_lines(&f);
        assert_eq!(
            lines[0],
            "FAIL seed=12 scenario=toy step=7 inv=INV-3 GET k\\nreturned v"
        );
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[1], "step=1 t=0 x");
        assert_eq!(lines[2].chars().count(), 299);
        assert!(lines[2].ends_with(CUT_MARK));
        assert_eq!(lines[3].chars().count(), 299);
        assert!(lines[3].ends_with(CUT_MARK));
        assert_eq!(trace_line(&"y".repeat(299)), "y".repeat(299));
        assert_eq!(trace_line("a\nb"), "a\\nb");
        f.violation.detail = String::new();
        assert_eq!(
            report_lines(&f)[0],
            "FAIL seed=12 scenario=toy step=7 inv=INV-3"
        );
    }

    #[test]
    fn progress_line_format() {
        assert_eq!(
            progress_line(1000, 2000, 5.0, 4),
            "progress 1000/2000 seeds, 0.020 s/seed"
        );
        assert_eq!(
            progress_line(0, 10, 1.0, 1),
            "progress 0/10 seeds, 0.000 s/seed"
        );
    }

    // --seeds runs the first 1000 seeds of its range twice, the rest once, and
    // prints a progress line every 1000 seeds.
    #[test]
    fn in_process_doubles_the_first_seeds_and_prints_progress() {
        let first = 5;
        let end = first + 2003;
        let mut calls = Vec::new();
        let mut out = Vec::new();
        let got = run_in_process(first, end, check_end(first, end), 1, &mut out, |s, d| {
            calls.push((s, d));
            Ok(RunCounts {
                durable_puts_ok: 2,
                durable_puts_ok_after_reopen: 1,
                ..RunCounts::default()
            })
        })
        .expect("io");
        assert_eq!(
            got,
            Ok(RunCounts {
                durable_puts_ok: 2 * 2003,
                durable_puts_ok_after_reopen: 2003,
                ..RunCounts::default()
            })
        );
        let expect: Vec<(u64, bool)> = (first..end).map(|s| (s, s < first + 1000)).collect();
        assert_eq!(calls, expect);
        let text = String::from_utf8(out).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].starts_with("progress 1000/2003 seeds, "));
        assert!(lines[1].starts_with("progress 2000/2003 seeds, "));
        assert!(lines[1].ends_with(" s/seed"));
        // A short range is checked whole.
        assert_eq!(check_end(10, 20), 20);
        assert_eq!(check_end(u64::MAX - 1, u64::MAX), u64::MAX);
    }

    // The in-process loop stops at the first (smallest) failing seed.
    #[test]
    fn in_process_stops_at_first_failure() {
        let mut ran = Vec::new();
        let mut out = Vec::new();
        let got = run_in_process(0, 50, 50, 1, &mut out, |s, _| {
            ran.push(s);
            if s == 17 || s == 30 {
                Err(failure(s, "INV-1"))
            } else {
                Ok(RunCounts::default())
            }
        })
        .expect("io");
        assert_eq!(got.err().map(|f| f.seed), Some(17));
        assert_eq!(ran, (0..=17).collect::<Vec<_>>());
    }

    // A worker reports every seed of its share in order and stops at its
    // first failure.
    #[test]
    fn worker_protocol() {
        let mut out = Vec::new();
        let mut doubled = Vec::new();
        let code = run_worker(3, 20, 4, 8, &mut out, |s, d| {
            doubled.push((s, d));
            if s == 15 {
                Err(failure(s, "INV-2"))
            } else {
                Ok(RunCounts {
                    durable_puts_ok: s * 10,
                    durable_puts_ok_after_reopen: s,
                    ..RunCounts::default()
                })
            }
        })
        .expect("io");
        assert_eq!(code, EXIT_FAIL);
        assert_eq!(
            doubled,
            vec![(3, true), (7, true), (11, false), (15, false)]
        );
        let text = String::from_utf8(out).expect("utf-8");
        let report = report_lines(&failure(15, "INV-2"));
        let mut expect = vec![
            "ok 3 30 3".to_string(),
            "ok 7 70 7".to_string(),
            "ok 11 110 11".to_string(),
            format!("fail 15 {}", report.len()),
        ];
        expect.extend(report.clone());
        assert_eq!(text.lines().collect::<Vec<_>>(), expect);

        // The parent reads it back.
        let (tx, rx) = mpsc::channel();
        read_worker(text.as_bytes(), 2, tx);
        let msgs: Vec<(usize, Msg)> = rx.iter().collect();
        let c = |s: u64| RunCounts {
            durable_puts_ok: s * 10,
            durable_puts_ok_after_reopen: s,
            ..RunCounts::default()
        };
        assert_eq!(
            msgs,
            vec![
                (2, Msg::Ok(3, c(3))),
                (2, Msg::Ok(7, c(7))),
                (2, Msg::Ok(11, c(11))),
                (2, Msg::Fail(15, report)),
                (2, Msg::Eof),
            ]
        );

        let mut out = Vec::new();
        let code = run_worker(0, 3, 1, 0, &mut out, |s, _| {
            Ok(RunCounts {
                durable_puts_ok: s,
                durable_puts_ok_after_reopen: 0,
                ..RunCounts::default()
            })
        })
        .expect("io");
        assert_eq!(code, EXIT_PASS);
        assert_eq!(
            String::from_utf8(out).expect("utf-8"),
            "ok 0 0 0\nok 1 1 0\nok 2 2 0\n"
        );
    }

    #[test]
    fn worker_lines() {
        assert_eq!(
            parse_worker_line("ok 12 34 5"),
            Some(WorkerLine::Ok(
                12,
                RunCounts {
                    durable_puts_ok: 34,
                    durable_puts_ok_after_reopen: 5,
                    ..RunCounts::default()
                }
            ))
        );
        assert_eq!(
            parse_worker_line("fail 12 51"),
            Some(WorkerLine::Fail(12, 51))
        );
        for bad in [
            "",
            "ok",
            "ok 12",
            "ok 12 34",
            "ok x 1 2",
            "ok 1 2 x",
            "ok 1 2 3 4",
            "fail 1",
            "fail 1 2 3",
            "PASS 3",
        ] {
            assert_eq!(parse_worker_line(bad), None, "{bad}");
        }
        // A cut report is garbled.
        let (tx, rx) = mpsc::channel();
        read_worker("fail 4 3\nFAIL x\n".as_bytes(), 0, tx);
        let msgs: Vec<(usize, Msg)> = rx.iter().collect();
        assert_eq!(
            msgs,
            vec![(0, Msg::Garbled("fail 4 3".to_string())), (0, Msg::Eof)]
        );
    }

    // --regressions reports the smallest failing seed, the first one listed on a tie.
    #[test]
    fn list_reports_smallest_failing_seed() {
        let sc = toy();
        let other = scenario("toy-StaleRead").expect("exists");
        let runs = vec![
            (sc.clone(), 9),
            (sc.clone(), 4),
            (other.clone(), 2),
            (sc.clone(), 2),
            (sc.clone(), 1),
        ];
        let mut ran = Vec::new();
        let got = run_list(&runs, |s, seed| {
            ran.push(seed);
            if seed == 1 {
                return Ok(RunCounts::default());
            }
            Err(Failure {
                scenario: s.name.to_string(),
                ..failure(seed, "INV-5")
            })
        });
        assert_eq!(ran, vec![9, 4, 2, 2, 1]);
        let got = got.expect_err("fails");
        assert_eq!((got.seed, got.scenario.as_str()), (2, "toy-StaleRead"));
        assert_eq!(
            run_list(&runs, |_, seed| Ok(RunCounts {
                durable_puts_ok: seed,
                durable_puts_ok_after_reopen: 1,
                ..RunCounts::default()
            })),
            Ok(RunCounts {
                durable_puts_ok: 18,
                durable_puts_ok_after_reopen: 5,
                ..RunCounts::default()
            })
        );
    }

    // A panic is caught, quietly, with its message and location.
    #[test]
    fn catch_keeps_message_and_location() {
        assert_eq!(catch(|| 5), Ok(5));
        let msg = catch(|| -> u32 { panic!("boom {}", 7) }).expect_err("panics");
        assert!(msg.contains("boom 7"), "{msg}");
        assert!(msg.contains("cli.rs:"), "{msg}");
        // Nested catches.
        let outer = catch(|| {
            let inner = catch(|| -> u32 { panic!("inner") });
            assert!(inner.expect_err("panics").contains("inner"));
            panic!("outer")
        });
        assert!(outer.expect_err("panics").contains("outer"));
        assert_eq!(CATCHING.with(Cell::get), 0);
    }

    // A panic outside the machine (or one that does not recur) still fails
    // the seed with PANIC.
    #[test]
    fn panic_without_location_is_panic() {
        let sc = toy();
        let got = run_guarded(
            &sc,
            33,
            || -> Result<(), Failure> { panic!("lost") },
            |_| None,
        )
        .expect_err("fails");
        assert_eq!(got.violation.inv, PANIC);
        assert_eq!((got.seed, got.scenario.as_str(), got.step), (33, "toy", 0));
        assert!(got.violation.detail.contains("lost"), "{got:?}");
        assert!(got.trace.is_empty());
        // A panic while locating is caught too.
        let got = run_guarded(
            &sc,
            3,
            || -> Result<(), Failure> { panic!("a") },
            |_| panic!("b"),
        )
        .expect_err("fails");
        assert_eq!(got.violation.inv, PANIC);
        assert!(got.violation.detail.contains('a'), "{got:?}");
        // No panic: the result goes through.
        assert_eq!(run_guarded(&sc, 3, || Ok(()), |_| None), Ok(()));
        let f = failure(3, "INV-4");
        assert_eq!(
            run_guarded(&sc, 3, || Err::<(), _>(f.clone()), |_| None),
            Err(f)
        );
    }

    /// Replies `Stats` to every request; panics on request number `panic_at`.
    struct Panicky {
        seen: u32,
        panic_at: u32,
        in_check: bool,
    }

    impl Machine for Panicky {
        fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
            if let Event::Request { conn, req_id, .. } = ev {
                self.seen += 1;
                out.push(Action::Reply {
                    conn,
                    req_id,
                    resp: Response::Stats(String::new()),
                });
                if self.seen == self.panic_at && !self.in_check {
                    panic!("request {} broke the machine", self.seen);
                }
            }
        }
        fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            if self.in_check && self.seen >= self.panic_at {
                panic!("check after {}", self.seen);
            }
            Ok(())
        }
        fn phase(&self) -> Phase {
            Phase::Ready
        }
    }

    /// Only STATS requests, no closing, no crash: a machine replying `Stats`
    /// to everything is correct.
    fn stats_sc() -> Scenario {
        Scenario {
            name: "unit",
            steps: 300,
            get_pct: 0,
            put_pct: 0,
            delete_pct: 0,
            close_conn: Chance::NEVER,
            crash: Chance::NEVER,
            clock_jump: Chance::NEVER,
            ..toy()
        }
    }

    fn panicky(panic_at: u32, in_check: bool) -> impl FnMut(Time, &mut Vec<Action>) -> Panicky {
        move |_now, _out| Panicky {
            seen: 0,
            panic_at,
            in_check,
        }
    }

    // The guard finds the step and the last events of a panic in `handle`;
    // a later panic gives a later step; the run is the same as without the guard
    // up to the panic.
    #[test]
    fn guard_locates_a_panic_in_handle() {
        let sc = stats_sc();
        // Without a panic the guarded run passes and nothing is located.
        assert_eq!(locate_with(&sc, 4, panicky(u32::MAX, false)), None);
        let mut plain = Runner::new(&sc, 4, panicky(u32::MAX, false));
        assert!(plain.run().is_ok());

        let early = locate_with(&sc, 4, panicky(10, false)).expect("located");
        assert_eq!(early.violation.inv, PANIC);
        assert!(
            early
                .violation
                .detail
                .contains("request 10 broke the machine"),
            "{early:?}"
        );
        assert!(early.violation.detail.contains("cli.rs:"), "{early:?}");
        assert_eq!((early.seed, early.scenario.as_str()), (4, "unit"));
        assert!(early.step > 0, "{early:?}");
        assert!(!early.trace.is_empty() && early.trace.len() <= 50);
        let late = locate_with(&sc, 4, panicky(100, false)).expect("located");
        assert!(late.step > early.step, "{early:?} {late:?}");
        assert!(late.trace.len() > early.trace.len() || late.trace.len() == 50);
        // Same seed, same panic: same failure.
        assert_eq!(locate_with(&sc, 4, panicky(10, false)), Some(early));
    }

    // A panic in check_invariants is located as well.
    #[test]
    fn guard_locates_a_panic_in_check() {
        let sc = stats_sc();
        let f = locate_with(&sc, 2, panicky(30, true)).expect("located");
        assert_eq!(f.violation.inv, PANIC);
        assert!(f.violation.detail.contains("check after"), "{f:?}");
        assert!(f.step > 0);
    }

    // A panic while opening fails at step 0 with PANIC.
    #[test]
    fn guard_locates_a_panic_while_opening() {
        let sc = stats_sc();
        let f = locate_with(&sc, 1, |_now, _out| -> Panicky { panic!("cannot open") })
            .expect("located");
        assert_eq!(f.violation.inv, PANIC);
        assert!(f.violation.detail.contains("cannot open"), "{f:?}");
        assert_eq!(f.step, 0);
    }

    // T-3.5: a panic of the real shard while it opens again after a crash of the default
    // scenario (`durable-basic`, then `cold-read` from T-4.4, `cache-ssd` from T-5.5) is
    // found, and fails at the step of that opening, not at 0.
    #[test]
    fn guard_locates_a_panic_when_reopening_after_a_crash() {
        let sc = Scenario {
            steps: 3_000,
            ..default_scenario()
        };
        let cfg = sc.shard_config().expect("the real shard");
        let mut opens = 0u32;
        let f = locate_with(&sc, 3, move |now, out| {
            opens += 1;
            assert!(opens < 2, "planted panic at the first reopening");
            Shard::open(cfg.clone(), now, out)
        })
        .expect("located");
        assert_eq!(f.violation.inv, PANIC);
        assert!(f.violation.detail.contains("planted panic"), "{f:?}");
        assert!(f.step > 0, "{f:?}");
    }

    // The guard drops what a panicking call emitted and stays stopped.
    #[test]
    fn guard_drops_actions_of_the_panicking_call() {
        let record = Rc::new(RefCell::new(None));
        let now = Time {
            mono_ns: 0,
            wall_s: 0,
        };
        let mut out = vec![Action::Stopped];
        let mut g = PanicGuard::open(record.clone(), now, &mut out, &mut panicky(1, false));
        assert!(matches!(out.as_slice(), [Action::Stopped]));
        assert_eq!(g.phase(), Phase::Ready);
        let req = Event::Request {
            conn: 1,
            req_id: 1,
            op: Op::Stats,
        };
        g.handle(now, req.clone(), &mut out);
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[1], Action::Fatal { reason } if reason.starts_with("PANIC: ")));
        assert!(record
            .borrow()
            .as_deref()
            .is_some_and(|m| m.contains("request 1")));
        assert_eq!(g.phase(), Phase::Stopped);
        g.handle(now, req, &mut out);
        g.tick(now, &mut out);
        assert_eq!(out.len(), 2);
    }

    // The toy scenarios run the toy store, as run_seed does: locating a seed
    // that does not panic finds nothing.
    #[test]
    fn locate_panic_runs_the_toy_store() {
        let sc = Scenario {
            steps: 200,
            ..toy()
        };
        assert_eq!(locate_panic(&sc, 0, String::new()), None);
        let other = Scenario {
            name: "khong-co",
            ..toy()
        };
        assert_eq!(locate_panic(&other, 0, String::new()), None);
    }

    // A scenario of the real shard is located with the real shard: a seed that
    // does not panic finds nothing, whatever the scenario's name.
    #[test]
    fn locate_panic_runs_the_shard_of_a_shard_scenario() {
        let sc = Scenario {
            steps: 300,
            ..default_scenario()
        };
        assert!(sc.shard_config().is_some());
        assert_eq!(locate_panic(&sc, 0, String::new()), None);
    }

    // --seed and --regressions through run_with.
    #[test]
    fn run_with_seed_passes_and_fails() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_with(
            &args("--seed 3 --steps 300 --scenario ckpt"),
            &mut out,
            &mut err,
        );
        assert_eq!(code, EXIT_PASS);
        let text = String::from_utf8(out).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].starts_with("durable puts ok: "), "{text}");
        assert!(lines[0].contains(", after a reopen: "), "{text}");
        assert_eq!(lines[1], "PASS 1");
        assert!(err.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_with(&args("--regressions"), &mut out, &mut err);
        assert_eq!(code, EXIT_PASS);
        let n = regressions::load(&regressions::default_path())
            .expect("parses")
            .len();
        let text = String::from_utf8(out).expect("utf-8");
        // A regression seed of a scenario with a sweep adds the `sweep:` line
        // first, so only the last two lines are fixed.
        let lines: Vec<&str> = text.lines().rev().collect();
        assert!(lines.len() >= 2, "{text}");
        assert!(lines[1].starts_with("durable puts ok: "), "{text}");
        assert_eq!(lines[0], format!("PASS {n}"));
    }

    /// Wraps a real `Shard` and optionally answers `ERR_FULL` to every durable PUT.
    struct ErrFullDurable {
        inner: Shard,
        refuse: bool,
    }

    impl Machine for ErrFullDurable {
        fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
            if self.refuse && self.inner.phase() == Phase::Ready {
                if let Event::Request {
                    conn,
                    req_id,
                    op:
                        Op::Put {
                            class: Class::Durable,
                            ..
                        },
                } = &ev
                {
                    out.push(Action::Reply {
                        conn: *conn,
                        req_id: *req_id,
                        resp: Response::ErrFull,
                    });
                    return;
                }
            }
            self.inner.handle(now, ev, out);
        }

        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            self.inner.tick(now, out);
        }

        fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
            self.inner.check_invariants(disk)
        }

        fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
            self.inner.check_quick(disk)
        }

        fn phase(&self) -> Phase {
            self.inner.phase()
        }
    }

    /// Short version of the default scenario that still sends durable PUTs and reopens
    /// the machine, so 100 seeds run quickly with the real shard.
    fn short_durable_sc() -> Scenario {
        let mut sc = scenario("ckpt").expect("exists");
        sc.steps = 600;
        sc.check_every = 64;
        // Few keys: after a crash every key is read once before the commands go on.
        sc.keys_min = 100;
        sc.keys_per_class = 200;
        sc.hot = None;
        sc.bad_cmd = Chance::NEVER;
        if let Some(d) = sc.durable.as_mut() {
            d.crashes_min = 1;
            d.crashes_max = 1;
            d.straddle = Chance::NEVER;
            d.double = Chance::NEVER;
            d.small_ssd_pct = 0;
        }
        assert!(sc.checks_durable_puts());
        sc
    }

    /// Runs `first..end` with `ErrFullDurable` wrapping the real `Shard`:
    /// `refuse_from_open` is the opening number (0 = from start, 1 = after
    /// first reopen, `u32::MAX` = never) from which durable PUTs get `ERR_FULL`.
    fn run_shard_err_full(
        sc: &Scenario,
        first: u64,
        end: u64,
        refuse_from_open: u32,
    ) -> (i32, String) {
        let cfg = sc.shard_config().expect("real shard");
        let mut out = Vec::new();
        let code = run_seeds_in_process(sc, first, end, &mut out, |seed, double| {
            let make = || {
                let cfg = cfg.clone();
                let mut opens = 0u32;
                Runner::new(sc, seed, move |now, out| {
                    let refuse = opens >= refuse_from_open;
                    opens += 1;
                    ErrFullDurable {
                        inner: Shard::open(cfg.clone(), now, out),
                        refuse,
                    }
                })
            };
            if double {
                check_pair(make(), make())
            } else {
                let mut r = make();
                r.run().map(|_| r.counts())
            }
        })
        .expect("io");
        (code, String::from_utf8(out).expect("utf-8"))
    }

    // Finding 4 of review-T-3.5: a shard that answers ERR_FULL to every durable
    // PUT passes every individual seed, yet fails a 100-seed run.
    #[test]
    fn err_full_on_every_durable_put_fails_100_seed_run() {
        let sc = short_durable_sc();
        let (code, text) = run_shard_err_full(&sc, 0, MIN_DURABLE_CHECK_SEEDS, 0);
        assert_eq!(code, EXIT_FAIL, "{text}");
        assert!(text.contains("FAIL "), "{text}");
        assert!(
            text.contains("durable puts ok: 0, after a reopen: 0"),
            "{text}"
        );
        assert!(!text.contains("PASS"), "{text}");
    }

    // Answering ERR_FULL to durable PUTs only after the first reopen fails too.
    #[test]
    fn err_full_after_first_reopen_fails_100_seed_run() {
        let sc = short_durable_sc();
        let (code, text) = run_shard_err_full(&sc, 0, MIN_DURABLE_CHECK_SEEDS, 1);
        assert_eq!(code, EXIT_FAIL, "{text}");
        assert!(text.contains("FAIL "), "{text}");
        assert!(text.contains(", after a reopen: 0"), "{text}");
        assert!(!text.contains("durable puts ok: 0,"), "{text}");
        assert!(!text.contains("PASS"), "{text}");
    }

    // The real core passes a 100-seed durable run with both counts non-zero.
    #[test]
    fn real_shard_passes_100_seed_durable_run() {
        let sc = short_durable_sc();
        let (code, text) = run_shard_err_full(&sc, 0, MIN_DURABLE_CHECK_SEEDS, u32::MAX);
        assert_eq!(code, EXIT_PASS, "{text}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let (total, after) = parse_counts_line(lines[0]).expect("counts line");
        assert!(total > 0 && after > 0 && total >= after, "{text}");
        assert_eq!(lines[1], format!("PASS {MIN_DURABLE_CHECK_SEEDS}"));
    }

    // Fewer than 100 seeds, non-durable scenarios, and seed failures are handled
    // according to docs/sim.md section 7.
    #[test]
    fn short_runs_non_durable_scenarios_and_seed_failures() {
        let sc = short_durable_sc();
        // Fewer than 100 seeds: zero counts do not fail.
        let (code, text) = run_shard_err_full(&sc, 0, 5, 0);
        assert_eq!(code, EXIT_PASS, "{text}");
        assert_eq!(text, "durable puts ok: 0, after a reopen: 0\nPASS 5\n");

        // Boundary 99 vs 100 seeds via finish_seeds.
        let mut out = Vec::new();
        let code = finish_seeds(&mut out, &sc, 99, Ok(RunCounts::default())).expect("io");
        assert_eq!(code, EXIT_PASS);
        assert_eq!(
            String::from_utf8(out).expect("utf-8"),
            "durable puts ok: 0, after a reopen: 0\nPASS 99\n"
        );

        // Scenario without durable commands: 100 seeds with 0 counts passes.
        let cache = scenario("cache-ram").expect("exists");
        let mut out = Vec::new();
        let code = finish_seeds(&mut out, &cache, 100, Ok(RunCounts::default())).expect("io");
        assert_eq!(code, EXIT_PASS);
        assert_eq!(
            String::from_utf8(out).expect("utf-8"),
            "durable puts ok: 0, after a reopen: 0\nPASS 100\n"
        );

        // A failure found in a seed is still reported first.
        let mut out = Vec::new();
        let code = run_seeds_in_process(&sc, 0, 100, &mut out, |seed, _| {
            if seed == 5 {
                Err(failure(5, "INV-1"))
            } else {
                Ok(RunCounts::default())
            }
        })
        .expect("io");
        assert_eq!(code, EXIT_FAIL);
        let text = String::from_utf8(out).expect("utf-8");
        assert!(text.starts_with("FAIL seed=5 "), "{text}");
        assert!(!text.contains("durable puts ok:"), "{text}");
    }

    fn parse_counts_line(line: &str) -> Option<(u64, u64)> {
        let rest = line.strip_prefix("durable puts ok: ")?;
        let (a, b) = rest.split_once(", after a reopen: ")?;
        Some((a.parse().ok()?, b.parse().ok()?))
    }
}

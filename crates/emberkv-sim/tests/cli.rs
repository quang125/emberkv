//! The `emberkv-sim` program (T-1.10, `docs/sim.md` section 7), run as a
//! process. The full-size acceptance commands (2000 seeds, `scripts/sim.sh`)
//! are run by hand in release mode; these tests run the same paths on short
//! ranges.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use emberkv_sim::cli::{regressions, TRACE_LINE_MAX, USAGE};
use emberkv_sim::runner::{run_seed, TRACE_LEN};
use emberkv_sim::scenario::scenario;

const BIN: &str = env!("CARGO_BIN_EXE_emberkv-sim");

/// Bug scenarios and the invariant each must be caught on (T-1.9 table).
const BUGS: [(&str, &str); 5] = [
    ("toy-StaleRead", "INV-3"),
    ("toy-WrongKey", "INV-2"),
    ("toy-AckBeforeSync", "INV-1"),
    ("toy-IgnoreTtl", "INV-5"),
    ("toy-NonDeterministic", "INV-13"),
];

fn sim(args: &str) -> Output {
    Command::new(BIN)
        .args(args.split_whitespace())
        .output()
        .expect("emberkv-sim runs")
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).expect("utf-8")
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).expect("utf-8")
}

fn last_line(o: &Output) -> String {
    stdout(o).lines().last().unwrap_or_default().to_string()
}

fn first_line(o: &Output) -> String {
    stdout(o).lines().next().unwrap_or_default().to_string()
}

/// Parses `durable puts ok: <a>, after a reopen: <b>` from the line before `PASS <n>`.
fn parse_pass_summary(o: &Output, expected_seeds: usize) -> (u64, u64) {
    let text = stdout(o);
    let mut lines: Vec<&str> = text.lines().collect();
    // A scenario with a cleaner, as the default one, reports it first.
    if lines.first().is_some_and(|l| l.starts_with("sweep: ")) {
        lines.remove(0);
    }
    assert_eq!(lines.len(), 2, "{text}");
    let rest = lines[0]
        .strip_prefix("durable puts ok: ")
        .unwrap_or_else(|| panic!("missing counts line: {text}"));
    let (a, b) = rest
        .split_once(", after a reopen: ")
        .unwrap_or_else(|| panic!("bad counts line: {text}"));
    let a = a.parse::<u64>().expect("durable puts ok count");
    let b = b.parse::<u64>().expect("after reopen count");
    assert_eq!(lines[1], format!("PASS {expected_seeds}"), "{text}");
    (a, b)
}

/// The `inv=` field of a FAIL line.
fn inv_of(fail: &str) -> &str {
    fail.split(' ')
        .find_map(|f| f.strip_prefix("inv="))
        .unwrap_or_default()
}

fn field<'a>(fail: &'a str, name: &str) -> &'a str {
    fail.split(' ')
        .find_map(|f| f.strip_prefix(name).and_then(|v| v.strip_prefix('=')))
        .unwrap_or_default()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

// Acceptance 1 (short range): every seed passes, the summary prints the durable
// PUT counts then `PASS <seeds>`, exit code 0. Without --scenario the default one runs.
#[test]
fn seeds_pass() {
    let o = sim("--seeds 0..6 --scenario toy");
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let (a, b) = parse_pass_summary(&o, 6);
    assert!(a > 0 && b > 0 && a >= b, "{a} {b}");
    let o = sim("--seeds 10..13");
    assert_eq!(o.status.code(), Some(0));
    let (a, b) = parse_pass_summary(&o, 3);
    assert!(a > 0 && b > 0 && a >= b, "{a} {b}");
    let o = sim("--seeds 4..4");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(
        stdout(&o),
        "durable puts ok: 0, after a reopen: 0\nPASS 0\n"
    );
}

// Acceptance 2: each planted bug fails `--seeds 0..200` with exit code 1 and
// its invariant on the FAIL line.
#[test]
fn bug_scenarios_fail_with_their_invariant() {
    for (name, inv) in BUGS {
        let o = sim(&format!("--seeds 0..200 --scenario {name} --jobs 4"));
        assert_eq!(o.status.code(), Some(1), "{name}: {}", stdout(&o));
        let fail = first_line(&o);
        assert!(fail.starts_with("FAIL seed="), "{name}: {fail}");
        assert_eq!(inv_of(&fail), inv, "{name}: {fail}");
        assert_eq!(field(&fail, "scenario"), name);
        assert!(!stdout(&o).contains("PASS"), "{name}");
    }
}

// Acceptance 3: the FAIL line names seed, scenario, step and invariant; the
// last events follow, at most 50, each line shorter than 300 characters.
// `--seed <seed> --scenario <scenario>` prints the same report again
// (except toy-NonDeterministic).
#[test]
fn fail_report_replays_with_seed() {
    for (name, inv) in BUGS {
        let o = sim(&format!("--seeds 0..200 --scenario {name}"));
        assert_eq!(o.status.code(), Some(1), "{name}");
        let out = stdout(&o);
        let lines: Vec<&str> = out.lines().collect();
        let fail = lines[0];
        let seed = field(fail, "seed");
        assert!(seed.parse::<u64>().is_ok(), "{fail}");
        assert!(field(fail, "step").parse::<u64>().is_ok(), "{fail}");
        assert_eq!(field(fail, "scenario"), name);
        assert_eq!(inv_of(fail), inv);
        let trace = &lines[1..];
        assert!(!trace.is_empty() && trace.len() <= TRACE_LEN, "{name}");
        for t in trace {
            assert!(t.chars().count() < TRACE_LINE_MAX, "{name}: {t}");
            assert!(t.starts_with("step="), "{name}: {t}");
        }
        if name == "toy-NonDeterministic" {
            // --seed runs the seed twice, so the replay still fails with INV-13,
            // though not on the same step.
            let again = sim(&format!("--seed {seed} --scenario {name}"));
            assert_eq!(again.status.code(), Some(1), "{name}");
            assert_eq!(inv_of(&first_line(&again)), inv, "{name}");
            continue;
        }
        let again = sim(&format!("--seed {seed} --scenario {name}"));
        assert_eq!(again.status.code(), Some(1), "{name}");
        assert_eq!(first_line(&again), fail, "{name}");
        assert_eq!(stdout(&again), out, "{name}");
    }
}

// Acceptance 3: --steps shortens a --seed run, and a seed that fails late
// passes when cut before its failing step.
#[test]
fn steps_cuts_a_seed() {
    let first = first_line(&sim("--seeds 0..200 --scenario toy-AckBeforeSync"));
    let run = format!(
        "--seed {} --scenario toy-AckBeforeSync",
        field(&first, "seed")
    );
    let o = sim(&run);
    assert_eq!(o.status.code(), Some(1));
    let step: u32 = field(&first_line(&o), "step").parse().expect("step");
    assert!(step > 20, "{step}");
    let cut = sim(&format!("{run} --steps 10"));
    assert_eq!(cut.status.code(), Some(0), "{}", stdout(&cut));
    parse_pass_summary(&cut, 1);
}

// Acceptance 4: --jobs does not change the result: same output, same exit
// code, and the smallest failing seed of the range even when a later seed of
// another worker fails first.
#[test]
fn jobs_do_not_change_the_result() {
    let one = sim("--seeds 0..9 --scenario toy");
    let four = sim("--seeds 0..9 --scenario toy --jobs 4");
    assert_eq!(one.status.code(), Some(0));
    assert_eq!(four.status.code(), Some(0));
    assert_eq!(stdout(&one), stdout(&four));
    assert_eq!(last_line(&four), "PASS 9");

    // The first failing step of each seed; `None` when it passes.
    let sc = scenario("toy-AckBeforeSync").expect("scenario exists");
    let steps: Vec<Option<u64>> = (0..60)
        .map(|seed| run_seed(&sc, seed).err().map(|f| f.step))
        .collect();
    // A seed that fails late in its run, after both next seeds, which other
    // workers run, have failed; and one seed that passes before it, if any.
    let late = (1..58)
        .find(|&s| {
            steps[s].is_some_and(|at| {
                [s + 1, s + 2]
                    .iter()
                    .all(|&n| steps[n].is_some_and(|other| other * 2 < at))
            })
        })
        .expect("a seed that fails later than the next two");
    let from = late - usize::from(steps[late - 1].is_none());
    let stale = scenario("toy-StaleRead").expect("scenario exists");
    let first_stale = (0..200)
        .find(|&seed| run_seed(&stale, seed).is_err())
        .expect("a failing seed");

    for (args, smallest) in [
        (
            "--seeds 0..200 --scenario toy-StaleRead".to_string(),
            first_stale.to_string(),
        ),
        (
            format!("--seeds {from}..60 --scenario toy-AckBeforeSync"),
            late.to_string(),
        ),
    ] {
        let one = sim(&args);
        assert_eq!(one.status.code(), Some(1), "{args}");
        assert_eq!(field(&first_line(&one), "seed"), smallest, "{args}");
        for jobs in [2, 4, 7] {
            let many = sim(&format!("{args} --jobs {jobs}"));
            assert_eq!(many.status.code(), Some(1), "{args} --jobs {jobs}");
            assert_eq!(stdout(&many), stdout(&one), "{args} --jobs {jobs}");
        }
    }

    // More jobs than seeds.
    let o = sim("--seeds 3..5 --scenario toy --jobs 16");
    assert_eq!(o.status.code(), Some(0));
    parse_pass_summary(&o, 2);
    let o = sim("--seeds 3..3 --jobs 16");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(
        stdout(&o),
        "durable puts ok: 0, after a reopen: 0\nPASS 0\n"
    );
}

// Durable PUT counts with --jobs 1 and --jobs 4 are equal on the real core.
#[test]
fn durable_counts_match_between_jobs_1_and_jobs_4() {
    let one = sim("--seeds 0..8 --scenario durable-basic --jobs 1");
    let four = sim("--seeds 0..8 --scenario durable-basic --jobs 4");
    assert_eq!(one.status.code(), Some(0), "{}", stderr(&one));
    assert_eq!(four.status.code(), Some(0), "{}", stderr(&four));
    assert_eq!(stdout(&one), stdout(&four));
    let (a, b) = parse_pass_summary(&one, 8);
    assert!(a > 0 && b > 0 && a >= b, "{a} {b}");
}

// Acceptance 5: bad arguments and unknown scenarios print the usage and exit
// with 2.
#[test]
fn bad_arguments_exit_2() {
    for args in [
        "",
        "--seed",
        "--seed abc",
        "--seeds 10..2",
        "--seeds 0..10 --jobs 0",
        "--seed 1 --scenario khong-co",
        "--seeds 0..10 --scenario khong-co",
        "--regressions --seed 1",
        "--seeds 0..10 --steps 3",
        "--bogus",
    ] {
        let o = sim(args);
        assert_eq!(o.status.code(), Some(2), "`{args}`");
        assert!(stdout(&o).is_empty(), "`{args}`");
        assert!(stderr(&o).contains(USAGE), "`{args}`: {}", stderr(&o));
    }
}

// Acceptance 6: --regressions prints PASS with the number of seed lines of
// regressions.txt.
#[test]
fn regressions_pass_count() {
    let text = std::fs::read_to_string(regressions::default_path()).expect("reads");
    let seed_lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .count();
    let o = sim("--regressions");
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    parse_pass_summary(&o, seed_lines);
}

/// Runs `scripts/sim.sh` with `args` and the environment `env`, from the
/// crate directory (not the repository root).
fn sim_sh(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(repo_root().join("scripts/sim.sh"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env_remove("SIM_FULL_SEEDS")
        .env_remove("SIM_SCENARIO");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("bash runs")
}

// Acceptance 9 (the part that runs no simulation): setting only one of
// SIM_FULL_SEEDS and SIM_SCENARIO exits with 2, as do a bad mode and a bad
// seed count.
#[test]
fn sim_sh_refuses_half_an_override() {
    for env in [
        &[("SIM_FULL_SEEDS", "50")][..],
        &[("SIM_SCENARIO", "toy")][..],
        &[("SIM_FULL_SEEDS", "5x"), ("SIM_SCENARIO", "toy")][..],
        &[("SIM_FULL_SEEDS", "50"), ("SIM_SCENARIO", "")][..],
    ] {
        let o = sim_sh(&["full"], env);
        assert_eq!(o.status.code(), Some(2), "{env:?}: {}", stderr(&o));
        assert!(!stdout(&o).contains("SIM OK"), "{env:?}");
    }
    for args in [&[][..], &["fast"][..], &["quick", "full"][..]] {
        let o = sim_sh(args, &[]);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
    }
}

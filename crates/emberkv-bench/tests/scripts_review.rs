//! `scripts/soak.sh` and `scripts/bench.sh` against stand-ins for the server
//! and the load generator (`tests/fakes/`): a run that cannot be trusted must
//! say so (`docs/reports/review-measurement.md`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn script(name: &str) -> PathBuf {
    crate_dir().join("../../scripts").join(name)
}

/// A scratch directory on the file system of the build, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = crate_dir().join(format!("../../target/review-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        Scratch(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// `bash scripts/<name> <args>` with the stand-ins and `env`.
    fn command(&self, name: &str, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut c = Command::new("bash");
        c.arg(script(name))
            .args(args)
            .env("BENCH_BIN_DIR", crate_dir().join("tests/fakes"))
            .env("FAKE_DIR", &self.0)
            .envs(env.iter().copied());
        c
    }

    fn run(&self, name: &str, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
        text(self.command(name, args, env).output().expect("run"))
    }

    fn soak_env<'a>(&self, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut env = vec![
            ("SOAK_SHARD_GB", "0.0625"),
            ("SOAK_MIXED_SECONDS", "4"),
            ("SOAK_DURABLE_SECONDS", "2"),
            ("SOAK_SAMPLE_S", "1"),
        ];
        env.extend_from_slice(extra);
        env
    }

    fn soak_run(&self, extra: &[(&str, &str)]) -> (Option<i32>, String) {
        let dir = self.path("soak");
        self.run(
            "soak.sh",
            &["run", "--dir", dir.to_str().expect("utf8")],
            &self.soak_env(extra),
        )
    }

    fn soak_check(&self) -> (Option<i32>, String) {
        let dir = self.path("soak");
        self.run(
            "soak.sh",
            &[
                "check",
                dir.to_str().expect("utf8"),
                "--mixed-min-s",
                "4",
                "--durable-min-s",
                "2",
                "--rss-base-s",
                "1",
                "--full-ssd-window-s",
                "2",
                "--min-verify-keys",
                "1",
            ],
            &[],
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn text(out: Output) -> (Option<i32>, String) {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code(), s)
}

// ----- soak.sh -----

#[test]
fn a_good_soak_run_completes_and_passes_the_check() {
    let s = Scratch::new("soak-good");
    let (code, out) = s.soak_run(&[]);
    assert_eq!(code, Some(0), "{out}");
    // One server per phase: a second one would be marked.
    assert!(!s.read("soak/soak.csv").contains("#RESTART"), "{out}");
    let (code, out) = s.soak_check();
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn a_failing_slice_fails_the_run_and_the_check() {
    for (tag, env) in [
        ("lost", ("FAKE_MIX_FAIL", "1")),
        ("short", ("FAKE_ELAPSED", "0.0")),
        ("missed", ("FAKE_MISSED", "3")),
        ("fill", ("FAKE_FILL_FULL", "1")),
        ("verify", ("FAKE_LOST", "1")),
    ] {
        let s = Scratch::new(&format!("soak-{tag}"));
        let (code, out) = s.soak_run(&[env]);
        assert_eq!(code, Some(1), "{tag}: {out}");
        assert!(out.contains("SOAK=FAILED"), "{tag}: {out}");
        assert!(s.read("soak/soak.csv").contains("#FAILED"), "{tag}");
        let (code, out) = s.soak_check();
        assert_eq!(code, Some(1), "{tag}: {out}");
        assert!(out.contains("run_failed"), "{tag}: {out}");
        let (code, out) = s.soak_run(&[]);
        assert_eq!(code, Some(1), "{tag}: a failed run is not resumed: {out}");
    }
}

#[test]
fn a_counter_the_server_does_not_report_is_not_zero() {
    let s = Scratch::new("soak-absent");
    let (code, out) = s.soak_run(&[("FAKE_DROP", "err_corrupt")]);
    assert_eq!(code, Some(0), "{out}");
    let (code, out) = s.soak_check();
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("no_err_corrupt"), "{out}");
}

/// Ctrl-C reaches the whole process group of the script.
#[test]
fn a_stop_by_the_user_lets_the_generator_save_and_the_run_resumes() {
    let s = Scratch::new("soak-stop");
    let dir = s.path("soak");
    let mut cmd = Command::new("setsid");
    cmd.arg("bash")
        .arg(script("soak.sh"))
        .args(["run", "--dir", dir.to_str().expect("utf8")])
        .env("BENCH_BIN_DIR", crate_dir().join("tests/fakes"))
        .env("FAKE_DIR", &s.0)
        .env("FAKE_HANG", "1")
        .envs(s.soak_env(&[]))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().expect("spawn");
    let start = Instant::now();
    while !s.path("hanging").exists() {
        assert!(start.elapsed() < Duration::from_secs(120), "no slice");
        assert!(child.try_wait().expect("wait").is_none(), "soak exited");
        std::thread::sleep(Duration::from_millis(20));
    }
    let group = format!("-{}", child.id());
    let sent = Command::new("bash")
        .args(["-c", "kill -INT -- \"$0\"", &group])
        .status()
        .expect("kill");
    assert!(sent.success());
    assert_eq!(child.wait().expect("wait").code(), Some(143));
    // One TERM, no INT: a second signal would end the generator before it saved.
    assert_eq!(s.read("signals"), "TERM\n");
    assert!(!s.read("soak/soak.csv").contains("#FAILED"));
    let (code, out) = s.soak_run(&[]);
    assert_eq!(code, Some(0), "resume: {out}");
    assert!(s.read("soak/soak.csv").contains("#RESTART"), "{out}");
}

const CSV_HEADER: &str = "timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count";

fn row(phase: &str, elapsed_s: u64, full_ssd: u64) -> String {
    format!("t,{phase},{elapsed_s},1,0,1000,9,0,{full_ssd},5,0,0,0,0,0,0\n")
}

fn check_rows(tag: &str, rows: &[String]) -> (Option<i32>, String) {
    let s = Scratch::new(tag);
    fs::write(
        s.path("soak.csv"),
        format!("{CSV_HEADER}\n{}", rows.concat()),
    )
    .expect("csv");
    s.run(
        "soak.sh",
        &["check", s.path("soak.csv").to_str().expect("utf8")],
        &[],
    )
}

fn hours(phase: &str, full_ssd: impl Fn(u64) -> u64) -> Vec<String> {
    (0..=24)
        .map(|h| row(phase, h * 3600, full_ssd(h)))
        .collect()
}

#[test]
fn soak_check_sees_full_ssd_grow_across_a_server_restart() {
    let durable = [
        row("durable", 0, 0),
        row("durable", 3600, 0),
        row("durable", 7200, 0),
    ];
    // 5, then a restarted server that already rejected 4 more.
    let mut rows = hours("mixed", |h| if h < 20 { 5 } else { 4 });
    rows.extend_from_slice(&durable);
    let (code, out) = check_rows("restart-lower", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("mixed_full_ssd_increased"), "{out}");
    // The same count again, which only the restart mark tells apart.
    let mut rows = hours("mixed", |_| 5);
    rows.insert(20, "#RESTART phase=mixed\n".into());
    rows.extend_from_slice(&durable);
    let (code, out) = check_rows("restart-same", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("mixed_full_ssd_increased"), "{out}");
}

#[test]
fn soak_check_refuses_too_few_samples() {
    let durable = [row("durable", 0, 0), row("durable", 7200, 0)];
    let mut rows = vec![row("mixed", 86_400, 0)];
    rows.extend_from_slice(&durable);
    let (code, out) = check_rows("one-row", &rows);
    assert_eq!(code, Some(1), "{out}");
    for name in [
        "rss_baseline_missing",
        "samples_gap",
        "mixed_samples_insufficient",
    ] {
        assert!(out.contains(name), "{name}: {out}");
    }
}

#[test]
fn soak_check_of_a_run_directory_needs_the_verification() {
    let s = Scratch::new("soak-noverify");
    let (code, out) = s.soak_run(&[]);
    assert_eq!(code, Some(0), "{out}");
    fs::remove_file(s.path("soak/verify.txt")).expect("remove");
    let (code, out) = s.soak_check();
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("verify_missing"), "{out}");
}

// ----- bench.sh h4 -----

fn h4(tag: &str, extra: &[(&str, &str)]) -> (Option<i32>, String) {
    let s = Scratch::new(tag);
    let mut env = vec![
        ("H4_SHARD_GB", "0.0625"),
        ("H4_DIR", s.0.to_str().expect("utf8")),
        ("H4_SETTLE_S", "0.01"),
        ("H4_SETTLE_TIMEOUT_S", "0.3"),
    ];
    env.extend_from_slice(extra);
    s.run("bench.sh", &["h4"], &env)
}

#[test]
fn h4_without_a_counter_or_with_errors_is_inconclusive() {
    for (tag, env, reason) in [
        ("h4-d1", ("FAKE_DROP", "ssd_bytes_d1"), "missing_counter"),
        ("h4-d2", ("FAKE_DROP", "ssd_bytes_d2"), "missing_counter"),
        ("h4-full", ("FAKE_DROP", "full_ssd"), "missing_counter"),
        ("h4-quiet", ("FAKE_RESTLESS", "1"), "never_became_quiet"),
    ] {
        let (code, out) = h4(tag, &[env]);
        assert_eq!(code, Some(3), "{tag}: {out}");
        assert!(
            out.contains("H4=INCONCLUSIVE") && out.contains(reason),
            "{tag}: {out}"
        );
        assert!(!out.contains("total_waf"), "{tag}: {out}");
    }
}

#[test]
fn h4_counts_the_writes_that_arrive_after_the_load() {
    let (code, out) = h4("h4-late", &[("FAKE_LATE", "1")]);
    assert_eq!(code, Some(0), "{out}");
    // (d0 1000 + d1 3000) / 1000, not the 1000 seen right after the load.
    assert!(out.contains("H4_ZIPF099_DATA_WAF=4.0000"), "{out}");
}

// ----- bench.sh h8 -----

fn h8(tag: &str, extra: &[(&str, &str)]) -> (Option<i32>, String) {
    let s = Scratch::new(tag);
    // A wall clock that steps backwards at every reading.
    let date = s.path("date");
    std::os::unix::fs::symlink(crate_dir().join("tests/fakes/date"), date).expect("link");
    let path = format!("{}:{}", s.0.display(), std::env::var("PATH").expect("PATH"));
    let mut env = vec![
        ("PATH", path.as_str()),
        ("H8_GB", "0.001"),
        ("H8_ROUNDS", "2"),
        ("H8_SEED", "1"),
        ("H8_KILL_MIN_S", "0.3"),
        ("H8_KILL_MAX_S", "0.3"),
        ("H8_WRITE_MBS", "1"),
        ("H8_DIR", s.0.to_str().expect("utf8")),
        ("FAKE_LOAD", "stay"),
    ];
    env.extend_from_slice(extra);
    s.run("bench.sh", &["h8"], &env)
}

#[test]
fn h8_times_recovery_with_a_clock_that_does_not_step() {
    let (code, out) = h8("h8-good", &[]);
    assert_eq!(code, Some(0), "{out}");
    let median: f64 = out
        .lines()
        .find_map(|l| l.strip_prefix("H8_MEDIAN_S="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no median: {out}"));
    assert!(median >= 0.0, "{out}");
}

#[test]
fn h8_rounds_without_load_writes_or_replay_are_inconclusive() {
    for (tag, env, reason) in [
        ("h8-died", ("FAKE_LOAD", "exit"), "load_not_running"),
        ("h8-replay", ("FAKE_REPLAYED", "0"), "recover_replayed=0"),
        (
            "h8-absent",
            ("FAKE_DROP", "recover_replayed"),
            "recover_replayed=absent",
        ),
        ("h8-ckpt", ("FAKE_CKPTS", "0"), "no_checkpoint_completed"),
        ("h8-error", ("FAKE_ERR_READ", "7"), "err_read=7"),
    ] {
        let (code, out) = h8(tag, &[env]);
        assert_eq!(code, Some(3), "{tag}: {out}");
        assert!(
            out.contains("H8=INCONCLUSIVE") && out.contains(reason),
            "{tag}: {out}"
        );
        assert!(!out.contains("H8_MEDIAN_S"), "{tag}: {out}");
    }
}

// ----- bench.sh h7, h2/h3, cold -----

#[test]
fn h7_with_data_outside_ram_is_inconclusive() {
    for (tag, env) in [
        ("h7-miss", ("FAKE_MISS_CACHE", "3")),
        ("h7-absent", ("FAKE_DROP", "hit_ssd_cache")),
    ] {
        let s = Scratch::new(tag);
        let (code, out) = s.run(
            "bench.sh",
            &["h7"],
            &[
                env,
                ("H7_DIR", s.0.to_str().expect("utf8")),
                ("H7_WARMUP_SECONDS", "0"),
            ],
        );
        assert_eq!(code, Some(3), "{tag}: {out}");
        assert!(
            out.contains("H7=INCONCLUSIVE reason=data_not_all_in_ram"),
            "{tag}: {out}"
        );
        assert!(
            !out.contains("RATIO=") && !out.contains("_ratio="),
            "{tag}: {out}"
        );
    }
}

#[test]
fn h2_of_a_short_or_failing_replay_is_inconclusive() {
    let s = Scratch::new("h2");
    let trace = s.path("trace.csv");
    fs::write(&trace, "x\n").expect("trace");
    let run = |extra: (&str, &str)| {
        s.run(
            "bench.sh",
            &["h2"],
            &[
                ("TRACE_FILE", trace.to_str().expect("utf8")),
                ("TRACE_SECONDS", "100"),
                extra,
            ],
        )
    };
    let (code, out) = run(("FAKE_SPAN", "100"));
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("H2=0.5000"), "{out}");
    let (code, out) = run(("FAKE_SPAN", "10"));
    assert_eq!(code, Some(3), "{out}");
    assert!(
        out.contains("H2=INCONCLUSIVE reason=trace_ended_early"),
        "{out}"
    );
}

#[test]
fn cold_warms_up_with_other_random_numbers_than_it_measures_with() {
    let s = Scratch::new("cold");
    let (_, out) = s.run("bench.sh", &["cold"], &[]);
    let calls = s.read("calls");
    let mixes: Vec<&str> = calls.lines().filter(|l| l.starts_with("mix ")).collect();
    assert_eq!(mixes.len(), 2, "{out}\n{calls}");
    let seed = |l: &str| {
        let mut words = l.split_whitespace().skip_while(|w| *w != "--seed");
        words.nth(1).map(str::to_string)
    };
    assert_ne!(seed(mixes[0]), seed(mixes[1]), "{calls}");
}

#[test]
fn the_stand_ins_are_executable() {
    use std::os::unix::fs::PermissionsExt;
    for name in ["emberkv-server", "emberkv-bench", "date"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fakes")
            .join(name);
        let mode = fs::metadata(&path).expect("stat").permissions().mode();
        assert!(mode & 0o111 != 0, "{name}");
    }
}

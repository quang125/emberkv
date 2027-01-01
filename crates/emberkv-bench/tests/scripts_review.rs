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
        let mut c = self.fake_bash(env);
        c.arg(script(name)).args(args);
        c
    }

    fn fake_bash(&self, env: &[(&str, &str)]) -> Command {
        let mut c = Command::new("bash");
        c.env("BENCH_BIN_DIR", crate_dir().join("tests/fakes"))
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
        ("empty-stderr", ("FAKE_QUIET_FAILURE", "empty")),
        ("only-misses", ("FAKE_QUIET_FAILURE", "misses")),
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
    // The run itself stops at the first sample, and "check" rejects its CSV too.
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("early stop: mixed server counter err_corrupt=absent"),
        "{out}"
    );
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
    let (code, out) = s.soak_check();
    assert_eq!(code, Some(0), "check resumed run: {out}");
}

// ----- Third review reproducing tests -----

#[test]
fn soak_run_and_check_fail_when_server_fails_during_shutdown() {
    for (tag, env) in [
        (
            "durable-shutdown-exit",
            vec![
                ("FAKE_SERVER_SHUTDOWN_PHASE", "durable"),
                ("FAKE_SERVER_SHUTDOWN_EXIT", "1"),
            ],
        ),
        (
            "mixed-shutdown-exit",
            vec![
                ("FAKE_SERVER_SHUTDOWN_PHASE", "mixed"),
                ("FAKE_SERVER_SHUTDOWN_EXIT", "1"),
            ],
        ),
        (
            "durable-shutdown-fatal-log",
            vec![
                ("FAKE_SERVER_SHUTDOWN_PHASE", "durable"),
                ("FAKE_SERVER_SHUTDOWN_LOG", "Fatal: shutdown write failed"),
            ],
        ),
    ] {
        let s = Scratch::new(&format!("soak-{tag}"));
        let (code, out) = s.soak_run(&env);
        assert_eq!(code, Some(1), "{tag}: {out}");
        assert!(out.contains("SOAK=FAILED"), "{tag}: {out}");
        assert!(s.read("soak/soak.csv").contains("#FAILED"), "{tag}");
        let (code, out) = s.soak_check();
        assert_eq!(code, Some(1), "{tag}: check must fail: {out}");
    }

    // Even if soak.csv has no #FAILED and state.env says done, a fatal line
    // written to a server log after the last sample must fail soak.sh check.
    for log_name in ["mixed-server.log", "durable-server.log"] {
        let s = Scratch::new(&format!("soak-post-log-{log_name}"));
        let (code, out) = s.soak_run(&[]);
        assert_eq!(code, Some(0), "{out}");
        fs::write(
            s.path(&format!("soak/{log_name}")),
            "emberkv-server: Fatal: post-sample crash\n",
        )
        .expect("write log");
        let (code, out) = s.soak_check();
        assert_eq!(code, Some(1), "{log_name}: {out}");
        assert!(out.contains("no_fatal"), "{log_name}: {out}");
    }
}

#[test]
fn soak_check_checks_cache_segs_across_whole_mixed_phase() {
    for row_idx in [0usize, 1, 6, 11] {
        let mut rows = complete_rows();
        change_field(&mut rows[row_idx], 9, "0");
        let (code, out) = check_rows(&format!("early-cache-empty-{row_idx}"), &rows);
        assert_eq!(code, Some(1), "row {row_idx}: {out}");
        assert!(out.contains("cache_segs_empty"), "row {row_idx}: {out}");
    }
    // Durable-only phase is allowed to have cache_segs=0.
    let mut rows = complete_rows();
    for sample in &mut rows[25..28] {
        change_field(sample, 9, "0");
    }
    let (code, out) = check_rows("durable-cache-zero", &rows);
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn soak_interrupted_before_last_slice_and_resumed_passes_check() {
    let s = Scratch::new("soak-resume-last-slice");
    let dir = s.path("soak");
    let mut cmd = Command::new("setsid");
    cmd.arg("bash")
        .arg(script("soak.sh"))
        .args(["run", "--dir", dir.to_str().expect("utf8")])
        .env("BENCH_BIN_DIR", crate_dir().join("tests/fakes"))
        .env("FAKE_DIR", &s.0)
        .env("FAKE_HANG_AFTER", "3")
        .envs(s.soak_env(&[]))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().expect("spawn");
    let start = Instant::now();
    while !s.path("hanging").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "no hang on slice 4"
        );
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

    let (code, out) = s.soak_run(&[]);
    assert_eq!(code, Some(0), "resume: {out}");
    assert!(s.read("soak/soak.csv").contains("#RESTART"), "{out}");
    let (code, out) = s.soak_check();
    assert_eq!(
        code,
        Some(0),
        "check resumed run: {out}\nCSV:\n{}",
        s.read("soak/soak.csv")
    );
}

#[test]
fn h4_refuses_mismatched_ops_or_implausible_client_bytes() {
    for (tag, env) in [
        ("h4-short-ops", ("FAKE_OPS_DONE", "10")),
        ("h4-short-put-durable", ("FAKE_PUT_DURABLE", "10")),
        ("h4-bad-client-bytes", ("FAKE_CLIENT_BYTES", "1000")),
        ("h4-missing-put-durable", ("FAKE_DROP", "put_durable")),
        ("h4-short-fill", ("FAKE_FILLED_KEYS", "10")),
    ] {
        let (code, out) = h4(tag, &[env]);
        assert_ne!(code, Some(0), "{tag}: {out}");
        assert!(out.contains("H4=INCONCLUSIVE"), "{tag}: {out}");
        assert!(!out.contains("H4_ZIPF099_TOTAL_WAF="), "{tag}: {out}");
        assert!(!out.contains("H4=1."), "{tag}: {out}");
    }
}

#[test]
fn h8_checks_load_exit_status_diagnostics_and_recovery_fields() {
    // A clean disconnect caused by kill -9 of the server is fine.
    let (code, out) = h8("h8-disconnect", &[("FAKE_LOAD", "disconnect")]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("H8_MEDIAN_S="), "{out}");

    // A crashing or failing load generator must produce no median.
    for (tag, mode) in [
        ("h8-panic", "panic"),
        ("h8-sigsegv", "sigsegv"),
        ("h8-bad-exit1", "bad_exit1"),
    ] {
        let (code, out) = h8(tag, &[("FAKE_LOAD", mode)]);
        assert_eq!(code, Some(3), "{tag}: {out}");
        assert!(out.contains("H8=INCONCLUSIVE"), "{tag}: {out}");
        assert!(!out.contains("H8_MEDIAN_S="), "{tag}: {out}");
    }

    // Missing any required recovery field must produce no median.
    for field in [
        "recover_ckpt_us",
        "recover_replay_us",
        "recover_total_us",
        "recover_verify_reads",
        "ckpt_count",
    ] {
        let (code, out) = h8(&format!("h8-drop-{field}"), &[("FAKE_DROP", field)]);
        assert_eq!(code, Some(3), "{field}: {out}");
        assert!(out.contains("H8=INCONCLUSIVE"), "{field}: {out}");
        assert!(!out.contains("H8_MEDIAN_S="), "{field}: {out}");
    }

    // Errors during fill must also make h8 inconclusive.
    let (code, out) = h8("h8-fill-err", &[("FAKE_FILL_ERR_READ", "1")]);
    assert_eq!(code, Some(3), "{out}");
    assert!(out.contains("H8=INCONCLUSIVE"), "{out}");
    assert!(!out.contains("H8_MEDIAN_S="), "{out}");
}

#[test]
fn extra_audit_server_shutdown_and_missing_fields_across_bench_scripts() {
    // Dropped server shutdown exit status in h4, h8, h2, h7, cold.
    let (code, out) = h4("h4-shutdown-fail", &[("FAKE_SERVER_SHUTDOWN_EXIT", "1")]);
    assert_ne!(code, Some(0), "h4 shutdown: {out}");
    assert!(!out.contains("H4_ZIPF099_TOTAL_WAF="), "{out}");

    let (code, out) = h4(
        "h4-shutdown-fatal",
        &[("FAKE_SERVER_SHUTDOWN_LOG", "Fatal: flush failed")],
    );
    assert_ne!(code, Some(0), "h4 shutdown log: {out}");
    assert!(!out.contains("H4_ZIPF099_TOTAL_WAF="), "{out}");

    let (code, out) = h8("h8-shutdown-fail", &[("FAKE_SERVER_SHUTDOWN_EXIT", "1")]);
    assert_ne!(code, Some(0), "h8 shutdown: {out}");
    assert!(!out.contains("H8_MEDIAN_S="), "{out}");

    let s = Scratch::new("h2-shutdown-fail");
    let trace = s.path("trace.csv");
    fs::write(&trace, "x\n").expect("trace");
    let (code, out) = s.run(
        "bench.sh",
        &["h2"],
        &[
            ("TRACE_FILE", trace.to_str().expect("utf8")),
            ("TRACE_SECONDS", "100"),
            ("FAKE_SPAN", "100"),
            ("FAKE_SERVER_SHUTDOWN_EXIT", "1"),
        ],
    );
    assert_eq!(code, Some(3), "h2 shutdown: {out}");
    assert!(out.contains("H2=INCONCLUSIVE"), "{out}");

    // h1: missing index_bytes must fail instead of printing H1=0.0000.
    let s = Scratch::new("h1-missing-bytes");
    let (code, out) = s.run(
        "bench.sh",
        &["h1"],
        &[("H1_KEYS", "10"), ("FAKE_DROP", "index_bytes")],
    );
    assert_ne!(code, Some(0), "h1 missing index_bytes: {out}");
    assert!(!out.contains("H1="), "{out}");

    // cold: err_read during fill/warmup must fail instead of being ignored.
    let s = Scratch::new("cold-fill-err");
    let (code, out) = s.run("bench.sh", &["cold"], &[("FAKE_FILL_ERR_READ", "1")]);
    assert_ne!(code, Some(0), "cold fill err_read: {out}");
    assert!(!out.contains("cold: ram_hit="), "{out}");

    // h7: missing p99_us or err_read in stats must fail.
    let s = Scratch::new("h7-missing-p99");
    let (code, out) = h7(&s, &[("FAKE_MIX_DROP", "p99_us")]);
    assert_ne!(code, Some(0), "h7 missing p99_us: {out}");
    assert!(!out.contains("H7_BATCHED_RATIO="), "{out}");

    let s = Scratch::new("h7-err-read");
    let (code, out) = h7(&s, &[("FAKE_ERR_READ", "1")]);
    assert_eq!(code, Some(3), "h7 err_read: {out}");
    assert!(out.contains("H7=INCONCLUSIVE"), "{out}");
    assert!(!out.contains("H7_BATCHED_RATIO="), "{out}");

    // soak: mixed durable fill reporting wrong filled count must fail.
    let s = Scratch::new("soak-short-mixed-fill");
    let (code, out) = s.soak_run(&[("FAKE_FILLED_KEYS", "1")]);
    assert_eq!(code, Some(1), "soak mixed fill mismatch: {out}");
    assert!(out.contains("SOAK=FAILED"), "{out}");
}

const CSV_HEADER: &str = "timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count";

fn row(phase: &str, elapsed_s: u64, full_ssd: u64) -> String {
    format!("2027-01-01T00:00:00Z,{phase},{elapsed_s},1,0,1000,9,0,{full_ssd},5,0,0,0,0,0,0\n")
}

fn check_rows(tag: &str, rows: &[String]) -> (Option<i32>, String) {
    check_artifacts(tag, CSV_HEADER, rows, None)
}

fn check_artifacts(
    tag: &str,
    header: &str,
    rows: &[String],
    verify: Option<&str>,
) -> (Option<i32>, String) {
    let s = Scratch::new(tag);
    fs::write(s.path("soak.csv"), format!("{header}\n{}", rows.concat())).expect("csv");
    let csv = s.path("soak.csv");
    let verify_path = s.path("verify.txt");
    let mut args = vec!["check", csv.to_str().expect("utf8")];
    if let Some(content) = verify {
        fs::write(&verify_path, content).expect("verify");
        args.extend(["--verify", verify_path.to_str().expect("utf8")]);
    }
    s.run("soak.sh", &args, &[])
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
        (
            "h8-no-err-read",
            ("FAKE_DROP", "err_read"),
            "missing_counter",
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

fn h7(s: &Scratch, env: &[(&str, &str)]) -> (Option<i32>, String) {
    // The fake server and generator need a valid topology, irrespective of the
    // host's CPU affinity. Keep the real workload and verification paths.
    text(
        s.fake_bash(env)
            .env("H7_DIR", &s.0)
            .env("H7_WARMUP_SECONDS", "0")
            .args([
                "-c",
                r#"
                    source "$1"
                    detect_cpus() {
                        PHYS_CPUS=(0 1 2 3)
                        LOGICAL_CPUS=(0 1 2 3)
                        CORE_CPUS=(0 1 2 3)
                    }
                    # In this topology only the background server uses taskset.
                    taskset() { shift 2; exec "$@"; }
                    bench_h7
                "#,
                "h7-fixture",
            ])
            .arg(script("bench.sh"))
            .output()
            .expect("run h7"),
    )
}

#[test]
fn h7_with_data_outside_ram_is_inconclusive() {
    for (tag, env) in [
        ("h7-miss", ("FAKE_MISS_CACHE", "3")),
        ("h7-absent", ("FAKE_DROP", "hit_ssd_cache")),
    ] {
        let s = Scratch::new(tag);
        let (code, out) = h7(&s, &[env]);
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

fn complete_rows() -> Vec<String> {
    let mut rows = hours("mixed", |_| 0);
    rows.extend([0, 3600, 7200].map(|elapsed| row("durable", elapsed, 0)));
    rows
}

fn change_field(row: &mut String, index: usize, value: &str) {
    let mut fields: Vec<_> = row.trim_end().split(',').collect();
    fields[index] = value;
    *row = fields.join(",") + "\n";
}

#[test]
fn soak_check_validates_every_column_on_every_row() {
    let mut failures = Vec::new();
    for (index, name) in CSV_HEADER.split(',').enumerate() {
        for value in ["", "bad", "absent", "-1", "18446744073709551616"] {
            let mut rows = complete_rows();
            change_field(&mut rows[1], index, value);
            let (code, out) = check_rows("strict-columns", &rows);
            if code != Some(1) || !out.contains(name) {
                failures.push(format!("{name}={value:?}: {out}"));
            }
        }
    }
    // Durable phase cannot omit cache_segs either, nor start with full_ssd > 0.
    let mut rows = complete_rows();
    change_field(&mut rows[25], 9, "absent");
    let (code, out) = check_rows("durable-cache-absent", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("cache_segs"), "{out}");

    let mut rows = complete_rows();
    for sample in &mut rows[25..28] {
        change_field(sample, 8, "5");
    }
    let (code, out) = check_rows("durable-nonzero-start", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("durable_full_ssd_increased"), "{out}");

    // Consecutive #RESTART lines without an intervening sample fail.
    let mut rows = complete_rows();
    rows.insert(20, "#RESTART phase=mixed\n".into());
    rows.insert(20, "#RESTART phase=mixed\n".into());
    let (code, out) = check_rows("double-restart", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("csv_format"), "{out}");

    // A restart whose trailing samples have no elapsed progression fails RSS check.
    let mut rows = complete_rows();
    rows.truncate(24);
    rows.push("#RESTART phase=mixed\n".into());
    rows.push(row("mixed", 24 * 3600, 0));
    rows.push(row("mixed", 24 * 3600, 0));
    rows.extend(complete_rows().into_iter().skip(25));
    let (code, out) = check_rows("restart-no-progress", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("rss_baseline_missing"), "{out}");

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn soak_check_rejects_bad_samples_even_outside_the_full_ssd_window() {
    for (row_idx, column, value, reason) in [
        (1, 10, "1", "no_err_corrupt"),
        (1, 11, "1", "no_err_read"),
        (18, 9, "0", "cache_segs_empty"),
        (1, 3, "2", "alive"),
        (1, 4, "2", "fatal"),
    ] {
        let mut rows = complete_rows();
        change_field(&mut rows[row_idx], column, value);
        let (code, out) = check_rows("bad-samples", &rows);
        assert_eq!(code, Some(1), "{reason}: {out}");
        assert!(out.contains(reason), "{reason}: {out}");
    }

    let mut rows = complete_rows();
    for sample in &mut rows[4..25] {
        change_field(sample, 5, "0");
    }
    let (code, out) = check_rows("rss-missing-end", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("rss_kb"), "{out}");
}

#[test]
fn soak_check_requires_ordered_phases_and_a_sample_near_each_start() {
    let mut rows = complete_rows();
    rows.splice(25..27, [row("durable", 7199, 0)]);
    let (code, out) = check_rows("no-durable-start", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("samples_gap"), "{out}");

    let mut rows = complete_rows();
    rows.swap(23, 24);
    let (code, out) = check_rows("time-backwards", &rows);
    assert_eq!(code, Some(1), "{out}");

    let mut rows = complete_rows();
    rows.swap(24, 25);
    let (code, out) = check_rows("phase-backwards", &rows);
    assert_eq!(code, Some(1), "{out}");

    let mut rows = complete_rows();
    rows.push("#RESTART phase=durable\n".into());
    let (code, out) = check_rows("unobserved-restart", &rows);
    assert_eq!(code, Some(1), "{out}");
}

#[test]
fn soak_check_uses_a_distinct_rss_baseline_for_each_server() {
    for (leak, code) in [(true, Some(1)), (false, Some(0))] {
        let mut rows = complete_rows();
        change_field(&mut rows[19], 5, if leak { "50000" } else { "1000" });
        for sample in &mut rows[20..25] {
            change_field(sample, 5, "5000");
        }
        rows.insert(20, "#RESTART phase=mixed\n".into());
        let (got, out) = check_rows("rss-restart", &rows);
        assert_eq!(got, code, "{out}");
        if leak {
            assert!(out.contains("rss_growth"), "{out}");
        }
    }
}

#[test]
fn soak_check_does_not_take_a_young_server_as_the_rss_baseline() {
    // Started again at hour 20 or 23. The first samples are low, as the
    // server has touched little of its memory.
    for (at, end, code) in [(20, "1000", 0), (23, "1000", 0), (23, "2000", 1)] {
        let mut rows = complete_rows();
        for sample in &mut rows[2..25] {
            change_field(sample, 5, "1000");
        }
        change_field(&mut rows[at], 5, "300");
        change_field(&mut rows[24], 5, end);
        rows.insert(at, "#RESTART phase=mixed\n".into());
        let (got, out) = check_rows("rss-young", &rows);
        assert_eq!(got, Some(code), "restart at hour {at}: {out}");
        if code != 0 {
            assert!(out.contains("rss_growth"), "{out}");
        }
    }
}

#[test]
fn soak_check_uses_each_counter_epoch_within_the_full_ssd_window() {
    let mut rows = hours("mixed", |h| u64::from(h < 20) * 5);
    rows.extend(complete_rows().into_iter().skip(25));
    let (code, out) = check_rows("unmarked-reset", &rows);
    assert_eq!(code, Some(1), "{out}");
    rows.insert(20, "#RESTART phase=mixed\n".into());
    let (code, out) = check_rows("marked-reset", &rows);
    assert_eq!(code, Some(0), "{out}");

    let mut rows = hours("mixed", |h| if h < 20 { u64::MAX - 1 } else { u64::MAX });
    rows.extend(complete_rows().into_iter().skip(25));
    let (code, out) = check_rows("large-full-counter", &rows);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("mixed_full_ssd_increased"), "{out}");
}

#[test]
fn soak_check_validates_the_verification_file_and_requires_done_state() {
    let valid = "checked=1000000\nok=1000000\nlost=0\nold=0\nwrong=0\ncorrupt=0\nerrors=0\nverify_exit_code=0\n";
    let rows = complete_rows();
    let (code, out) = check_artifacts("verify-valid", CSV_HEADER, &rows, Some(valid));
    assert_eq!(code, Some(0), "{out}");
    let mut accepted = Vec::new();
    for line in valid.lines() {
        let (name, _) = line.split_once('=').expect("key");
        let mut replacements = vec![
            format!("{name}=\n"),
            format!("{name}=bad\n"),
            format!("{name}=18446744073709551616\n"),
            format!("{line}=0\n"),
            format!("{line}\n{line}\n"),
        ];
        // Standalone `--verify` accepts direct `emberkv-bench verify` output
        // (no verify_exit_code); a run directory requires verify_exit_code below.
        if name != "verify_exit_code" {
            replacements.insert(0, String::new());
        }
        for replacement in replacements {
            let invalid = valid.replace(&format!("{line}\n"), &replacement);
            let (code, out) = check_artifacts("verify-bad", CSV_HEADER, &rows, Some(&invalid));
            if code != Some(1) || !out.contains(name) {
                accepted.push(format!("{name}: {replacement:?}: {out}"));
            }
        }
    }
    let mismatch = valid.replace("ok=1000000", "ok=999999");
    let (code, out) = check_artifacts("verify-mismatch", CSV_HEADER, &rows, Some(&mismatch));
    if code != Some(1) || !out.contains("verify_ok") {
        accepted.push(out);
    }
    assert!(accepted.is_empty(), "{}", accepted.join("\n"));

    let s = Scratch::new("soak-state");
    let dir = s.path("soak");
    fs::create_dir(&dir).expect("mkdir");
    fs::write(dir.join("verify.txt"), valid).expect("verify");
    fs::write(
        dir.join("soak.csv"),
        format!("{CSV_HEADER}\n{}", rows.concat()),
    )
    .expect("csv");
    let (code, out) = s.run("soak.sh", &["check", dir.to_str().expect("utf8")], &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("run_incomplete"), "{out}");

    // In a run directory, state.env=done is accepted, but missing verify_exit_code is refused.
    fs::write(dir.join("state.env"), "PHASE='done'\n").expect("state");
    let no_code = valid.replace("verify_exit_code=0\n", "");
    fs::write(dir.join("verify.txt"), no_code).expect("verify");
    let (code, out) = s.run("soak.sh", &["check", dir.to_str().expect("utf8")], &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("verify_exit_code"), "{out}");
}

#[test]
fn h4_accepts_three_quiet_intervals_at_the_deadline() {
    let (code, out) = h4("h4-deadline", &[("H4_SETTLE_TIMEOUT_S", "0.03")]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("H4=1.1000"), "{out}");
}

#[test]
fn h4_refuses_errors_from_fill_and_reports_missing_overwrite_counters() {
    for (tag, setting, reason) in [
        (
            "h4-fill-read",
            ("FAKE_FILL_ERR_READ", "1"),
            "errors_during_the_fill",
        ),
        (
            "h4-no-read",
            ("FAKE_NO_READ_AFTER_LOAD", "1"),
            "missing_counter",
        ),
    ] {
        let (code, out) = h4(tag, &[setting]);
        assert_eq!(code, Some(3), "{out}");
        assert!(out.contains(reason), "{out}");
        assert!(!out.contains("total_waf"), "{out}");
    }
}

#[test]
fn h2_accepts_short_trace_buckets_and_refuses_subsecond_lag_or_replay_errors() {
    let s = Scratch::new("h2-buckets");
    let trace = s.path("trace.csv");
    fs::write(&trace, "x\n").expect("trace");
    for (secs, span, lag, failed, code, reason) in [
        ("10", "9", "0.00", "", 0, "H2=0.5000"),
        ("1000", "999", "0.99", "", 3, "replay_fell_behind"),
        ("1000", "999", "0.82", "", 0, "H2=0.5000"),
        ("10", "9", "0.00", "1", 3, "trace_command_failed"),
    ] {
        let (got, out) = s.run(
            "bench.sh",
            &["h2"],
            &[
                ("TRACE_FILE", trace.to_str().expect("utf8")),
                ("TRACE_SECONDS", secs),
                ("FAKE_SPAN", span),
                ("FAKE_BEHIND", lag),
                ("FAKE_TRACE_ERROR", failed),
            ],
        );
        assert_eq!(got, Some(code), "{out}");
        assert!(out.contains(reason), "{out}");
    }
}

#[test]
fn h7_cpu_measurement_does_not_read_the_wall_clock() {
    let s = Scratch::new("h7-clock");
    std::os::unix::fs::symlink(crate_dir().join("tests/fakes/date"), s.path("date")).expect("link");
    let path = format!("{}:{}", s.0.display(), std::env::var("PATH").expect("PATH"));
    let (_, out) = h7(&s, &[("PATH", &path), ("FAKE_MIX_DELAY", "0.03")]);
    assert!(out.contains("_cpu gen="), "{out}");
    assert!(!s.path("clock").exists(), "{out}");
}

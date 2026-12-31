//! Tests for T-7.6 tooling: `scripts/soak.sh check` against synthetic CSV and
//! verify files (passing and failing each acceptance threshold), plus the
//! pre-flight disk-space guard in `scripts/bench.sh h4`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CSV_HEADER: &str = "timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "emberkv-t76-script-test-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[derive(Clone)]
struct Row {
    phase: &'static str,
    elapsed_s: u64,
    alive: u64,
    fatal: u64,
    rss_kb: u64,
    segs_free: u64,
    segs_pending: &'static str,
    full_ssd: u64,
    cache_segs: u64,
    err_corrupt: u64,
}

impl Row {
    fn to_csv(&self) -> String {
        format!(
            "2027-01-01T00:00:00Z,{},{},{},{},{},{},{},{},{},{},0,104857600,10,5,3",
            self.phase,
            self.elapsed_s,
            self.alive,
            self.fatal,
            self.rss_kb,
            self.segs_free,
            self.segs_pending,
            self.full_ssd,
            self.cache_segs,
            self.err_corrupt,
        )
    }
}

/// Builds a synthetic 24 h mixed + 2 h durable CSV that satisfies every T-7.6
/// acceptance 4 threshold (including hour-1 transient `full_ssd` before the
/// last-12h window and `<= 1.05x` RSS growth from hour 2 to hour 24).
fn passing_rows() -> Vec<Row> {
    let mut rows = Vec::new();
    // Mixed phase: 0s to 86400s (24h) in 1-hour steps (25 samples).
    for h in 0..=24u64 {
        rows.push(Row {
            phase: "mixed",
            elapsed_s: h * 3600,
            alive: 1,
            fatal: 0,
            rss_kb: if h < 2 { 100_000 } else { 100_000 + h * 200 }, // h2=100400, h24=104800 -> 1.0438x <= 1.05
            segs_free: 200,
            segs_pending: "4",
            full_ssd: if h < 4 { h } else { 3 }, // settles to 3 before last 12h (43200..86400)
            cache_segs: 50,
            err_corrupt: 0,
        });
    }
    // Durable-only phase: 0s to 7200s (2h) in 30-min steps (5 samples).
    for m in [0u64, 1800, 3600, 5400, 7200] {
        rows.push(Row {
            phase: "durable",
            elapsed_s: m,
            alive: 1,
            fatal: 0,
            rss_kb: 90_000,
            segs_free: 120,
            segs_pending: "2",
            full_ssd: 0,
            cache_segs: 0,
            err_corrupt: 0,
        });
    }
    rows
}

fn write_csv(dir: &Path, rows: &[Row]) -> PathBuf {
    let path = dir.join("soak.csv");
    let mut text = String::from(CSV_HEADER);
    text.push('\n');
    for r in rows {
        text.push_str(&r.to_csv());
        text.push('\n');
    }
    fs::write(&path, text).expect("write csv");
    path
}

fn run_soak_check(args: &[&str]) -> Output {
    let script = repo_root().join("scripts/soak.sh");
    Command::new("bash")
        .arg(&script)
        .arg("check")
        .args(args)
        .output()
        .expect("run scripts/soak.sh check")
}

#[test]
fn soak_check_passes_valid_24h_mixed_and_2h_durable_csv() {
    let dir = temp_dir("pass");
    let csv = write_csv(&dir, &passing_rows());
    let out = run_soak_check(&[csv.to_str().expect("utf8")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected PASS, got {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    assert!(stdout.contains("SOAK CHECK PASS"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn soak_check_fails_and_names_rss_growth() {
    let dir = temp_dir("rss_growth");
    let mut rows = passing_rows();
    // Hour 2 RSS is 100_400; bump hour 24 to 106_000 (> 1.05x).
    for r in &mut rows {
        if r.phase == "mixed" && r.elapsed_s == 24 * 3600 {
            r.rss_kb = 106_000;
        }
    }
    let csv = write_csv(&dir, &rows);
    let out = run_soak_check(&[csv.to_str().expect("utf8")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("FAIL: rss_growth"), "{stdout}");
    assert!(
        stdout.contains("SOAK CHECK FAIL (1 failed: rss_growth)"),
        "{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn soak_check_fails_and_names_mixed_full_ssd_increased() {
    let dir = temp_dir("mixed_full_ssd");
    let mut rows = passing_rows();
    for r in &mut rows {
        if r.phase == "mixed" && r.elapsed_s >= 20 * 3600 {
            r.full_ssd = 4;
        }
    }
    let csv = write_csv(&dir, &rows);
    let out = run_soak_check(&[csv.to_str().expect("utf8")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("FAIL: mixed_full_ssd_increased"),
        "{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn soak_check_fails_and_names_cache_segs_empty() {
    let dir = temp_dir("cache_empty");
    let mut rows = passing_rows();
    for r in &mut rows {
        if r.phase == "mixed" && r.elapsed_s == 18 * 3600 {
            r.cache_segs = 0;
        }
    }
    let csv = write_csv(&dir, &rows);
    let out = run_soak_check(&[csv.to_str().expect("utf8")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("FAIL: cache_segs_empty"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn soak_check_fails_and_names_durable_full_ssd_increased() {
    let dir = temp_dir("durable_full_ssd");
    let mut rows = passing_rows();
    for r in &mut rows {
        if r.phase == "durable" && r.elapsed_s >= 3600 {
            r.full_ssd = 1;
        }
    }
    let csv = write_csv(&dir, &rows);
    let out = run_soak_check(&[csv.to_str().expect("utf8")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("FAIL: durable_full_ssd_increased"),
        "{stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn soak_check_reports_multiple_failures_together() {
    let dir = temp_dir("multi_fail");
    let mut rows = passing_rows();
    // Truncate mixed phase at 10h, inject dead sample, fatal, err_corrupt,
    // and drop durable phase completely.
    rows.retain(|r| r.phase == "mixed" && r.elapsed_s <= 10 * 3600);
    rows[5].alive = 0;
    rows[6].fatal = 1;
    rows[7].err_corrupt = 2;
    rows[8].cache_segs = 0;
    let csv = write_csv(&dir, &rows);
    let out = run_soak_check(&[csv.to_str().expect("utf8")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    for expected in [
        "FAIL: server_alive",
        "FAIL: no_fatal",
        "FAIL: no_err_corrupt",
        "FAIL: mixed_duration",
        "FAIL: cache_segs_empty",
        "FAIL: durable_phase_missing",
    ] {
        assert!(
            stdout.contains(expected),
            "missing `{expected}` in:\n{stdout}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn soak_check_validates_verify_output_and_names_lost_old_wrong() {
    let dir = temp_dir("verify_file");
    let csv = write_csv(&dir, &passing_rows());
    let verify_ok = dir.join("verify-ok.txt");
    fs::write(
        &verify_ok,
        "checked=1000000\nok=1000000\nlost=0\nold=0\nwrong=0\ncorrupt=0\nerrors=0\n",
    )
    .expect("write verify ok");

    let out = run_soak_check(&[
        csv.to_str().expect("utf8"),
        "--verify",
        verify_ok.to_str().expect("utf8"),
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("SOAK CHECK PASS"), "{stdout}");

    let verify_bad = dir.join("verify-bad.txt");
    fs::write(
        &verify_bad,
        "checked=500\nok=496\nlost=1\nold=2\nwrong=1\ncorrupt=0\nerrors=0\n",
    )
    .expect("write verify bad");

    let out_bad = run_soak_check(&[
        csv.to_str().expect("utf8"),
        "--verify",
        verify_bad.to_str().expect("utf8"),
    ]);
    let stdout_bad = String::from_utf8_lossy(&out_bad.stdout);
    assert_eq!(out_bad.status.code(), Some(1), "{stdout_bad}");
    for expected in [
        "FAIL: verify_sample_size",
        "FAIL: verify_lost",
        "FAIL: verify_old",
        "FAIL: verify_wrong",
    ] {
        assert!(
            stdout_bad.contains(expected),
            "missing `{expected}` in:\n{stdout_bad}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bench_h4_refuses_when_disk_space_is_insufficient() {
    let script = repo_root().join("scripts/bench.sh");
    let out = Command::new("bash")
        .arg(&script)
        .arg("h4")
        .env("H4_SHARD_GB", "999999")
        .output()
        .expect("run scripts/bench.sh h4");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected exit 3 (INCONCLUSIVE)\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("H4=INCONCLUSIVE reason=disk_too_small"),
        "{stdout}"
    );
}

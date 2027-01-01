//! Physical drive fsync floor measurement (`docs/stages/stage-9.md`, T-9.4
//! acceptance item 1).
//!
//! Writes `block_size` bytes (default 4 KiB) with `O_DIRECT` followed by
//! `fdatasync`, repeated `iters` times (default 100,000), and reports p50,
//! p99, and p99.9 latency in microseconds. Supports both:
//! - `fallocate`: a freshly allocated area (`fallocate`) that has never been
//!   written yet (matching D0 log appends into a formatted shard file);
//! - `overwrite`: an area that has been written and synced before.
//!
//! Uses [`emberkv_buf::AlignedBuf`] and the safe wrappers in
//! [`emberkv_uring::sys`]. Contains no `unsafe` and does not call `libc`.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use emberkv_buf::{AlignedBuf, ALIGN};
use emberkv_uring::sys;

use crate::hist::Histogram;
use crate::report::format_us;
use crate::BenchError;

/// Default number of write + `fdatasync` iterations (T-9.4 acceptance item 1).
pub const DEFAULT_ITERS: u64 = 100_000;
/// Default write size in bytes: 4 KiB (`ALIGN`).
pub const DEFAULT_BLOCK_SIZE: usize = ALIGN;
/// Maximum allowed write size in bytes (16 MiB).
pub const MAX_BLOCK_SIZE: usize = 16 * 1024 * 1024;
/// Chunk size used when pre-writing a file for standalone `overwrite` mode.
const PREFILL_CHUNK_BYTES: usize = 1024 * 1024;

/// Which area(s) `fsync-floor` measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloorMode {
    /// Measure freshly `fallocate`d unwritten blocks first, then overwrite those
    /// same now-written blocks.
    Both,
    /// Measure freshly `fallocate`d blocks that have never been written yet.
    Fallocate,
    /// Pre-write and sync the whole area, then measure overwrites of it.
    Overwrite,
}

impl FloorMode {
    pub fn parse(s: &str) -> Result<FloorMode, String> {
        match s.to_ascii_lowercase().as_str() {
            "both" => Ok(FloorMode::Both),
            "fallocate" => Ok(FloorMode::Fallocate),
            "overwrite" => Ok(FloorMode::Overwrite),
            other => Err(format!(
                "--mode: `{other}` is not one of both, fallocate, overwrite"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FloorMode::Both => "both",
            FloorMode::Fallocate => "fallocate",
            FloorMode::Overwrite => "overwrite",
        }
    }
}

/// Configuration for `emberkv-bench fsync-floor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsyncFloorCfg {
    /// Path of the new regular file to create (must not already exist).
    pub file: PathBuf,
    /// Which area(s) to measure.
    pub mode: FloorMode,
    /// Number of sequential `write + fdatasync` iterations per pass.
    pub iters: u64,
    /// Bytes written per iteration; a non-zero multiple of `ALIGN` (4096).
    pub block_size: usize,
    /// Fall back to buffered I/O when the file system refuses `O_DIRECT`.
    pub allow_buffered: bool,
    /// Keep the created file after the run instead of deleting it.
    pub keep_file: bool,
    /// Optional path for a `[params]`/`[result]` text report.
    pub out_path: Option<PathBuf>,
}

/// Metrics of one `write + fdatasync` pass.
#[derive(Debug, Clone, PartialEq)]
pub struct PassResult {
    pub iters: u64,
    pub elapsed_s: f64,
    pub ops_per_s: f64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
}

/// Output of [`run_fsync_floor`].
#[derive(Debug, Clone, PartialEq)]
pub struct FsyncFloorResult {
    pub mode: FloorMode,
    pub iters: u64,
    pub block_size: usize,
    pub o_direct: bool,
    pub overwrite: Option<PassResult>,
    pub fallocate: Option<PassResult>,
}

impl FsyncFloorResult {
    /// Key-value lines printed to stdout.
    pub fn lines(&self) -> Vec<(&'static str, String)> {
        let mut lines = vec![
            ("mode", self.mode.as_str().to_string()),
            ("iters", self.iters.to_string()),
            ("block_size", self.block_size.to_string()),
            ("o_direct", self.o_direct.to_string()),
        ];
        match self.mode {
            FloorMode::Both => {
                if let Some(ow) = &self.overwrite {
                    lines.push(("overwrite_elapsed_s", format!("{:.6}", ow.elapsed_s)));
                    lines.push(("overwrite_ops_per_s", format!("{:.0}", ow.ops_per_s)));
                    lines.push(("overwrite_p50_us", format_us(ow.p50_us)));
                    lines.push(("overwrite_p99_us", format_us(ow.p99_us)));
                    lines.push(("overwrite_p999_us", format_us(ow.p999_us)));
                }
                if let Some(fa) = &self.fallocate {
                    lines.push(("fallocate_elapsed_s", format!("{:.6}", fa.elapsed_s)));
                    lines.push(("fallocate_ops_per_s", format!("{:.0}", fa.ops_per_s)));
                    lines.push(("fallocate_p50_us", format_us(fa.p50_us)));
                    lines.push(("fallocate_p99_us", format_us(fa.p99_us)));
                    lines.push(("fallocate_p999_us", format_us(fa.p999_us)));
                }
            }
            FloorMode::Fallocate => {
                if let Some(fa) = &self.fallocate {
                    lines.push(("elapsed_s", format!("{:.6}", fa.elapsed_s)));
                    lines.push(("ops_per_s", format!("{:.0}", fa.ops_per_s)));
                    lines.push(("p50_us", format_us(fa.p50_us)));
                    lines.push(("p99_us", format_us(fa.p99_us)));
                    lines.push(("p999_us", format_us(fa.p999_us)));
                }
            }
            FloorMode::Overwrite => {
                if let Some(ow) = &self.overwrite {
                    lines.push(("elapsed_s", format!("{:.6}", ow.elapsed_s)));
                    lines.push(("ops_per_s", format!("{:.0}", ow.ops_per_s)));
                    lines.push(("p50_us", format_us(ow.p50_us)));
                    lines.push(("p99_us", format_us(ow.p99_us)));
                    lines.push(("p999_us", format_us(ow.p999_us)));
                }
            }
        }
        lines
    }

    /// Renders a `[params]`/`[result]` text report for `--out`.
    pub fn render_report(&self, cfg: &FsyncFloorCfg) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "[params]");
        let _ = writeln!(s, "command=fsync-floor");
        let _ = writeln!(s, "file={}", cfg.file.display());
        let _ = writeln!(s, "mode={}", cfg.mode.as_str());
        let _ = writeln!(s, "iters={}", cfg.iters);
        let _ = writeln!(s, "block_size={}", cfg.block_size);
        let _ = writeln!(s, "allow_buffered={}", cfg.allow_buffered);
        let _ = writeln!(s, "keep_file={}", cfg.keep_file);
        let _ = writeln!(s, "[result]");
        for (k, v) in self.lines() {
            let _ = writeln!(s, "{k}={v}");
        }
        s
    }
}

/// Validates `cfg` and returns the total file length in bytes.
pub fn validate_cfg(cfg: &FsyncFloorCfg) -> Result<u64, BenchError> {
    if cfg.file.as_os_str().is_empty() {
        return Err(BenchError::Usage("--file must not be empty".into()));
    }
    if cfg.iters == 0 {
        return Err(BenchError::Usage("--iters must be at least 1".into()));
    }
    if cfg.block_size == 0
        || !cfg.block_size.is_multiple_of(ALIGN)
        || cfg.block_size > MAX_BLOCK_SIZE
    {
        return Err(BenchError::Usage(format!(
            "--block-size must be a non-zero multiple of {ALIGN} up to {MAX_BLOCK_SIZE}"
        )));
    }
    let total = cfg
        .iters
        .checked_mul(cfg.block_size as u64)
        .filter(|&n| n <= i64::MAX as u64)
        .ok_or_else(|| {
            BenchError::Usage("--iters * --block-size exceeds the largest file offset".into())
        })?;
    Ok(total)
}

/// Deletes the newly created test file when dropped unless `keep` is set.
struct TempFileGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Opens an existing file with `O_DIRECT` via [`sys::open_shard_file`],
/// returning whether `O_DIRECT` is active. Falls back to buffered I/O only
/// when `allow_buffered` is true and the kernel refused `O_DIRECT`.
fn open_direct_tracking(path: &Path, allow_buffered: bool) -> io::Result<(File, bool)> {
    match sys::open_shard_file(path, false) {
        Ok(file) => Ok((file, true)),
        Err(err) if allow_buffered && err.to_string().contains("O_DIRECT") => {
            let file = sys::open_shard_file(path, true)?;
            Ok((file, false))
        }
        Err(err) => Err(err),
    }
}

/// Writes the whole aligned slice at `offset`, retrying only on `EINTR` and
/// failing on any short write.
fn write_exact_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    loop {
        match file.write_at(buf, offset) {
            Ok(n) if n == buf.len() => return Ok(()),
            Ok(n) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!(
                        "short write at offset {offset}: wrote {n} of {} bytes",
                        buf.len()
                    ),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// Pre-writes every byte of `[0, total_bytes)` using aligned writes and syncs,
/// converting all `fallocate`d unwritten extents into written extents.
fn prefill_written_area(file: &File, total_bytes: u64, block_size: usize) -> io::Result<()> {
    let chunk_blocks = (PREFILL_CHUNK_BYTES / block_size).max(1);
    let max_chunk = chunk_blocks * block_size;
    let chunk_len = usize::try_from(total_bytes.min(max_chunk as u64)).unwrap_or(max_chunk);
    let mut chunk = AlignedBuf::zeroed(chunk_len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot allocate aligned prefill buffer of {chunk_len} bytes"),
        )
    })?;
    chunk.as_mut_slice().fill(0xA5);

    let mut offset = 0u64;
    while offset < total_bytes {
        let remaining = total_bytes - offset;
        let to_write = usize::try_from(remaining.min(chunk.len() as u64)).unwrap_or(chunk.len());
        write_exact_at(file, &chunk.as_slice()[..to_write], offset)?;
        offset += to_write as u64;
    }
    file.sync_all()
}

/// Runs one sequential `iters * (pwrite + fdatasync)` pass and records
/// per-operation latency in a [`Histogram`].
fn run_pass(
    file: &File,
    buf: &mut AlignedBuf,
    iters: u64,
    block_size: usize,
    pass_tag: u64,
) -> io::Result<PassResult> {
    let mut hist = Histogram::new();
    let total_start = Instant::now();
    for i in 0..iters {
        // Stamp distinct non-zero metadata before timing starts so storage
        // layers cannot trivially elide repeated identical blocks.
        buf.as_mut_slice()[..8].copy_from_slice(&pass_tag.to_le_bytes());
        buf.as_mut_slice()[8..16].copy_from_slice(&i.to_le_bytes());
        let offset = i * block_size as u64;
        let t0 = Instant::now();
        write_exact_at(file, buf.as_slice(), offset)?;
        file.sync_data()?;
        let nanos = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        hist.record(nanos);
    }
    Ok(pass_result(
        &hist,
        iters,
        total_start.elapsed().as_secs_f64(),
    ))
}

fn pass_result(hist: &Histogram, iters: u64, elapsed_s: f64) -> PassResult {
    let ops_per_s = if elapsed_s > 0.0 {
        iters as f64 / elapsed_s
    } else {
        0.0
    };
    let us = |p: f64| {
        hist.known_percentile(p)
            .map_or(f64::INFINITY, |n| n as f64 / 1000.0)
    };
    PassResult {
        iters,
        elapsed_s,
        ops_per_s,
        p50_us: us(50.0),
        p99_us: us(99.0),
        p999_us: us(99.9),
    }
}

/// Executes `emberkv-bench fsync-floor`.
///
/// Creates a brand-new regular file with `O_CREAT | O_EXCL` (`create_new(true)`),
/// so an existing file, symlink, directory, or block device is never opened or
/// overwritten.
pub fn run_fsync_floor(cfg: &FsyncFloorCfg) -> Result<FsyncFloorResult, BenchError> {
    let total_bytes = validate_cfg(cfg)?;

    // Atomic create_new prevents ever clobbering an existing file or device.
    let setup_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&cfg.file)
        .map_err(|e| {
            BenchError::Failed(format!(
                "cannot create new file {}: {e}",
                cfg.file.display()
            ))
        })?;
    let _guard = TempFileGuard {
        path: cfg.file.clone(),
        keep: cfg.keep_file,
    };

    sys::allocate(&setup_file, total_bytes).map_err(|e| {
        BenchError::Failed(format!(
            "fallocate({total_bytes}) on {} failed: {e}",
            cfg.file.display()
        ))
    })?;
    setup_file.sync_all().map_err(|e| {
        BenchError::Failed(format!("sync_all on {} failed: {e}", cfg.file.display()))
    })?;
    drop(setup_file);

    let (file, o_direct) = open_direct_tracking(&cfg.file, cfg.allow_buffered).map_err(|e| {
        BenchError::Failed(format!(
            "cannot open {} with O_DIRECT: {e}",
            cfg.file.display()
        ))
    })?;

    let mut buf = AlignedBuf::zeroed(cfg.block_size).ok_or_else(|| {
        BenchError::Failed(format!(
            "cannot allocate aligned buffer of {} bytes",
            cfg.block_size
        ))
    })?;
    // Non-zero body bytes; the first 16 bytes are updated each iteration.
    buf.as_mut_slice().fill(0x5A);

    let (fallocate, overwrite) = match cfg.mode {
        FloorMode::Fallocate => {
            let fa = run_pass(&file, &mut buf, cfg.iters, cfg.block_size, 1)
                .map_err(|e| BenchError::Failed(format!("fallocate pass failed: {e}")))?;
            (Some(fa), None)
        }
        FloorMode::Overwrite => {
            prefill_written_area(&file, total_bytes, cfg.block_size)
                .map_err(|e| BenchError::Failed(format!("overwrite prefill failed: {e}")))?;
            let ow = run_pass(&file, &mut buf, cfg.iters, cfg.block_size, 2)
                .map_err(|e| BenchError::Failed(format!("overwrite pass failed: {e}")))?;
            (None, Some(ow))
        }
        FloorMode::Both => {
            // Run the freshly fallocated (unwritten) pass first so every block
            // transitions from unwritten -> written during pass 1, leaving the
            // entire area written and synced for the overwrite pass right after.
            let fa = run_pass(&file, &mut buf, cfg.iters, cfg.block_size, 1)
                .map_err(|e| BenchError::Failed(format!("fallocate pass failed: {e}")))?;
            let ow = run_pass(&file, &mut buf, cfg.iters, cfg.block_size, 2)
                .map_err(|e| BenchError::Failed(format!("overwrite pass failed: {e}")))?;
            (Some(fa), Some(ow))
        }
    };

    drop(file);

    let result = FsyncFloorResult {
        mode: cfg.mode,
        iters: cfg.iters,
        block_size: cfg.block_size,
        o_direct,
        overwrite,
        fallocate,
    };

    if let Some(out_path) = &cfg.out_path {
        fs::write(out_path, result.render_report(cfg)).map_err(|e| {
            BenchError::Failed(format!(
                "cannot write result file {}: {e}",
                out_path.display()
            ))
        })?;
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!(
                    "emberkv-bench-fsync-floor-{name}-{}-{id}",
                    std::process::id()
                ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fsync_floor_mode_parsing() {
        assert_eq!(FloorMode::parse("both").unwrap(), FloorMode::Both);
        assert_eq!(FloorMode::parse("FALLOCATE").unwrap(), FloorMode::Fallocate);
        assert_eq!(FloorMode::parse("Overwrite").unwrap(), FloorMode::Overwrite);
        assert!(FloorMode::parse("other").is_err());
    }

    #[test]
    fn fsync_floor_rejects_bad_cfg() {
        let base = FsyncFloorCfg {
            file: PathBuf::from("probe.bin"),
            mode: FloorMode::Both,
            iters: 10,
            block_size: ALIGN,
            allow_buffered: false,
            keep_file: false,
            out_path: None,
        };
        assert_eq!(validate_cfg(&base).unwrap(), 10 * ALIGN as u64);

        let mut bad = base.clone();
        bad.file = PathBuf::new();
        assert!(matches!(validate_cfg(&bad), Err(BenchError::Usage(_))));

        let mut bad = base.clone();
        bad.iters = 0;
        assert!(matches!(validate_cfg(&bad), Err(BenchError::Usage(_))));

        for size in [0, 512, ALIGN + 1, MAX_BLOCK_SIZE + ALIGN] {
            let mut bad = base.clone();
            bad.block_size = size;
            assert!(matches!(validate_cfg(&bad), Err(BenchError::Usage(_))));
        }

        let mut bad = base;
        bad.iters = u64::MAX;
        assert!(matches!(validate_cfg(&bad), Err(BenchError::Usage(_))));
    }

    #[test]
    fn fsync_floor_reports_unmeasurable_percentiles() {
        let mut hist = Histogram::new();
        for _ in 0..95 {
            hist.record(50_000);
        }
        for _ in 0..5 {
            hist.record(101_000_000_000);
        }
        let result = FsyncFloorResult {
            mode: FloorMode::Fallocate,
            iters: 100,
            block_size: ALIGN,
            o_direct: true,
            overwrite: None,
            fallocate: Some(pass_result(&hist, 100, 505.0)),
        };
        let lines = result.lines();
        assert!(
            lines.contains(&("p99_us", "INCONCLUSIVE".into())),
            "{lines:?}"
        );
        assert!(
            lines.contains(&("p999_us", "INCONCLUSIVE".into())),
            "{lines:?}"
        );
        assert!(lines
            .iter()
            .any(|(name, v)| *name == "p50_us" && v.parse::<f64>().is_ok()));
    }

    #[test]
    fn fsync_floor_refuses_existing_file_without_modifying_it() {
        let dir = TempDir::new("existing");
        let path = dir.0.join("already-there.bin");
        fs::write(&path, b"keep-me").expect("write sentinel");

        let cfg = FsyncFloorCfg {
            file: path.clone(),
            mode: FloorMode::Fallocate,
            iters: 4,
            block_size: ALIGN,
            allow_buffered: true,
            keep_file: false,
            out_path: None,
        };
        let err = run_fsync_floor(&cfg).expect_err("must refuse existing file");
        assert!(matches!(err, BenchError::Failed(_)), "{err:?}");
        assert_eq!(fs::read(&path).expect("read sentinel"), b"keep-me");
    }

    #[test]
    fn fsync_floor_runs_both_passes_on_regular_file_and_cleans_up() {
        let dir = TempDir::new("both");
        let path = dir.0.join("floor.bin");
        let out_path = dir.0.join("floor.out");

        let cfg = FsyncFloorCfg {
            file: path.clone(),
            mode: FloorMode::Both,
            iters: 16,
            block_size: ALIGN,
            allow_buffered: true,
            keep_file: false,
            out_path: Some(out_path.clone()),
        };
        let res = run_fsync_floor(&cfg).expect("run fsync-floor both");
        assert!(!path.exists(), "temp file should be removed on exit");
        assert_eq!(res.iters, 16);
        assert_eq!(res.block_size, ALIGN);

        let fa = res.fallocate.as_ref().expect("fallocate pass");
        let ow = res.overwrite.as_ref().expect("overwrite pass");
        for pass in [fa, ow] {
            assert_eq!(pass.iters, 16);
            assert!(pass.elapsed_s > 0.0);
            assert!(pass.ops_per_s > 0.0);
            assert!(pass.p50_us >= 1.0);
            assert!(pass.p99_us >= pass.p50_us);
            assert!(pass.p999_us >= pass.p99_us);
        }

        let report = fs::read_to_string(&out_path).expect("read report");
        assert!(report.contains("[params]\ncommand=fsync-floor\n"));
        assert!(report.contains("mode=both\n"));
        assert!(report.contains("overwrite_p99_us="));
        assert!(report.contains("fallocate_p99_us="));
    }

    #[test]
    fn fsync_floor_standalone_overwrite_and_fallocate_modes() {
        let dir = TempDir::new("single");

        for (mode, name) in [
            (FloorMode::Fallocate, "fa.bin"),
            (FloorMode::Overwrite, "ow.bin"),
        ] {
            let path = dir.0.join(name);
            let cfg = FsyncFloorCfg {
                file: path.clone(),
                mode,
                iters: 8,
                block_size: 2 * ALIGN,
                allow_buffered: true,
                keep_file: true,
                out_path: None,
            };
            let res = run_fsync_floor(&cfg).expect("run single mode");
            assert!(path.exists(), "keep_file must preserve file");
            assert_eq!(
                fs::metadata(&path).expect("stat").len(),
                8 * (2 * ALIGN) as u64
            );
            let lines: Vec<&str> = res.lines().into_iter().map(|(k, _)| k).collect();
            assert!(lines.contains(&"ops_per_s"));
            assert!(lines.contains(&"p50_us"));
            assert!(lines.contains(&"p99_us"));
            assert!(lines.contains(&"p999_us"));
            assert_eq!(res.fallocate.is_some(), mode == FloorMode::Fallocate);
            assert_eq!(res.overwrite.is_some(), mode == FloorMode::Overwrite);
        }
    }
}

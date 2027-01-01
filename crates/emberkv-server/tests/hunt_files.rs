//! Real-file damaged-shard-file robustness tests (Area 2: damaged shard file).
//!
//! Creates a real small store under `CARGO_TARGET_TMPDIR` (`target/`) with `emberkv-server format`,
//! populates durable data, overwrites, deletes, SSD cache, and a checkpoint, captures both a clean
//! shutdown (`SIGTERM`) snapshot and a `kill -9` snapshot, then tests real file truncations,
//! extensions, bit flips, block zeroing, old-state block mixing, and valid-CRC absurd superblock
//! fields by starting `emberkv-server run --dir --allow-buffered` on each damaged copy.
//!
//! Every spawned child process is stopped only through its own `Child` handle, and all temporary
//! files under `target/` are removed on drop.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::{Class, Client, Status};
use emberkv_core::consts::{BLOCK, SB_SIZE, SEG_BASE, VAL_MAX};
use emberkv_core::superblock::{decode_superblock, encode_superblock};

const SERVER: &str = env!("CARGO_BIN_EXE_emberkv-server");
const TARGET_TMP: &str = env!("CARGO_TARGET_TMPDIR");
const WAIT: Duration = Duration::from_secs(15);

/// Small store: 24 MiB shard file (24 segments + 1 MiB header), 32 MiB RAM.
const SHARD_GB: &str = "0.0234375"; // 24 segments
const RAM_GB: &str = "0.03125"; // 32 segments (RAM_SEGS_MIN_SSD)
const MAX_KEYS: &str = "1000";

static SPAWN: Mutex<()> = Mutex::new(());

fn spawn_lock() -> MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn free_port() -> u16 {
    let _lock = spawn_lock();
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    l.local_addr().expect("addr").port()
}

struct Rng {
    s: [u64; 4],
}

impl Rng {
    fn new(seed: u64) -> Self {
        let mut sm = seed;
        let mut s = [0u64; 4];
        for w in &mut s {
            sm = sm.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = sm;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *w = z ^ (z >> 31);
        }
        Self { s }
    }

    fn next_u64(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    fn below(&mut self, n: u64) -> u64 {
        let threshold = n.wrapping_neg() % n;
        loop {
            let x = self.next_u64();
            if x >= threshold {
                return x % n;
            }
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = Path::new(TARGET_TMP).join(format!("hunt-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn shard0(&self) -> PathBuf {
        self.0.join("shard-000.dat")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RunningServer {
    child: Child,
    port: u16,
}

enum StartResult {
    Ready(RunningServer),
    Refused { code: Option<i32>, stderr: String },
}

impl RunningServer {
    fn spawn(dir: &Path, extra: &[&str]) -> StartResult {
        let port = free_port();
        let lock = spawn_lock();
        let mut child = Command::new(SERVER)
            .args([
                "run",
                "--dir",
                dir.to_str().expect("utf8 path"),
                "--port",
                &port.to_string(),
                "--ram-gb",
                RAM_GB,
                "--allow-buffered",
            ])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn server");
        drop(lock);

        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                let out = child.wait_with_output().expect("wait output");
                return StartResult::Refused {
                    code: status.code(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                };
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                if let Ok(mut c) = Client::connect("127.0.0.1", port) {
                    if c.stats(0).is_ok() {
                        return StartResult::Ready(RunningServer { child, port });
                    }
                }
            }
            assert!(Instant::now() < deadline, "server hung during startup");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn client(&self) -> Client {
        Client::connect("127.0.0.1", self.port).expect("client connect")
    }

    fn stop_clean(mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill -TERM");
        assert!(status.success());
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                assert_eq!(st.code(), Some(0), "clean stop exit code");
                return;
            }
            assert!(Instant::now() < deadline, "server hung on SIGTERM");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill_9(mut self) {
        self.child.kill().expect("kill -9 child");
        let _ = self.child.wait();
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn format_dir(dir: &Path) {
    let lock = spawn_lock();
    let out = Command::new(SERVER)
        .args([
            "format",
            "--dir",
            dir.to_str().expect("utf8"),
            "--shards",
            "1",
            "--shard-gb",
            SHARD_GB,
            "--max-keys",
            MAX_KEYS,
        ])
        .output()
        .expect("format");
    drop(lock);
    assert!(
        out.status.success(),
        "format failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stat_val(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("missing stat {name}"))
        .parse()
        .expect("u64")
}

/// Verifies every tracked key on a live server: any returned value must have been
/// written for that `(Class, key)` and cache GET must never return `ErrCorrupt`.
fn check_live_server(
    srv: &RunningServer,
    written: &BTreeMap<(u8, Vec<u8>), BTreeSet<Vec<u8>>>,
) -> Result<(), String> {
    let mut c = srv.client();
    for ((class_code, key), allowed) in written {
        let class = Class::from_code(*class_code).expect("valid class");
        let got = c.get(class, key).map_err(|e| format!("io error: {e}"))?;
        match got {
            Ok(Some(v)) => {
                if !allowed.contains(&v) {
                    return Err(format!(
                        "WRONG VALUE for ({class:?}, {key:?}): got {:?}, allowed {allowed:?}",
                        &v[..v.len().min(32)]
                    ));
                }
            }
            Ok(None) => {}
            Err(Status::ErrCorrupt) if class == Class::Durable => {}
            Err(other) => {
                return Err(format!(
                    "unexpected status {other:?} for ({class:?}, {key:?})"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn hunt_files_real_store_truncation_corruption_and_kill9_mix() {
    let base_dir = TempDir::new("base");
    format_dir(base_dir.path());

    let mut written: BTreeMap<(u8, Vec<u8>), BTreeSet<Vec<u8>>> = BTreeMap::new();
    let mut record = |c: &mut Client, class: Class, k: &[u8], v: &[u8], ttl: u32| {
        assert_eq!(c.put(class, k, v, ttl).expect("put io"), Ok(()));
        written
            .entry((class.code(), k.to_vec()))
            .or_default()
            .insert(v.to_vec());
    };

    // 1. Populate durable data + deletes + SSD cache + periodic checkpoint, then clean stop.
    let srv = match RunningServer::spawn(base_dir.path(), &["--ckpt-interval-s", "1"]) {
        StartResult::Ready(s) => s,
        StartResult::Refused { code, stderr } => {
            panic!("initial start failed ({code:?}): {stderr}")
        }
    };
    {
        let mut c = srv.client();
        for i in 0..10u32 {
            let k = format!("dur-{i:02}").into_bytes();
            let v = format!("v1-{i:02}").into_bytes();
            record(&mut c, Class::Durable, &k, &v, 0);
        }
        record(&mut c, Class::Durable, b"dur-00", b"v2-00", 0);
        assert_eq!(c.delete(Class::Durable, b"dur-03").expect("del"), Ok(()));
        // Spill 2 heated cache keys to SSD.
        record(&mut c, Class::Cache, b"hot-c7", b"cache-forever", 0);
        record(&mut c, Class::Cache, b"hot-c1", b"cache-ttl", 3600);
        assert_eq!(
            c.get(Class::Cache, b"hot-c7").expect("get"),
            Ok(Some(b"cache-forever".to_vec()))
        );
        assert_eq!(
            c.get(Class::Cache, b"hot-c1").expect("get"),
            Ok(Some(b"cache-ttl".to_vec()))
        );
        let big = vec![0x66; VAL_MAX];
        for i in 0..5_000u32 {
            let k = format!("pad-{i:05}").into_bytes();
            let _ = c.put(Class::Cache, &k, &big, 0).expect("pad put");
            if i % 256 == 255 && stat_val(&c.stats(0).expect("stats"), "ram_to_ssd") >= 2 {
                break;
            }
        }
    }
    srv.stop_clean();

    let clean_snap = base_dir.path().join("clean.snap");
    fs::copy(base_dir.shard0(), &clean_snap).expect("copy clean snap");
    let orig_len = fs::metadata(&clean_snap).expect("meta").len();

    // 2. Reopen warm, write more durable data, then kill -9.
    let srv = match RunningServer::spawn(base_dir.path(), &[]) {
        StartResult::Ready(s) => s,
        StartResult::Refused { code, stderr } => panic!("warm start failed ({code:?}): {stderr}"),
    };
    {
        let mut c = srv.client();
        record(&mut c, Class::Durable, b"dur-01", b"after-warm", 0);
        record(&mut c, Class::Durable, b"after-kill9", b"survived", 0);
        record(&mut c, Class::Cache, b"ram-after", b"lost-on-kill9", 0);
    }
    srv.kill_9();

    let kill9_snap = base_dir.path().join("kill9.snap");
    fs::copy(base_dir.shard0(), &kill9_snap).expect("copy kill9 snap");

    // 3. Truncation and extension cases must all be refused cleanly with a message.
    let work_dir = TempDir::new("work");
    for (label, target_len) in [
        ("trunc_0", 0u64),
        ("trunc_4095", 4095),
        ("trunc_4096", 4096),
        ("trunc_8191", 8191),
        ("trunc_8192", 8192),
        ("trunc_seg_base", SEG_BASE),
        ("trunc_mid_seg0", SEG_BASE + 12_345),
        ("trunc_minus_block", orig_len - u64::from(BLOCK)),
        ("extend_plus_block", orig_len + u64::from(BLOCK)),
    ] {
        fs::copy(&kill9_snap, work_dir.shard0()).expect("copy");
        let f = OpenOptions::new()
            .write(true)
            .open(work_dir.shard0())
            .expect("open");
        f.set_len(target_len).expect("set_len");
        drop(f);
        match RunningServer::spawn(work_dir.path(), &[]) {
            StartResult::Refused { code, stderr } => {
                assert_ne!(code, Some(0), "{label}: expected non-zero exit");
                assert!(!stderr.trim().is_empty(), "{label}: empty stderr");
            }
            StartResult::Ready(s) => {
                s.kill_9();
                panic!("{label}: server opened file of invalid length {target_len}");
            }
        }
    }

    // 4. Seeded real-file corruptions (bit flips, zeroed blocks, mixed clean/kill9 blocks,
    // valid-CRC mismatched ssd_segs).
    let mut rng = Rng::new(0xA2F1_0001_0000_0001);
    let clean_bytes = fs::read(&clean_snap).expect("read clean");
    let kill9_bytes = fs::read(&kill9_snap).expect("read kill9");

    // Collect non-zero block offsets to target mutations where real data lives.
    let active_offs: Vec<u64> = (0..(orig_len / u64::from(BLOCK)))
        .map(|b| b * u64::from(BLOCK))
        .filter(|&off| {
            let s = off as usize;
            kill9_bytes[s..s + BLOCK as usize].iter().any(|&x| x != 0)
        })
        .collect();

    for case in 0..12usize {
        let base_src = if case % 2 == 0 {
            &clean_bytes
        } else {
            &kill9_bytes
        };
        fs::write(work_dir.shard0(), base_src).expect("write work file");
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(work_dir.shard0())
            .expect("open work");

        match case % 4 {
            0 => {
                // Bit flip in an active block.
                let base_off = active_offs[rng.below(active_offs.len() as u64) as usize];
                let off = base_off + rng.below(u64::from(BLOCK));
                let mut b = [0u8; 1];
                f.read_exact_at(&mut b, off).expect("read");
                b[0] ^= 1 << rng.below(8);
                f.write_all_at(&b, off).expect("write");
            }
            1 => {
                // Zero an active block.
                let base_off = active_offs[rng.below(active_offs.len() as u64) as usize];
                f.write_all_at(&[0u8; BLOCK as usize], base_off)
                    .expect("zero");
            }
            2 => {
                // Mix a block from the other snapshot (clean <-> kill9).
                let other = if case % 2 == 0 {
                    &kill9_bytes
                } else {
                    &clean_bytes
                };
                let base_off = active_offs[rng.below(active_offs.len() as u64) as usize];
                let s = base_off as usize;
                f.write_all_at(&other[s..s + BLOCK as usize], base_off)
                    .expect("mix");
            }
            _ => {
                // Valid-CRC superblock with ssd_segs larger than file size -> must refuse.
                let mut sb_buf = [0u8; SB_SIZE as usize];
                f.read_exact_at(&mut sb_buf, 0).expect("read sb");
                if let Ok(mut sb) = decode_superblock(&sb_buf) {
                    sb.ssd_segs += 5;
                    sb.sb_seq += 10;
                    encode_superblock(&sb, &mut sb_buf);
                    f.write_all_at(&sb_buf, 0).expect("write sb");
                    f.write_all_at(&sb_buf, SB_SIZE).expect("write sb b");
                }
            }
        }
        drop(f);

        match RunningServer::spawn(work_dir.path(), &[]) {
            StartResult::Refused { code, stderr } => {
                assert_ne!(code, Some(0), "case {case}: expected non-zero exit");
                assert!(!stderr.trim().is_empty(), "case {case}: empty stderr");
                assert!(
                    !stderr.contains("panicked at"),
                    "case {case}: server panicked: {stderr}"
                );
            }
            StartResult::Ready(s) => {
                let check = check_live_server(&s, &written);
                s.stop_clean();
                if let Err(e) = check {
                    panic!("case {case}: live server violation: {e}");
                }
            }
        }
    }

    // Note: swapped superblocks (A <-> B) on a real file are tested deterministically in
    // `emberkv-sim/tests/hunt_damaged.rs::bug_h4_swapped_superblocks_overwrite_newer_copy_in_place`.
}

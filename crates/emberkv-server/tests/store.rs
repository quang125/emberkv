//! T-4.6 and T-8.1 acceptance: `emberkv-server format` and `run --dir` on real files,
//! the lock on the file, the checks of the superblock, and `kill -9` of a
//! server under write load.
//!
//! Every test makes its own directory under `CARGO_TARGET_TMPDIR` and removes
//! it when done. A test that starts a process takes the `SPAWN` lock around
//! choosing a port and spawning, as `ram_only.rs` does. A server is only ever
//! killed through the `Child` handle the test got when it spawned it.
//!
//! The long kill test is `#[ignore]`d; run it with
//! `cargo test --release -p emberkv-server --test store -- --ignored kill_9_200_rounds`.
//! Its size is set by environment variables, see [`KillCfg::from_env`].

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use emberkv_buf::AlignedBuf;
use emberkv_client::{Class, Client, Status};
use emberkv_core::api::{Action, Event, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, MAX_SSD_SEGS, NONE_U32,
    RAM_SEGS_MIN_SSD, SB_SIZE, SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{decode_superblock, Superblock};
use emberkv_core::types::Time;
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, PROTO_VER,
};
use emberkv_server::store::{open_store, shard_path};
use emberkv_server::StoreArgs;

#[path = "support/lock.rs"]
mod test_lock;
use test_lock::assert_lock_released;

#[path = "support/ports.rs"]
mod test_ports;
use test_ports::bind_consecutive;

const SERVER: &str = env!("CARGO_BIN_EXE_emberkv-server");
const TARGET_TMP: &str = env!("CARGO_TARGET_TMPDIR");

/// Longest to wait for a process to listen or exit.
const WAIT: Duration = Duration::from_secs(20);
/// Longest to wait for the shard to be ready once the server listens.
const READY_WITHIN: Duration = Duration::from_secs(20);
/// A lock that stays busy is given up after about this long (architecture 17).
const LOCK_RETRY: Duration = Duration::from_secs(5);

/// The size of every small store: 16 segments.
const SMALL_GB: &str = "0.015625";
const SMALL_SEGS: u32 = 16;
/// A store that can run: 64 segments.
const RUN_GB: &str = "0.0625";
const RUN_SEGS: u32 = 64;
/// RAM of every running server: 64 segments.
const RUN_RAM_GB: &str = "0.0625";
const MAX_KEYS: &str = "1000";
/// Buckets for `MAX_KEYS`: `ceil(1000 / 7)`.
const NBUCKETS: u32 = 143;

// Byte offsets of the superblock fields (`docs/formats.md` section 8.1).
const SB_AT_SHARD_ID: usize = 12;
const SB_AT_NSHARDS: usize = 14;
const SB_AT_STORE_ID: usize = 16;
const SB_AT_HASH_SEED: usize = 32;
const SB_AT_SEG_SIZE: usize = 40;
const SB_AT_BLOCK: usize = 44;
const SB_AT_SSD_SEGS: usize = 48;
const SB_AT_CKPT_LSN: usize = 80;
const SB_AT_CRC: usize = 4092;
const SB_LEN: usize = SB_SIZE as usize;

/// Held while a child process is started and while [`free_port`] or
/// [`free_port_range`] has its probe listeners open: a child forked in that
/// moment would inherit the listeners. Also tracks port ranges already handed
/// out in this test binary so concurrent multi-shard tests do not collide.
static SPAWN: Mutex<Vec<std::ops::Range<u16>>> = Mutex::new(Vec::new());

fn spawn_lock() -> MutexGuard<'static, Vec<std::ops::Range<u16>>> {
    SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn free_port() -> u16 {
    let mut used = spawn_lock();
    free_port_range_locked(&mut used, 1)
}

fn free_port_range(n: u16) -> u16 {
    let mut used = spawn_lock();
    free_port_range_locked(&mut used, n)
}

fn free_port_range_locked(used: &mut Vec<std::ops::Range<u16>>, n: u16) -> u16 {
    reserve_port_range_locked(used, n).1
}

fn reserve_port_range_locked(
    used: &mut Vec<std::ops::Range<u16>>,
    n: u16,
) -> (Vec<TcpListener>, u16) {
    for _ in 0..500 {
        let (listeners, base) = bind_consecutive(n);
        let Some(end) = base.checked_add(n) else {
            continue;
        };
        if used.iter().any(|r| base < r.end && r.start < end) {
            continue;
        }
        used.push(base..end);
        return (listeners, base);
    }
    panic!("cannot find {n} consecutive free ports");
}

// --- a directory of one test --------------------------------------------------

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let dir = Path::new(TARGET_TMP).join(format!("store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("make the test directory");
        TestDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn file(&self) -> PathBuf {
        shard_path(&self.0, 0)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// --- processes ----------------------------------------------------------------

struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn spawn_piped(args: &[&str]) -> Child {
    let lock = spawn_lock();
    let child = Command::new(SERVER)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the server binary");
    drop(lock);
    child
}

/// Runs the binary to its end.
fn run_to_end(args: &[&str]) -> Output {
    let out = spawn_piped(args).wait_with_output().expect("wait");
    Output {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into(),
        stderr: String::from_utf8_lossy(&out.stderr).into(),
    }
}

fn format_args<'a>(dir: &'a Path, gb: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut v = vec!["format", "--dir", dir.to_str().expect("utf-8 path")];
    v.extend_from_slice(&["--shards", "1", "--shard-gb", gb, "--max-keys", MAX_KEYS]);
    v.extend_from_slice(extra);
    v
}

fn format_cli(dir: &Path, gb: &str, extra: &[&str]) -> Output {
    run_to_end(&format_args(dir, gb, extra))
}

/// A running server; killed through its own handle when dropped.
struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(dir: &Path, extra: &[&str]) -> Server {
        Self::start_shards(dir, 1, RUN_RAM_GB, extra)
    }

    fn start_shards(dir: &Path, nshards: u16, ram_gb: &str, extra: &[&str]) -> Server {
        let mut lock = spawn_lock();
        let port = free_port_range_locked(&mut lock, nshards);
        let child = Command::new(SERVER)
            .args(["run", "--dir", dir.to_str().expect("utf-8 path")])
            .args(["--port", &port.to_string(), "--ram-gb", ram_gb])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn server");
        drop(lock);
        let mut server = Server { child, port };
        server.wait_listening_all(nshards);
        server
    }

    fn start_shards_taskset(
        cores: &[usize],
        dir: &Path,
        nshards: u16,
        ram_gb: &str,
        extra: &[&str],
    ) -> Server {
        let list = cores
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut lock = spawn_lock();
        let port = free_port_range_locked(&mut lock, nshards);
        let child = Command::new("taskset")
            .args(["-c", &list, SERVER])
            .args(["run", "--dir", dir.to_str().expect("utf-8 path")])
            .args(["--port", &port.to_string(), "--ram-gb", ram_gb])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn server under taskset");
        drop(lock);
        let mut server = Server { child, port };
        server.wait_listening_all(nshards);
        server
    }

    /// Waits until every shard port accepts a connection. A server that exits
    /// first is a failure: nobody retries for it.
    fn wait_listening_all(&mut self, nshards: u16) {
        let start = Instant::now();
        for id in 0..nshards {
            let port = self.port + id;
            while TcpStream::connect(("127.0.0.1", port)).is_err() {
                if let Some(status) = self.child.try_wait().expect("try_wait") {
                    let mut err = String::new();
                    if let Some(mut e) = self.child.stderr.take() {
                        let _ = e.read_to_string(&mut err);
                    }
                    panic!("server exited early with {status}: {err}");
                }
                assert!(start.elapsed() < WAIT, "shard {id} never listened");
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// A client of this server, once its shard answers requests.
    fn ready_client(&mut self) -> Client {
        self.ready_client_n(1)
    }

    /// A client of this server, once every shard answers requests.
    fn ready_client_n(&mut self, nshards: u16) -> Client {
        let start = Instant::now();
        loop {
            if let Ok(mut c) = Client::connect("127.0.0.1", self.port) {
                if (0..nshards).all(|id| c.stats(id).is_ok()) {
                    return c;
                }
            }
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                panic!("server exited while starting: {status}");
            }
            assert!(start.elapsed() < READY_WITHIN, "shards never became ready");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// `Child::kill` (SIGKILL) of this child, then `wait`.
    fn kill9(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// `SIGTERM` to this child only; the exit status within `WAIT`, and what it
    /// wrote to stderr.
    fn terminate(&mut self) -> (Option<i32>, String) {
        let pid = self.child.id().to_string();
        let status = {
            let _lock = spawn_lock();
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .expect("run kill")
        };
        assert!(status.success(), "kill -TERM failed");
        let start = Instant::now();
        let code = loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                break status.code();
            }
            assert!(start.elapsed() < WAIT, "server ignored SIGTERM");
            thread::sleep(Duration::from_millis(5));
        };
        let mut err = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        (code, err)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// --- the file -----------------------------------------------------------------

fn sb_at(file: &File, offset: u64) -> Result<Superblock, String> {
    let mut buf = [0; SB_LEN];
    file.read_exact_at(&mut buf, offset).expect("read");
    decode_superblock(&buf).map_err(|e| format!("{e:?}"))
}

/// Both superblocks of the shard file in `dir`.
fn superblocks(dir: &TestDir) -> (Superblock, Superblock) {
    let file = File::open(dir.file()).expect("open the shard file");
    let a = sb_at(&file, 0).expect("superblock A");
    let b = sb_at(&file, SB_SIZE).expect("superblock B");
    (a, b)
}

/// Every byte of `[from, to)` of `file` is 0.
fn assert_zero(file: &File, from: u64, to: u64) {
    const CHUNK: usize = 1 << 20;
    let mut buf = vec![0u8; CHUNK];
    let mut at = from;
    while at < to {
        let n = CHUNK.min((to - at) as usize);
        file.read_exact_at(&mut buf[..n], at).expect("read");
        if let Some(i) = buf[..n].iter().position(|&b| b != 0) {
            panic!("byte {} is {}, not 0", at + i as u64, buf[i]);
        }
        at += n as u64;
    }
}

fn segs_len(segs: u32) -> u64 {
    SEG_BASE + u64::from(segs) * u64::from(SEG_SIZE)
}

fn hex(bytes: &[u8], upper: bool) -> String {
    bytes
        .iter()
        .map(|b| {
            if upper {
                format!("{b:02X}")
            } else {
                format!("{b:02x}")
            }
        })
        .collect()
}

/// True when `store_id` shows in `text` in hex (all of it or its first 8 bytes).
fn shows_store_id(text: &str, store_id: &[u8; 16]) -> bool {
    [false, true].iter().any(|&upper| {
        text.contains(&hex(store_id, upper)) || text.contains(&hex(&store_id[..8], upper))
    })
}

fn now_s() -> u32 {
    u32::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after 1970")
            .as_secs(),
    )
    .expect("before 2106")
}

// === acceptance 1 and 2: format ===============================================

// Acceptance 1.
#[test]
fn format_makes_one_zeroed_file_of_the_exact_length_with_two_superblocks() {
    let dir = TestDir::new("format-layout");
    // The directory does not exist yet: `format` makes it.
    let target = dir.path().join("new").join("store");
    let before = now_s();
    let out = format_cli(&target, SMALL_GB, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("done"), "{}", out.stdout);
    let names: Vec<_> = fs::read_dir(&target)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["shard-000.dat"]);

    let path = shard_path(&target, 0);
    let file = File::open(&path).expect("open");
    assert_eq!(
        file.metadata().expect("stat").len(),
        segs_len(SMALL_SEGS),
        "SEG_BASE + ssd_segs * SEG_SIZE"
    );
    // Everything but the two superblocks reads as 0.
    assert_zero(&file, SB_SIZE * 2, segs_len(SMALL_SEGS));
    assert_eq!(
        file.metadata().expect("stat").mode() & 0o777,
        0o600,
        "format must create files with mode 0600"
    );

    let a = sb_at(&file, 0).expect("copy A");
    let b = sb_at(&file, SB_SIZE).expect("copy B");
    assert_eq!((a.sb_seq, b.sb_seq), (1, 2));
    // The same in every other field.
    assert_eq!(
        Superblock {
            sb_seq: 2,
            ..a.clone()
        },
        b
    );
    assert_eq!(a.shard_id, 0);
    assert_eq!(a.nshards, 1);
    assert_eq!(a.ssd_segs, SMALL_SEGS);
    assert_eq!(a.nbuckets, NBUCKETS);
    assert_eq!((a.epoch, a.clean, a.ckpt_lsn), (0, false, 0));
    assert_eq!(a.ckpt_first_seg, None);
    assert_eq!(a.d0_first_seg.0, 0);
    assert!(
        (before..=now_s()).contains(&a.wall_floor),
        "wall_floor {} is the clock at format",
        a.wall_floor
    );
    // The reserved bytes are 0 on disk, and the space between the copies and
    // the first segment too.
    let mut raw = [0u8; SB_LEN];
    file.read_exact_at(&mut raw, 0).expect("read");
    assert!(raw[65..72].iter().all(|&x| x == 0));
    assert!(raw[96..SB_AT_CRC].iter().all(|&x| x == 0));
    assert_eq!(
        u32::from_le_bytes(raw[72..76].try_into().expect("4 bytes")),
        NONE_U32
    );
    assert_zero(&file, 2 * SB_SIZE, SEG_BASE);
    assert!(!shows_store_id(&out.stdout, &a.store_id));
    assert!(!shows_store_id(&out.stderr, &a.store_id));
}

// Acceptance 1: `format` refuses a size no shard can have, before it touches
// anything.
#[test]
fn format_refuses_too_many_segments_and_does_nothing() {
    let dir = TestDir::new("format-too-big");
    let target = dir.path().join("never");
    // MAX_SSD_SEGS is 4 096 GiB; 5 000 GiB is over.
    let out = format_cli(&target, "5000", &[]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("segments"), "{}", out.stderr);
    assert!(!target.exists(), "the directory was made");
    assert_eq!(MAX_SSD_SEGS, 4_194_304, "the limit this test relies on");
    // Less than one segment, and a store that already stands, are refused too.
    let out = format_cli(&target, "0.0000001", &[]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(!target.exists());
    // Not a number: a usage error (2), nothing made.
    assert_eq!(format_cli(&target, "lots", &[]).code, Some(2));
    assert!(!target.exists());
}

#[test]
fn format_rejects_shard_counts_outside_1_to_1000() {
    let dir = TestDir::new("format-bad-shards");
    let target = dir.path().join("s");
    for bad in ["0", "1001"] {
        let mut args = format_args(&target, SMALL_GB, &[]);
        args[4] = bad;
        let out = run_to_end(&args);
        assert_eq!(out.code, Some(2), "{bad}: {}", out.stderr);
        assert!(out.stderr.contains("--shards"), "{bad}: {}", out.stderr);
        assert!(!target.exists(), "{bad} created the directory");
    }
}

// Acceptance 2.
#[test]
fn format_on_a_store_refuses_and_leaves_every_byte_alone() {
    let dir = TestDir::new("format-refuse");
    assert_eq!(format_cli(dir.path(), SMALL_GB, &[]).code, Some(0));
    let before = fs::read(dir.file()).expect("read");
    // The same size and another size.
    for gb in [SMALL_GB, "0.03125"] {
        let out = format_cli(dir.path(), gb, &[]);
        assert_eq!(out.code, Some(1), "{}", out.stderr);
        assert!(out.stderr.contains("--force"), "{}", out.stderr);
        assert_eq!(fs::read(dir.file()).expect("read"), before);
    }
    assert_eq!(fs::read_dir(dir.path()).expect("read_dir").count(), 1);
}

// Acceptance 2, and D-24: a new file, new ids, a zeroed segment area.
#[test]
fn force_replaces_the_store_with_a_new_zeroed_file_and_new_ids() {
    let dir = TestDir::new("format-force");
    assert_eq!(format_cli(dir.path(), SMALL_GB, &[]).code, Some(0));
    let (first, _) = superblocks(&dir);
    // Dirty the old file: the middle of the segment area and its last byte.
    let old = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.file())
        .expect("open");
    old.write_all_at(&[0xAA; 4096], segs_len(SMALL_SEGS) / 2)
        .expect("poke");
    old.write_all_at(&[0xBB], segs_len(SMALL_SEGS) - 1)
        .expect("poke");
    // `old` stays open, so its inode cannot be given to the new file.
    let old_ino = old.metadata().expect("stat").ino();

    let out = format_cli(dir.path(), SMALL_GB, &["--force"]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(!shows_store_id(&out.stdout, &first.store_id));
    let file = File::open(dir.file()).expect("open");
    let meta = file.metadata().expect("stat");
    assert_ne!(meta.ino(), old_ino, "the old file was written over");
    assert_eq!(meta.mode() & 0o777, 0o600, "forced file must be mode 0600");
    assert_eq!(meta.len(), segs_len(SMALL_SEGS));
    assert_zero(&file, SB_SIZE * 2, segs_len(SMALL_SEGS));
    let (a, b) = superblocks(&dir);
    assert_eq!((a.sb_seq, b.sb_seq), (1, 2));
    assert_ne!(a.store_id, first.store_id);
    assert_ne!(a.hash_seed, first.hash_seed);
    // The old file kept its bytes: it is another file.
    let mut byte = [0u8];
    old.read_exact_at(&mut byte, segs_len(SMALL_SEGS) - 1)
        .expect("read");
    assert_eq!(byte, [0xBB]);
}

// D-24: both ids come from the operating system and neither from the other.
#[test]
fn every_format_draws_a_new_store_id_and_a_new_seed_unrelated_to_it() {
    let dir = TestDir::new("format-ids");
    let mut ids = Vec::new();
    let mut seeds = Vec::new();
    for i in 0..5 {
        let extra: &[&str] = if i == 0 { &[] } else { &["--force"] };
        assert_eq!(format_cli(dir.path(), SMALL_GB, extra).code, Some(0));
        let (a, b) = superblocks(&dir);
        assert_eq!((a.store_id, a.hash_seed), (b.store_id, b.hash_seed));
        ids.push(a.store_id);
        seeds.push(a.hash_seed);
        let seed = a.hash_seed.to_le_bytes();
        let seed_be = a.hash_seed.to_be_bytes();
        for window in a.store_id.windows(8) {
            assert_ne!(window, seed, "the seed is a slice of the id");
            assert_ne!(window, seed_be, "the seed is a slice of the id");
        }
        assert_ne!(a.store_id, [0; 16]);
        assert_ne!(a.hash_seed, 0);
        // Neither is a small number or a clock reading.
        assert!(a.hash_seed > u64::from(u32::MAX));
    }
    for (i, id) in ids.iter().enumerate() {
        assert!(!ids[..i].contains(id), "store_id {i} repeats");
        assert!(!seeds[..i].contains(&seeds[i]), "hash_seed {i} repeats");
    }
}

// === acceptance 5: what `run` checks ==========================================

/// Rewrites both superblocks: `edit` changes the 4 096 bytes, the CRC is made
/// again.
fn patch_superblocks(path: &Path, edit: impl Fn(&mut [u8; SB_LEN])) {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open");
    for offset in [0, SB_SIZE] {
        let mut buf = [0; SB_LEN];
        file.read_exact_at(&mut buf, offset).expect("read");
        edit(&mut buf);
        let crc = crc32c(&buf[..SB_AT_CRC]);
        buf[SB_AT_CRC..].copy_from_slice(&crc.to_le_bytes());
        file.write_all_at(&buf, offset).expect("write");
    }
}

/// CRC32C (Castagnoli), bit by bit: a second opinion on the one in the core.
fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn store_args(dir: &Path, ram_segs: u32) -> StoreArgs {
    StoreArgs {
        dir: dir.to_path_buf(),
        port: 1,
        ram_gb: f64::from(ram_segs) / 1024.0,
        allow_buffered: false,
        pin: false,
        wall_scale: 1,
        no_ttl_classes: false,
        ckpt_d0_mb: None,
        ckpt_interval_s: None,
    }
}

/// A formatted store of `RUN_SEGS` segments in its own directory.
fn run_store_dir(name: &str) -> TestDir {
    let dir = TestDir::new(name);
    assert_eq!(format_cli(dir.path(), RUN_GB, &[]).code, Some(0));
    dir
}

/// The reason `open_store` refuses, or a failure of the test when it opens.
#[track_caller]
fn refusal(dir: &TestDir, ram_segs: u32) -> String {
    match open_store(&store_args(dir.path(), ram_segs)) {
        Ok(_) => panic!("the store opened"),
        Err(reason) => reason,
    }
}

#[test]
fn an_unchanged_store_opens_with_its_own_config_and_hello() {
    let dir = run_store_dir("open-ok");
    let (sb, _) = superblocks(&dir);
    let [opened]: [_; 1] = open_store(&store_args(dir.path(), RAM_SEGS_MIN_SSD))
        .expect("opens")
        .try_into()
        .expect("one shard");
    assert_eq!(opened.cfg.shard_id, 0);
    assert_eq!(opened.cfg.nshards, 1);
    assert!(!opened.cfg.ram_only);
    assert_eq!(opened.cfg.hash_seed, sb.hash_seed);
    assert_eq!(opened.cfg.nbuckets, NBUCKETS);
    assert_eq!(opened.cfg.ram_segs, RAM_SEGS_MIN_SSD);
    assert_eq!(
        opened.hello,
        Hello {
            proto_ver: PROTO_VER,
            shard_id: 0,
            nshards: 1,
            hash_seed: sb.hash_seed,
            key_max: 255,
            val_max: 8192,
        }
    );
    assert_eq!(
        opened.file.metadata().expect("stat").len(),
        segs_len(RUN_SEGS)
    );
    // The lock goes with the file: nothing else gets it until this is dropped.
    let other = File::open(dir.file()).expect("open");
    assert!(
        matches!(other.try_lock(), Err(fs::TryLockError::WouldBlock)),
        "the file is not locked"
    );
    drop(opened);
    assert_lock_released(&dir.file());
}

#[test]
fn an_empty_directory_asks_for_format() {
    let dir = TestDir::new("open-empty");
    let reason = refusal(&dir, 64);
    assert!(reason.contains("format"), "{reason}");
}

/// Inverts one byte. The ids in a superblock are random, so writing a fixed value over
/// one of their bytes changes nothing once in 256 runs.
fn flip_byte(file: &File, at: u64) {
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).expect("peek");
    file.write_all_at(&[!byte[0]], at).expect("poke");
}

#[test]
fn one_good_superblock_is_enough_and_two_bad_ones_are_not() {
    let dir = run_store_dir("open-copies");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.file())
        .expect("open");
    // Copy B damaged: A is used. Then A damaged too.
    flip_byte(&file, SB_SIZE + 20);
    assert!(open_store(&store_args(dir.path(), 64)).is_ok());
    flip_byte(&file, 20);
    let reason = refusal(&dir, 64);
    assert!(reason.contains("no valid superblock"), "{reason}");
    assert!(
        reason.contains("copy A") && reason.contains("copy B"),
        "{reason}"
    );
    // Both zeroed.
    file.write_all_at(&[0; 2 * SB_LEN], 0).expect("poke");
    assert!(refusal(&dir, 64).contains("no valid superblock"));
}

#[test]
fn a_superblock_patched_with_a_right_crc_still_opens() {
    // The control of the tests below: `patch_superblocks` itself is sound.
    let dir = run_store_dir("open-patch-id");
    patch_superblocks(&dir.file(), |_| {});
    assert!(open_store(&store_args(dir.path(), 64)).is_ok());
}

#[test]
fn another_seg_size_or_block_is_refused() {
    for (name, at, value) in [
        ("seg", SB_AT_SEG_SIZE, SEG_SIZE * 2),
        ("seg-half", SB_AT_SEG_SIZE, SEG_SIZE / 2),
        ("block", SB_AT_BLOCK, BLOCK * 2),
        ("block-half", SB_AT_BLOCK, BLOCK / 2),
    ] {
        let dir = run_store_dir(&format!("open-limits-{name}"));
        patch_superblocks(&dir.file(), |b| {
            b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        });
        let reason = refusal(&dir, 64);
        assert!(reason.contains("no valid superblock"), "{name}: {reason}");
        assert!(
            reason.contains("seg_size or block"),
            "{name}: the reason is not named: {reason}"
        );
    }
}

#[test]
fn ssd_segs_above_the_limit_is_refused() {
    let dir = run_store_dir("open-ssd-segs");
    patch_superblocks(&dir.file(), |b| {
        b[SB_AT_SSD_SEGS..SB_AT_SSD_SEGS + 4].copy_from_slice(&(MAX_SSD_SEGS + 1).to_le_bytes());
    });
    assert!(refusal(&dir, 64).contains("no valid superblock"));
}

#[test]
fn a_superblock_of_another_shard_than_the_file_name_is_refused() {
    let dir = run_store_dir("open-shard-id");
    patch_superblocks(&dir.file(), |b| {
        b[SB_AT_SHARD_ID..SB_AT_SHARD_ID + 2].copy_from_slice(&1u16.to_le_bytes());
    });
    let reason = refusal(&dir, 64);
    assert!(reason.contains("shard 1"), "{reason}");
    assert!(reason.contains("file name"), "{reason}");
    // The same file under the name of shard 1 and a superblock that says 0.
    let dir = run_store_dir("open-renamed");
    fs::rename(dir.file(), shard_path(dir.path(), 1)).expect("rename");
    let reason = refusal(&dir, 64);
    assert!(reason.contains("shard 0"), "{reason}");
}

// Finding 2: `shard_id >= nshards` must be refused by both `check_store` and
// `Shard::open` before anything is written.
#[test]
fn a_superblock_with_shard_id_at_or_above_nshards_is_refused() {
    let dir = run_store_dir("open-shard-oob");
    patch_superblocks(&dir.file(), |b| {
        b[SB_AT_SHARD_ID..SB_AT_SHARD_ID + 2].copy_from_slice(&1u16.to_le_bytes());
    });
    let shard1 = shard_path(dir.path(), 1);
    fs::rename(dir.file(), &shard1).expect("rename to shard-001.dat");
    let reason = refusal(&dir, 64);
    assert!(
        reason.contains("shard_id 1") && reason.contains("1 shards"),
        "{reason}"
    );

    let raw = fs::read(&shard1).expect("read shard file");
    let cfg = ShardConfig {
        shard_id: 1,
        ram_segs: 64,
        ram_only: false,
        nshards: 1,
        hash_seed: 0,
        nbuckets: NBUCKETS,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    };
    let now = Time {
        mono_ns: 0,
        wall_s: 1,
    };
    let mut actions = Vec::new();
    let mut shard = Shard::open(cfg, now, &mut actions);
    let mut fatal = false;
    while let Some(action) = actions.first().cloned() {
        actions.remove(0);
        match action {
            Action::Read { io, offset, len } => {
                let mut buf = AlignedBuf::zeroed(len as usize).expect("aligned buf");
                let from = offset as usize;
                buf.as_mut_slice()
                    .copy_from_slice(&raw[from..from + len as usize]);
                shard.handle(
                    now,
                    Event::ReadDone {
                        io,
                        result: Ok(buf),
                    },
                    &mut actions,
                );
            }
            Action::Write { .. } => {
                panic!("Shard::open wrote to a store with shard_id >= nshards")
            }
            Action::Fatal { .. } => {
                fatal = true;
                break;
            }
            other => panic!("unexpected action {other:?}"),
        }
    }
    assert!(
        fatal,
        "Shard::open must fail fatally for shard_id >= nshards"
    );
}

#[test]
fn open_store_ignores_a_leftover_temporary_file() {
    let dir = run_store_dir("open-with-temp");
    fs::write(dir.path().join(".shard-000-99999.tmp"), b"leftover").expect("write temp");
    let _no_spawn = spawn_lock();
    assert!(open_store(&store_args(dir.path(), RAM_SEGS_MIN_SSD)).is_ok());
}

#[test]
fn nshards_must_be_the_number_of_files() {
    // The superblock counts two shards, the directory holds one file.
    let dir = run_store_dir("open-nshards");
    patch_superblocks(&dir.file(), |b| {
        b[SB_AT_NSHARDS..SB_AT_NSHARDS + 2].copy_from_slice(&2u16.to_le_bytes());
    });
    let reason = refusal(&dir, 64);
    assert!(
        reason.contains("2 shards") && reason.contains("1 "),
        "{reason}"
    );
    // The superblock counts one shard, the directory holds two files.
    let dir = run_store_dir("open-extra-file");
    fs::copy(dir.file(), shard_path(dir.path(), 1)).expect("copy");
    let reason = refusal(&dir, 64);
    assert!(
        reason.contains("1 shards") && reason.contains("2 "),
        "{reason}"
    );
    // The counts match, but the second file claims to be shard 0.
    let dir = run_store_dir("open-two-shards");
    patch_superblocks(&dir.file(), |b| {
        b[SB_AT_NSHARDS..SB_AT_NSHARDS + 2].copy_from_slice(&2u16.to_le_bytes());
    });
    fs::copy(dir.file(), shard_path(dir.path(), 1)).expect("copy");
    let reason = refusal(&dir, 64);
    assert!(
        reason.contains("shard 0") && reason.contains("file name"),
        "{reason}"
    );
}

#[test]
fn the_file_must_be_exactly_as_long_as_the_superblock_says() {
    for delta in [-1i64, 1] {
        let dir = run_store_dir("open-length");
        let file = OpenOptions::new()
            .write(true)
            .open(dir.file())
            .expect("open");
        let len = segs_len(RUN_SEGS)
            .checked_add_signed(delta)
            .expect("length");
        file.set_len(len).expect("set_len");
        let reason = refusal(&dir, 64);
        assert!(reason.contains("bytes long"), "{delta}: {reason}");
    }
    // Shorter than the two superblocks.
    let dir = run_store_dir("open-tiny");
    OpenOptions::new()
        .write(true)
        .open(dir.file())
        .expect("open")
        .set_len(5000)
        .expect("set_len");
    assert!(!refusal(&dir, 64).is_empty());
}

#[test]
fn ram_gb_must_give_at_least_the_minimum_of_segments() {
    let dir = run_store_dir("open-ram");
    let reason = refusal(&dir, RAM_SEGS_MIN_SSD - 1);
    assert!(
        reason.contains("--ram-gb") && reason.contains("32"),
        "{reason}"
    );
    assert!(open_store(&store_args(dir.path(), RAM_SEGS_MIN_SSD)).is_ok());
    // A fraction of a segment is not a segment: 32.99 segments are 32.
    let mut args = store_args(dir.path(), RAM_SEGS_MIN_SSD);
    args.ram_gb = 32.99 / 1024.0;
    assert_eq!(open_store(&args).expect("opens")[0].cfg.ram_segs, 32);
    args.ram_gb = 31.99 / 1024.0;
    assert!(open_store(&args).is_err());
}

// Acceptance 5, through the binary: reason on stderr, exit code 1, no listener.
#[test]
fn run_refuses_a_bad_store_with_a_reason_and_exit_code_1() {
    let dir = run_store_dir("run-bad");
    let d = dir.path().to_str().expect("utf-8");
    let port = free_port().to_string();
    let run = |ram: &str| run_to_end(&["run", "--dir", d, "--port", &port, "--ram-gb", ram]);
    let out = run("0.0078125"); // 8 segments
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("--ram-gb"), "{}", out.stderr);
    patch_superblocks(&dir.file(), |b| {
        b[SB_AT_BLOCK..SB_AT_BLOCK + 4].copy_from_slice(&512u32.to_le_bytes());
    });
    let out = run(RUN_RAM_GB);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("no valid superblock"), "{}", out.stderr);
    let empty = TestDir::new("run-nothing");
    let e = empty.path().to_str().expect("utf-8");
    let out = run_to_end(&["run", "--dir", e, "--port", &port, "--ram-gb", "1"]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("format"), "{}", out.stderr);
}

#[test]
fn run_and_force_format_refuse_nonregular_shard_paths() {
    use std::os::unix::fs::{symlink, FileTypeExt};

    let dir = TestDir::new("nonregular-shard");
    let path = dir.file();
    let d = dir.path().to_str().unwrap();
    let port = free_port().to_string();
    let run = [
        "run",
        "--dir",
        d,
        "--port",
        &port,
        "--ram-gb",
        RUN_RAM_GB,
        "--allow-buffered",
    ];
    let format = format_args(dir.path(), SMALL_GB, &["--force"]);
    let format_without_force = format_args(dir.path(), SMALL_GB, &[]);
    for dangling in [false, true] {
        if dangling {
            symlink(dir.path().join("missing"), &path).unwrap();
        } else {
            assert!(Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success());
        }
        for args in [&run[..], &format[..], &format_without_force[..]] {
            let mut child = ChildGuard(Some(spawn_piped(args)));
            let (code, stderr) = wait_child_exit(&mut child);
            assert_eq!(code, Some(1), "{stderr}");
            assert!(
                stderr.contains("shard-000.dat") && stderr.contains("not a regular file"),
                "{stderr}"
            );
            let kind = path.symlink_metadata().unwrap().file_type();
            assert!(if dangling {
                kind.is_symlink()
            } else {
                kind.is_fifo()
            });
        }
        fs::remove_file(&path).unwrap();
    }
}

/// Acceptance 6: at `--wall-scale 60` a cache record with `ttl_s = 120` expires
/// after 2 real seconds. It is read after 1 real second and is `NOT_FOUND` by 3
/// real seconds. Nothing here depends on an exact sleep: the early read is
/// repeated with a fresh key when a loaded machine made it late, and the
/// disappearance is polled for under a deadline.
fn check_ttl_at_wall_scale_60(c: &mut Client) {
    let mut seen_at_one_second = false;
    for attempt in 0..5 {
        let key = format!("ttl120-{attempt}").into_bytes();
        let t0 = Instant::now();
        assert_eq!(c.put(Class::Cache, &key, b"t", 120).expect("io"), Ok(()));
        let until_one_second = Duration::from_secs(1).saturating_sub(t0.elapsed());
        thread::sleep(until_one_second);
        let got = c.get(Class::Cache, &key).expect("io");
        let late = t0.elapsed();
        if late < Duration::from_millis(1800) {
            // The record is two real seconds old at most 1.8 s ago: still there.
            assert_eq!(got, Ok(Some(b"t".to_vec())), "read after {late:?}");
            seen_at_one_second = true;
            // Gone by the deadline; never before about two real seconds.
            let deadline = Instant::now() + Duration::from_secs(20);
            let gone_at = loop {
                if c.get(Class::Cache, &key).expect("io") == Ok(None) {
                    break t0.elapsed();
                }
                assert!(Instant::now() < deadline, "record never expired");
                thread::sleep(Duration::from_millis(20));
            };
            assert!(
                gone_at >= Duration::from_millis(1900),
                "expired after only {gone_at:?}"
            );
            // 3 s of real time is 180 s of store time: still NOT_FOUND.
            assert_eq!(c.get(Class::Cache, &key).expect("io"), Ok(None));
            break;
        }
    }
    assert!(
        seen_at_one_second,
        "the machine was too slow for five tries"
    );
}

#[test]
fn wall_scale_60_expires_a_ttl_120_cache_record_after_two_real_seconds() {
    let dir = run_store_dir("wall-scale-ttl");
    let mut server = Server::start(dir.path(), &["--wall-scale", "60"]);
    let mut c = server.ready_client();
    check_ttl_at_wall_scale_60(&mut c);
}

#[test]
fn no_ttl_classes_reaches_the_shard_config_and_is_off_by_default() {
    let dir = run_store_dir("no-ttl-classes");
    let _no_spawn = spawn_lock();
    let mut args = store_args(dir.path(), RAM_SEGS_MIN_SSD);
    assert!(!open_store(&args).expect("opens")[0].cfg.no_ttl_classes);
    args.no_ttl_classes = true;
    assert!(open_store(&args).expect("opens")[0].cfg.no_ttl_classes);
}

#[test]
fn ckpt_flags_reach_the_shard_config_and_default_to_the_constants() {
    let dir = run_store_dir("ckpt-flags");
    let _no_spawn = spawn_lock();
    let mut args = store_args(dir.path(), RAM_SEGS_MIN_SSD);
    let cfg = open_store(&args).expect("opens")[0].cfg.clone();
    assert_eq!(cfg.ckpt_d0_bytes, CKPT_D0_BYTES);
    assert_eq!(cfg.ckpt_max_interval_s, CKPT_MAX_INTERVAL_S);
    args.ckpt_d0_mb = Some(1);
    args.ckpt_interval_s = Some(1);
    let cfg = open_store(&args).expect("opens")[0].cfg.clone();
    assert_eq!(cfg.ckpt_d0_bytes, 1 << 20);
    assert_eq!(cfg.ckpt_max_interval_s, 1);
    args.ckpt_d0_mb = Some(3);
    args.ckpt_interval_s = Some(600);
    let cfg = open_store(&args).expect("opens")[0].cfg.clone();
    assert_eq!(cfg.ckpt_d0_bytes, 3 << 20);
    assert_eq!(cfg.ckpt_max_interval_s, 600);
    // Nothing else changes.
    assert_eq!(cfg.ckpt_pages_per_tick, CKPT_PAGES_PER_TICK);
    assert!(!cfg.no_ttl_classes);
}

// === T-8.1: multi-shard stores ================================================

fn format_shards(dir: &TestDir, count: &str, extra: &[&str]) -> Output {
    let mut args = format_args(dir.path(), SMALL_GB, extra);
    args[4] = count;
    run_to_end(&args)
}

fn four_shards(name: &str) -> TestDir {
    let dir = TestDir::new(name);
    let out = format_shards(&dir, "4", &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let (sb, _) = superblocks(&dir);
    assert!(!shows_store_id(&out.stdout, &sb.store_id));
    assert!(!shows_store_id(&out.stderr, &sb.store_id));
    dir
}

fn run_shards(dir: &TestDir, segments: u32) -> Output {
    let ram = store_args(dir.path(), segments).ram_gb.to_string();
    let out = run_to_end(&[
        "run",
        "--dir",
        dir.path().to_str().unwrap(),
        "--port",
        &free_port().to_string(),
        "--ram-gb",
        &ram,
    ]);
    let (sb, _) = superblocks(dir);
    assert!(!shows_store_id(&out.stdout, &sb.store_id));
    assert!(!shows_store_id(&out.stderr, &sb.store_id));
    out
}

#[test]
fn format_four_shards() {
    let dir = four_shards("layout-four");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    let (first, _) = superblocks(&dir);
    for id in 0..4 {
        let path = dir.path().join(format!("shard-{id:03}.dat"));
        let file = File::open(path).unwrap();
        assert_eq!(file.metadata().unwrap().len(), segs_len(SMALL_SEGS));
        for (offset, seq) in [(0, 1), (SB_SIZE, 2)] {
            let sb = sb_at(&file, offset).unwrap();
            assert_eq!((sb.shard_id, sb.nshards, sb.sb_seq), (id, 4, seq));
            assert_eq!((sb.ssd_segs, sb.nbuckets), (SMALL_SEGS, NBUCKETS));
            assert!(sb.store_id == first.store_id);
            assert_eq!(sb.hash_seed, first.hash_seed);
        }
    }
}

#[test]
fn open_locks_every_shard() {
    let dir = four_shards("open-four");
    let (first, _) = superblocks(&dir);
    let opened = open_store(&store_args(dir.path(), 128)).expect("opens");
    assert_eq!(opened.len(), 4);
    for (id, shard) in (0u16..4).zip(&opened) {
        let other = File::open(shard_path(dir.path(), id)).unwrap();
        assert_eq!(
            shard.file.metadata().unwrap().ino(),
            other.metadata().unwrap().ino()
        );
        assert!(matches!(
            other.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        assert_eq!((shard.cfg.shard_id, shard.cfg.nshards), (id, 4));
        assert_eq!((shard.hello.shard_id, shard.hello.nshards), (id, 4));
        assert_eq!(shard.cfg.hash_seed, first.hash_seed);
        assert_eq!(shard.hello.hash_seed, first.hash_seed);
        assert_eq!(shard.cfg.nbuckets, NBUCKETS);
    }
    drop(opened);
    for id in 0..4 {
        assert_lock_released(&shard_path(dir.path(), id));
    }
}

#[test]
fn split_ram_per_shard() {
    let dir = four_shards("ram-four");
    let min = 4 * RAM_SEGS_MIN_SSD;
    for total in [min, min + 3, min + 4] {
        let mut args = store_args(dir.path(), total);
        args.ram_gb += 0.75 / 1024.0;
        let shards = open_store(&args).unwrap();
        assert_eq!(shards.len(), 4);
        assert!(shards.iter().all(|s| s.cfg.ram_segs == total / 4));
    }
    let out = run_shards(&dir, min - 1);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("--ram-gb"), "{}", out.stderr);
    // With the exact minimum RAM, all four shards start and answer HELLO.
    let ram = store_args(dir.path(), min).ram_gb.to_string();
    let mut server = Server::start_shards(dir.path(), 4, &ram, &[]);
    for id in 0..4u16 {
        let hello = Hello::decode(&raw_hello(server.port + id)).expect("HELLO");
        assert_eq!((hello.shard_id, hello.nshards), (id, 4));
    }
    let (code, err) = server.terminate();
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn reject_inconsistent_last_shard() {
    let dir = four_shards("bad-last");
    let last = shard_path(dir.path(), 3);
    for (at, reason) in [
        (SB_AT_STORE_ID, "store_id"),
        (SB_AT_STORE_ID + 15, "store_id"),
        (SB_AT_HASH_SEED, "hash_seed"),
        (SB_AT_SHARD_ID, "file name"),
        (SB_AT_NSHARDS, "shards"),
        (SB_AT_SEG_SIZE, "seg_size or block"),
        (SB_AT_BLOCK, "seg_size or block"),
    ] {
        patch_superblocks(&last, |b| b[at] ^= 1);
        let out = run_shards(&dir, 128);
        assert_eq!(out.code, Some(1), "{}", out.stderr);
        assert!(
            out.stderr.contains("shard-003.dat") && out.stderr.contains(reason),
            "offset {at}: {}",
            out.stderr
        );
        patch_superblocks(&last, |b| b[at] ^= 1);
    }
    File::options()
        .write(true)
        .open(last)
        .unwrap()
        .set_len(segs_len(SMALL_SEGS) - 1)
        .unwrap();
    assert!(refusal(&dir, 128).contains("bytes long"));
}

#[test]
fn reject_missing_shard() {
    let dir = four_shards("missing");
    let middle = shard_path(dir.path(), 1);
    let extra = shard_path(dir.path(), 4);
    fs::rename(middle, &extra).unwrap();
    patch_superblocks(&extra, |b| b[SB_AT_SHARD_ID] = 4);
    // Matching names and counts still leave a hole at shard 1.
    assert_eq!(run_shards(&dir, 128).code, Some(1));
    fs::remove_file(extra).unwrap();
    let out = run_shards(&dir, 128);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("4 shards") && out.stderr.contains("3 "));
}

#[test]
fn force_changes_shard_count() {
    let dir = four_shards("force-count");
    let keep = dir.path().join("notes.dat");
    fs::write(&keep, b"keep").unwrap();
    fs::write(dir.path().join("shard-extra.dat"), b"old").unwrap();
    let (old, _) = superblocks(&dir);
    assert_eq!(format_shards(&dir, "2", &[]).code, Some(1));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 6);
    for (count, n) in [("2", 2), ("3", 3)] {
        let out = format_shards(&dir, count, &["--force"]);
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert_eq!(fs::read(&keep).unwrap(), b"keep");
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            usize::from(n) + 1
        );
        for id in 0..n {
            let file = File::open(shard_path(dir.path(), id)).unwrap();
            let sb = sb_at(&file, 0).unwrap();
            assert_eq!((sb.shard_id, sb.nshards), (id, n));
            assert!(sb.store_id != old.store_id);
        }
    }
}

#[test]
fn force_waits_for_the_last_lock_before_removing_any_file() {
    let dir = four_shards("force-locked");
    let last = File::open(shard_path(dir.path(), 3)).unwrap();
    last.try_lock().unwrap();
    let out = format_shards(&dir, "2", &["--force"]);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("in use"), "{}", out.stderr);
    drop(last);
    assert_eq!(open_store(&store_args(dir.path(), 128)).unwrap().len(), 4);
}

// === acceptance 5: HELLO, and D-24 on the wire ================================

fn raw_hello(port: u16) -> Vec<u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let mut out = Vec::new();
    encode_request(
        &RequestFrame {
            opcode: Opcode::Hello,
            class: Class::Cache,
            req_id: 9,
            ttl_s: 0,
            key: Vec::new(),
            value: Vec::new(),
        },
        &mut out,
    );
    s.write_all(&out).expect("send");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 256];
    let resp = loop {
        if let Parsed::Frame { frame, .. } = parse_response(&buf) {
            break frame;
        }
        let n = s.read(&mut chunk).expect("read");
        assert!(n > 0, "closed before the answer");
        buf.extend_from_slice(&chunk[..n]);
    };
    assert_eq!((resp.status, resp.req_id), (Status::Ok, 9));
    resp.payload
}

// Acceptance 5, and D-24.
#[test]
fn hello_carries_the_superblock_seed_and_nothing_shows_the_store_id() {
    let dir = TestDir::new("hello");
    let out = format_cli(dir.path(), RUN_GB, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let (sb, _) = superblocks(&dir);
    assert!(!shows_store_id(&out.stdout, &sb.store_id));
    assert!(!shows_store_id(&out.stderr, &sb.store_id));

    let mut server = Server::start(dir.path(), &[]);
    let payload = raw_hello(server.port);
    assert_eq!(
        Hello::decode(&payload),
        Some(Hello {
            proto_ver: PROTO_VER,
            shard_id: 0,
            nshards: 1,
            hash_seed: sb.hash_seed,
            key_max: 255,
            val_max: 8192,
        })
    );
    assert!(
        !payload.windows(16).any(|w| w == sb.store_id),
        "HELLO holds the store_id"
    );

    // The client routes with that seed, and STATS has no id.
    let mut c = server.ready_client();
    assert_eq!(c.put(Class::Durable, b"k", b"v", 0).expect("io"), Ok(()));
    assert_eq!(
        c.get(Class::Durable, b"k").expect("io"),
        Ok(Some(b"v".to_vec()))
    );
    let stats = c.stats(0).expect("stats");
    assert!(!shows_store_id(&stats, &sb.store_id), "{stats}");
    assert!(!stats.contains("store_id"), "{stats}");
    drop(c);
    let (code, err) = server.terminate();
    assert_eq!(code, Some(0), "{err}");
    assert!(!shows_store_id(&err, &sb.store_id), "{err}");
}

// === acceptance 4: the lock ====================================================

/// Polls every child until all have exited; the exit code and the time since
/// `start` of each.
fn wait_exits(children: &mut [&mut Child], start: Instant) -> Vec<(Option<i32>, Duration, String)> {
    let mut done: Vec<Option<(Option<i32>, Duration)>> = vec![None; children.len()];
    while done.iter().any(Option::is_none) {
        for (i, child) in children.iter_mut().enumerate() {
            if done[i].is_none() {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    done[i] = Some((status.code(), start.elapsed()));
                }
            }
        }
        assert!(start.elapsed() < WAIT, "a process never exited");
        thread::sleep(Duration::from_millis(10));
    }
    children
        .iter_mut()
        .zip(done)
        .map(|(child, d)| {
            let (code, took) = d.expect("exited");
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            (code, took, err)
        })
        .collect()
}

// Acceptance 4, first test.
#[test]
fn a_second_run_and_format_force_find_the_store_in_use_and_the_first_server_is_not_hurt() {
    let dir = run_store_dir("lock");
    let d = dir.path().to_str().expect("utf-8");
    let (sb_before, _) = superblocks(&dir);
    let mut first = Server::start(dir.path(), &[]);
    let mut c = first.ready_client();
    assert_eq!(c.put(Class::Durable, b"k", b"v1", 0).expect("io"), Ok(()));

    let other_port = free_port().to_string();
    let start = Instant::now();
    let mut second = spawn_piped(&[
        "run",
        "--dir",
        d,
        "--port",
        &other_port,
        "--ram-gb",
        RUN_RAM_GB,
    ]);
    let mut forced = spawn_piped(&format_args(dir.path(), RUN_GB, &["--force"]));
    let results = wait_exits(&mut [&mut second, &mut forced], start);
    for (what, (code, took, err)) in ["run", "format --force"].iter().zip(&results) {
        assert_eq!(*code, Some(1), "{what}: {err}");
        assert!(err.contains("in use"), "{what}: {err}");
        assert!(
            *took >= LOCK_RETRY - Duration::from_millis(500),
            "{what} gave up after {took:?}, before the retry time"
        );
        assert!(*took < LOCK_RETRY * 3, "{what} took {took:?}");
    }

    // The first server serves as before, and the file is the same one.
    assert_eq!(
        c.get(Class::Durable, b"k").expect("io"),
        Ok(Some(b"v1".to_vec()))
    );
    assert_eq!(c.put(Class::Durable, b"k2", b"v2", 0).expect("io"), Ok(()));
    let (sb_after, _) = superblocks(&dir);
    assert_eq!(sb_after.store_id, sb_before.store_id);
    assert_eq!(fs::read_dir(dir.path()).expect("read_dir").count(), 1);
    // Once the first server has stopped, the lock is free: `format --force` works.
    drop(c);
    let (code, err) = first.terminate();
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(format_cli(dir.path(), RUN_GB, &["--force"]).code, Some(0));
}

// BUG-2: `format --force` must not remove a replacement inode whose lock it
// never held.
#[test]
fn force_refuses_when_the_file_is_replaced_and_locked_while_it_waits() {
    let dir = TestDir::new("bug-2-toctou");
    assert_eq!(format_cli(dir.path(), SMALL_GB, &[]).code, Some(0));
    let f1 = File::open(dir.file()).expect("open inode 1");
    f1.try_lock().expect("lock inode 1");
    let ino1 = f1.metadata().expect("stat inode 1").ino();

    let start = Instant::now();
    let mut forced = spawn_piped(&format_args(dir.path(), SMALL_GB, &["--force"]));
    thread::sleep(Duration::from_millis(300));

    let replacement = dir.path().join("replacement");
    let f2 = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&replacement)
        .expect("create inode 2");
    f2.try_lock().expect("lock inode 2");
    let ino2 = f2.metadata().expect("stat inode 2").ino();
    assert_ne!(ino1, ino2);
    fs::rename(&replacement, dir.file()).expect("replace shard-000.dat with inode 2");
    // Release inode 1 while `format --force` is waiting on its lock.
    drop(f1);

    let results = wait_exits(&mut [&mut forced], start);
    let (code, took, err) = &results[0];
    assert_eq!(*code, Some(1), "format --force must fail: {err}");
    assert!(err.contains("in use"), "expected 'in use', got: {err}");
    assert!(
        *took >= LOCK_RETRY - Duration::from_millis(500),
        "gave up after {took:?}, before the retry time"
    );
    assert_eq!(
        fs::metadata(dir.file())
            .expect("inode 2 must still be there")
            .ino(),
        ino2,
        "inode 2 was replaced or deleted"
    );
}

// Acceptance 4, second test.
#[test]
fn a_run_right_after_kill_9_under_write_load_opens_the_store_without_a_retry_by_the_caller() {
    let cfg = KillCfg {
        rounds: 3,
        // Keep batches flowing through the delay after the first answer.
        bytes_per_round: 4 << 20,
        delay_ms: 80..=120,
        wait_for_first_batch: true,
        ..KillCfg::short()
    };
    kill_rounds("kill-then-run", &cfg, Stop::Kill);
}

// === acceptance 3 and SIGTERM: the kill test ===================================

/// How a round ends the server.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stop {
    /// `Child::kill()`: SIGKILL.
    Kill,
    /// `SIGTERM`: the exit code must be 0.
    Term,
}

#[derive(Clone)]
struct KillCfg {
    nshards: u16,
    rounds: u32,
    /// `format --force` again before every round whose number is a multiple of this.
    format_every: u32,
    /// Keys the writer picks from.
    keys: usize,
    /// The writer stops sending after about this many value bytes in a round.
    bytes_per_round: usize,
    /// Wait before the server is stopped, in milliseconds.
    delay_ms: std::ops::RangeInclusive<u64>,
    /// Require an answered batch before starting the stop conditions.
    wait_for_first_batch: bool,
    shard_gb: String,
    ram_gb: String,
    seed: u64,
}

impl KillCfg {
    /// The short version that runs in `cargo test`: at most 5 rounds.
    fn short() -> KillCfg {
        KillCfg {
            nshards: 1,
            rounds: 5,
            format_every: 50,
            keys: 2000,
            bytes_per_round: 2 << 20,
            delay_ms: 5..=200,
            wait_for_first_batch: false,
            shard_gb: RUN_GB.to_string(),
            ram_gb: RUN_RAM_GB.to_string(),
            seed: env_num("EMBERKV_KILL_SEED", time_seed()),
        }
    }

    /// The full version of the spec (200 rounds, a new store every 50, a 1 GiB
    /// store, 2 MiB a round), each number overridable:
    /// `EMBERKV_KILL_ROUNDS`, `EMBERKV_KILL_FORMAT_EVERY`, `EMBERKV_KILL_KEYS`,
    /// `EMBERKV_KILL_BYTES` (per round), `EMBERKV_KILL_SHARD_GB`,
    /// `EMBERKV_KILL_SEED`.
    fn from_env() -> KillCfg {
        let short = KillCfg::short();
        KillCfg {
            rounds: env_num("EMBERKV_KILL_ROUNDS", 200),
            format_every: env_num("EMBERKV_KILL_FORMAT_EVERY", 50),
            keys: env_num("EMBERKV_KILL_KEYS", 4000),
            bytes_per_round: env_num("EMBERKV_KILL_BYTES", 2 << 20),
            shard_gb: env_num("EMBERKV_KILL_SHARD_GB", "1".to_string()),
            ..short
        }
    }

    /// Short 4-shard kill test that runs in `cargo test` (5 rounds).
    fn four_shards_short() -> KillCfg {
        let ram = store_args(Path::new("."), 4 * RAM_SEGS_MIN_SSD)
            .ram_gb
            .to_string();
        KillCfg {
            nshards: 4,
            rounds: 5,
            format_every: 25,
            keys: 2000,
            bytes_per_round: 4 << 20,
            delay_ms: 5..=200,
            wait_for_first_batch: false,
            shard_gb: RUN_GB.to_string(),
            ram_gb: ram,
            seed: env_num("EMBERKV_KILL_SEED", time_seed()),
        }
    }

    /// Full 4-shard 100-round kill test (`T-8.4` acceptance 4), overridable
    /// with the same `EMBERKV_KILL_*` environment variables.
    fn four_shards_100() -> KillCfg {
        let short = KillCfg::four_shards_short();
        KillCfg {
            rounds: env_num("EMBERKV_KILL_ROUNDS", 100),
            format_every: env_num("EMBERKV_KILL_FORMAT_EVERY", 25),
            keys: env_num("EMBERKV_KILL_KEYS", 4000),
            bytes_per_round: env_num("EMBERKV_KILL_BYTES", 4 << 20),
            shard_gb: env_num("EMBERKV_KILL_SHARD_GB", "0.25".to_string()),
            ..short
        }
    }
}

fn env_num<T: FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(text) => text
            .parse()
            .unwrap_or_else(|_| panic!("{name}={text:?} is not valid")),
        Err(_) => default,
    }
}

fn time_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_nanos() as u64
}

/// SplitMix64: a small generator for the test's own choices.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix(self.0)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// What a key holds, as far as a test can know.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    Absent,
    Ver(u64),
}

/// The state of every key: the last one confirmed, and the ones sent after it
/// whose answer never came.
struct Model {
    confirmed: Vec<St>,
    pending: Vec<Vec<St>>,
    next_version: u64,
    /// Writes answered `OK`, in all rounds.
    acked: u64,
}

impl Model {
    fn new(keys: usize) -> Model {
        Model {
            confirmed: vec![St::Absent; keys],
            pending: vec![Vec::new(); keys],
            next_version: 1,
            acked: 0,
        }
    }

    /// A new, empty store.
    fn reset(&mut self) {
        self.confirmed.fill(St::Absent);
        self.pending.iter_mut().for_each(Vec::clear);
    }

    /// An answer `OK`: this is what the key holds now, whatever was sent before.
    fn confirm(&mut self, key: usize, st: St) {
        self.confirmed[key] = st;
        self.pending[key].clear();
    }

    /// Sent, and not answered `OK`: it may or may not have been applied.
    fn maybe(&mut self, key: usize, st: St) {
        self.pending[key].push(st);
    }
}

fn key_bytes(key: usize) -> Vec<u8> {
    format!("key-{key:06}").into_bytes()
}

/// The value of version `version` of `key`: 12 to 1 024 bytes, the version
/// and the key first, then bytes that only the version decides.
fn value_for(version: u64, key: usize) -> Vec<u8> {
    let len = 12 + (mix(version) % 1013) as usize;
    let mut v = Vec::with_capacity(len);
    v.extend_from_slice(&version.to_le_bytes());
    v.extend_from_slice(&(key as u32).to_le_bytes());
    let mut x = mix(version ^ 0xABCD);
    while v.len() < len {
        x = mix(x);
        v.push((x >> 24) as u8);
    }
    v
}

/// Operations in one pipeline.
const BATCH: usize = 32;

/// Sends pipelined PUTs and DELETEs of the durable group until `stop` is set,
/// the connection breaks, or `budget` value bytes have gone out; returns the
/// model with everything sent noted down.
fn write_load(
    mut client: Client,
    mut model: Model,
    mut rng: Rng,
    stop: Arc<AtomicBool>,
    budget: usize,
    batch_size: usize,
    mut first_batch: Option<(mpsc::Sender<Duration>, Instant)>,
) -> JoinHandle<Model> {
    thread::spawn(move || {
        let keys = model.confirmed.len() as u64;
        let mut sent = 0usize;
        while !stop.load(Ordering::Relaxed) {
            if sent >= budget {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let mut ops = Vec::with_capacity(batch_size);
            let mut pipe = client.pipeline();
            for _ in 0..batch_size {
                let key = rng.below(keys) as usize;
                if rng.below(4) == 0 {
                    pipe.delete(Class::Durable, &key_bytes(key));
                    ops.push((key, St::Absent));
                } else {
                    let version = model.next_version;
                    model.next_version += 1;
                    let value = value_for(version, key);
                    sent += value.len();
                    pipe.put(Class::Durable, &key_bytes(key), &value, 0);
                    ops.push((key, St::Ver(version)));
                }
            }
            match pipe.finish() {
                Ok(replies) => {
                    let first = first_batch
                        .take()
                        .map(|(notify, started)| (notify, started.elapsed()));
                    for ((key, st), reply) in ops.into_iter().zip(replies) {
                        match reply.status {
                            Status::Ok => {
                                model.acked += 1;
                                model.confirm(key, st);
                            }
                            // Finding 6 (INV-6): a rejected write must not take effect.
                            Status::ErrShuttingDown => {}
                            other => panic!("a write was answered {other:?}"),
                        }
                    }
                    if let Some((notify, took)) = first {
                        let _ = notify.send(took);
                    }
                }
                Err(_) => {
                    for (key, st) in ops {
                        model.maybe(key, st);
                    }
                    return model;
                }
            }
        }
        model
    })
}

/// Reads every key and checks it against the model, then makes what was read
/// the confirmed state.
fn verify(model: &mut Model, client: &mut Client, ctx: &str) {
    let keys = model.confirmed.len();
    for first in (0..keys).step_by(256) {
        let last = (first + 256).min(keys);
        let mut pipe = client.pipeline();
        for key in first..last {
            pipe.get(Class::Durable, &key_bytes(key));
        }
        let replies = pipe.finish().expect("read the keys");
        for (key, reply) in (first..last).zip(replies) {
            let seen = match reply.status {
                Status::NotFound => St::Absent,
                Status::Ok => {
                    let v = &reply.payload;
                    assert!(
                        v.len() >= 12,
                        "{ctx}: key {key}: a value of {} bytes",
                        v.len()
                    );
                    let version = u64::from_le_bytes(v[..8].try_into().expect("8 bytes"));
                    assert_eq!(
                        *v,
                        value_for(version, key),
                        "{ctx}: key {key}: version {version} is not intact"
                    );
                    St::Ver(version)
                }
                other => panic!("{ctx}: key {key}: GET answered {other:?}"),
            };
            assert!(
                seen == model.confirmed[key] || model.pending[key].contains(&seen),
                "{ctx}: key {key} reads {seen:?}; confirmed {:?}, sent after it {:?}",
                model.confirmed[key],
                model.pending[key]
            );
            model.confirm(key, seen);
        }
    }
}

fn format_store_for_test(dir: &Path, nshards: u16, gb: &str, force: bool) {
    let extra: &[&str] = if force { &["--force"] } else { &[] };
    let shards = nshards.to_string();
    let mut args = format_args(dir, gb, extra);
    args[4] = &shards;
    let out = run_to_end(&args);
    assert_eq!(out.code, Some(0), "format failed: {}", out.stderr);
}

/// Flags of every server of the kill test: a checkpoint after every MiB of D0 or
/// every second (T-6.6, D-34). With the defaults no round would reach one.
const CKPT_FLAGS: [&str; 4] = ["--ckpt-d0-mb", "1", "--ckpt-interval-s", "1"];

/// The longest wait for a checkpoint: `bytes_per_round` is enough D0 for one, and the
/// interval is a second.
const CKPT_WAIT: Duration = Duration::from_secs(10);

/// Checkpoints a round tries to be stopped in; the writer may send one MiB for each.
/// One try misses in about a quarter of the rounds: the checkpoint is over before the
/// last STATS answer.
const CKPT_TRIES: u32 = 6;

/// The value of counter `name` in the STATS text, or `None` when this build of
/// the server has no such counter.
fn stat_counter(stats: &str, name: &str) -> Option<u64> {
    stats.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == name).then(|| v.trim().parse().ok()).flatten()
    })
}

/// What the running server says of its checkpoints across all shards, on a
/// connection of its own while the writer uses the other.
struct CkptWatch {
    client: Client,
    nshards: u16,
    /// `ckpt_count` and `ssd_bytes_ckpt` of each shard when `ckpt_count` was
    /// last seen to change.
    last: Vec<(u64, u64)>,
}

#[test]
fn a_checkpoint_completed_during_the_delay_does_not_count_as_running() {
    let last = (2, 8192);
    assert!(checkpoint_running(last, (2, 12288)));
    assert!(!checkpoint_running(last, (3, 12288)));
}

fn checkpoint_running(last: (u64, u64), now: (u64, u64)) -> bool {
    now.0 == last.0 && now.1 > last.1
}

fn checkpoint_running_any(last: &[(u64, u64)], now: &[(u64, u64)]) -> bool {
    last.iter()
        .zip(now)
        .any(|(&l, &n)| checkpoint_running(l, n))
}

impl CkptWatch {
    fn new(server: &Server, nshards: u16) -> CkptWatch {
        let client = Client::connect("127.0.0.1", server.port).expect("connect for STATS");
        let mut watch = CkptWatch {
            client,
            nshards,
            last: vec![(0, 0); usize::from(nshards)],
        };
        watch.last = watch.read();
        watch
    }

    fn read(&mut self) -> Vec<(u64, u64)> {
        (0..self.nshards)
            .map(|id| {
                let stats = self.client.stats(id).expect("STATS");
                let of =
                    |name: &str| stat_counter(&stats, name).unwrap_or_else(|| panic!("no {name}"));
                (of("ckpt_count"), of("ssd_bytes_ckpt"))
            })
            .collect()
    }

    /// Reads `(ckpt_count, ssd_bytes_ckpt)` and `put_durable + delete_durable`
    /// for every shard.
    fn read_with_durable_ops(&mut self) -> (Vec<(u64, u64)>, Vec<u64>) {
        let mut ckpts = Vec::with_capacity(usize::from(self.nshards));
        let mut ops = Vec::with_capacity(usize::from(self.nshards));
        for id in 0..self.nshards {
            let stats = self.client.stats(id).expect("STATS");
            let of = |name: &str| stat_counter(&stats, name).unwrap_or_else(|| panic!("no {name}"));
            ckpts.push((of("ckpt_count"), of("ssd_bytes_ckpt")));
            ops.push(of("put_durable") + of("delete_durable"));
        }
        (ckpts, ops)
    }

    /// True while a checkpoint runs on any shard: it has written, and is not
    /// counted yet.
    fn is_running(&mut self) -> bool {
        let now = self.read();
        for (l, &n) in self.last.iter_mut().zip(&now) {
            if n.0 != l.0 {
                *l = n;
            }
        }
        checkpoint_running_any(&self.last, &now)
    }

    /// Reads the counters until `seen` is true, or `CKPT_WAIT` is over (false).
    fn wait_until(&mut self, seen: fn(&mut CkptWatch) -> bool) -> bool {
        let deadline = Instant::now() + CKPT_WAIT;
        while !seen(self) {
            if Instant::now() >= deadline {
                return false;
            }
        }
        true
    }

    /// Waits for a checkpoint on any shard, then up to 6 ms more so that the
    /// stop is not always at its first write. When it is over by then, tries
    /// the next one with half the wait. Returns the counters and per-shard
    /// durable op counts just before the stop.
    fn wait_inside(&mut self, rng: &mut Rng) -> (Vec<(u64, u64)>, Vec<u64>) {
        let mut sample = (self.last.clone(), vec![0; usize::from(self.nshards)]);
        for n in 0..CKPT_TRIES {
            let seen = self.wait_until(CkptWatch::is_running);
            thread::sleep(Duration::from_micros(rng.below(6_000) >> n));
            sample = self.read_with_durable_ops();
            if !seen || checkpoint_running_any(&self.last, &sample.0) {
                break;
            }
            if n + 1 < CKPT_TRIES {
                self.last = sample.0.clone();
            }
        }
        sample
    }
}

/// The most rounds `kill_rounds` adds to see a stop during a checkpoint.
const EXTRA_ROUNDS: u32 = 12;

/// The kill test: rounds of write load, stop the server (`stop`), start it
/// again, wait for it, read every key. The servers run with `CKPT_FLAGS`.
///
/// A round of `delay_ms` alone is shorter than the time to a checkpoint: one MiB of
/// D0 takes about 220 ms (a sync for every 32 commands), and the checkpoint then runs
/// for 6 to 10 ms, a few in a hundred of the time. So every second round lasts until a
/// checkpoint is seen running, and the stop comes within its few milliseconds
/// (`CkptWatch::wait_inside`); one round in four lasts until a checkpoint is over, and `delay_ms` more.
fn kill_rounds(name: &str, cfg: &KillCfg, stop: Stop) {
    let dir = TestDir::new(name);
    let seed = cfg.seed;
    let nshards = cfg.nshards;
    let batch_size = BATCH * usize::from(nshards);
    format_store_for_test(dir.path(), nshards, &cfg.shard_gb, false);
    let mut model = Model::new(cfg.keys);
    let mut server = Server::start_shards(dir.path(), nshards, &cfg.ram_gb, &CKPT_FLAGS);
    let mut client = server.ready_client_n(nshards);
    // `ckpt_count` of the server of each round, read just before it is stopped.
    // A server restarts with 0, so the rounds are summed.
    let mut ckpt_total = 0u64;
    // Rounds stopped while a checkpoint ran.
    let mut during_ckpt = 0u32;
    // Durable write operations observed on each shard across all rounds.
    let mut shard_durable_ops = vec![0u64; usize::from(nshards)];
    let mut round = 0;
    // A loaded machine can miss the few milliseconds of every checkpoint: then more
    // rounds of the kind that looks for one follow, up to `EXTRA_ROUNDS`.
    while round < cfg.rounds || (during_ckpt == 0 && round < cfg.rounds + EXTRA_ROUNDS) {
        let ctx = format!("seed {seed}, {nshards} shards, {stop:?} round {round}");
        if round > 0 && round % cfg.format_every == 0 {
            drop(client);
            server.kill9();
            format_store_for_test(dir.path(), nshards, &cfg.shard_gb, true);
            model.reset();
            server = Server::start_shards(dir.path(), nshards, &cfg.ram_gb, &CKPT_FLAGS);
            client = server.ready_client_n(nshards);
        }
        let inside = round % 2 == 1 || round >= cfg.rounds;
        let budget = cfg.bytes_per_round
            + if inside {
                (CKPT_TRIES as usize * usize::from(nshards)) << 20
            } else {
                0
            };
        let mut rng = Rng(mix(seed ^ u64::from(round)));
        let delay = rng.below(cfg.delay_ms.end() - cfg.delay_ms.start() + 1) + cfg.delay_ms.start();
        let flag = Arc::new(AtomicBool::new(false));
        let (notify, first_batch) = cfg.wait_for_first_batch.then(mpsc::channel).unzip();
        let started = Instant::now();
        let writer = write_load(
            client,
            model,
            Rng(mix(seed ^ 0x77 ^ u64::from(round))),
            flag.clone(),
            budget,
            batch_size,
            notify.map(|notify| (notify, started)),
        );
        if let Some(first_batch) = first_batch {
            let took = first_batch
                .recv_timeout(WAIT.saturating_sub(started.elapsed()))
                .unwrap_or_else(|e| {
                    panic!(
                        "{ctx}: no first write batch answer within {WAIT:?} (waited {:?}, {e})",
                        started.elapsed()
                    );
                });
            assert!(
                took <= WAIT,
                "{ctx}: first write batch took {took:?}, limit {WAIT:?}"
            );
            println!("{ctx}: first write batch answered in {took:?}");
        }
        let mut watch = CkptWatch::new(&server, nshards);
        // The same last STATS answer serves both counts: a checkpoint seen before the
        // delay may be over.
        let (sample, round_ops) = if inside {
            watch.wait_inside(&mut rng)
        } else {
            if round % 4 == 2 {
                watch.wait_until(|w| w.read().iter().any(|&(c, _)| c > 0));
            }
            thread::sleep(Duration::from_millis(delay));
            watch.read_with_durable_ops()
        };
        match stop {
            Stop::Kill => server.kill9(),
            Stop::Term => {
                let (code, err) = server.terminate();
                assert_eq!(
                    code,
                    Some(0),
                    "{ctx}: exit code after SIGTERM, stderr: {err}"
                );
                assert!(err.trim().is_empty(), "{ctx}: stderr after SIGTERM: {err}");
            }
        }
        ckpt_total += sample.iter().map(|&(c, _)| c).sum::<u64>();
        during_ckpt += u32::from(checkpoint_running_any(&watch.last, &sample));
        for (total, ops) in shard_durable_ops.iter_mut().zip(round_ops) {
            *total += ops;
        }
        flag.store(true, Ordering::Relaxed);
        model = writer
            .join()
            .unwrap_or_else(|_| panic!("{ctx}: the writer panicked"));
        // The next server opens the store at once.
        server = Server::start_shards(dir.path(), nshards, &cfg.ram_gb, &CKPT_FLAGS);
        client = server.ready_client_n(nshards);
        verify(&mut model, &mut client, &ctx);
        for id in 0..nshards {
            let stats = client.stats(id).expect("verify stats");
            assert!(
                stat_counter(&stats, "get_durable").unwrap_or(0) > 0,
                "{ctx}: shard {id} served no durable GETs during verify"
            );
        }
        round += 1;
    }
    // A test that never got an answer proves nothing.
    assert!(
        model.acked >= batch_size as u64,
        "seed {seed}: only {} writes were answered in {} rounds",
        model.acked,
        round
    );
    for (id, &ops) in shard_durable_ops.iter().enumerate() {
        assert!(
            ops >= BATCH as u64,
            "seed {seed}: shard {id} only saw {ops} durable ops in {} rounds",
            round
        );
    }
    // Acceptance 4: a run in which no checkpoint ran proves nothing about them.
    assert!(
        ckpt_total > 0 && during_ckpt > 0,
        "seed {seed}: {ckpt_total} checkpoints ran in {} rounds with {CKPT_FLAGS:?}, \
         {during_ckpt} rounds were stopped during one",
        round
    );
    println!(
        "{name}: {} writes answered across {nshards} shards in {} rounds, seed {seed}, \
         ckpt_count summed {ckpt_total}, {during_ckpt} rounds stopped during a checkpoint, \
         per-shard ops {shard_durable_ops:?}",
        model.acked, round
    );
}

// Acceptance 3, the short version.
#[test]
fn kill_9_five_rounds_lose_no_confirmed_key() {
    kill_rounds("kill-short", &KillCfg::short(), Stop::Kill);
}

// Acceptance 3, the full version: `cargo test --release -p emberkv-server
// --test store -- --ignored kill_9_200_rounds`.
#[test]
#[ignore = "200 rounds; run by hand in release mode"]
fn kill_9_200_rounds_lose_no_confirmed_key() {
    let cfg = KillCfg::from_env();
    let started = Instant::now();
    kill_rounds("kill-long", &cfg, Stop::Kill);
    println!(
        "kill_9: {} rounds, format every {}, {} keys, {} B a round, {} GiB, seed {}: ok in {:.1?}",
        cfg.rounds,
        cfg.format_every,
        cfg.keys,
        cfg.bytes_per_round,
        cfg.shard_gb,
        cfg.seed,
        started.elapsed()
    );
}

/// Give the eviction workload room in the index for live data beyond RAM.
fn format_cache_pressure_store(dir: &TestDir, shards: &str) {
    let out = run_to_end(&[
        "format",
        "--dir",
        dir.path().to_str().expect("store path"),
        "--shards",
        shards,
        "--shard-gb",
        RUN_GB,
        "--max-keys",
        "6000",
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
}

#[test]
fn sigterm_keeps_a_cache_key_read_from_ssd_across_restart() {
    let dir = TestDir::new("sigterm-warm-cache");
    format_cache_pressure_store(&dir, "1");
    let mut server = Server::start(dir.path(), &[]);
    let mut c = server.ready_client();
    let value = vec![7; VAL_MAX];

    // Heat more than one C segment of records. The oldest heated record lands
    // in the first C7 segment, which must be written before the test sends SIGTERM.
    for i in 0..160_u32 {
        let key = i.to_le_bytes();
        assert_eq!(
            c.put(Class::Cache, &key, &value, 0).expect("put I/O"),
            Ok(())
        );
        assert_eq!(
            c.get(Class::Cache, &key).expect("get I/O"),
            Ok(Some(value.clone()))
        );
    }
    let stat = |c: &mut Client, name: &str| {
        stat_counter(&c.stats(0).expect("stats I/O"), name).expect("counter")
    };
    let mut wrote_c = false;
    for round in 0..320 {
        let mut batch = c.pipeline();
        for i in 0..32 {
            let key = format!("cold filler {}", 32 * round + i);
            batch.put(Class::Cache, key.as_bytes(), &value, 0);
        }
        assert!(batch
            .finish()
            .expect("batch I/O")
            .iter()
            .all(|r| r.status == Status::Ok));
        if stat(&mut c, "ssd_bytes_c") >= u64::from(SEG_SIZE) {
            wrote_c = true;
            break;
        }
    }
    assert!(wrote_c, "expected a full C segment write");
    let before = stat(&mut c, "hit_ssd_cache");
    let key = (0..120_u32)
        .map(u32::to_le_bytes)
        .find(|key| {
            // Try each key once. A second cold GET could promote it back to RAM.
            assert_eq!(
                c.get(Class::Cache, key).expect("cold get I/O"),
                Ok(Some(value.clone()))
            );
            let cold = stat(&mut c, "hit_ssd_cache") > before;
            if !cold {
                thread::sleep(Duration::from_millis(10));
            }
            cold
        })
        .expect("a cache key served by an SSD read");

    let (code, stderr) = server.terminate();
    assert_eq!(code, Some(0), "{stderr}");
    let mut server = Server::start(dir.path(), &[]);
    let mut c = server.ready_client();
    assert_eq!(
        c.get(Class::Cache, &key).expect("warm get I/O"),
        Ok(Some(value))
    );
    assert_eq!(stat(&mut c, "recover_replayed"), 0);
    let (code, stderr) = server.terminate();
    assert_eq!(code, Some(0), "{stderr}");
}

// SIGTERM under write load: exit code 0, nothing on stderr (a `Write` cut by
// the signal would be `Fatal`, D-15), and every confirmed key still there.
#[test]
fn sigterm_under_write_load_exits_zero_and_keeps_every_confirmed_key() {
    let cfg = KillCfg {
        delay_ms: 20..=150,
        ..KillCfg::short()
    };
    kill_rounds("sigterm-short", &cfg, Stop::Term);
}

// === T-8.2: one thread, ring, file and port per shard; --pin; Fatal ==========

/// Reads `Cpus_allowed_list` for every `shard-*` thread of process `pid`.
///
/// A new io_uring worker carries the name of its parent until the kernel renames
/// it, so a name seen twice is looked at again before it counts.
fn shard_thread_cpus(pid: u32) -> std::collections::BTreeMap<String, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match try_shard_thread_cpus(pid) {
            Ok(cpus) => return cpus,
            Err(why) => assert!(Instant::now() < deadline, "{why}"),
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn try_shard_thread_cpus(pid: u32) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut out = std::collections::BTreeMap::new();
    let task_dir = format!("/proc/{pid}/task");
    for entry in fs::read_dir(&task_dir).expect("read /proc/<pid>/task") {
        let path = entry.expect("task entry").path();
        let Ok(comm) = fs::read_to_string(path.join("comm")) else {
            continue;
        };
        let name = comm.trim();
        if !name.starts_with("shard-") {
            continue;
        }
        let Ok(status) = fs::read_to_string(path.join("status")) else {
            continue; // The thread has ended.
        };
        let cpus = status
            .lines()
            .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
            .expect("Cpus_allowed_list in /proc/<pid>/task/<tid>/status")
            .trim()
            .to_string();
        if out.insert(name.to_string(), cpus).is_some() {
            return Err(format!("duplicate thread name {name}"));
        }
    }
    Ok(out)
}

/// Counts open `io_uring` file descriptors of process `pid`.
fn io_uring_fd_count(pid: u32) -> usize {
    let fd_dir = format!("/proc/{pid}/fd");
    fs::read_dir(&fd_dir)
        .expect("read /proc/<pid>/fd")
        .filter_map(|e| fs::read_link(e.ok()?.path()).ok())
        .filter(|target| target.to_string_lossy().contains("io_uring"))
        .count()
}

fn format_run_shards(dir: &TestDir, count: &str, extra: &[&str]) -> Output {
    let mut args = format_args(dir.path(), RUN_GB, extra);
    args[4] = count;
    run_to_end(&args)
}

// Acceptance 1: each shard has its own thread, ring, file, and port_base + id.
#[test]
fn multi_shard_server_listens_on_consecutive_ports_with_own_thread_ring_and_file() {
    let dir = TestDir::new("t82-four-shards");
    let out = format_run_shards(&dir, "4", &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let (sb, _) = superblocks(&dir);
    let ram = store_args(dir.path(), 4 * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let mut server = Server::start_shards(dir.path(), 4, &ram, &[]);

    for id in 0..4u16 {
        let payload = raw_hello(server.port + id);
        assert_eq!(
            Hello::decode(&payload),
            Some(Hello {
                proto_ver: PROTO_VER,
                shard_id: id,
                nshards: 4,
                hash_seed: sb.hash_seed,
                key_max: 255,
                val_max: 8192,
            })
        );
    }

    let pid = server.child.id();
    let threads = shard_thread_cpus(pid);
    let names: Vec<&str> = threads.keys().map(String::as_str).collect();
    assert_eq!(names, ["shard-0", "shard-1", "shard-2", "shard-3"]);
    assert_eq!(io_uring_fd_count(pid), 4, "expected one io_uring per shard");

    let mut client = server.ready_client_n(4);
    for i in 0..64u32 {
        let key = format!("ms-key-{i}");
        let val = format!("ms-val-{i}");
        assert_eq!(
            client
                .put(Class::Durable, key.as_bytes(), val.as_bytes(), 0)
                .expect("put"),
            Ok(())
        );
        assert_eq!(
            client.get(Class::Durable, key.as_bytes()).expect("get"),
            Ok(Some(val.into_bytes()))
        );
    }
    for id in 0..4u16 {
        let stats = client.stats(id).expect("stats");
        assert!(
            stat_counter(&stats, "put_durable").unwrap_or(0) > 0,
            "shard {id} served no durable PUTs: {stats}"
        );
    }
    drop(client);
    let (code, err) = server.terminate();
    assert_eq!(code, Some(0), "{err}");
}

// Acceptance 1: port_base + shard_id overflow and a busy shard port are
// rejected cleanly before any shard starts.
#[test]
fn run_rejects_port_overflow_and_busy_shard_port_before_starting_shards() {
    let dir = four_shards("t82-ports");
    let d = dir.path().to_str().expect("utf-8");
    let ram = store_args(dir.path(), 4 * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();

    let out = run_to_end(&["run", "--dir", d, "--port", "65534", "--ram-gb", &ram]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("--port"), "{}", out.stderr);

    let (mut listeners, base) = reserve_port_range_locked(&mut spawn_lock(), 4);
    let busy = listeners.swap_remove(2);
    drop(listeners);
    let out = run_to_end(&[
        "run",
        "--dir",
        d,
        "--port",
        &base.to_string(),
        "--ram-gb",
        &ram,
    ]);
    drop(busy);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains(&(base + 2).to_string()),
        "stderr should name the busy port {}: {}",
        base + 2,
        out.stderr
    );
    // All shard locks were released on error.
    for id in 0..4 {
        assert_lock_released(&shard_path(dir.path(), id));
    }
}

// Acceptance 2: `--pin` pins shard `i` to the `i`-th allowed core, and refuses
// when the store has more shards than allowed cores.
#[test]
fn pin_assigns_each_shard_thread_to_its_allowed_core_and_rejects_too_few_cores() {
    let allowed = emberkv_uring::sys::allowed_cores().expect("allowed_cores");
    assert!(!allowed.is_empty());
    let chosen: Vec<usize> = if allowed.len() >= 3 {
        vec![
            allowed[0],
            allowed[allowed.len() / 2],
            allowed[allowed.len() - 1],
        ]
    } else {
        allowed
    };
    let n = chosen.len() as u16;
    let core_list = chosen
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");

    // Too many shards for the allowed cores -> error, non-zero exit.
    let too_many = TestDir::new("t82-pin-too-many");
    let n_plus_one = (n + 1).to_string();
    assert_eq!(format_shards(&too_many, &n_plus_one, &[]).code, Some(0));
    let ram_over = store_args(too_many.path(), u32::from(n + 1) * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let port_over = free_port_range(n + 1).to_string();
    let out = {
        let _lock = spawn_lock();
        Command::new("taskset")
            .args([
                "-c",
                &core_list,
                SERVER,
                "run",
                "--dir",
                too_many.path().to_str().expect("utf-8"),
                "--port",
                &port_over,
                "--ram-gb",
                &ram_over,
                "--pin",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run taskset")
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("--pin") && stderr.contains("cores"),
        "{stderr}"
    );

    // Exact match: shard i runs pinned to chosen[i].
    let dir = TestDir::new("t82-pin-ok");
    assert_eq!(format_run_shards(&dir, &n.to_string(), &[]).code, Some(0));
    let ram = store_args(dir.path(), u32::from(n) * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let mut server = Server::start_shards_taskset(&chosen, dir.path(), n, &ram, &["--pin"]);
    for id in 0..n {
        let hello = Hello::decode(&raw_hello(server.port + id)).expect("HELLO");
        assert_eq!((hello.shard_id, hello.nshards), (id, n));
    }
    let cpus = shard_thread_cpus(server.child.id());
    for (i, &core) in chosen.iter().enumerate() {
        let name = format!("shard-{i}");
        assert_eq!(
            cpus.get(&name).map(String::as_str),
            Some(core.to_string().as_str()),
            "expected {name} on core {core}, got {cpus:?}"
        );
    }
    let mut c = server.ready_client_n(n);
    assert_eq!(
        c.put(Class::Durable, b"pinned-k", b"pinned-v", 0)
            .expect("put"),
        Ok(())
    );
    assert_eq!(
        c.get(Class::Durable, b"pinned-k").expect("get"),
        Ok(Some(b"pinned-v".to_vec()))
    );
    drop(c);
    let (code, err) = server.terminate();
    assert_eq!(code, Some(0), "{err}");
}

// Acceptance 4 (real binary): when one shard emits `Fatal`, the server writes
// the error to stderr and exits non-zero without cleanly shutting down the
// other shard.
#[test]
fn fatal_in_one_shard_of_real_server_exits_nonzero_without_clean_shutdown() {
    let dir = TestDir::new("t82-fatal-bin");
    assert_eq!(format_run_shards(&dir, "2", &[]).code, Some(0));
    let (sb0_init, _) = superblocks(&dir);
    let ram = store_args(dir.path(), 2 * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();

    // Run once and kill -9 so shard 0 is dirty (`clean == false`).
    let mut server = Server::start_shards(dir.path(), 2, &ram, &[]);
    let mut client = server.ready_client_n(2);
    for i in 0..16u32 {
        let k = format!("dirty-{i}");
        assert_eq!(
            client
                .put(Class::Durable, k.as_bytes(), b"val", 0)
                .expect("put"),
            Ok(())
        );
    }
    drop(client);
    server.kill9();
    let (a0, b0) = superblocks(&dir);
    assert!(
        !a0.clean && !b0.clean,
        "shard 0 must be dirty after kill -9"
    );

    // Make shard 1 pass `open_store` but emit `Action::Fatal` in `Shard`:
    // `ckpt_lsn = 1` with `ckpt_first_seg = None` is valid to decode yet fatal
    // during boot.
    patch_superblocks(&shard_path(dir.path(), 1), |b| {
        b[SB_AT_CKPT_LSN..SB_AT_CKPT_LSN + 8].copy_from_slice(&1u64.to_le_bytes());
    });

    let port = free_port_range(2).to_string();
    let out = run_to_end(&[
        "run",
        "--dir",
        dir.path().to_str().expect("utf-8"),
        "--port",
        &port,
        "--ram-gb",
        &ram,
    ]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains("shard 1") && out.stderr.contains("ckpt_lsn"),
        "expected shard 1 fatal reason on stderr, got: {}",
        out.stderr
    );
    assert!(!shows_store_id(&out.stderr, &sb0_init.store_id));

    // Shard 0 did not perform a graceful shutdown (`clean` stays false).
    let (a0_after, b0_after) = superblocks(&dir);
    assert!(
        !a0_after.clean && !b0_after.clean,
        "shard 0 should not have cleanly shut down on shard 1's Fatal"
    );
}

// === T-8.4: multi-shard graceful shutdown, warm restart, and kill -9 =========

/// Active superblock of `shard_id` in `dir`.
fn active_superblock(dir: &Path, shard_id: u16) -> Superblock {
    let file = File::open(shard_path(dir, shard_id)).expect("open shard file");
    let mut a = [0u8; SB_LEN];
    let mut b = [0u8; SB_LEN];
    file.read_exact_at(&mut a, 0).expect("read copy A");
    file.read_exact_at(&mut b, SB_SIZE).expect("read copy B");
    emberkv_core::superblock::pick_superblock(&a, &b).expect("valid superblock")
}

// Acceptance 1 and 3: 4 shards, write both classes (durable PUT/overwrite/DELETE
// plus SSD-resident cache keys on every shard), SIGTERM -> exit 0, reopen ->
// every shard takes the warm path (recover_replayed == 0, clean flipped back to
// 0 per INV-20), every durable key is intact, and every SSD cache key is still
// served from the SSD.
#[test]
fn four_shards_sigterm_warm_restart_preserves_durable_and_ssd_cache_keys() {
    let dir = TestDir::new("t84-warm-four");
    format_cache_pressure_store(&dir, "4");
    let ram = store_args(dir.path(), 4 * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let mut server = Server::start_shards(dir.path(), 4, &ram, &[]);
    let mut client = server.ready_client_n(4);

    let stat = |c: &mut Client, id: u16, name: &str| {
        stat_counter(&c.stats(id).expect("stats I/O"), name).expect("counter")
    };

    // Durable class: live keys, overwrites, and tombstones routed across all 4 shards.
    let mut durable_live = Vec::new();
    let mut durable_deleted = Vec::new();
    for i in 0..200u32 {
        let key = format!("t84-dur-{i:04}").into_bytes();
        let val = format!("t84-val-v1-{i:04}").into_bytes();
        assert_eq!(
            client.put(Class::Durable, &key, &val, 0).expect("put"),
            Ok(())
        );
        if i % 5 == 0 {
            let val2 = format!("t84-val-v2-{i:04}").into_bytes();
            assert_eq!(
                client
                    .put(Class::Durable, &key, &val2, 0)
                    .expect("overwrite"),
                Ok(())
            );
            durable_live.push((key, val2));
        } else if i % 7 == 0 {
            assert_eq!(client.delete(Class::Durable, &key).expect("delete"), Ok(()));
            durable_deleted.push(key);
        } else {
            durable_live.push((key, val));
        }
    }
    for id in 0..4u16 {
        assert!(
            stat(&mut client, id, "put_durable") > 0,
            "shard {id} received no durable PUTs"
        );
    }

    // Cache class: heat keys on every shard and push them down to C streams on SSD.
    let make_cache_val = |i: u32| {
        let mut v = vec![(i.wrapping_mul(17) & 0xFF) as u8; VAL_MAX];
        v[..4].copy_from_slice(&i.to_le_bytes());
        v
    };
    let mut heated = Vec::with_capacity(800);
    for i in 0..800u32 {
        let key = format!("t84-cache-{i:04}").into_bytes();
        let val = make_cache_val(i);
        assert_eq!(
            client.put(Class::Cache, &key, &val, 0).expect("cache put"),
            Ok(())
        );
        assert_eq!(
            client.get(Class::Cache, &key).expect("cache heat get"),
            Ok(Some(val.clone()))
        );
        heated.push((key, val));
    }

    let filler_val = vec![0xA5u8; VAL_MAX];
    let mut filler_seq = 0u32;
    let mut all_wrote_c = false;
    for _ in 0..600 {
        let mut pipe = client.pipeline();
        for _ in 0..64 {
            let k = format!("t84-filler-{filler_seq:05}");
            filler_seq += 1;
            pipe.put(Class::Cache, k.as_bytes(), &filler_val, 0);
        }
        assert!(pipe
            .finish()
            .expect("filler batch")
            .iter()
            .all(|r| r.status == Status::Ok));
        if (0..4u16).all(|id| stat(&mut client, id, "ssd_bytes_c") >= u64::from(SEG_SIZE)) {
            all_wrote_c = true;
            break;
        }
    }
    assert!(all_wrote_c, "every shard must write a C segment to SSD");

    // Confirm SSD-resident cache keys on every shard (one GET per key moves
    // freq 0 -> 1 so the record stays on SSD without RAM promotion).
    let mut ssd_cache: [Vec<(Vec<u8>, Vec<u8>)>; 4] = Default::default();
    for (key, val) in heated {
        if ssd_cache.iter().all(|v| v.len() >= 8) {
            break;
        }
        let before: [u64; 4] =
            std::array::from_fn(|id| stat(&mut client, id as u16, "hit_ssd_cache"));
        match client.get(Class::Cache, &key).expect("ssd probe get") {
            Ok(Some(got)) => {
                assert_eq!(got, val);
                for id in 0..4usize {
                    if stat(&mut client, id as u16, "hit_ssd_cache") > before[id] {
                        ssd_cache[id].push((key, val));
                        break;
                    }
                }
            }
            Ok(None) => {}
            Err(other) => panic!("unexpected cache probe status {other:?}"),
        }
    }
    for (id, keys) in ssd_cache.iter().enumerate() {
        assert!(
            !keys.is_empty(),
            "expected confirmed SSD cache keys on shard {id}"
        );
    }

    // One SIGTERM stops every shard cleanly and exits 0.
    drop(client);
    let (code, stderr) = server.terminate();
    assert_eq!(code, Some(0), "SIGTERM exit failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    for id in 0..4u16 {
        assert!(
            active_superblock(dir.path(), id).clean,
            "shard {id} did not write clean=1 superblock on SIGTERM"
        );
    }

    // Reopen: every shard takes the warm path.
    let mut server = Server::start_shards(dir.path(), 4, &ram, &[]);
    let mut client = server.ready_client_n(4);

    for id in 0..4u16 {
        assert_eq!(
            stat(&mut client, id, "recover_replayed"),
            0,
            "shard {id} should have taken the warm path (recover_replayed == 0)"
        );
        assert!(
            !active_superblock(dir.path(), id).clean,
            "shard {id} must clear clean=0 before Ready (INV-20)"
        );
    }

    for (key, val) in &durable_live {
        assert_eq!(
            client.get(Class::Durable, key).expect("durable get"),
            Ok(Some(val.clone()))
        );
    }
    for key in &durable_deleted {
        assert_eq!(
            client
                .get(Class::Durable, key)
                .expect("deleted durable get"),
            Ok(None)
        );
    }
    for (id, keys) in ssd_cache.iter().enumerate() {
        let before = stat(&mut client, id as u16, "hit_ssd_cache");
        for (key, val) in keys {
            assert_eq!(
                client.get(Class::Cache, key).expect("warm ssd cache get"),
                Ok(Some(val.clone())),
                "shard {id} lost an SSD cache key across warm restart"
            );
        }
        let after = stat(&mut client, id as u16, "hit_ssd_cache");
        assert!(
            after >= before + keys.len() as u64,
            "shard {id} expected >= {} SSD cache hits after reopen, got {}",
            before + keys.len() as u64,
            after
        );
    }

    drop(client);
    let (code, stderr) = server.terminate();
    assert_eq!(code, Some(0), "second clean SIGTERM failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
}

// Acceptance 1 under concurrent 4-shard write load: SIGTERM exits 0 and keeps
// every acknowledged durable key on every shard.
#[test]
fn four_shards_sigterm_under_write_load_exits_zero_and_keeps_every_confirmed_key() {
    let cfg = KillCfg {
        rounds: 3,
        delay_ms: 20..=150,
        ..KillCfg::four_shards_short()
    };
    kill_rounds("t84-sigterm-four", &cfg, Stop::Term);
}

// Acceptance 4, short version (runs in `cargo test`): 5 rounds with 4 shards.
#[test]
fn kill_9_four_shards_short_lose_no_confirmed_key() {
    kill_rounds(
        "t84-kill-four-short",
        &KillCfg::four_shards_short(),
        Stop::Kill,
    );
}

// Acceptance 4, full version: `cargo test --release -p emberkv-server
// --test store kill_9_100_rounds_four_shards -- --ignored`.
#[test]
#[ignore = "100 rounds across 4 shards; run by hand in release mode"]
fn kill_9_100_rounds_four_shards_lose_no_confirmed_key() {
    let cfg = KillCfg::four_shards_100();
    let started = Instant::now();
    kill_rounds("t84-kill-four-100", &cfg, Stop::Kill);
    println!(
        "kill_9_four_shards: {} rounds, {} shards, format every {}, {} keys, {} B a round, \
         {} GiB/shard, seed {}: ok in {:.1?}",
        cfg.rounds,
        cfg.nshards,
        cfg.format_every,
        cfg.keys,
        cfg.bytes_per_round,
        cfg.shard_gb,
        cfg.seed,
        started.elapsed()
    );
}

// === Stage-8 review fixes: startup SIGTERM, multi-shard ckpt flags, 8-shard routing ===

/// Kills and reaps the child if the test panics before waiting on it.
struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            if matches!(c.try_wait(), Ok(None)) {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

fn read_superblock_bytes(dir: &Path, shard_id: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 2 * SB_LEN];
    File::open(shard_path(dir, shard_id))
        .expect("open shard")
        .read_exact_at(&mut buf, 0)
        .expect("read superblock copies");
    buf
}

fn send_sigterm_to(pid: u32) {
    let status = {
        let _lock = spawn_lock();
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("run kill")
    };
    assert!(status.success(), "kill -TERM {pid} failed");
}

fn wait_child_exit(guard: &mut ChildGuard) -> (Option<i32>, String) {
    let start = Instant::now();
    let child = guard.0.as_mut().expect("child");
    let code = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status.code();
        }
        assert!(start.elapsed() < WAIT, "server did not exit after SIGTERM");
        thread::sleep(Duration::from_millis(5));
    };
    let mut stderr = String::new();
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut stderr);
    }
    (code, stderr)
}

// Finding 1: SIGTERM during the lock retry loop ends the wait at once, exits
// with code 0, boots no shard, and leaves every superblock unchanged.
#[test]
fn sigterm_during_lock_wait_exits_zero_without_booting_or_mutating_superblocks() {
    let dir = TestDir::new("s8-sigterm-lock-wait");
    let out = format_run_shards(&dir, "2", &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let sb0_before = read_superblock_bytes(dir.path(), 0);
    let sb1_before = read_superblock_bytes(dir.path(), 1);

    // Hold shard 1's lock; leave shard 0 unlocked so observing shard 0 become
    // locked proves the server installed its signal handler and is waiting on
    // shard 1's lock.
    let lock1 = File::open(shard_path(dir.path(), 1)).expect("open shard 1");
    lock1.try_lock().expect("lock shard 1");

    let ram = store_args(dir.path(), 2 * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let port = free_port_range(2).to_string();
    let child = spawn_piped(&[
        "run",
        "--dir",
        dir.path().to_str().expect("utf-8"),
        "--port",
        &port,
        "--ram-gb",
        &ram,
    ]);
    let mut guard = ChildGuard(Some(child));

    let start = Instant::now();
    loop {
        if let Some(status) = guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
        {
            let mut err = String::new();
            if let Some(mut s) = guard.0.as_mut().expect("child").stderr.take() {
                let _ = s.read_to_string(&mut err);
            }
            panic!("server exited before locking shard 0: {status}: {err}");
        }
        let probe = File::open(shard_path(dir.path(), 0)).expect("open shard 0");
        match probe.try_lock() {
            Err(fs::TryLockError::WouldBlock) => break,
            Ok(()) => drop(probe),
            Err(fs::TryLockError::Error(e)) => panic!("try_lock shard 0: {e}"),
        }
        assert!(start.elapsed() < WAIT, "server never locked shard 0");
        thread::sleep(Duration::from_millis(10));
    }

    // Send SIGTERM while shard 1's lock is still held: if SIGTERM were ignored
    // the server would wait RETRY_FOR and exit 1 ("in use").
    send_sigterm_to(guard.0.as_ref().expect("child").id());
    let (code, stderr) = wait_child_exit(&mut guard);
    drop(lock1);

    assert_eq!(
        code,
        Some(0),
        "expected exit 0 on SIGTERM during lock wait: {stderr}"
    );
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert_eq!(
        read_superblock_bytes(dir.path(), 0),
        sb0_before,
        "shard 0 superblocks changed"
    );
    assert_eq!(
        read_superblock_bytes(dir.path(), 1),
        sb1_before,
        "shard 1 superblocks changed"
    );
    for id in 0..2u16 {
        assert_lock_released(&shard_path(dir.path(), id));
    }
}

// Finding 1: SIGTERM during the port retry loop ends the wait at once, exits
// with code 0, boots no shard, and leaves every superblock unchanged.
#[test]
fn sigterm_during_port_wait_exits_zero_without_booting_or_mutating_superblocks() {
    let dir = TestDir::new("s8-sigterm-port-wait");
    let out = format_run_shards(&dir, "2", &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let sb0_before = read_superblock_bytes(dir.path(), 0);
    let sb1_before = read_superblock_bytes(dir.path(), 1);

    let (listeners, base) = reserve_port_range_locked(&mut spawn_lock(), 2);
    // Hold shard 1's port; leave shard 0's port free so observing `base` become
    // busy proves the server installed its signal handler, opened all shards,
    // bound `base`, and is now retrying `base + 1`.
    let [free_port0, busy_port1] = listeners.try_into().expect("two listeners");
    drop(free_port0);

    let ram = store_args(dir.path(), 2 * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let child = spawn_piped(&[
        "run",
        "--dir",
        dir.path().to_str().expect("utf-8"),
        "--port",
        &base.to_string(),
        "--ram-gb",
        &ram,
    ]);
    let mut guard = ChildGuard(Some(child));

    let start = Instant::now();
    loop {
        if let Some(status) = guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
        {
            let mut err = String::new();
            if let Some(mut s) = guard.0.as_mut().expect("child").stderr.take() {
                let _ = s.read_to_string(&mut err);
            }
            panic!("server exited before binding shard 0 port: {status}: {err}");
        }
        match TcpListener::bind(("127.0.0.1", base)) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => break,
            Ok(probe) => drop(probe),
            Err(e) => panic!("probe bind {base}: {e}"),
        }
        assert!(start.elapsed() < WAIT, "server never bound shard 0 port");
        thread::sleep(Duration::from_millis(10));
    }

    // Send SIGTERM while port+1 is still held: if SIGTERM were ignored the
    // server would wait RETRY_FOR and exit 1 ("Address already in use").
    send_sigterm_to(guard.0.as_ref().expect("child").id());
    let (code, stderr) = wait_child_exit(&mut guard);
    drop(busy_port1);

    assert_eq!(
        code,
        Some(0),
        "expected exit 0 on SIGTERM during port wait: {stderr}"
    );
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
    assert_eq!(
        read_superblock_bytes(dir.path(), 0),
        sb0_before,
        "shard 0 superblocks changed"
    );
    assert_eq!(
        read_superblock_bytes(dir.path(), 1),
        sb1_before,
        "shard 1 superblocks changed"
    );
    for id in 0..2u16 {
        assert_lock_released(&shard_path(dir.path(), id));
    }
    TcpListener::bind(("127.0.0.1", base)).expect("shard 0 port must be released");
}

// Finding 3: `--ckpt-d0-mb` and `--ckpt-interval-s` apply to every shard of a
// multi-shard store, and default to the constants when omitted.
#[test]
fn ckpt_flags_reach_every_shard_in_a_multi_shard_store() {
    let dir = four_shards("ckpt-flags-four");
    let _no_spawn = spawn_lock();
    let ram_segs = 4 * RAM_SEGS_MIN_SSD;

    let mut args = store_args(dir.path(), ram_segs);
    let shards = open_store(&args).expect("open default");
    assert_eq!(shards.len(), 4);
    for (id, shard) in (0u16..4).zip(&shards) {
        assert_eq!(shard.cfg.shard_id, id);
        assert_eq!(shard.cfg.ckpt_d0_bytes, CKPT_D0_BYTES);
        assert_eq!(shard.cfg.ckpt_max_interval_s, CKPT_MAX_INTERVAL_S);
        assert_eq!(shard.cfg.ckpt_pages_per_tick, CKPT_PAGES_PER_TICK);
        assert!(!shard.cfg.no_ttl_classes);
    }
    drop(shards);

    args.ckpt_d0_mb = Some(1);
    args.ckpt_interval_s = Some(1);
    let shards = open_store(&args).expect("open 1/1");
    assert_eq!(shards.len(), 4);
    for shard in &shards {
        assert_eq!(shard.cfg.ckpt_d0_bytes, 1 << 20);
        assert_eq!(shard.cfg.ckpt_max_interval_s, 1);
    }
    drop(shards);

    args.ckpt_d0_mb = Some(3);
    args.ckpt_interval_s = Some(600);
    let shards = open_store(&args).expect("open 3/600");
    assert_eq!(shards.len(), 4);
    for shard in &shards {
        assert_eq!(shard.cfg.ckpt_d0_bytes, 3 << 20);
        assert_eq!(shard.cfg.ckpt_max_interval_s, 600);
        assert_eq!(shard.cfg.ckpt_pages_per_tick, CKPT_PAGES_PER_TICK);
        assert!(!shard.cfg.no_ttl_classes);
    }
    drop(shards);

    // Each flag independently reaches every shard while the other stays default.
    args.ckpt_d0_mb = Some(2);
    args.ckpt_interval_s = None;
    let shards = open_store(&args).expect("open d0 only");
    for shard in &shards {
        assert_eq!(shard.cfg.ckpt_d0_bytes, 2 << 20);
        assert_eq!(shard.cfg.ckpt_max_interval_s, CKPT_MAX_INTERVAL_S);
    }
    drop(shards);

    args.ckpt_d0_mb = None;
    args.ckpt_interval_s = Some(45);
    let shards = open_store(&args).expect("open interval only");
    for shard in &shards {
        assert_eq!(shard.cfg.ckpt_d0_bytes, CKPT_D0_BYTES);
        assert_eq!(shard.cfg.ckpt_max_interval_s, 45);
    }
}

/// Sends one framed request directly to `127.0.0.1:port` and returns the
/// decoded response.
fn raw_request(
    port: u16,
    opcode: Opcode,
    class: Class,
    key: &[u8],
    value: &[u8],
) -> emberkv_proto::ResponseFrame {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(WAIT))
        .expect("set_read_timeout");
    let mut out = Vec::new();
    encode_request(
        &RequestFrame {
            opcode,
            class,
            req_id: 1,
            ttl_s: 0,
            key: key.to_vec(),
            value: value.to_vec(),
        },
        &mut out,
    );
    stream.write_all(&out).expect("write request");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Parsed::Frame { frame, .. } = parse_response(&buf) {
            return frame;
        }
        let n = stream.read(&mut chunk).expect("read response");
        assert!(n > 0, "connection closed before response");
        buf.extend_from_slice(&chunk[..n]);
    }
}

// Finding 4: real 8-shard server - a wrong-shard request is refused with
// ERR_WRONG_SHARD and creates no slot, and keys routed by Client reach the
// exact right shard.
#[test]
fn eight_shard_real_server_refuses_wrong_shard_without_slot_and_routes_client_keys() {
    const N: u16 = 8;
    let dir = TestDir::new("s8-real-8-shard-routing");
    let out = format_run_shards(&dir, "8", &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let (sb0, _) = superblocks(&dir);
    let ram = store_args(dir.path(), u32::from(N) * RAM_SEGS_MIN_SSD)
        .ram_gb
        .to_string();
    let mut server = Server::start_shards(dir.path(), N, &ram, &[]);
    let mut client = server.ready_client_n(N);

    for id in 0..N {
        let h = Hello::decode(&raw_hello(server.port + id)).expect("HELLO");
        assert_eq!((h.shard_id, h.nshards, h.hash_seed), (id, N, sb0.hash_seed));
    }

    let stat = |c: &mut Client, id: u16, name: &str| {
        stat_counter(&c.stats(id).expect("STATS"), name).expect("counter")
    };

    // Discover one key owned by each of the 8 shards for both classes by
    // probing raw GET across all 8 shard ports.
    let mut owned_keys: Vec<(Class, u16, Vec<u8>, Vec<u8>)> = Vec::new();
    for class in [Class::Cache, Class::Durable] {
        let mut found = [false; N as usize];
        let mut i = 0u32;
        while found.iter().any(|&ok| !ok) {
            let key = format!("r8-{}-{i}", class.code()).into_bytes();
            i += 1;
            let mut owner = None;
            for id in 0..N {
                let resp = raw_request(server.port + id, Opcode::Get, class, &key, &[]);
                match resp.status {
                    Status::NotFound => {
                        assert!(owner.is_none(), "two shards accepted key {key:?}");
                        owner = Some(id);
                    }
                    Status::ErrWrongShard => {}
                    other => panic!("unexpected probe status {other:?} on shard {id}"),
                }
            }
            let owner = owner.expect("exactly one shard must own every key");
            if !found[usize::from(owner)] {
                found[usize::from(owner)] = true;
                let val = format!("val-{}-{owner}", class.code()).into_bytes();
                owned_keys.push((class, owner, key, val));
            }
        }
    }

    // Wrong-shard PUT and DELETE are refused and create no slot on any shard.
    for &(class, owner, ref key, ref val) in &owned_keys {
        let wrong = (owner + 1) % N;
        let put_resp = raw_request(server.port + wrong, Opcode::Put, class, key, val);
        assert_eq!(
            put_resp.status,
            Status::ErrWrongShard,
            "wrong-shard PUT to shard {wrong} (owner {owner}) must be refused"
        );
        let del_resp = raw_request(server.port + wrong, Opcode::Delete, class, key, &[]);
        assert_eq!(
            del_resp.status,
            Status::ErrWrongShard,
            "wrong-shard DELETE to shard {wrong} (owner {owner}) must be refused"
        );
    }
    for id in 0..N {
        assert_eq!(
            stat(&mut client, id, "index_used_slots"),
            0,
            "wrong-shard requests must create no slot on shard {id}"
        );
        assert_eq!(stat(&mut client, id, "put_cache"), 0);
        assert_eq!(stat(&mut client, id, "put_durable"), 0);
    }

    // Client-routed PUT reaches the exact owner shard (verified by per-shard
    // stats delta and a direct raw GET on that owner shard).
    for &(class, owner, ref key, ref val) in &owned_keys {
        let put_stat = match class {
            Class::Cache => "put_cache",
            Class::Durable => "put_durable",
        };
        let before_puts: [u64; N as usize] =
            std::array::from_fn(|id| stat(&mut client, id as u16, put_stat));
        let before_slots: [u64; N as usize] =
            std::array::from_fn(|id| stat(&mut client, id as u16, "index_used_slots"));

        assert_eq!(client.put(class, key, val, 0).expect("client put"), Ok(()));

        for id in 0..N {
            let delta = u64::from(id == owner);
            assert_eq!(
                stat(&mut client, id, put_stat),
                before_puts[usize::from(id)] + delta,
                "client PUT for owner {owner} hit wrong shard {id}"
            );
            assert_eq!(
                stat(&mut client, id, "index_used_slots"),
                before_slots[usize::from(id)] + delta,
                "slot count mismatch on shard {id} after PUT for owner {owner}"
            );
        }

        let direct = raw_request(server.port + owner, Opcode::Get, class, key, &[]);
        assert_eq!(direct.status, Status::Ok);
        assert_eq!(direct.payload, *val);
        let wrong_get = raw_request(
            server.port + ((owner + 1) % N),
            Opcode::Get,
            class,
            key,
            &[],
        );
        assert_eq!(wrong_get.status, Status::ErrWrongShard);
        assert_eq!(
            client.get(class, key).expect("client get"),
            Ok(Some(val.clone()))
        );
    }

    // Bulk pipelined PUTs and GETs across all 8 shards route with zero
    // ErrWrongShard and reach every shard.
    const BULK_CACHE: usize = 400;
    const BULK_DURABLE: usize = 160;
    let mut pipe = client.pipeline();
    for i in 0..BULK_CACHE {
        pipe.put(
            Class::Cache,
            format!("bulk-c-{i}").as_bytes(),
            format!("vc-{i}").as_bytes(),
            0,
        );
    }
    for i in 0..BULK_DURABLE {
        pipe.put(
            Class::Durable,
            format!("bulk-d-{i}").as_bytes(),
            format!("vd-{i}").as_bytes(),
            0,
        );
    }
    let put_replies = pipe.finish().expect("bulk put pipeline");
    assert_eq!(put_replies.len(), BULK_CACHE + BULK_DURABLE);
    assert!(
        put_replies.iter().all(|r| r.status == Status::Ok),
        "pipelined PUTs hit unexpected status"
    );

    let mut pipe = client.pipeline();
    for i in 0..BULK_CACHE {
        pipe.get(Class::Cache, format!("bulk-c-{i}").as_bytes());
    }
    for i in 0..BULK_DURABLE {
        pipe.get(Class::Durable, format!("bulk-d-{i}").as_bytes());
    }
    let get_replies = pipe.finish().expect("bulk get pipeline");
    assert_eq!(get_replies.len(), BULK_CACHE + BULK_DURABLE);
    for (i, reply) in get_replies[..BULK_CACHE].iter().enumerate() {
        assert_eq!(reply.status, Status::Ok);
        assert_eq!(reply.payload, format!("vc-{i}").as_bytes());
    }
    for (i, reply) in get_replies[BULK_CACHE..].iter().enumerate() {
        assert_eq!(reply.status, Status::Ok);
        assert_eq!(reply.payload, format!("vd-{i}").as_bytes());
    }

    let mut total_cache = 0u64;
    let mut total_durable = 0u64;
    for id in 0..N {
        let pc = stat(&mut client, id, "put_cache");
        let pd = stat(&mut client, id, "put_durable");
        assert!(pc > 1, "shard {id} received too few cache keys ({pc})");
        assert!(pd > 1, "shard {id} received too few durable keys ({pd})");
        assert!(stat(&mut client, id, "get_cache") > 0);
        assert!(stat(&mut client, id, "get_durable") > 0);
        total_cache += pc;
        total_durable += pd;
    }
    assert_eq!(total_cache, u64::from(N) + BULK_CACHE as u64);
    assert_eq!(total_durable, u64::from(N) + BULK_DURABLE as u64);

    drop(client);
    let (code, stderr) = server.terminate();
    assert_eq!(code, Some(0), "8-shard SIGTERM failed: {stderr}");
    assert!(stderr.trim().is_empty(), "unexpected stderr: {stderr}");
}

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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use emberkv_buf::AlignedBuf;
use emberkv_client::{Class, Client, Status};
use emberkv_core::api::{Action, Event, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, MAX_SSD_SEGS, NONE_U32,
    RAM_SEGS_MIN_SSD, SB_SIZE, SEG_BASE, SEG_SIZE,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{decode_superblock, Superblock};
use emberkv_core::types::Time;
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, PROTO_VER,
};
use emberkv_server::store::{open_store, shard_path};
use emberkv_server::StoreArgs;

const SERVER: &str = env!("CARGO_BIN_EXE_emberkv-server");
const TARGET_TMP: &str = env!("CARGO_TARGET_TMPDIR");

/// Longest to wait for a process to listen or exit.
const WAIT: Duration = Duration::from_secs(20);
/// Longest to wait for the shard to be ready once the server listens.
const READY_WITHIN: Duration = Duration::from_secs(10);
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
const SB_AT_CRC: usize = 4092;
const SB_LEN: usize = SB_SIZE as usize;

/// Held while a child process is started and while [`free_port`] has its
/// listener open: a child forked in that moment would inherit the listener.
static SPAWN: Mutex<()> = Mutex::new(());

fn spawn_lock() -> MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn free_port() -> u16 {
    let _lock = spawn_lock();
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    l.local_addr().expect("addr").port()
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
        let port = free_port();
        let lock = spawn_lock();
        let child = Command::new(SERVER)
            .args(["run", "--dir", dir.to_str().expect("utf-8 path")])
            .args(["--port", &port.to_string(), "--ram-gb", RUN_RAM_GB])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn server");
        drop(lock);
        let mut server = Server { child, port };
        server.wait_listening();
        server
    }

    /// Waits until the port accepts a connection. A server that exits first
    /// is a failure: nobody retries for it.
    fn wait_listening(&mut self) {
        let start = Instant::now();
        while TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                let mut err = String::new();
                if let Some(mut e) = self.child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                panic!("server exited early with {status}: {err}");
            }
            assert!(start.elapsed() < WAIT, "server never listened");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A client of this server, once its shard answers requests.
    fn ready_client(&mut self) -> Client {
        let start = Instant::now();
        loop {
            if let Ok(mut c) = Client::connect("127.0.0.1", self.port) {
                match c.get(Class::Durable, b"ready-probe") {
                    Ok(Ok(_)) => return c,
                    Ok(Err(Status::ErrNotReady)) | Err(_) => {}
                    Ok(Err(other)) => panic!("probe answered {other:?}"),
                }
            }
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                panic!("server exited while starting: {status}");
            }
            assert!(start.elapsed() < READY_WITHIN, "shard never became ready");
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
fn only_serving_multiple_shards_and_pinning_are_still_unsupported() {
    let dir = TestDir::new("format-unsupported");
    let target = dir.path().join("s");
    let t = target.to_str().expect("utf-8");
    let out = run_to_end(&["run", "--dir", t, "--port", "7", "--ram-gb", "1", "--pin"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("not supported yet"), "{}", out.stderr);
    assert!(!target.exists());
    let mut args = format_args(&target, SMALL_GB, &[]);
    args[4] = "1001";
    let out = run_to_end(&args);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("--shards"));
    assert!(!target.exists());
    args[4] = "2";
    assert_eq!(run_to_end(&args).code, Some(0));
    let out = run_to_end(&["run", "--dir", t, "--port", "7", "--ram-gb", "1"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("not supported yet"), "{}", out.stderr);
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
    // A child forked by another test while the file is open holds the lock too
    // until its `exec`, so nothing may be spawned meanwhile.
    let _no_spawn = spawn_lock();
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
    assert!(other.try_lock().is_err(), "the file is not locked");
    drop(opened);
    assert!(other.try_lock().is_ok(), "the lock outlived its file");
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
    let _no_spawn = spawn_lock();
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
        File::open(shard_path(dir.path(), id))
            .unwrap()
            .try_lock()
            .unwrap();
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
    let out = run_shards(&dir, min);
    assert_eq!(out.code, Some(2));
    assert!(out.stderr.contains("not supported yet"), "{}", out.stderr);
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
        delay_ms: 80..=120,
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
    rounds: u32,
    /// `format --force` again before every round whose number is a multiple of this.
    format_every: u32,
    /// Keys the writer picks from.
    keys: usize,
    /// The writer stops sending after about this many value bytes in a round.
    bytes_per_round: usize,
    /// Wait before the server is stopped, in milliseconds.
    delay_ms: std::ops::RangeInclusive<u64>,
    shard_gb: String,
    seed: u64,
}

impl KillCfg {
    /// The short version that runs in `cargo test`: at most 5 rounds.
    fn short() -> KillCfg {
        KillCfg {
            rounds: 5,
            format_every: 50,
            keys: 2000,
            bytes_per_round: 2 << 20,
            delay_ms: 5..=200,
            shard_gb: RUN_GB.to_string(),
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
) -> JoinHandle<Model> {
    thread::spawn(move || {
        let keys = model.confirmed.len() as u64;
        let mut sent = 0usize;
        while !stop.load(Ordering::Relaxed) {
            if sent >= budget {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let mut ops = Vec::with_capacity(BATCH);
            let mut pipe = client.pipeline();
            for _ in 0..BATCH {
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

fn format_store_for_test(dir: &Path, gb: &str, force: bool) {
    let extra: &[&str] = if force { &["--force"] } else { &[] };
    let out = format_cli(dir, gb, extra);
    assert_eq!(out.code, Some(0), "format failed: {}", out.stderr);
}

/// The kill test: rounds of write load, stop the server (`stop`), start it
/// again, wait for it, read every key.
fn kill_rounds(name: &str, cfg: &KillCfg, stop: Stop) {
    let dir = TestDir::new(name);
    let seed = cfg.seed;
    format_store_for_test(dir.path(), &cfg.shard_gb, false);
    let mut model = Model::new(cfg.keys);
    let mut server = Server::start(dir.path(), &[]);
    let mut client = server.ready_client();
    for round in 0..cfg.rounds {
        let ctx = format!("seed {seed}, {stop:?} round {round}");
        if round > 0 && round % cfg.format_every == 0 {
            drop(client);
            server.kill9();
            format_store_for_test(dir.path(), &cfg.shard_gb, true);
            model.reset();
            server = Server::start(dir.path(), &[]);
            client = server.ready_client();
        }
        let mut rng = Rng(mix(seed ^ u64::from(round)));
        let delay = rng.below(cfg.delay_ms.end() - cfg.delay_ms.start() + 1) + cfg.delay_ms.start();
        let flag = Arc::new(AtomicBool::new(false));
        let writer = write_load(
            client,
            model,
            Rng(mix(seed ^ 0x77 ^ u64::from(round))),
            flag.clone(),
            cfg.bytes_per_round,
        );
        thread::sleep(Duration::from_millis(delay));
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
        flag.store(true, Ordering::Relaxed);
        model = writer
            .join()
            .unwrap_or_else(|_| panic!("{ctx}: the writer panicked"));
        // The next server opens the store at once.
        server = Server::start(dir.path(), &[]);
        client = server.ready_client();
        verify(&mut model, &mut client, &ctx);
    }
    // A test that never got an answer proves nothing.
    assert!(
        model.acked >= BATCH as u64,
        "seed {seed}: only {} writes were answered in {} rounds",
        model.acked,
        cfg.rounds
    );
    println!(
        "{name}: {} writes answered in {} rounds, seed {seed}",
        model.acked, cfg.rounds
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

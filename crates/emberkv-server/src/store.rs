//! The store on files: `format` creates the file of a shard, `run --dir` opens,
//! locks and checks it (`docs/architecture.md` sections 16 and 17,
//! `docs/formats.md` section 8).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_core::api::{Action, IoBuf, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, KEY_MAX, MAX_SSD_SEGS,
    RAM_SEGS_MIN_SSD, SB_SIZE, SEG_BASE, SEG_SIZE, SLOTS_PER_BUCKET, VAL_MAX,
};
use emberkv_core::record::RecordError;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{
    decode_superblock, format, pick_superblock, FormatConfig, Superblock,
};
use emberkv_core::types::Time;
use emberkv_proto::{Hello, PROTO_VER};
use emberkv_uring::{sys, Driver};

use crate::{FormatArgs, StoreArgs, GIB};

/// How long `run` and `format --force` keep trying for a lock or a port that
/// is busy: after `kill -9` the kernel can hold the file a little longer for
/// the io_uring commands still in flight (`docs/architecture.md` section 17).
pub const RETRY_FOR: Duration = Duration::from_secs(5);

/// Time between two tries of a lock or a port.
const RETRY_STEP: Duration = Duration::from_millis(50);

/// The operating system's source of random bytes (D-24).
const RANDOM_SOURCE: &str = "/dev/urandom";

/// Bytes of `store_id` in the superblock.
const STORE_ID_LEN: usize = 16;

/// Bytes of `hash_seed` in the superblock.
const HASH_SEED_LEN: usize = 8;

/// Both superblocks, read together at the start of the file.
const SB_PAIR_LEN: usize = 2 * SB_SIZE as usize;

/// Prefix and suffix of the name of a shard file.
const SHARD_PREFIX: &str = "shard-";
const SHARD_SUFFIX: &str = ".dat";

/// The one shard this version runs (more come in stage 8).
const ONLY_SHARD: u16 = 0;

/// Path of the file of shard `shard_id`: `shard-000.dat`.
pub fn shard_path(dir: &Path, shard_id: u16) -> PathBuf {
    dir.join(shard_name(shard_id))
}

fn shard_name(shard_id: u16) -> String {
    format!("{SHARD_PREFIX}{shard_id:03}{SHARD_SUFFIX}")
}

/// What `run --dir` hands to the driver: the locked file, the configuration of
/// the shard and the `HELLO` answer, all taken from the superblock.
#[derive(Debug)]
pub struct OpenedStore {
    pub file: File,
    pub cfg: ShardConfig,
    pub hello: Hello,
}

// ---------------------------------------------------------------------------
// format
// ---------------------------------------------------------------------------

/// What a `format` command line asks for, once checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FormatPlan {
    pub ssd_segs: u32,
    pub nbuckets: u32,
}

/// `ssd_segs = floor(shard_gb * GiB / SEG_SIZE)` and
/// `nbuckets = ceil(max_keys / SLOTS_PER_BUCKET)`, or the reason one of them
/// cannot be.
pub(crate) fn plan_format(shard_gb: f64, max_keys: u64) -> Result<FormatPlan, String> {
    // SEG_SIZE is a power of two, so the division loses nothing.
    let segs = (shard_gb * GIB / f64::from(SEG_SIZE)).floor();
    if !segs.is_finite() || segs < 1.0 {
        return Err(format!(
            "--shard-gb {shard_gb} is less than one segment of {SEG_SIZE} bytes"
        ));
    }
    if segs > f64::from(MAX_SSD_SEGS) {
        return Err(format!(
            "--shard-gb {shard_gb} is more than the {MAX_SSD_SEGS} segments a shard can have"
        ));
    }
    let nbuckets = max_keys.div_ceil(SLOTS_PER_BUCKET as u64);
    let Ok(nbuckets) = u32::try_from(nbuckets) else {
        return Err(format!(
            "--max-keys {max_keys} needs more index buckets than a shard can have"
        ));
    };
    if nbuckets == 0 {
        return Err("--max-keys must be at least 1".to_string());
    }
    Ok(FormatPlan {
        // Checked above: a whole number from 1 to MAX_SSD_SEGS.
        ssd_segs: segs as u32,
        nbuckets,
    })
}

/// Creates the shard file in `args.dir` (`format`, steps 1 to 6 of the
/// contract). Nothing is printed here, and nothing printed or returned ever
/// holds the `store_id`.
pub fn format_store(args: &FormatArgs) -> Result<(), String> {
    format_store_with(args, Path::new(RANDOM_SOURCE), sys::now())
}

/// `format_store` with the source of random bytes and the clock given.
fn format_store_with(args: &FormatArgs, random: &Path, now: Time) -> Result<(), String> {
    let plan = plan_format(args.shard_gb, args.max_keys)?;
    if args.shards != 1 {
        return Err(format!(
            "--shards {} is not supported yet: one shard only",
            args.shards
        ));
    }
    // The ids are drawn before any file is touched: no randomness, no store.
    let (store_id, hash_seed) = draw_ids(random)?;

    let dir = args.dir.as_path();
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let old = list_shard_files(dir)?;
    if !old.is_empty() && !args.force {
        return Err(format!(
            "{} already holds a store ({}); use --force to replace it",
            dir.display(),
            old.join(", ")
        ));
    }
    // The locks stay until the new file is complete, so a `run` that waits on
    // an old file finds the new one when it gets the lock.
    let _old_locks = lock_and_remove(dir, &old)?;

    let path = shard_path(dir, ONLY_SHARD);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let cfg = FormatConfig {
        shard_id: ONLY_SHARD,
        nshards: 1,
        ssd_segs: plan.ssd_segs,
        nbuckets: plan.nbuckets,
    };
    let built = write_store(&file, dir, &cfg, store_id, hash_seed, now);
    drop(file);
    if built.is_err() {
        // Best effort: the error to report is the first one.
        let _ = fs::remove_file(&path);
    }
    built
}

/// Locks every file of `names` in `dir` (trying again for `RETRY_FOR`), then
/// removes them. The locked files are returned: dropping them lets go.
fn lock_and_remove(dir: &Path, names: &[String]) -> Result<Vec<File>, String> {
    let deadline = Instant::now() + RETRY_FOR;
    let mut held = Vec::new();
    for name in names {
        let path = dir.join(name);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        lock_until(&file, deadline, &path)?;
        held.push(file);
    }
    for name in names {
        let path = dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {}: {e}", path.display())),
        }
    }
    Ok(held)
}

/// Takes the exclusive lock of `file`, trying again until `deadline`.
fn lock_until(file: &File, deadline: Instant, path: &Path) -> Result<(), String> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(in_use(path));
                }
                thread::sleep(RETRY_STEP);
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
    }
}

fn in_use(path: &Path) -> String {
    format!(
        "the store is in use: {} is locked by another process",
        path.display()
    )
}

/// What `format` does to the file and its directory, one call per step, so that
/// a test can watch the order.
trait StoreIo {
    /// Makes the file `len` bytes long, all of it allocated.
    fn allocate(&mut self, len: u64) -> Result<(), String>;
    /// `write_all_at`.
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), String>;
    /// `sync_all` of the file.
    fn sync_file(&mut self) -> Result<(), String>;
    /// `sync_all` of the directory that holds the file.
    fn sync_dir(&mut self) -> Result<(), String>;
}

/// The real file `file` in the directory `dir`.
struct FileIo<'a> {
    file: &'a File,
    dir: &'a Path,
}

impl StoreIo for FileIo<'_> {
    fn allocate(&mut self, len: u64) -> Result<(), String> {
        sys::allocate(self.file, len).map_err(|e| format!("cannot allocate {len} bytes: {e}"))
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), String> {
        self.file
            .write_all_at(bytes, offset)
            .map_err(|e| format!("cannot write at {offset}: {e}"))
    }

    fn sync_file(&mut self) -> Result<(), String> {
        self.file
            .sync_all()
            .map_err(|e| format!("cannot sync the file: {e}"))
    }

    fn sync_dir(&mut self) -> Result<(), String> {
        // Without this the name of the file can be lost with the power.
        File::open(self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("cannot sync the directory {}: {e}", self.dir.display()))
    }
}

/// Steps 4 to 6 of `format` on the new, empty `file`.
fn write_store(
    file: &File,
    dir: &Path,
    cfg: &FormatConfig,
    store_id: [u8; STORE_ID_LEN],
    hash_seed: u64,
    now: Time,
) -> Result<(), String> {
    let path = shard_path(dir, cfg.shard_id);
    file.try_lock()
        .map_err(|e| format!("cannot lock the new file {}: {e}", path.display()))?;
    build_store(&mut FileIo { file, dir }, cfg, store_id, hash_seed, now)
}

/// Allocates the file, carries out the actions of `superblock::format` in
/// order, then syncs the file and the directory.
fn build_store(
    io: &mut impl StoreIo,
    cfg: &FormatConfig,
    store_id: [u8; STORE_ID_LEN],
    hash_seed: u64,
    now: Time,
) -> Result<(), String> {
    let len = u64::from(cfg.ssd_segs)
        .checked_mul(u64::from(SEG_SIZE))
        .and_then(|segs| segs.checked_add(SEG_BASE))
        .ok_or_else(|| "the file length does not fit in 64 bits".to_string())?;
    let mut actions = Vec::new();
    format(cfg, store_id, hash_seed, now, &mut actions);
    // A size `format` refuses is known before anything is done to the file.
    if let Some(Action::Fatal { reason }) = actions.first() {
        return Err(reason.clone());
    }
    io.allocate(len)?;
    for action in actions {
        match action {
            Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } => io.write_at(offset, buf.as_slice())?,
            Action::Sync { .. } => io.sync_file()?,
            Action::Fatal { reason } => return Err(reason),
            _ => return Err("format produced an action it cannot carry out".to_string()),
        }
    }
    io.sync_file()?;
    io.sync_dir()
}

/// `store_id` and `hash_seed` (D-24): two separate reads of `source`, so that
/// neither is derived from the other. A short or failed read is an error.
fn draw_ids(source: &Path) -> Result<([u8; STORE_ID_LEN], u64), String> {
    let store_id = read_random::<STORE_ID_LEN>(source)?;
    let seed = read_random::<HASH_SEED_LEN>(source)?;
    Ok((store_id, u64::from_le_bytes(seed)))
}

fn read_random<const N: usize>(source: &Path) -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    File::open(source)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| {
            format!(
                "cannot read {N} random bytes from {}: {e}",
                source.display()
            )
        })?;
    Ok(bytes)
}

/// The names of the `shard-*.dat` files in `dir`, sorted.
fn list_shard_files(dir: &Path) -> Result<Vec<String>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(SHARD_PREFIX) && name.ends_with(SHARD_SUFFIX) {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

// ---------------------------------------------------------------------------
// run --dir
// ---------------------------------------------------------------------------

/// Opens, locks and checks the store of `args.dir` (steps 1 to 4 of `run`).
/// The lock stays with the returned `File`.
pub fn open_store(args: &StoreArgs) -> Result<OpenedStore, String> {
    open_store_until(args, Instant::now() + RETRY_FOR)
}

/// `open_store` that gives up on a busy lock at `deadline`.
pub(crate) fn open_store_until(args: &StoreArgs, deadline: Instant) -> Result<OpenedStore, String> {
    let names = list_shard_files(&args.dir)?;
    let Some(name) = names.first() else {
        return Err(format!(
            "{} holds no store (no {SHARD_PREFIX}*{SHARD_SUFFIX} file); run `emberkv-server format` first",
            args.dir.display()
        ));
    };
    let path = args.dir.join(name);
    let (file, head) = lock_and_read(&path, args.allow_buffered, deadline)?;
    check_store(args, &names, &path, name, file, &head)
}

/// Opens `path` for the driver, takes its lock, and reads the two superblocks
/// through another, read-only `File` (reading through the `O_DIRECT` file
/// would need an aligned buffer, which this crate cannot make).
///
/// The lock is taken on the very `File` that is returned. Once held, the file
/// must still be the one at `path`: if `format --force` replaced it while this
/// process waited, everything starts again, within the same `deadline`.
fn lock_and_read(
    path: &Path,
    allow_buffered: bool,
    deadline: Instant,
) -> Result<(File, [u8; SB_PAIR_LEN]), String> {
    loop {
        let retry = |why: String| {
            if Instant::now() >= deadline {
                return Err(why);
            }
            thread::sleep(RETRY_STEP);
            Ok(())
        };
        let file = match sys::open_shard_file(path, allow_buffered) {
            Ok(f) => f,
            // Between `format --force` removing the old file and creating the new one.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                retry(format!("cannot open {}: {e}", path.display()))?;
                continue;
            }
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                retry(in_use(path))?;
                continue;
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
        let mut head = [0; SB_PAIR_LEN];
        let reader = File::open(path);
        let same = match &reader {
            Ok(r) => same_file(&file, r),
            Err(_) => false,
        };
        if !same {
            retry(format!(
                "{} was replaced while it was opened",
                path.display()
            ))?;
            continue;
        }
        let read = reader.and_then(|mut r| r.read_exact(&mut head));
        return match read {
            Ok(()) => Ok((file, head)),
            Err(e) => Err(format!(
                "cannot read the superblocks of {}: {e}",
                path.display()
            )),
        };
    }
}

/// True when both handles are the same file: same device and inode. `a` is the
/// locked file and `b` was opened by path just now, so a replaced file shows.
fn same_file(a: &File, b: &File) -> bool {
    match (a.metadata(), b.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Step 4 of `run`: the checks, then the `ShardConfig` and the `Hello`.
fn check_store(
    args: &StoreArgs,
    names: &[String],
    path: &Path,
    name: &str,
    file: File,
    head: &[u8; SB_PAIR_LEN],
) -> Result<OpenedStore, String> {
    let (copy_a, copy_b) = head.split_at(SB_SIZE as usize);
    let Some(sb) = pick_superblock(copy_a, copy_b) else {
        return Err(format!(
            "{}: no valid superblock (copy A: {}; copy B: {})",
            path.display(),
            why_invalid(copy_a),
            why_invalid(copy_b)
        ));
    };
    if name != shard_name(sb.shard_id) {
        return Err(format!(
            "{}: the superblock belongs to shard {}, not to the shard the file name says",
            path.display(),
            sb.shard_id
        ));
    }
    if usize::from(sb.nshards) != names.len() {
        return Err(format!(
            "{}: the store has {} shards but the directory holds {} {SHARD_PREFIX}*{SHARD_SUFFIX} files",
            path.display(),
            sb.nshards,
            names.len()
        ));
    }
    let want_len = u64::from(sb.ssd_segs)
        .checked_mul(u64::from(SEG_SIZE))
        .and_then(|segs| segs.checked_add(SEG_BASE));
    let len = file
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
        .len();
    if want_len != Some(len) {
        return Err(format!(
            "{}: the file is {len} bytes long, the superblock asks for {} segments",
            path.display(),
            sb.ssd_segs
        ));
    }
    // `as` saturates for a float, and NaN cannot get here.
    let ram_segs = (args.ram_gb * GIB / f64::from(SEG_SIZE)).floor() as u32;
    if ram_segs < RAM_SEGS_MIN_SSD {
        return Err(format!(
            "--ram-gb {} gives {ram_segs} RAM segments, at least {RAM_SEGS_MIN_SSD} are needed",
            args.ram_gb
        ));
    }
    if sb.nshards != 1 {
        return Err(format!(
            "the store has {} shards: more than one shard is not supported yet",
            sb.nshards
        ));
    }
    Ok(opened(file, &sb, ram_segs))
}

/// Why `copy` is not a superblock, without any of its content.
fn why_invalid(copy: &[u8]) -> String {
    match decode_superblock(copy) {
        Ok(_) => "valid".to_string(),
        Err(RecordError::BadLimits) => {
            "seg_size or block differs from this build, or ssd_segs is too large".to_string()
        }
        Err(e) => format!("{e:?}"),
    }
}

fn opened(file: File, sb: &Superblock, ram_segs: u32) -> OpenedStore {
    OpenedStore {
        file,
        cfg: ShardConfig {
            shard_id: sb.shard_id,
            ram_segs,
            ram_only: false,
            nshards: sb.nshards,
            hash_seed: sb.hash_seed,
            nbuckets: sb.nbuckets,
            ckpt_d0_bytes: CKPT_D0_BYTES,
            ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
            ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        },
        hello: Hello {
            proto_ver: PROTO_VER,
            shard_id: sb.shard_id,
            nshards: sb.nshards,
            hash_seed: sb.hash_seed,
            key_max: KEY_MAX as u16,
            val_max: VAL_MAX as u32,
        },
    }
}

/// `run --dir`: open the store, listen, and serve until a stop signal.
pub fn run_store(args: &StoreArgs) -> Result<(), String> {
    let stop = sys::stop_flag().map_err(|e| format!("cannot install signal handlers: {e}"))?;
    // One time limit for the lock and the port.
    let deadline = Instant::now() + RETRY_FOR;
    let OpenedStore { file, cfg, hello } = open_store_until(args, deadline)?;
    let listener = bind_until(args.port, deadline)?;
    let mut driver = Driver::with_file(listener, hello, file, move |now, out| {
        Shard::open(cfg, now, out)
    })
    .map_err(|e| e.to_string())?;
    driver.run(stop).map_err(|e| e.to_string())
}

/// Listens on `127.0.0.1:port`, trying again while the port is busy.
fn bind_until(port: u16, deadline: Instant) -> Result<TcpListener, String> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => return Ok(l),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                thread::sleep(RETRY_STEP);
            }
            Err(e) => return Err(format!("cannot listen on {addr}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_of_a_shard_is_named_with_three_digits() {
        assert_eq!(
            shard_path(Path::new("/s"), 0),
            PathBuf::from("/s/shard-000.dat")
        );
        assert_eq!(
            shard_path(Path::new("d"), 12).to_str(),
            Some("d/shard-012.dat")
        );
    }

    #[test]
    fn ssd_segs_is_the_whole_segments_in_the_size() {
        let segs = |gb: f64| plan_format(gb, 1).map(|p| p.ssd_segs);
        assert_eq!(segs(1.0), Ok(1024));
        assert_eq!(segs(0.0625), Ok(64));
        assert_eq!(segs(1.0 / 1024.0), Ok(1));
        // 1.9 segments is one.
        assert_eq!(segs(1.9 / 1024.0), Ok(1));
        assert_eq!(segs(2.0 / 1024.0 - 1e-9), Ok(1));
        assert!(segs(0.5 / 1024.0).is_err(), "half a segment is none");
        assert!(segs(0.0).is_err());
        assert!(segs(f64::NAN).is_err());
    }

    #[test]
    fn ssd_segs_above_the_limit_is_refused_and_the_limit_itself_is_not() {
        let gb_of = |segs: u32| f64::from(segs) / 1024.0;
        assert_eq!(
            plan_format(gb_of(MAX_SSD_SEGS), 1).map(|p| p.ssd_segs),
            Ok(MAX_SSD_SEGS)
        );
        let over = plan_format(gb_of(MAX_SSD_SEGS) + 1.0 / 1024.0, 1);
        assert!(over.is_err(), "one segment past the limit");
        assert!(plan_format(1e30, 1).is_err());
        assert!(plan_format(f64::INFINITY, 1).is_err());
    }

    #[test]
    fn nbuckets_is_max_keys_over_seven_rounded_up_and_must_fit_u32() {
        let buckets = |keys: u64| plan_format(1.0, keys).map(|p| p.nbuckets);
        assert_eq!(buckets(1), Ok(1));
        assert_eq!(buckets(7), Ok(1));
        assert_eq!(buckets(8), Ok(2));
        assert_eq!(buckets(15), Ok(3));
        let most = u64::from(u32::MAX) * 7;
        assert_eq!(buckets(most), Ok(u32::MAX));
        assert!(buckets(most + 1).is_err(), "2^32 buckets do not fit");
        assert!(buckets(u64::MAX).is_err());
        assert!(buckets(0).is_err());
    }

    /// A directory of its own, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("emberkv-store-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("make the directory");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_two_ids_come_from_two_separate_reads() {
        let tmp = TempDir::new("ids");
        let source = tmp.0.join("source");
        let bytes: Vec<u8> = (0..16).collect();
        fs::write(&source, &bytes).expect("write the source");
        // Both reads start at the start of the source: one read of 24 bytes
        // would fail on these 16, and the seed would not repeat the id's head.
        let (store_id, seed) = draw_ids(&source).expect("two reads");
        assert_eq!(store_id.to_vec(), bytes);
        assert_eq!(seed.to_le_bytes().to_vec(), bytes[..8].to_vec());
    }

    #[test]
    fn a_short_or_missing_source_of_random_bytes_fails_the_draw() {
        let tmp = TempDir::new("short");
        let source = tmp.0.join("source");
        for len in [0usize, 7, 15] {
            fs::write(&source, vec![7; len]).expect("write the source");
            assert!(draw_ids(&source).is_err(), "{len} bytes are not enough");
        }
        fs::write(&source, [7; 16]).expect("write the source");
        assert!(
            draw_ids(&source).is_ok(),
            "16 bytes are enough for two reads"
        );
        assert!(draw_ids(&tmp.0.join("nothing")).is_err());
    }

    #[test]
    fn a_failed_draw_leaves_the_directory_as_it_was() {
        let tmp = TempDir::new("nodraw");
        let dir = tmp.0.join("new");
        let args = FormatArgs {
            dir: dir.clone(),
            shards: 1,
            shard_gb: 0.0625,
            max_keys: 100,
            force: false,
        };
        let now = Time {
            mono_ns: 0,
            wall_s: 1,
        };
        let err = format_store_with(&args, &tmp.0.join("no-such-source"), now);
        assert!(err.is_err());
        assert!(!dir.exists(), "no file and no directory without randomness");
    }

    #[test]
    fn format_checks_the_size_before_it_touches_anything() {
        let tmp = TempDir::new("plan-first");
        let dir = tmp.0.join("new");
        for (gb, keys) in [(1e9, 100), (0.0, 100), (1.0, 0)] {
            let args = FormatArgs {
                dir: dir.clone(),
                shards: 1,
                shard_gb: gb,
                max_keys: keys,
                force: true,
            };
            assert!(format_store(&args).is_err(), "{gb} GiB, {keys} keys");
            assert!(!dir.exists(), "{gb} GiB, {keys} keys made the directory");
        }
    }

    /// A `StoreIo` that records the calls and fails the one numbered `fail_at`.
    #[derive(Default)]
    struct Recorder {
        steps: Vec<String>,
        writes: Vec<(u64, Vec<u8>)>,
        fail_at: Option<usize>,
    }

    impl Recorder {
        fn step(&mut self, what: String) -> Result<(), String> {
            self.steps.push(what);
            if self.fail_at == Some(self.steps.len() - 1) {
                return Err("injected".to_string());
            }
            Ok(())
        }
    }

    impl StoreIo for Recorder {
        fn allocate(&mut self, len: u64) -> Result<(), String> {
            self.step(format!("allocate {len}"))
        }
        fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), String> {
            self.writes.push((offset, bytes.to_vec()));
            self.step(format!("write {offset} {}", bytes.len()))
        }
        fn sync_file(&mut self) -> Result<(), String> {
            self.step("sync file".to_string())
        }
        fn sync_dir(&mut self) -> Result<(), String> {
            self.step("sync dir".to_string())
        }
    }

    const NOW: Time = Time {
        mono_ns: 0,
        wall_s: 1_234_567,
    };
    const ID: [u8; STORE_ID_LEN] = *b"0123456789abcdef";

    fn cfg() -> FormatConfig {
        FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: 16,
            nbuckets: 143,
        }
    }

    #[test]
    fn format_allocates_writes_a_then_b_and_syncs_the_file_before_the_directory() {
        let mut rec = Recorder::default();
        build_store(&mut rec, &cfg(), ID, 0xFEED, NOW).expect("builds");
        let len = SEG_BASE + 16 * u64::from(SEG_SIZE);
        let sb = SB_SIZE;
        assert_eq!(
            rec.steps,
            [
                format!("allocate {len}"),
                format!("write 0 {sb}"),
                format!("write {sb} {sb}"),
                "sync file".to_string(),
                "sync file".to_string(),
                "sync dir".to_string(),
            ]
        );
        // Nothing reaches the segment area, and the copies are as the contract says.
        assert!(rec
            .writes
            .iter()
            .all(|(at, b)| at + b.len() as u64 <= SEG_BASE));
        let seqs: Vec<_> = rec
            .writes
            .iter()
            .map(|(_, bytes)| decode_superblock(bytes).expect("a superblock"))
            .collect();
        assert_eq!(seqs.iter().map(|s| s.sb_seq).collect::<Vec<_>>(), [1, 2]);
        for s in &seqs {
            assert_eq!(
                (s.store_id, s.hash_seed, s.wall_floor),
                (ID, 0xFEED, 1_234_567)
            );
            assert_eq!((s.ssd_segs, s.nbuckets, s.epoch), (16, 143, 0));
        }
    }

    #[test]
    fn a_step_that_fails_stops_format_there_and_the_error_reaches_the_caller() {
        for fail_at in 0..6 {
            let mut rec = Recorder {
                fail_at: Some(fail_at),
                ..Recorder::default()
            };
            assert!(build_store(&mut rec, &cfg(), ID, 1, NOW).is_err());
            assert_eq!(rec.steps.len(), fail_at + 1, "went on after step {fail_at}");
        }
    }

    #[test]
    fn more_segments_than_a_file_can_hold_fail_before_any_step() {
        let mut rec = Recorder::default();
        let huge = FormatConfig {
            ssd_segs: MAX_SSD_SEGS + 1,
            ..cfg()
        };
        assert!(build_store(&mut rec, &huge, ID, 1, NOW).is_err());
        assert!(rec.steps.is_empty(), "{:?}", rec.steps);
    }
}

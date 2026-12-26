//! The store on files: `format` creates the shard files, `run --dir` opens,
//! locks and checks them (`docs/architecture.md` sections 16 and 17,
//! `docs/formats.md` section 8).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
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

/// Prefix and suffix of the temporary file `format` builds before linking it
/// to its real name. Does not match `shard-*.dat`, so `run` ignores leftovers.
const TEMP_PREFIX: &str = ".shard-";
const TEMP_SUFFIX: &str = ".tmp";

/// File mode of every shard file `format` creates.
const SHARD_FILE_MODE: u32 = 0o600;

/// Three decimal digits in each file name, starting at 000 (formats, section 8).
const MAX_SHARDS: u16 = 1000;

pub(crate) fn check_shard_count(shards: u16) -> Result<(), String> {
    if !(1..=MAX_SHARDS).contains(&shards) {
        return Err(format!("--shards must be between 1 and {MAX_SHARDS}"));
    }
    Ok(())
}

/// Path of the file of shard `shard_id`: `shard-000.dat`.
pub fn shard_path(dir: &Path, shard_id: u16) -> PathBuf {
    dir.join(shard_name(shard_id))
}

fn shard_name(shard_id: u16) -> String {
    format!("{SHARD_PREFIX}{shard_id:03}{SHARD_SUFFIX}")
}

fn temp_shard_path(dir: &Path, shard_id: u16) -> PathBuf {
    dir.join(format!(
        "{TEMP_PREFIX}{shard_id:03}-{}{TEMP_SUFFIX}",
        std::process::id()
    ))
}

fn is_temp_name(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX)
}

/// What `run --dir` hands to the driver: the locked file, the configuration of
/// the shard and the `HELLO` answer, all taken from the superblock.
#[derive(Debug)]
pub struct OpenedShard {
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
    // SEG_SIZE is a power of two, so the division loses nothing and avoids
    // overflowing `f64` for a huge `--shard-gb`.
    let segs = (shard_gb * (GIB / f64::from(SEG_SIZE))).floor();
    if segs.is_nan() || segs < 1.0 {
        return Err(format!(
            "--shard-gb {shard_gb} is less than one segment of {SEG_SIZE} bytes"
        ));
    }
    if !segs.is_finite() || segs > f64::from(MAX_SSD_SEGS) {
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

/// Creates all shard files in `args.dir`. Errors never include the store ID.
pub fn format_store(args: &FormatArgs) -> Result<(), String> {
    format_store_with(args, Path::new(RANDOM_SOURCE), sys::now())
}

/// `format_store` with the source of random bytes and the clock given.
fn format_store_with(args: &FormatArgs, random: &Path, now: Time) -> Result<(), String> {
    check_shard_count(args.shards)?;
    let plan = plan_format(args.shard_gb, args.max_keys)?;
    // Draw once for the whole store, before touching any files.
    let (store_id, hash_seed) = draw_ids(random)?;

    let dir = args.dir.as_path();
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // Serialize formatters before listing: a second --force must never act
    // on a partial list left over from the first formatter's creation loop.
    let directory = File::open(dir).map_err(|e| format!("cannot open {}: {e}", dir.display()))?;
    let deadline = Instant::now() + RETRY_FOR;
    lock_until(&directory, deadline, dir)?;
    let old = list_shard_files(dir)?;
    if !old.is_empty() && !args.force {
        return Err(format!(
            "{} already holds a store; use --force to replace it",
            dir.display()
        ));
    }
    // Lock, verify and remove all old files, then drop their handles so their
    // blocks are free before the new store is allocated. The directory lock
    // taken above keeps other formatters out meanwhile.
    lock_and_remove(&old, deadline)?;
    remove_stale_temps(dir);

    let mut created: Vec<File> = Vec::with_capacity(usize::from(args.shards));
    let result = (0..args.shards).try_for_each(|shard_id| {
        let cfg = FormatConfig {
            shard_id,
            nshards: args.shards,
            ssd_segs: plan.ssd_segs,
            nbuckets: plan.nbuckets,
        };
        let temp_path = temp_shard_path(dir, shard_id);
        let final_path = shard_path(dir, shard_id);
        let file = format_new_file(dir, &temp_path, &final_path, &cfg, store_id, hash_seed, now)?;
        created.push(file);
        Ok(())
    });
    if result.is_err() {
        // The locks of the files made so far are still held: remove their
        // names, then report the original error.
        for id in 0..created.len() {
            let _ = fs::remove_file(shard_path(dir, id as u16));
        }
    }
    result
}

/// Creates one shard under `temp_path` (mode 0600, locked), builds it, links
/// it to `final_path`, removes `temp_path`, and (for the last shard) syncs
/// `dir`. Returns the locked file: the caller keeps it until the whole store
/// is made. On any failure, removes `temp_path` (and `final_path` if it is
/// this very file) before dropping the lock.
fn format_new_file(
    dir: &Path,
    temp_path: &Path,
    final_path: &Path,
    cfg: &FormatConfig,
    store_id: [u8; STORE_ID_LEN],
    hash_seed: u64,
    now: Time,
) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(SHARD_FILE_MODE)
        .open(temp_path)
        .map_err(|e| format!("cannot create {}: {e}", temp_path.display()))?;
    let built = write_store(
        &file, dir, temp_path, final_path, cfg, store_id, hash_seed, now,
    );
    if let Err(e) = built {
        // Best effort: remove the names before dropping the lock.
        let _ = fs::remove_file(temp_path);
        if File::open(final_path).is_ok_and(|f| same_file(&file, &f)) {
            let _ = fs::remove_file(final_path);
        }
        return Err(format!("{}: {e}", final_path.display()));
    }
    Ok(file)
}

/// Locks and checks `(dev, ino)` of every file in `paths` (retrying until
/// `deadline`), then removes them all and closes all handles.
fn lock_and_remove(paths: &[PathBuf], deadline: Instant) -> Result<(), String> {
    let mut to_remove: Vec<(&PathBuf, Option<File>)> = Vec::new();
    for path in paths {
        if let Some(entry) = lock_same_file(path, deadline)? {
            to_remove.push((path, entry));
        }
    }
    for (path, file) in &to_remove {
        if file.is_none() && !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {}: {e}", path.display())),
        }
    }
    // `to_remove` is dropped here so every old inode's blocks are freed before
    // the new store is allocated.
    Ok(())
}

/// Opens `path`, takes its exclusive lock, and verifies that the locked inode
/// is still the one `path` names now. Returns:
/// - `Ok(Some(Some(file)))`: locked and verified.
/// - `Ok(Some(None))`: dangling symlink (no inode to lock).
/// - `Ok(None)`: file no longer exists.
fn lock_same_file(path: &Path, deadline: Instant) -> Result<Option<Option<File>>, String> {
    loop {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
                    Ok(Some(None))
                } else {
                    Ok(None)
                };
            }
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        let retry = |why: String| {
            if Instant::now() >= deadline {
                return Err(why);
            }
            thread::sleep(RETRY_STEP);
            Ok(())
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                drop(file);
                retry(in_use(path))?;
                continue;
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
        let same = File::open(path).is_ok_and(|r| same_file(&file, &r));
        if same {
            return Ok(Some(Some(file)));
        }
        drop(file);
        retry(in_use(path))?;
    }
}

/// Removes leftover temporary files from a killed `format` if they can be
/// locked immediately and still match their path.
fn remove_stale_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_temp_name(name) {
            continue;
        }
        let path = dir.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        if file.try_lock().is_ok() && File::open(&path).is_ok_and(|r| same_file(&file, &r)) {
            let _ = fs::remove_file(&path);
        }
        drop(file);
    }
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
    /// `std::fs::hard_link` from the temporary name to the real name.
    fn link_file(&mut self) -> Result<(), String>;
    /// `std::fs::remove_file` of the temporary name.
    fn remove_temp(&mut self) -> Result<(), String>;
    /// `sync_all` of the directory that holds the file.
    fn sync_dir(&mut self) -> Result<(), String>;
}

/// The real file `file` at `temp_path` in `dir`, to be linked to `final_path`.
struct FileIo<'a> {
    file: &'a File,
    dir: &'a Path,
    temp_path: &'a Path,
    final_path: &'a Path,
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

    fn link_file(&mut self) -> Result<(), String> {
        fs::hard_link(self.temp_path, self.final_path).map_err(|e| {
            format!(
                "cannot link {} to {}: {e}",
                self.temp_path.display(),
                self.final_path.display()
            )
        })
    }

    fn remove_temp(&mut self) -> Result<(), String> {
        fs::remove_file(self.temp_path)
            .map_err(|e| format!("cannot remove {}: {e}", self.temp_path.display()))
    }

    fn sync_dir(&mut self) -> Result<(), String> {
        // Without this the name of the file can be lost with the power.
        File::open(self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("cannot sync the directory {}: {e}", self.dir.display()))
    }
}

/// Steps 4 to 6 of `format` on the new, empty `file` at `temp_path`.
#[allow(clippy::too_many_arguments)]
fn write_store(
    file: &File,
    dir: &Path,
    temp_path: &Path,
    final_path: &Path,
    cfg: &FormatConfig,
    store_id: [u8; STORE_ID_LEN],
    hash_seed: u64,
    now: Time,
) -> Result<(), String> {
    file.try_lock()
        .map_err(|e| format!("cannot lock the new file {}: {e}", temp_path.display()))?;
    build_store(
        &mut FileIo {
            file,
            dir,
            temp_path,
            final_path,
        },
        cfg,
        store_id,
        hash_seed,
        now,
    )
}

/// Allocates the file, carries out the actions of `superblock::format` in
/// order, syncs the file, links it to its real name, removes the temporary
/// name, and, after the last shard, syncs the directory.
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
    io.link_file()?;
    io.remove_temp()?;
    if cfg.shard_id + 1 == cfg.nshards {
        io.sync_dir()?;
    }
    Ok(())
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

/// All shard paths, including non-UTF-8 matches of `shard-*.dat`.
fn list_shard_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.starts_with(SHARD_PREFIX.as_bytes()) && bytes.ends_with(SHARD_SUFFIX.as_bytes()) {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

// ---------------------------------------------------------------------------
// run --dir
// ---------------------------------------------------------------------------

/// Opens all shards in ID order. Each returned file holds its own lock.
pub fn open_store(args: &StoreArgs) -> Result<Vec<OpenedShard>, String> {
    open_store_until(args, Instant::now() + RETRY_FOR)
}

/// Validate the entire store before any shard can start serving.
pub(crate) fn open_store_until(
    args: &StoreArgs,
    deadline: Instant,
) -> Result<Vec<OpenedShard>, String> {
    let paths = list_shard_files(&args.dir)?;
    if paths.is_empty() {
        return Err(format!(
            "{} holds no store (no {SHARD_PREFIX}*{SHARD_SUFFIX} file); run `emberkv-server format` first",
            args.dir.display()
        ));
    }
    if paths.len() > usize::from(MAX_SHARDS) {
        return Err(format!("too many shard files: {}", paths.len()));
    }
    let nshards = paths.len() as u16;
    let total = (args.ram_gb * GIB / f64::from(SEG_SIZE)).floor() as u64;
    let ram_segs = u32::try_from(total / u64::from(nshards)).unwrap_or(u32::MAX);
    let mut shards = Vec::with_capacity(paths.len());
    let mut identity = None;
    for (id, path) in (0..nshards).zip(paths) {
        let (file, head) = lock_and_read(&path, args.allow_buffered, deadline)?;
        let sb = check_shard(&path, &file, &head, id, nshards)?;
        let (store_id, seed) = *identity.get_or_insert((sb.store_id, sb.hash_seed));
        if sb.store_id != store_id {
            return Err(format!("{}: store_id differs from shard 0", path.display()));
        }
        if sb.hash_seed != seed {
            return Err(format!(
                "{}: hash_seed differs from shard 0",
                path.display()
            ));
        }
        shards.push(opened(file, &sb, ram_segs));
    }
    if ram_segs < RAM_SEGS_MIN_SSD {
        return Err(format!(
            "--ram-gb {} gives {ram_segs} RAM segments per shard, at least {RAM_SEGS_MIN_SSD} are needed",
            args.ram_gb
        ));
    }
    Ok(shards)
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
        let Some(head) = read_if_same(&file, path)? else {
            retry(format!(
                "{} was replaced while it was opened",
                path.display()
            ))?;
            continue;
        };
        return Ok((file, head));
    }
}

/// Reads the two superblocks at `path` through a second, read-only handle,
/// returning `Ok(None)` when `path` no longer names the same inode as `file`.
fn read_if_same(file: &File, path: &Path) -> Result<Option<[u8; SB_PAIR_LEN]>, String> {
    let mut head = [0; SB_PAIR_LEN];
    let reader = File::open(path);
    let same = match &reader {
        Ok(r) => same_file(file, r),
        Err(_) => false,
    };
    if !same {
        return Ok(None);
    }
    reader
        .and_then(|mut r| r.read_exact(&mut head))
        .map(|()| Some(head))
        .map_err(|e| format!("cannot read the superblocks of {}: {e}", path.display()))
}

/// True when both handles are the same file: same device and inode. `a` is the
/// locked file and `b` was opened by path just now, so a replaced file shows.
fn same_file(a: &File, b: &File) -> bool {
    match (a.metadata(), b.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Check the selected superblock against the file and its position in the store.
fn check_shard(
    path: &Path,
    file: &File,
    head: &[u8; SB_PAIR_LEN],
    id: u16,
    nshards: u16,
) -> Result<Superblock, String> {
    let (copy_a, copy_b) = head.split_at(SB_SIZE as usize);
    let Some(sb) = pick_superblock(copy_a, copy_b) else {
        return Err(format!(
            "{}: no valid superblock (copy A: {}; copy B: {})",
            path.display(),
            why_invalid(copy_a),
            why_invalid(copy_b)
        ));
    };
    if path.file_name() != Some(shard_name(sb.shard_id).as_ref()) {
        return Err(format!(
            "{}: the superblock belongs to shard {}, not to the shard the file name says",
            path.display(),
            sb.shard_id
        ));
    }
    if sb.nshards != nshards {
        return Err(format!(
            "{}: the store has {} shards but the directory holds {} {SHARD_PREFIX}*{SHARD_SUFFIX} files",
            path.display(),
            sb.nshards,
            nshards
        ));
    }
    if sb.shard_id >= sb.nshards {
        return Err(format!(
            "{}: the superblock has shard_id {} for a store of {} shards",
            path.display(),
            sb.shard_id,
            sb.nshards
        ));
    }
    if sb.shard_id != id {
        return Err(format!(
            "{}: the superblock belongs to shard {}, but the file name sorts as shard {id}",
            path.display(),
            sb.shard_id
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
    Ok(sb)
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

fn opened(file: File, sb: &Superblock, ram_segs: u32) -> OpenedShard {
    OpenedShard {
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
            no_ttl_classes: false,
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
pub fn run_store(args: &StoreArgs) -> i32 {
    run_store_inner(args).unwrap_or_else(|reason| crate::finish(Err(reason)))
}

fn run_store_inner(args: &StoreArgs) -> Result<i32, String> {
    let stop = sys::stop_flag().map_err(|e| format!("cannot install signal handlers: {e}"))?;
    // One time limit for the lock and the port.
    let deadline = Instant::now() + RETRY_FOR;
    let shards = open_store_until(args, deadline)?;
    let Ok([OpenedShard { file, cfg, hello }]) = <[_; 1]>::try_from(shards) else {
        eprintln!("emberkv-server: serving more than one shard is not supported yet");
        return Ok(crate::EXIT_USAGE);
    };
    let listener = bind_until(args.port, deadline)?;
    let mut driver = Driver::with_file(listener, hello, file, move |now, out| {
        Shard::open(cfg, now, out)
    })
    .map_err(|e| e.to_string())?;
    driver.run(stop).map_err(|e| e.to_string())?;
    Ok(crate::EXIT_OK)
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
        for huge in [1e30, 1e300, f64::INFINITY] {
            let err = plan_format(huge, 1).expect_err("must refuse huge --shard-gb");
            assert!(
                err.contains("more than") && !err.contains("less than"),
                "wrong message for {huge}: {err}"
            );
        }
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
        fn link_file(&mut self) -> Result<(), String> {
            self.step("link file".to_string())
        }
        fn remove_temp(&mut self) -> Result<(), String> {
            self.step("remove temp".to_string())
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
                "link file".to_string(),
                "remove temp".to_string(),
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
    fn only_the_last_shard_syncs_the_directory() {
        let mut rec = Recorder::default();
        for shard_id in 0..4 {
            let cfg = FormatConfig {
                shard_id,
                nshards: 4,
                ..cfg()
            };
            build_store(&mut rec, &cfg, ID, 1, NOW).unwrap();
            assert_eq!(
                rec.steps.last().unwrap(),
                if shard_id == 3 {
                    "sync dir"
                } else {
                    "remove temp"
                }
            );
        }
        assert_eq!(
            rec.steps
                .iter()
                .filter(|s| s.as_str() == "sync dir")
                .count(),
            1
        );
    }

    #[test]
    fn invalid_counts_leave_an_existing_store_untouched() {
        let tmp = TempDir::new("bad-count");
        let path = shard_path(&tmp.0, 0);
        fs::write(&path, b"old").unwrap();
        for shards in [0, 1001] {
            let args = FormatArgs {
                dir: tmp.0.clone(),
                shards,
                shard_gb: 0.01,
                max_keys: 100,
                force: true,
            };
            assert!(format_store(&args).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"old");
        }
    }

    #[test]
    fn a_step_that_fails_stops_format_there_and_the_error_reaches_the_caller() {
        for fail_at in 0..8 {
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

    // Kills M2: a failure while building removes the temporary file and never
    // touches an existing shard file.
    #[test]
    fn a_failed_format_removes_the_temporary_file_and_keeps_the_existing_store() {
        let tmp = TempDir::new("cleanup-temp");
        let dir = &tmp.0;
        let final_path = shard_path(dir, 0);
        let temp_path = temp_shard_path(dir, 0);
        let sentinel = b"existing-store-bytes";
        fs::write(&final_path, sentinel).expect("write existing file");

        let err = format_new_file(dir, &temp_path, &final_path, &cfg(), ID, 1, NOW);
        assert!(err.is_err(), "hard_link must fail when final_path exists");
        assert!(!temp_path.exists(), "temporary file was left behind");
        assert_eq!(
            fs::read(&final_path).expect("read existing"),
            sentinel,
            "existing file was changed"
        );
    }

    // Kills M7: `write_store` must take the exclusive lock on the new file
    // before allocating or writing anything.
    #[test]
    fn write_store_refuses_a_file_locked_by_another_handle() {
        let tmp = TempDir::new("locked-new-file");
        let dir = &tmp.0;
        let temp_path = temp_shard_path(dir, 0);
        let final_path = shard_path(dir, 0);
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(SHARD_FILE_MODE)
            .open(&temp_path)
            .expect("create temp");
        holder.try_lock().expect("lock temp");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&temp_path)
            .expect("open second handle");

        let err = write_store(&file, dir, &temp_path, &final_path, &cfg(), ID, 1, NOW);
        assert!(
            err.as_ref().is_err_and(|e| e.contains("lock")),
            "expected lock error, got {err:?}"
        );
        assert_eq!(
            temp_path.metadata().expect("stat temp").len(),
            0,
            "wrote to an unlocked temp file"
        );
        assert!(!final_path.exists(), "linked an unlocked temp file");
    }

    // Kills M1: `read_if_same` (used by `lock_and_read`) must refuse a path
    // whose inode no longer matches the locked file handle.
    #[test]
    fn read_if_same_refuses_a_replaced_file() {
        let tmp = TempDir::new("m1-same-file");
        let first = tmp.0.join("first");
        let second = tmp.0.join("second");
        fs::write(&first, vec![1u8; SB_PAIR_LEN]).expect("write first");
        fs::write(&second, vec![2u8; SB_PAIR_LEN]).expect("write second");
        let file = File::open(&first).expect("open first");
        assert_eq!(
            read_if_same(&file, &first).expect("same inode"),
            Some([1u8; SB_PAIR_LEN])
        );
        assert_eq!(
            read_if_same(&file, &second).expect("different inode"),
            None,
            "read superblocks from a different inode than the locked file"
        );
    }

    #[test]
    fn format_removes_an_unlocked_temp_file_and_keeps_a_locked_one() {
        let tmp = TempDir::new("stale-temps");
        let dir = &tmp.0;
        let source = dir.join("rand");
        fs::write(&source, [3u8; 16]).expect("write rand");
        let stale_unlocked = dir.join(".shard-000-1.tmp");
        let stale_locked = dir.join(".shard-000-2.tmp");
        fs::write(&stale_unlocked, b"dead").expect("write unlocked");
        let locked = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(SHARD_FILE_MODE)
            .open(&stale_locked)
            .expect("create locked");
        locked.try_lock().expect("lock stale temp");

        let args = FormatArgs {
            dir: dir.to_path_buf(),
            shards: 1,
            shard_gb: 0.015625,
            max_keys: 100,
            force: false,
        };
        format_store_with(&args, &source, NOW).expect("format succeeds");
        assert!(
            !stale_unlocked.exists(),
            "unlocked leftover temp file should be removed"
        );
        assert!(stale_locked.exists(), "locked temp file must be left alone");
        assert!(shard_path(dir, 0).exists());
    }

    fn small_args(dir: &Path, shards: u16, force: bool) -> FormatArgs {
        FormatArgs {
            dir: dir.to_path_buf(),
            shards,
            shard_gb: 0.015625,
            max_keys: 100,
            force,
        }
    }

    fn rand_source(dir: &Path) -> PathBuf {
        let source = dir.join("rand");
        fs::write(&source, [5u8; 16]).expect("write rand");
        source
    }

    // Contract step 4: a failure in shard k removes the shard files made
    // before it. A locked temporary name of shard 2 (left by a live process
    // with the same pid, so `remove_stale_temps` must keep it) makes
    // `create_new` fail after shards 0 and 1 are linked.
    #[test]
    fn a_failure_in_a_later_shard_removes_the_shards_made_before_it() {
        let tmp = TempDir::new("later-failure");
        let source = rand_source(&tmp.0);
        let dir = tmp.0.join("store");
        fs::create_dir_all(&dir).unwrap();
        let blocker = temp_shard_path(&dir, 2);
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&blocker)
            .unwrap();
        held.try_lock().unwrap();
        let err = format_store_with(&small_args(&dir, 3, false), &source, NOW);
        assert!(err.is_err(), "shard 2 cannot be created");
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [blocker.file_name().unwrap()],
            "left over: {names:?}"
        );
    }

    // Contract step 2: the directory lock keeps a second formatter out.
    #[test]
    fn a_locked_directory_stops_format_before_it_changes_anything() {
        let tmp = TempDir::new("dir-lock");
        let source = rand_source(&tmp.0);
        let dir = tmp.0.join("store");
        fs::create_dir_all(&dir).unwrap();
        let holder = File::open(&dir).unwrap();
        holder.try_lock().unwrap();
        let started = Instant::now();
        let err = format_store_with(&small_args(&dir, 2, false), &source, NOW)
            .expect_err("directory is locked");
        assert!(err.contains("in use"), "{err}");
        assert!(started.elapsed() >= RETRY_FOR - Duration::from_millis(500));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    // A non-UTF-8 `shard-*.dat` name is a shard file for `format` too.
    #[test]
    fn a_non_utf8_shard_name_counts_as_an_old_store() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let tmp = TempDir::new("non-utf8");
        let source = rand_source(&tmp.0);
        let dir = tmp.0.join("store");
        fs::create_dir_all(&dir).unwrap();
        let odd = dir.join(OsString::from_vec(b"shard-\xff.dat".to_vec()));
        fs::write(&odd, b"old").unwrap();
        let err = format_store_with(&small_args(&dir, 1, false), &source, NOW);
        assert!(err.is_err_and(|e| e.contains("--force")));
        assert_eq!(fs::read(&odd).unwrap(), b"old");
        format_store_with(&small_args(&dir, 1, true), &source, NOW).unwrap();
        assert!(!odd.exists());
    }
}

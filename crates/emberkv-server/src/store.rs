//! The store on files: `format` creates the shard files, `run --dir` opens,
//! locks and checks them, then serves each shard on a thread of its own
//! (`docs/architecture.md` sections 16 and 17, `docs/formats.md` section 8).

use std::cell::Cell;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::thread;
use std::time::Instant;

use emberkv_core::api::{Action, IoBuf, Machine, ShardConfig};
use emberkv_core::consts::{MAX_SSD_SEGS, SEG_BASE, SEG_SIZE, SLOTS_PER_BUCKET};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, max_nbuckets, FormatConfig};
use emberkv_core::types::Time;
use emberkv_uring::store::{
    in_use, list_shard_files, open_store_until_or_stop as open_shard_store_until_or_stop,
    same_file, MAX_SHARDS, RETRY_STEP,
};
use emberkv_uring::{sys, Driver};

pub use emberkv_uring::store::{shard_path, OpenedShard, RETRY_FOR};

use crate::{FormatArgs, StoreArgs, GIB, MIB};

/// The operating system's source of random bytes (D-24).
const RANDOM_SOURCE: &str = "/dev/urandom";

/// Bytes of `store_id` in the superblock.
const STORE_ID_LEN: usize = 16;

/// Bytes of `hash_seed` in the superblock.
const HASH_SEED_LEN: usize = 8;

/// Prefix and suffix of the temporary file `format` builds before linking it
/// to its real name. Does not match `shard-*.dat`, so `run` ignores leftovers.
const TEMP_PREFIX: &str = ".shard-";
const TEMP_SUFFIX: &str = ".tmp";

/// File mode of every shard file `format` creates.
const SHARD_FILE_MODE: u32 = 0o600;

pub(crate) fn check_shard_count(shards: u16) -> Result<(), String> {
    if !(1..=MAX_SHARDS).contains(&shards) {
        return Err(format!("--shards must be between 1 and {MAX_SHARDS}"));
    }
    Ok(())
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
    // Checked above: a whole number from 1 to MAX_SSD_SEGS.
    let ssd_segs = segs as u32;
    // `superblock::format` refuses this too, but `--force` removes the old
    // store before it gets there: every refusal belongs here.
    let max = max_nbuckets(ssd_segs);
    if nbuckets > max {
        return Err(format!(
            "--max-keys {max_keys} is more than a shard of {ssd_segs} segments can index \
             (at most {}); use a larger --shard-gb",
            u64::from(max) * SLOTS_PER_BUCKET as u64
        ));
    }
    Ok(FormatPlan { ssd_segs, nbuckets })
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
        for path in &old {
            match sys::open_regular_path(path) {
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                    return Err(format!("cannot open {}: {e}", path.display()));
                }
                _ => {}
            }
        }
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
        if sys::open_regular_path(final_path).is_ok_and(|f| same_file(&file, &f)) {
            let _ = fs::remove_file(final_path);
        }
        return Err(format!("{}: {e}", final_path.display()));
    }
    Ok(file)
}

/// Locks and checks `(dev, ino)` of every file in `paths` (retrying until
/// `deadline`), then removes them all and closes all handles.
fn lock_and_remove(paths: &[PathBuf], deadline: Instant) -> Result<(), String> {
    let mut to_remove = Vec::new();
    for path in paths {
        if let Some(entry) = lock_same_file(path, deadline)? {
            to_remove.push((path, entry));
        }
    }
    for (path, _) in &to_remove {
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
/// is still the one `path` names now. Returns `Ok(None)` if the file is gone.
fn lock_same_file(path: &Path, deadline: Instant) -> Result<Option<File>, String> {
    loop {
        let file = match sys::open_regular_read(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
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
        let same = match sys::open_regular_path(path) {
            Ok(r) => same_file(&file, &r),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                return Err(format!("cannot open {}: {e}", path.display()));
            }
            Err(_) => false,
        };
        if same {
            return Ok(Some(file));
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
        let Ok(file) = sys::open_regular_read(&path) else {
            continue;
        };
        if file.try_lock().is_ok()
            && sys::open_regular_path(&path).is_ok_and(|r| same_file(&file, &r))
        {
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

// ---------------------------------------------------------------------------
// run --dir
// ---------------------------------------------------------------------------

/// Opens all shards in ID order. Each returned file holds its own lock.
pub fn open_store(args: &StoreArgs) -> Result<Vec<OpenedShard>, String> {
    open_store_until(args, Instant::now() + RETRY_FOR)
}

/// `open_store` that gives up on a busy lock at `deadline`.
pub(crate) fn open_store_until(
    args: &StoreArgs,
    deadline: Instant,
) -> Result<Vec<OpenedShard>, String> {
    let shards = open_store_until_or_stop(args, deadline, || false)?;
    Ok(shards.expect("open_store_until never stops"))
}

/// `open_store` that gives up on a busy lock at `deadline`, or returns
/// `Ok(None)` at once when `should_stop()` becomes true.
fn open_store_until_or_stop(
    args: &StoreArgs,
    deadline: Instant,
    should_stop: impl FnMut() -> bool,
) -> Result<Option<Vec<OpenedShard>>, String> {
    let Some(mut shards) = open_shard_store_until_or_stop(
        &args.dir,
        args.ram_gb,
        args.allow_buffered,
        args.no_ttl_classes,
        deadline,
        should_stop,
    )?
    else {
        return Ok(None);
    };
    for shard in &mut shards {
        if let Some(mb) = args.ckpt_d0_mb {
            // The parser has checked that the product fits; D-34.
            shard.cfg.ckpt_d0_bytes = mb.saturating_mul(MIB);
        }
        if let Some(s) = args.ckpt_interval_s {
            shard.cfg.ckpt_max_interval_s = s;
        }
    }
    Ok(Some(shards))
}

/// `run --dir`: open the store, listen, and serve until a stop signal.
///
/// Returns once every shard has stopped, or on an error found before any shard
/// thread runs. An error of a running shard ends the whole process, see
/// [`serve_shards`].
pub fn run_store(args: &StoreArgs) -> i32 {
    crate::finish(run_store_inner(args))
}

fn run_store_inner(args: &StoreArgs) -> Result<(), String> {
    let stop = sys::stop_flag().map_err(|e| format!("cannot install signal handlers: {e}"))?;
    run_store_with_stop(args, stop)
}

fn run_store_with_stop(args: &StoreArgs, stop: &'static AtomicBool) -> Result<(), String> {
    let stopped = || stop.load(Ordering::Acquire);
    if stopped() {
        return Ok(());
    }
    // One time limit for the locks and the ports.
    let deadline = Instant::now() + RETRY_FOR;
    let Some(shards) = open_store_until_or_stop(args, deadline, stopped)? else {
        return Ok(());
    };
    if stopped() {
        return Ok(());
    }
    let ports = shard_ports(args.port, shards.len())?;
    let cores = if args.pin {
        let allowed = sys::allowed_cores()
            .map_err(|e| format!("cannot list the cores this process may use: {e}"))?;
        pin_plan(allowed, shards.len())?
    } else {
        vec![None; shards.len()]
    };
    // Every port is taken before any shard starts: opening a shard writes to
    // its file, and a busy port must not leave a store that is half open.
    let mut jobs = Vec::with_capacity(shards.len());
    for ((shard, port), core) in shards.into_iter().zip(ports).zip(cores) {
        let Some(listener) = bind_until(port, deadline, stopped)? else {
            return Ok(());
        };
        jobs.push(ShardJob {
            shard,
            listener,
            core,
            wall_scale: args.wall_scale,
        });
    }
    if stopped() {
        return Ok(());
    }
    serve_shards(jobs, stop, Shard::open)
}

/// The port of each shard: `base + shard_id`.
fn shard_ports(base: u16, nshards: usize) -> Result<Vec<u16>, String> {
    let ports: Vec<u16> = (base..=u16::MAX).take(nshards).collect();
    if ports.len() < nshards {
        return Err(format!(
            "--port {base} is too high: {nshards} shards need the ports up to {}",
            usize::from(base) + nshards - 1
        ));
    }
    Ok(ports)
}

/// The core of each shard with `--pin`: shard `i` gets the `i`-th of `allowed`.
fn pin_plan(allowed: Vec<usize>, nshards: usize) -> Result<Vec<Option<usize>>, String> {
    if nshards > allowed.len() {
        return Err(format!(
            "--pin needs one core per shard: the store has {nshards} shards, this process may use {} cores",
            allowed.len()
        ));
    }
    Ok(allowed.into_iter().take(nshards).map(Some).collect())
}

/// All that the thread of one shard works with. It is moved into that thread:
/// nothing in it is shared with another shard.
struct ShardJob {
    shard: OpenedShard,
    listener: TcpListener,
    /// The core to pin the thread to.
    core: Option<usize>,
    wall_scale: u32,
}

/// Runs every shard on a thread of its own until all have stopped. The threads
/// share the `stop` flag and nothing else, and each shard boots by itself:
/// clients of one that is ready do not wait for the others.
///
/// A shard that fails ends the process from its own thread, see
/// [`end_process`]; this function does not return then. If spawning a later
/// shard thread fails, every shard already started is stopped and joined before
/// the error is returned.
fn serve_shards<M: Machine>(
    jobs: Vec<ShardJob>,
    stop: &'static AtomicBool,
    open: impl Fn(ShardConfig, Time, &mut Vec<Action>) -> M + Copy + Send + 'static,
) -> Result<(), String> {
    serve_shards_with_spawn(jobs, stop, open, |id, task| {
        thread::Builder::new()
            .name(format!("shard-{id}"))
            .spawn(task)
    })
}

fn serve_shards_with_spawn<M: Machine>(
    jobs: Vec<ShardJob>,
    stop: &'static AtomicBool,
    open: impl Fn(ShardConfig, Time, &mut Vec<Action>) -> M + Copy + Send + 'static,
    mut spawn: impl FnMut(u16, Box<dyn FnOnce() + Send + 'static>) -> io::Result<thread::JoinHandle<()>>,
) -> Result<(), String> {
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    install_shard_panic_hook();
    let mut threads = Vec::with_capacity(jobs.len());
    let mut pending = jobs.into_iter();
    while let Some(job) = pending.next() {
        let id = job.shard.cfg.shard_id;
        let spawned = spawn(
            id,
            Box::new(move || {
                SHARD_THREAD.set(Some(id));
                serve_shard(job, stop, open);
            }),
        );
        match spawned {
            Ok(thread) => threads.push((id, thread)),
            Err(e) => {
                // Drop remaining unstarted jobs and stop+join all started
                // shards so no background thread keeps locks or ports open.
                drop(pending);
                stop.store(true, Ordering::SeqCst);
                for (_, thread) in threads {
                    let _ = thread.join();
                }
                return Err(format!("cannot start the thread of shard {id}: {e}"));
            }
        }
    }
    for (id, thread) in threads {
        thread
            .join()
            .map_err(|_| format!("the thread of shard {id} panicked"))?;
    }
    Ok(())
}

/// The life of one shard, all of it on the calling thread: the ring belongs to
/// the thread that opens it. Returns when the shard has stopped.
fn serve_shard<M: Machine>(
    job: ShardJob,
    stop: &AtomicBool,
    open: impl FnOnce(ShardConfig, Time, &mut Vec<Action>) -> M,
) {
    let OpenedShard { file, cfg, hello } = job.shard;
    let id = cfg.shard_id;
    if let Some(core) = job.core {
        if let Err(e) = sys::pin_current_thread(core) {
            end_process(id, &format!("cannot pin the thread to core {core}: {e}"));
        }
    }
    let opened = Driver::with_file(job.listener, hello, file, move |now, out| {
        open(cfg, now, out)
    });
    let mut driver = match opened {
        Ok(driver) => driver.with_wall_scale(job.wall_scale),
        Err(e) => end_process(id, &e.to_string()),
    };
    if let Err(e) = driver.run(stop) {
        // `driver` is still alive here, so its buffers outlive the process.
        end_process(id, &e.to_string());
    }
}

/// Writes why shard `id` failed to stderr and ends the process at once with
/// [`crate::EXIT_FAILURE`]. The other shards get no graceful shutdown: for
/// them this is a crash, which recovery handles.
fn end_process(id: u16, reason: &str) -> ! {
    let msg = format!("emberkv-server: shard {id}: {reason}\n");
    sys::exit_immediately(crate::EXIT_FAILURE, msg.as_bytes())
}

thread_local! {
    static SHARD_THREAD: Cell<Option<u16>> = const { Cell::new(None) };
}

/// End the process on a shard panic before the default hook can block on
/// stderr or unwinding can release the shard's buffers.
fn install_shard_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Ok(Some(id)) = SHARD_THREAD.try_with(Cell::get) {
                end_process(id, &info.to_string());
            }
            previous(info);
        }));
    });
}

/// Listens on `127.0.0.1:port`, trying again while the port is busy, and
/// returning `Ok(None)` immediately if `should_stop()` becomes true.
fn bind_until(
    port: u16,
    deadline: Instant,
    mut should_stop: impl FnMut() -> bool,
) -> Result<Option<TcpListener>, String> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    loop {
        if should_stop() {
            return Ok(None);
        }
        match TcpListener::bind(addr) {
            Ok(l) => return Ok(Some(l)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                if should_stop() {
                    return Ok(None);
                }
                if Instant::now() >= deadline {
                    return Err(format!("cannot listen on {addr}: {e}"));
                }
                thread::sleep(RETRY_STEP);
            }
            Err(e) => return Err(format!("cannot listen on {addr}: {e}")),
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/lock.rs"]
mod test_lock;

#[cfg(test)]
#[path = "../tests/support/ports.rs"]
mod test_ports;

#[cfg(test)]
mod tests {
    use super::test_lock::assert_lock_released;
    use super::test_ports::bind_consecutive;
    use super::*;
    use emberkv_core::consts::SB_SIZE;
    use emberkv_core::superblock::decode_superblock;
    use std::io::Write;
    use std::time::Duration;

    // `shard_path` and `read_if_same` tests live in `emberkv_uring::store`.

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
        // A shard large enough to index any `u32` of buckets (D-40).
        let buckets = |keys: u64| plan_format(1024.0, keys).map(|p| p.nbuckets);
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

    // `read_if_same` tests moved alongside the helper in `emberkv_uring::store`.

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

    // --- T-8.2: ports, pinning, independent booting, and fatal exit ----------

    #[test]
    fn shard_ports_computes_port_base_plus_shard_id_and_rejects_overflow() {
        assert_eq!(shard_ports(7000, 1), Ok(vec![7000]));
        assert_eq!(shard_ports(7000, 4), Ok(vec![7000, 7001, 7002, 7003]));
        assert_eq!(shard_ports(u16::MAX, 1), Ok(vec![u16::MAX]));
        assert_eq!(
            shard_ports(u16::MAX - 1, 2),
            Ok(vec![u16::MAX - 1, u16::MAX])
        );
        let err = shard_ports(u16::MAX, 2).expect_err("port 65536 overflows u16");
        assert!(err.contains("--port") && err.contains("65536"), "{err}");
        assert!(shard_ports(u16::MAX - 2, 4).is_err());
    }

    #[test]
    fn pin_plan_picks_first_n_allowed_cores_and_rejects_shortage() {
        assert_eq!(pin_plan(vec![2, 5, 9], 2), Ok(vec![Some(2), Some(5)]));
        assert_eq!(
            pin_plan(vec![2, 5, 9], 3),
            Ok(vec![Some(2), Some(5), Some(9)])
        );
        let err = pin_plan(vec![2, 5], 3).expect_err("3 shards need 3 cores");
        assert!(
            err.contains("--pin") && err.contains("3 shards") && err.contains("2 cores"),
            "{err}"
        );
        assert!(pin_plan(vec![], 1).is_err());
    }

    /// Sends one request to `127.0.0.1:port` and returns the decoded response.
    fn raw_call(
        port: u16,
        opcode: emberkv_proto::Opcode,
        key: &[u8],
    ) -> emberkv_proto::ResponseFrame {
        use emberkv_core::types::Class;
        use emberkv_proto::{encode_request, parse_response, Parsed, RequestFrame};
        use std::net::TcpStream;

        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut out = Vec::new();
        encode_request(
            &RequestFrame {
                opcode,
                class: Class::Durable,
                req_id: 1,
                ttl_s: 0,
                key: key.to_vec(),
                value: Vec::new(),
            },
            &mut out,
        );
        stream.write_all(&out).expect("write");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            if let Parsed::Frame { frame, .. } = parse_response(&buf) {
                return frame;
            }
            let n = stream.read(&mut chunk).expect("read");
            assert!(n > 0, "closed before response");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn test_jobs(dir: &Path, nshards: u16) -> (Vec<ShardJob>, Vec<u16>) {
        let source = rand_source(dir);
        let store_dir = dir.join("store");
        format_store_with(&small_args(&store_dir, nshards, false), &source, NOW).expect("format");
        let args = StoreArgs {
            dir: store_dir,
            port: 1,
            ram_gb: f64::from(nshards * 32) / 1024.0,
            pin: false,
            allow_buffered: true,
            wall_scale: 1,
            no_ttl_classes: false,
            ckpt_d0_mb: None,
            ckpt_interval_s: None,
        };
        let shards = open_store(&args).expect("open_store");
        let mut jobs = Vec::with_capacity(shards.len());
        let mut ports = Vec::with_capacity(shards.len());
        for shard in shards {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            ports.push(listener.local_addr().expect("addr").port());
            jobs.push(ShardJob {
                shard,
                listener,
                core: None,
                wall_scale: 1,
            });
        }
        (jobs, ports)
    }

    // Acceptance 1 and 5: each shard runs `open` and `Driver::run` on its own
    // named thread, and a shard that finishes `Booting` first serves while
    // another shard is still `Booting`.
    #[test]
    fn serve_shards_runs_distinct_threads_and_boots_shards_independently() {
        use emberkv_core::api::{DiskView, Event, Phase, Response};
        use emberkv_proto::{Opcode, Status};
        use std::sync::atomic::Ordering;

        static RELEASE_SHARD0: AtomicBool = AtomicBool::new(false);
        RELEASE_SHARD0.store(false, Ordering::Release);

        struct BootProbe {
            shard_id: u16,
            open_thread: thread::ThreadId,
            open_name: String,
            phase: Phase,
        }

        impl BootProbe {
            fn open(cfg: ShardConfig, now: Time, out: &mut Vec<Action>) -> Self {
                let phase = if cfg.shard_id == 0 {
                    out.push(Action::WakeAt {
                        mono_ns: now.mono_ns.saturating_add(5_000_000),
                    });
                    Phase::Booting
                } else {
                    Phase::Ready
                };
                BootProbe {
                    shard_id: cfg.shard_id,
                    open_thread: thread::current().id(),
                    open_name: thread::current().name().unwrap_or("").to_string(),
                    phase,
                }
            }
        }

        impl Machine for BootProbe {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                match ev {
                    Event::Shutdown => {
                        self.phase = Phase::Stopped;
                        out.push(Action::Stopped);
                    }
                    Event::Request { conn, req_id, .. } => {
                        let resp = if self.phase == Phase::Booting {
                            Response::ErrNotReady
                        } else {
                            let same = thread::current().id() == self.open_thread;
                            Response::Value(
                                format!(
                                    "{}:{}:{same}:{:?}",
                                    self.shard_id, self.open_name, self.open_thread
                                )
                                .into_bytes(),
                            )
                        };
                        out.push(Action::Reply { conn, req_id, resp });
                    }
                    _ => {}
                }
            }

            fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
                if self.phase == Phase::Booting {
                    if RELEASE_SHARD0.load(Ordering::Acquire) {
                        self.phase = Phase::Ready;
                    } else {
                        out.push(Action::WakeAt {
                            mono_ns: now.mono_ns.saturating_add(5_000_000),
                        });
                    }
                }
            }

            fn check_invariants(&self, _: &dyn DiskView) -> Result<(), String> {
                Ok(())
            }

            fn phase(&self) -> Phase {
                self.phase
            }
        }

        let tmp = TempDir::new("independent-boot");
        let (jobs, ports) = test_jobs(&tmp.0, 3);
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let caller_tid = format!("{:?}", thread::current().id());

        let server = thread::spawn(move || serve_shards(jobs, stop, BootProbe::open));

        // Shard 0 is still Booting; shards 1 and 2 must already serve.
        let r0 = raw_call(ports[0], Opcode::Get, b"probe");
        assert_eq!(r0.status, Status::ErrNotReady, "shard 0 must still boot");

        let mut tids = Vec::new();
        for id in [1usize, 2] {
            let r = raw_call(ports[id], Opcode::Get, b"probe");
            assert_eq!(
                r.status,
                Status::Ok,
                "shard {id} must serve while shard 0 boots"
            );
            let text = String::from_utf8(r.payload).expect("utf-8");
            let parts: Vec<&str> = text.split(':').collect();
            assert_eq!(parts[0], id.to_string());
            assert_eq!(parts[1], format!("shard-{id}"));
            assert_eq!(parts[2], "true", "open and handle ran on different threads");
            assert_ne!(parts[3], caller_tid, "shard {id} ran on the caller thread");
            tids.push(parts[3].to_string());
        }
        // Shard 0 is still Booting after shards 1 and 2 answered.
        assert_eq!(
            raw_call(ports[0], Opcode::Get, b"probe").status,
            Status::ErrNotReady
        );

        // Release shard 0 and wait for it to finish Booting and serve.
        RELEASE_SHARD0.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        let r0 = loop {
            let r = raw_call(ports[0], Opcode::Get, b"probe");
            if r.status == Status::Ok {
                break r;
            }
            assert_eq!(r.status, Status::ErrNotReady);
            assert!(Instant::now() < deadline, "shard 0 never left Booting");
            thread::sleep(Duration::from_millis(5));
        };
        let text = String::from_utf8(r0.payload).expect("utf-8");
        let parts: Vec<&str> = text.split(':').collect();
        assert_eq!(parts[0], "0");
        assert_eq!(parts[1], "shard-0");
        assert_eq!(parts[2], "true");
        assert_ne!(parts[3], caller_tid);
        tids.push(parts[3].to_string());
        assert_ne!(tids[0], tids[1]);
        assert_ne!(tids[0], tids[2]);
        assert_ne!(tids[1], tids[2]);

        stop.store(true, Ordering::Release);
        server
            .join()
            .expect("server thread panicked")
            .expect("serve_shards");
    }

    // Acceptance 4: when one shard emits `Fatal`, the process writes the error
    // to stderr and exits non-zero without trying a graceful shutdown of the
    // other shards.
    #[test]
    fn fatal_in_one_shard_ends_process_without_graceful_shutdown() {
        use emberkv_core::api::{DiskView, Event, Op, Phase, Response};
        use emberkv_proto::{Opcode, Status};
        use std::process::{Command, Stdio};

        const ENV_DIR: &str = "EMBERKV_TEST_FATAL_SUBPROCESS_DIR";

        if let Ok(dir) = std::env::var(ENV_DIR) {
            let dir = PathBuf::from(dir);
            let (jobs, ports) = test_jobs(&dir, 2);

            struct FatalProbe {
                shard_id: u16,
                phase: Phase,
                marker_dir: PathBuf,
            }

            impl Machine for FatalProbe {
                fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                    match ev {
                        Event::Shutdown => {
                            let _ = fs::write(
                                self.marker_dir.join(format!("shutdown-{}", self.shard_id)),
                                b"shutdown",
                            );
                            self.phase = Phase::Stopped;
                            out.push(Action::Stopped);
                        }
                        Event::Request { conn, req_id, op } => match op {
                            Op::Delete { .. } => {
                                self.phase = Phase::Stopped;
                                out.push(Action::Fatal {
                                    reason: format!("injected fatal on shard {}", self.shard_id),
                                });
                            }
                            _ => out.push(Action::Reply {
                                conn,
                                req_id,
                                resp: Response::Ok,
                            }),
                        },
                        _ => {}
                    }
                }

                fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
                fn check_invariants(&self, _: &dyn DiskView) -> Result<(), String> {
                    Ok(())
                }
                fn phase(&self) -> Phase {
                    self.phase
                }
            }

            let ports_tmp = dir.join("ports.tmp");
            fs::write(&ports_tmp, format!("{} {}", ports[0], ports[1])).expect("write ports");
            fs::rename(&ports_tmp, dir.join("ports.txt")).expect("publish ports");

            let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
            let _ = serve_shards(jobs, stop, |cfg, _now, _out| FatalProbe {
                shard_id: cfg.shard_id,
                phase: Phase::Ready,
                marker_dir: PathBuf::from(std::env::var(ENV_DIR).expect("env")),
            });
            return;
        }

        let tmp = TempDir::new("fatal-shard");
        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "store::tests::fatal_in_one_shard_ends_process_without_graceful_shutdown",
                "--nocapture",
            ])
            .env(ENV_DIR, &tmp.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn subprocess");

        let ports_path = tmp.0.join("ports.txt");
        let deadline = Instant::now() + Duration::from_secs(10);
        let ports_text = loop {
            if let Ok(text) = fs::read_to_string(&ports_path) {
                break text;
            }
            if let Some(status) = child.try_wait().expect("try_wait") {
                let mut err = String::new();
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut err);
                }
                panic!("subprocess exited early with {status}: {err}");
            }
            assert!(Instant::now() < deadline, "subprocess never wrote ports");
            thread::sleep(Duration::from_millis(10));
        };
        let ports: Vec<u16> = ports_text
            .split_whitespace()
            .map(|p| p.parse().expect("port"))
            .collect();
        assert_eq!(ports.len(), 2);

        // Both shards are live and serving.
        assert_eq!(raw_call(ports[0], Opcode::Get, b"ok").status, Status::Ok);
        assert_eq!(raw_call(ports[1], Opcode::Get, b"ok").status, Status::Ok);

        // Trigger Fatal on shard 1; the connection may close before any reply.
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", ports[1])).expect("connect");
        let mut frame = Vec::new();
        emberkv_proto::encode_request(
            &emberkv_proto::RequestFrame {
                opcode: Opcode::Delete,
                class: emberkv_core::types::Class::Durable,
                req_id: 7,
                ttl_s: 0,
                key: b"boom".to_vec(),
                value: Vec::new(),
            },
            &mut frame,
        );
        stream.write_all(&frame).expect("send fatal trigger");
        drop(stream);

        let output = child.wait_with_output().expect("wait");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(crate::EXIT_FAILURE),
            "expected non-zero exit, stderr: {stderr}"
        );
        assert!(
            stderr.contains("shard 1") && stderr.contains("injected fatal on shard 1"),
            "stderr missed fatal reason: {stderr}"
        );
        assert!(
            !tmp.0.join("shutdown-0").exists(),
            "shard 0 received Shutdown on another shard's Fatal"
        );
        assert!(
            !tmp.0.join("shutdown-1").exists(),
            "shard 1 received Shutdown on its own Fatal"
        );
    }

    // --- T-8.4: multi-shard SIGTERM and second SIGTERM -----------------------

    /// Sends `SIGTERM` to `pid` only.
    fn send_sigterm(pid: u32) {
        let status = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -TERM {pid} failed");
    }

    /// Writes `marker` atomically via rename so a polling parent never sees a
    /// half-written file.
    fn write_marker(dir: &Path, name: &str) {
        let tmp = dir.join(format!("{name}.tmp"));
        let dst = dir.join(name);
        let _ = fs::write(&tmp, b"ok");
        let _ = fs::rename(&tmp, &dst);
    }

    /// Waits for `cond` while `child` is still alive; fails early if `child`
    /// exits before `cond` holds.
    fn wait_while_alive(
        child: &mut std::process::Child,
        what: &str,
        mut cond: impl FnMut() -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let (failure, status) = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break ("subprocess exited early while waiting for", status);
            }
            if cond() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                break (
                    "timed out waiting for",
                    child.wait().expect("wait after timeout"),
                );
            }
            thread::sleep(Duration::from_millis(5));
        };
        let mut stderr = Vec::new();
        if let Some(mut pipe) = child.stderr.take() {
            pipe.read_to_end(&mut stderr)
                .expect("read subprocess stderr");
        }
        panic!(
            "{failure} {what} ({status}): {}",
            String::from_utf8_lossy(&stderr)
        );
    }

    /// Reads the active superblock of `shard_id` in `dir`.
    fn picked_superblock(dir: &Path, shard_id: u16) -> emberkv_core::superblock::Superblock {
        let file = File::open(shard_path(dir, shard_id)).expect("open shard file");
        let mut a = [0u8; SB_SIZE as usize];
        let mut b = [0u8; SB_SIZE as usize];
        file.read_exact_at(&mut a, 0).expect("read sb A");
        file.read_exact_at(&mut b, SB_SIZE).expect("read sb B");
        emberkv_core::superblock::pick_superblock(&a, &b).expect("valid superblock")
    }

    fn stat_value(stats: &str, name: &str) -> u64 {
        stats
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once('=')?;
                (k.trim() == name).then(|| v.trim().parse().ok()).flatten()
            })
            .unwrap_or_else(|| panic!("missing counter {name} in {stats}"))
    }

    fn connect_all_ready(
        child: &mut std::process::Child,
        port_base: u16,
        nshards: u16,
    ) -> emberkv_client::Client {
        let mut ready = None;
        wait_while_alive(
            child,
            "all shards to accept connections and answer STATS",
            || {
                if let Ok(mut client) = emberkv_client::Client::connect("127.0.0.1", port_base) {
                    if (0..nshards).all(|id| client.stats(id).is_ok()) {
                        ready = Some(client);
                        return true;
                    }
                }
                false
            },
        );
        ready.expect("ready client")
    }

    // T-8.4 acceptance 1: one SIGTERM delivers Event::Shutdown to every shard,
    // and the process exits with code 0 only after the last shard emits Stopped.
    #[test]
    fn sigterm_delivers_shutdown_to_every_shard_and_exits_zero_after_last_stopped() {
        use emberkv_core::api::{DiskView, Event, Phase, Response};
        use emberkv_proto::{Opcode, Status};
        use std::process::{Command, Stdio};

        const ENV_DIR: &str = "EMBERKV_TEST_SIGTERM_ALL_DIR";

        if let Ok(dir) = std::env::var(ENV_DIR) {
            let dir = PathBuf::from(dir);
            let (jobs, ports) = test_jobs(&dir, 4);

            struct ShutdownProbe {
                shard_id: u16,
                phase: Phase,
                dir: PathBuf,
            }

            impl Machine for ShutdownProbe {
                fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
                    match ev {
                        Event::Shutdown => {
                            write_marker(&self.dir, &format!("shutdown-{}", self.shard_id));
                            if self.shard_id < 3 {
                                self.phase = Phase::Stopped;
                                write_marker(&self.dir, &format!("stopped-{}", self.shard_id));
                                out.push(Action::Stopped);
                            } else {
                                self.phase = Phase::Draining;
                                out.push(Action::WakeAt {
                                    mono_ns: now.mono_ns.saturating_add(5_000_000),
                                });
                            }
                        }
                        Event::Request { conn, req_id, .. } => {
                            let resp = if self.phase == Phase::Draining {
                                Response::ErrShuttingDown
                            } else {
                                Response::Ok
                            };
                            out.push(Action::Reply { conn, req_id, resp });
                        }
                        _ => {}
                    }
                }

                fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
                    if self.phase == Phase::Draining {
                        if self.dir.join("release-3").exists() {
                            self.phase = Phase::Stopped;
                            write_marker(&self.dir, "stopped-3");
                            out.push(Action::Stopped);
                        } else {
                            out.push(Action::WakeAt {
                                mono_ns: now.mono_ns.saturating_add(5_000_000),
                            });
                        }
                    }
                }

                fn check_invariants(&self, _: &dyn DiskView) -> Result<(), String> {
                    Ok(())
                }

                fn phase(&self) -> Phase {
                    self.phase
                }
            }

            let stop = sys::stop_flag().expect("stop_flag");
            let ports_text = ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let ports_tmp = dir.join("ports.tmp");
            fs::write(&ports_tmp, ports_text).expect("write ports");
            fs::rename(&ports_tmp, dir.join("ports.txt")).expect("publish ports");

            let res = serve_shards(jobs, stop, |cfg, _now, _out| ShutdownProbe {
                shard_id: cfg.shard_id,
                phase: Phase::Ready,
                dir: PathBuf::from(std::env::var(ENV_DIR).expect("env")),
            });
            assert!(res.is_ok(), "serve_shards failed: {res:?}");
            return;
        }

        let tmp = TempDir::new("t84-sigterm-all");
        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "store::tests::sigterm_delivers_shutdown_to_every_shard_and_exits_zero_after_last_stopped",
                "--nocapture",
            ])
            .env(ENV_DIR, &tmp.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn subprocess");

        let ports_path = tmp.0.join("ports.txt");
        wait_while_alive(&mut child, "ports.txt", || ports_path.exists());
        let ports: Vec<u16> = fs::read_to_string(&ports_path)
            .expect("read ports")
            .split_whitespace()
            .map(|p| p.parse().expect("port"))
            .collect();
        assert_eq!(ports.len(), 4);

        for &port in &ports {
            assert_eq!(raw_call(port, Opcode::Get, b"ready").status, Status::Ok);
        }

        send_sigterm(child.id());

        // Every shard receives Shutdown and shards 0..3 emit Stopped, while
        // shard 3 remains in Draining.
        wait_while_alive(&mut child, "all shutdown markers and stopped 0..3", || {
            (0..4).all(|id| tmp.0.join(format!("shutdown-{id}")).exists())
                && (0..3).all(|id| tmp.0.join(format!("stopped-{id}")).exists())
        });
        assert!(
            !tmp.0.join("stopped-3").exists(),
            "shard 3 stopped before release"
        );
        assert_eq!(
            raw_call(ports[3], Opcode::Get, b"draining").status,
            Status::ErrShuttingDown
        );
        assert!(
            child.try_wait().expect("try_wait").is_none(),
            "process exited before the last shard emitted Stopped"
        );

        // Release shard 3: now the process must exit 0.
        write_marker(&tmp.0, "release-3");
        let output = child.wait_with_output().expect("wait");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(crate::EXIT_OK),
            "expected exit 0 after last Stopped, stderr: {stderr}"
        );
        assert!(tmp.0.join("stopped-3").exists());
    }

    // T-8.4 acceptance 2: a second SIGTERM while shutting down exits at once
    // with a non-zero code; at the next open, shards that had finished take
    // the warm path (SSD cache keys survive, recover_replayed == 0, clean
    // cleared to 0 per INV-20) and shards that had not finished take the crash
    // recovery path (cache keys NOT_FOUND per INV-4, recover_replayed > 0,
    // durable keys intact per INV-1).
    #[test]
    fn second_sigterm_exits_nonzero_and_reopen_splits_warm_and_recovery() {
        use emberkv_client::{Class, Status};
        use emberkv_core::api::{DiskView, Event, Phase, Response};
        use emberkv_core::consts::{RAM_SEGS_MIN_SSD, VAL_MAX};
        use std::process::{Command, Stdio};

        const ENV_MODE: &str = "EMBERKV_TEST_SECOND_TERM_MODE";
        const ENV_DIR: &str = "EMBERKV_TEST_SECOND_TERM_DIR";
        const ENV_PORT: &str = "EMBERKV_TEST_SECOND_TERM_PORT";

        if let Ok(mode) = std::env::var(ENV_MODE) {
            let dir = PathBuf::from(std::env::var(ENV_DIR).expect("dir env"));
            let store_dir = dir.join("store");
            let mut args = StoreArgs {
                dir: store_dir,
                port: 0,
                ram_gb: f64::from(4 * RAM_SEGS_MIN_SSD) / 1024.0,
                pin: false,
                allow_buffered: true,
                wall_scale: 1,
                no_ttl_classes: false,
                ckpt_d0_mb: None,
                ckpt_interval_s: None,
            };

            if mode == "reopen" {
                args.port = std::env::var(ENV_PORT)
                    .expect("port env")
                    .parse()
                    .expect("port");
                std::process::exit(run_store(&args));
            }

            assert_eq!(mode, "split");
            let stop = sys::stop_flag().expect("stop_flag");
            let shards = open_store(&args).expect("open_store");
            let (listeners, base) = bind_consecutive(shards.len().try_into().expect("shard count"));
            let jobs = shards
                .into_iter()
                .zip(listeners)
                .map(|(shard, listener)| ShardJob {
                    shard,
                    listener,
                    core: None,
                    wall_scale: 1,
                })
                .collect();
            let port_tmp = dir.join("port.tmp");
            fs::write(&port_tmp, base.to_string()).expect("write port");
            fs::rename(&port_tmp, dir.join("port.txt")).expect("publish port");

            struct HalfStuckShutdown {
                shard: Shard,
                shard_id: u16,
                dir: PathBuf,
                hold_shutdown: bool,
                holding: bool,
            }

            impl Machine for HalfStuckShutdown {
                fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
                    if self.hold_shutdown {
                        if matches!(ev, Event::Shutdown) {
                            self.holding = true;
                            write_marker(&self.dir, &format!("draining-{}", self.shard_id));
                            out.push(Action::WakeAt {
                                mono_ns: now.mono_ns.saturating_add(5_000_000),
                            });
                            return;
                        }
                        if self.holding {
                            if let Event::Request { conn, req_id, .. } = ev {
                                out.push(Action::Reply {
                                    conn,
                                    req_id,
                                    resp: Response::ErrShuttingDown,
                                });
                                return;
                            }
                        }
                    }
                    self.shard.handle(now, ev, out);
                    if out.iter().any(|a| matches!(a, Action::Stopped)) {
                        write_marker(&self.dir, &format!("stopped-{}", self.shard_id));
                    }
                }

                fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
                    if self.holding {
                        out.push(Action::WakeAt {
                            mono_ns: now.mono_ns.saturating_add(5_000_000),
                        });
                        return;
                    }
                    self.shard.tick(now, out);
                    if out.iter().any(|a| matches!(a, Action::Stopped)) {
                        write_marker(&self.dir, &format!("stopped-{}", self.shard_id));
                    }
                }

                fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
                    self.shard.check_invariants(disk)
                }

                fn phase(&self) -> Phase {
                    if self.holding {
                        Phase::Draining
                    } else {
                        self.shard.phase()
                    }
                }
            }

            let res = serve_shards(jobs, stop, |cfg, now, out| {
                let shard_id = cfg.shard_id;
                let shard = Shard::open(cfg, now, out);
                HalfStuckShutdown {
                    shard,
                    shard_id,
                    dir: PathBuf::from(std::env::var(ENV_DIR).expect("dir env")),
                    hold_shutdown: shard_id == 1 || shard_id == 3,
                    holding: false,
                }
            });
            assert!(res.is_ok(), "serve_shards failed: {res:?}");
            return;
        }

        let tmp = TempDir::new("t84-second-sigterm");
        let store_dir = tmp.0.join("store");
        let source = rand_source(&tmp.0);
        let fmt_args = FormatArgs {
            dir: store_dir.clone(),
            shards: 4,
            shard_gb: 0.0625, // 64 segments per shard
            max_keys: 6000,
            force: false,
        };
        format_store_with(&fmt_args, &source, NOW).expect("format 4 shards");

        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "store::tests::second_sigterm_exits_nonzero_and_reopen_splits_warm_and_recovery",
                "--nocapture",
            ])
            .env(ENV_MODE, "split")
            .env(ENV_DIR, &tmp.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn split subprocess");

        let port_path = tmp.0.join("port.txt");
        wait_while_alive(&mut child, "split child's port", || port_path.exists());
        let port_base = fs::read_to_string(port_path)
            .expect("read port")
            .parse()
            .expect("port");
        let mut client = connect_all_ready(&mut child, port_base, 4);

        // Write durable keys across all 4 shards.
        let mut durable_keys = Vec::new();
        for i in 0..120u32 {
            let key = format!("dur-{i:04}").into_bytes();
            let val = format!("durable-value-{i:04}").into_bytes();
            assert_eq!(
                client.put(Class::Durable, &key, &val, 0).expect("put"),
                Ok(())
            );
            durable_keys.push((key, val));
        }
        for id in 0..4u16 {
            let stats = client.stats(id).expect("stats");
            assert!(
                stat_value(&stats, "put_durable") > 0,
                "shard {id} got no durable keys"
            );
        }

        // Heat cache keys and flush them to SSD on every shard.
        let make_cache_val = |i: u32| {
            let mut v = vec![(i & 0xFF) as u8; VAL_MAX];
            v[..4].copy_from_slice(&i.to_le_bytes());
            v
        };
        let mut heated = Vec::with_capacity(800);
        for i in 0..800u32 {
            let key = format!("cache-hot-{i:04}").into_bytes();
            let val = make_cache_val(i);
            assert_eq!(
                client.put(Class::Cache, &key, &val, 0).expect("put"),
                Ok(())
            );
            assert_eq!(
                client.get(Class::Cache, &key).expect("get"),
                Ok(Some(val.clone()))
            );
            heated.push((key, val));
        }
        // Distinct filler keys exceed the fit budget and force ordinary
        // eviction, so the restart exercises cache records on SSD.
        let filler_val = vec![0x5Au8; VAL_MAX];
        let mut filler_seq = 0u32;
        let mut all_wrote_c = false;
        for _ in 0..600 {
            let mut pipe = client.pipeline();
            for _ in 0..64 {
                let k = format!("filler-{filler_seq:05}");
                filler_seq += 1;
                pipe.put(Class::Cache, k.as_bytes(), &filler_val, 0);
            }
            assert!(pipe
                .finish()
                .expect("filler batch")
                .iter()
                .all(|r| r.status == Status::Ok));
            if (0..4u16).all(|id| {
                stat_value(&client.stats(id).expect("stats"), "ssd_bytes_c") >= u64::from(SEG_SIZE)
            }) {
                all_wrote_c = true;
                break;
            }
        }
        assert!(all_wrote_c, "every shard must write at least one C segment");

        // Confirm SSD-resident cache keys on every shard (each key probed once
        // so freq goes 0 -> 1 and stays on SSD without RAM promotion).
        let mut ssd_cache: [Vec<(Vec<u8>, Vec<u8>)>; 4] = Default::default();
        for (key, val) in heated {
            if ssd_cache.iter().all(|v| v.len() >= 4) {
                break;
            }
            let before: [u64; 4] = std::array::from_fn(|id| {
                stat_value(&client.stats(id as u16).expect("stats"), "hit_ssd_cache")
            });
            match client.get(Class::Cache, &key).expect("probe get") {
                Ok(Some(got)) => {
                    assert_eq!(got, val);
                    for id in 0..4usize {
                        let after =
                            stat_value(&client.stats(id as u16).expect("stats"), "hit_ssd_cache");
                        if after > before[id] {
                            ssd_cache[id].push((key, val));
                            break;
                        }
                    }
                }
                Ok(None) => {}
                Err(other) => panic!("unexpected probe status {other:?}"),
            }
        }
        for (id, keys) in ssd_cache.iter().enumerate() {
            assert!(
                !keys.is_empty(),
                "expected confirmed SSD cache keys on shard {id}"
            );
        }
        drop(client);

        // First SIGTERM: shards 0 & 2 finish clean shutdown; shards 1 & 3 stay
        // in Draining.
        send_sigterm(child.id());
        wait_while_alive(
            &mut child,
            "shards 0,2 stopped and shards 1,3 draining",
            || {
                tmp.0.join("stopped-0").exists()
                    && tmp.0.join("stopped-2").exists()
                    && tmp.0.join("draining-1").exists()
                    && tmp.0.join("draining-3").exists()
            },
        );
        assert!(
            child.try_wait().expect("try_wait").is_none(),
            "first SIGTERM exited while shards 1 and 3 were still shutting down"
        );
        for id in [0u16, 2] {
            assert!(
                picked_superblock(&store_dir, id).clean,
                "finished shard {id} must have clean=1"
            );
        }
        for id in [1u16, 3] {
            assert!(
                !picked_superblock(&store_dir, id).clean,
                "unfinished shard {id} must still have clean=0"
            );
        }

        // Second SIGTERM: must exit immediately with a non-zero exit code.
        send_sigterm(child.id());
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().expect("try_wait").is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let output = child.wait_with_output().expect("wait after timeout");
                let stderr = String::from_utf8_lossy(&output.stderr);
                panic!("second SIGTERM did not terminate the process: {stderr}");
            }
            thread::sleep(Duration::from_millis(5));
        }
        let output = child.wait_with_output().expect("wait after second SIGTERM");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(143),
            "expected exit code 143 after second SIGTERM: {stderr}"
        );

        // Reopen with unmodified run_store and check warm vs recovery paths
        // using STATS and observable data (not timing).
        let (_, reopen_port) = bind_consecutive(4);
        let mut reopened = Command::new(&exe)
            .args([
                "--exact",
                "store::tests::second_sigterm_exits_nonzero_and_reopen_splits_warm_and_recovery",
                "--nocapture",
            ])
            .env(ENV_MODE, "reopen")
            .env(ENV_DIR, &tmp.0)
            .env(ENV_PORT, reopen_port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn reopen subprocess");

        let mut client = connect_all_ready(&mut reopened, reopen_port, 4);

        // INV-20: every shard's active superblock has clean=0 once Ready.
        for id in 0..4u16 {
            assert!(
                !picked_superblock(&store_dir, id).clean,
                "shard {id} must have clean=0 after open (INV-20)"
            );
        }

        // Shards 0 & 2 took the warm path: recover_replayed == 0 and SSD cache
        // keys survive (read from SSD).
        for id in [0usize, 2] {
            let stats = client.stats(id as u16).expect("stats");
            assert_eq!(
                stat_value(&stats, "recover_replayed"),
                0,
                "warm shard {id} should replay 0 D0 records: {stats}"
            );
            let before_hits = stat_value(&stats, "hit_ssd_cache");
            for (key, val) in &ssd_cache[id] {
                assert_eq!(
                    client.get(Class::Cache, key).expect("warm cache get"),
                    Ok(Some(val.clone())),
                    "warm shard {id} lost SSD cache key"
                );
            }
            let after_hits = stat_value(&client.stats(id as u16).expect("stats"), "hit_ssd_cache");
            assert!(
                after_hits >= before_hits + ssd_cache[id].len() as u64,
                "warm shard {id} expected SSD cache hits >= {}, got {}",
                before_hits + ssd_cache[id].len() as u64,
                after_hits
            );
        }

        // Shards 1 & 3 took the crash recovery path: recover_replayed > 0 and
        // every cache key is NOT_FOUND (INV-4).
        for id in [1usize, 3] {
            let stats = client.stats(id as u16).expect("stats");
            assert!(
                stat_value(&stats, "recover_replayed") > 0,
                "recovery shard {id} should have replayed D0 records: {stats}"
            );
            for (key, _) in &ssd_cache[id] {
                assert_eq!(
                    client.get(Class::Cache, key).expect("recovery cache get"),
                    Ok(None),
                    "recovery shard {id} must drop cache keys (INV-4)"
                );
            }
        }

        // INV-1: every acknowledged durable key on every shard is intact.
        for (key, val) in &durable_keys {
            assert_eq!(
                client.get(Class::Durable, key).expect("durable get"),
                Ok(Some(val.clone()))
            );
        }

        drop(client);
        send_sigterm(reopened.id());
        let output = reopened.wait_with_output().expect("wait reopen");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(crate::EXIT_OK),
            "reopened server failed clean SIGTERM exit: {stderr}"
        );
    }

    // --- Stage-8 review fixes: stop during retries, panic guard, spawn seam ---

    #[test]
    fn fatal_shard_exits_with_full_stderr_pipe() {
        const ENV_CHILD: &str = "EMBERKV_TEST_FULL_STDERR_FATAL";
        if std::env::var_os(ENV_CHILD).is_some() {
            end_process(1, "injected fatal error");
        }
        exercise_exit_with_stderr(
            "store::tests::fatal_shard_exits_with_full_stderr_pipe",
            ENV_CHILD,
            crate::EXIT_FAILURE,
            "shard 1: injected fatal error",
            |_, _| {},
        );
    }

    #[test]
    fn panicking_shard_exits_with_full_stderr_pipe() {
        const ENV_CHILD: &str = "EMBERKV_TEST_FULL_STDERR_PANIC";
        if std::env::var_os(ENV_CHILD).is_some() {
            install_shard_panic_hook();
            thread::spawn(|| {
                SHARD_THREAD.set(Some(1));
                panic!("injected shard panic");
            })
            .join()
            .unwrap();
            return;
        }
        exercise_exit_with_stderr(
            "store::tests::panicking_shard_exits_with_full_stderr_pipe",
            ENV_CHILD,
            crate::EXIT_FAILURE,
            "injected shard panic",
            |_, _| {},
        );
    }

    #[test]
    fn second_signal_exits_with_full_stderr_pipe() {
        const ENV_CHILD: &str = "EMBERKV_TEST_FULL_STDERR_SIGNAL";
        if let Some(dir) = std::env::var_os(ENV_CHILD) {
            let dir = PathBuf::from(dir);
            let stop = sys::stop_flag().unwrap();
            write_marker(&dir, "signal-ready");
            while !stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            write_marker(&dir, "signal-stopping");
            loop {
                thread::park();
            }
        }
        exercise_exit_with_stderr(
            "store::tests::second_signal_exits_with_full_stderr_pipe",
            ENV_CHILD,
            143,
            "second stop signal",
            |child, dir| {
                wait_while_alive(child, "signal handlers", || {
                    dir.join("signal-ready").exists()
                });
                send_sigterm(child.id());
                wait_while_alive(child, "first signal", || {
                    dir.join("signal-stopping").exists()
                });
                send_sigterm(child.id());
            },
        );
    }

    fn fill_stderr_pipe(writer: &io::PipeWriter) {
        use std::process::{Command, Stdio};
        // Reopen stdout nonblocking in dd, keeping our writer blocking.
        // One-byte writes ensure the pipe is completely full at EAGAIN.
        let fill = Command::new("dd")
            .args([
                "if=/dev/zero",
                "of=/proc/self/fd/1",
                "oflag=nonblock",
                "bs=1",
                "status=none",
            ])
            .env("LC_ALL", "C")
            .stdout(Stdio::from(writer.try_clone().unwrap()))
            .stderr(Stdio::piped())
            .output()
            .expect("fill stderr pipe");
        assert!(
            !fill.status.success()
                && String::from_utf8_lossy(&fill.stderr)
                    .contains("Resource temporarily unavailable")
        );
    }

    fn exercise_exit_with_stderr(
        test_name: &str,
        env_child: &str,
        expected_code: i32,
        diagnostic: &str,
        trigger: impl Fn(&mut std::process::Child, &Path),
    ) {
        use std::process::{Child, Command, Stdio};

        struct KillOnDrop(Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        for mode in ["full-pipe", "pipe", "file"] {
            let dir = TempDir::new(&format!("{env_child}-{mode}"));
            let log = dir.0.join("stderr.log");
            let (mut reader, writer) = io::pipe().expect("stderr pipe");
            if mode == "full-pipe" {
                fill_stderr_pipe(&writer);
            }
            let stderr = if mode == "file" {
                Stdio::from(File::create(&log).expect("stderr file"))
            } else {
                Stdio::from(writer)
            };
            let mut child = KillOnDrop(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test_name, "--nocapture"])
                    .env(env_child, &dir.0)
                    .stdout(Stdio::null())
                    .stderr(stderr)
                    .spawn()
                    .expect("spawn subprocess"),
            );
            trigger(&mut child.0, &dir.0);
            let deadline = Instant::now() + Duration::from_secs(5);
            let code = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status.code();
                }
                assert!(Instant::now() < deadline, "{test_name} blocked on stderr");
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(code, Some(expected_code));
            if mode != "full-pipe" {
                let mut stderr = String::new();
                if mode == "file" {
                    stderr = fs::read_to_string(&log).expect("stderr file");
                } else {
                    reader.read_to_string(&mut stderr).unwrap();
                }
                assert!(stderr.contains(diagnostic), "{stderr}");
            }
        }
    }

    fn read_sb_pair(dir: &Path, shard_id: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 2 * SB_SIZE as usize];
        File::open(shard_path(dir, shard_id))
            .expect("open shard")
            .read_exact_at(&mut buf, 0)
            .expect("read superblocks");
        buf
    }

    // Finding 1: stop flag checked in bind_until, before serve_shards, and
    // across lock release after stop is requested; no shard boots and no
    // superblock is written.
    #[test]
    fn stop_flag_before_shards_start_boots_nothing_and_leaves_superblocks_unchanged() {
        use emberkv_core::consts::RAM_SEGS_MIN_SSD;

        let tmp = TempDir::new("stop-before-boot");
        let store_dir = tmp.0.join("store");
        let source = rand_source(&tmp.0);
        format_store_with(&small_args(&store_dir, 2, false), &source, NOW).expect("format");
        let sb0_before = read_sb_pair(&store_dir, 0);
        let sb1_before = read_sb_pair(&store_dir, 1);

        // 1) bind_until ends a busy-port wait as soon as stop flips.
        let busy = TcpListener::bind("127.0.0.1:0").expect("bind busy port");
        let busy_port = busy.local_addr().expect("addr").port();
        let port_stop = std::sync::Arc::new(AtomicBool::new(false));
        let port_stop_bg = std::sync::Arc::clone(&port_stop);
        let entered = std::sync::Arc::new(AtomicBool::new(false));
        let entered_bg = std::sync::Arc::clone(&entered);
        let waiter = thread::spawn(move || {
            bind_until(
                busy_port,
                Instant::now() + Duration::from_secs(60),
                move || {
                    entered_bg.store(true, Ordering::Release);
                    port_stop_bg.load(Ordering::Acquire)
                },
            )
        });
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::Acquire) {
            assert!(Instant::now() < wait_deadline, "bind_until never polled");
            thread::sleep(Duration::from_millis(1));
        }
        port_stop.store(true, Ordering::Release);
        assert!(
            waiter
                .join()
                .expect("bind_until thread panicked")
                .expect("stop is not an error")
                .is_none(),
            "bind_until must return Ok(None) on stop"
        );
        drop(busy);

        // 2) serve_shards checks the stop flag right before spawning any shard.
        let args = StoreArgs {
            dir: store_dir.clone(),
            port: bind_consecutive(2).1,
            ram_gb: f64::from(2 * RAM_SEGS_MIN_SSD) / 1024.0,
            pin: false,
            allow_buffered: true,
            wall_scale: 1,
            no_ttl_classes: false,
            ckpt_d0_mb: None,
            ckpt_interval_s: None,
        };
        let shards = open_store(&args).expect("open_store");
        let mut jobs = Vec::with_capacity(shards.len());
        for shard in shards {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            jobs.push(ShardJob {
                shard,
                listener,
                core: None,
                wall_scale: 1,
            });
        }
        let already_stopped: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(true)));
        serve_shards::<Shard>(jobs, already_stopped, |_, _, _| {
            panic!("no shard may boot when stop is already set")
        })
        .expect("stop before serve_shards is Ok");
        assert_eq!(read_sb_pair(&store_dir, 0), sb0_before);
        assert_eq!(read_sb_pair(&store_dir, 1), sb1_before);

        // 3) run_store_with_stop with stop already set returns Ok without booting.
        run_store_with_stop(&args, already_stopped).expect("already stopped is Ok");
        assert_eq!(read_sb_pair(&store_dir, 0), sb0_before);
        assert_eq!(read_sb_pair(&store_dir, 1), sb1_before);

        // 4) Lock shard 1, wait until shard 0 is locked, request stop, then
        // release shard 1's lock: run_store_with_stop must exit Ok without
        // booting or writing superblocks.
        let lock1 = File::open(shard_path(&store_dir, 1)).expect("open shard 1");
        lock1.try_lock().expect("lock shard 1");
        let stop_mid: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let args_bg = args.clone();
        let runner = thread::spawn(move || run_store_with_stop(&args_bg, stop_mid));
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let probe = File::open(shard_path(&store_dir, 0)).expect("open shard 0");
            match probe.try_lock() {
                Err(TryLockError::WouldBlock) => break,
                Ok(()) => drop(probe),
                Err(TryLockError::Error(e)) => panic!("try_lock shard 0: {e}"),
            }
            assert!(
                Instant::now() < wait_deadline,
                "runner never locked shard 0"
            );
            thread::sleep(Duration::from_millis(5));
        }
        stop_mid.store(true, Ordering::SeqCst);
        drop(lock1);
        runner
            .join()
            .expect("runner panicked")
            .expect("stop during lock wait must return Ok");
        assert_eq!(read_sb_pair(&store_dir, 0), sb0_before);
        assert_eq!(read_sb_pair(&store_dir, 1), sb1_before);
        for id in 0..2u16 {
            assert_lock_released(&shard_path(&store_dir, id));
        }
    }

    // A panic on one shard thread must end the process even while another shard
    // is serving and the main thread is blocked joining it.
    #[test]
    fn panic_in_one_shard_ends_process_nonzero_while_other_shard_serves() {
        use emberkv_core::api::{DiskView, Event, Op, Phase, Response};
        use emberkv_proto::{Opcode, Status};
        use std::process::{Command, Stdio};

        const ENV_DIR: &str = "EMBERKV_TEST_PANIC_SUBPROCESS_DIR";

        if let Ok(dir) = std::env::var(ENV_DIR) {
            let dir = PathBuf::from(dir);
            let (jobs, ports) = test_jobs(&dir, 2);

            struct PanicProbe {
                shard_id: u16,
                phase: Phase,
                marker_dir: PathBuf,
            }

            impl Machine for PanicProbe {
                fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                    match ev {
                        Event::Shutdown => {
                            write_marker(&self.marker_dir, &format!("shutdown-{}", self.shard_id));
                            self.phase = Phase::Stopped;
                            out.push(Action::Stopped);
                        }
                        Event::Request { conn, req_id, op } => match op {
                            Op::Delete { .. } => {
                                panic!("injected panic on shard {}", self.shard_id);
                            }
                            _ => out.push(Action::Reply {
                                conn,
                                req_id,
                                resp: Response::Ok,
                            }),
                        },
                        _ => {}
                    }
                }

                fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
                fn check_invariants(&self, _: &dyn DiskView) -> Result<(), String> {
                    Ok(())
                }
                fn phase(&self) -> Phase {
                    self.phase
                }
            }

            let ports_tmp = dir.join("ports.tmp");
            fs::write(&ports_tmp, format!("{} {}", ports[0], ports[1])).expect("write ports");
            fs::rename(&ports_tmp, dir.join("ports.txt")).expect("publish ports");

            let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
            let res = serve_shards(jobs, stop, |cfg, _now, _out| PanicProbe {
                shard_id: cfg.shard_id,
                phase: Phase::Ready,
                marker_dir: PathBuf::from(std::env::var(ENV_DIR).expect("env")),
            });
            std::process::exit(crate::finish(res));
        }

        struct ChildGuard(Option<std::process::Child>);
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

        let tmp = TempDir::new("panic-shard");
        let exe = std::env::current_exe().expect("current_exe");
        let child = Command::new(exe)
            .args([
                "--exact",
                "store::tests::panic_in_one_shard_ends_process_nonzero_while_other_shard_serves",
                "--nocapture",
            ])
            .env(ENV_DIR, &tmp.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn subprocess");
        let mut guard = ChildGuard(Some(child));

        let ports_path = tmp.0.join("ports.txt");
        wait_while_alive(guard.0.as_mut().expect("child"), "ports.txt", || {
            ports_path.exists()
        });
        let ports: Vec<u16> = fs::read_to_string(&ports_path)
            .expect("read ports")
            .split_whitespace()
            .map(|p| p.parse().expect("port"))
            .collect();
        assert_eq!(ports.len(), 2);

        // Both shards are live and serving.
        assert_eq!(raw_call(ports[0], Opcode::Get, b"ok").status, Status::Ok);
        assert_eq!(raw_call(ports[1], Opcode::Get, b"ok").status, Status::Ok);

        // Panic shard 1 while shard 0 (joined first) keeps serving.
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", ports[1])).expect("connect");
        let mut frame = Vec::new();
        emberkv_proto::encode_request(
            &emberkv_proto::RequestFrame {
                opcode: Opcode::Delete,
                class: emberkv_core::types::Class::Durable,
                req_id: 9,
                ttl_s: 0,
                key: b"panic".to_vec(),
                value: Vec::new(),
            },
            &mut frame,
        );
        stream.write_all(&frame).expect("send panic trigger");
        drop(stream);

        let deadline = Instant::now() + Duration::from_secs(10);
        let child = guard.0.as_mut().expect("child");
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "subprocess stayed alive after shard 1 panicked"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let mut stderr = String::new();
        if let Some(mut s) = child.stderr.take() {
            let _ = s.read_to_string(&mut stderr);
        }
        assert_eq!(
            status.code(),
            Some(crate::EXIT_FAILURE),
            "expected non-zero exit after shard panic, got {status:?}, stderr: {stderr}"
        );
        assert!(
            stderr.contains("injected panic on shard 1"),
            "stderr missed panic text: {stderr}"
        );
        assert!(
            !tmp.0.join("shutdown-0").exists(),
            "shard 0 received Shutdown on shard 1's panic"
        );
    }

    // Finding 2(b): when spawning a later shard fails, every shard already
    // started is stopped and joined before serve_shards returns Err, leaving
    // no thread running and releasing all locks and ports.
    #[test]
    fn spawn_failure_stops_and_joins_started_shards_before_returning_error() {
        use emberkv_core::api::{DiskView, Event, Phase, Response};
        use emberkv_proto::{Opcode, Status};
        use std::sync::atomic::AtomicUsize;

        static OPENED: AtomicUsize = AtomicUsize::new(0);
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        static SHUTDOWNS: AtomicUsize = AtomicUsize::new(0);
        static STOPPED: AtomicUsize = AtomicUsize::new(0);
        OPENED.store(0, Ordering::SeqCst);
        ACTIVE.store(0, Ordering::SeqCst);
        SHUTDOWNS.store(0, Ordering::SeqCst);
        STOPPED.store(0, Ordering::SeqCst);

        struct SeamProbe {
            phase: Phase,
        }

        impl SeamProbe {
            fn open(_cfg: ShardConfig, _now: Time, _out: &mut Vec<Action>) -> Self {
                OPENED.fetch_add(1, Ordering::SeqCst);
                ACTIVE.fetch_add(1, Ordering::SeqCst);
                SeamProbe {
                    phase: Phase::Ready,
                }
            }
        }

        impl Drop for SeamProbe {
            fn drop(&mut self) {
                ACTIVE.fetch_sub(1, Ordering::SeqCst);
            }
        }

        impl Machine for SeamProbe {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                match ev {
                    Event::Shutdown => {
                        SHUTDOWNS.fetch_add(1, Ordering::SeqCst);
                        self.phase = Phase::Stopped;
                        STOPPED.fetch_add(1, Ordering::SeqCst);
                        out.push(Action::Stopped);
                    }
                    Event::Request { conn, req_id, .. } => {
                        out.push(Action::Reply {
                            conn,
                            req_id,
                            resp: Response::Ok,
                        });
                    }
                    _ => {}
                }
            }

            fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
            fn check_invariants(&self, _: &dyn DiskView) -> Result<(), String> {
                Ok(())
            }
            fn phase(&self) -> Phase {
                self.phase
            }
        }

        let tmp = TempDir::new("spawn-seam");
        let (jobs, ports) = test_jobs(&tmp.0, 3);
        let store_dir = tmp.0.join("store");
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));

        let err = serve_shards_with_spawn(jobs, stop, SeamProbe::open, |id, task| {
            if id < 2 {
                thread::Builder::new()
                    .name(format!("shard-{id}"))
                    .spawn(task)
            } else {
                // Confirm shards 0 and 1 are genuinely serving before failing shard 2.
                for &port in &ports[..2] {
                    assert_eq!(raw_call(port, Opcode::Get, b"live").status, Status::Ok);
                }
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "injected spawn failure",
                ))
            }
        })
        .expect_err("shard 2 spawn must fail");

        assert!(
            err.contains("shard 2") && err.contains("injected spawn failure"),
            "unexpected error: {err}"
        );
        assert_eq!(OPENED.load(Ordering::SeqCst), 2, "shard 2 must not open");
        assert_eq!(
            ACTIVE.load(Ordering::SeqCst),
            0,
            "started shard threads were not joined before Err returned"
        );
        assert_eq!(SHUTDOWNS.load(Ordering::SeqCst), 2);
        assert_eq!(STOPPED.load(Ordering::SeqCst), 2);
        assert!(stop.load(Ordering::Acquire));

        // Check the locks and ports of both started and unstarted shards.
        for id in 0..3u16 {
            assert_lock_released(&shard_path(&store_dir, id));
        }
        for (id, &port) in ports.iter().enumerate() {
            TcpListener::bind(("127.0.0.1", port))
                .unwrap_or_else(|e| panic!("shard {id} port {port} still held: {e}"));
        }
    }
}

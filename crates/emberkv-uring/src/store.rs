//! Shared read/lock/check helpers for opening an existing shard directory
//! (`docs/architecture.md` sections 16 and 17, `docs/formats.md` section 8).
//!
//! Kept in `emberkv-uring` so both `emberkv-server` and `emberkv-bench` reuse
//! the exact same validation and locking logic without adding a dependency from
//! `emberkv-bench` to `emberkv-server` (`docs/architecture.md` section 3).

#![forbid(unsafe_code)]

use std::fs::{self, File, TryLockError};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_core::api::ShardConfig;
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, KEY_MAX, RAM_SEGS_MIN_SSD, SB_SIZE,
    SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::record::RecordError;
use emberkv_core::superblock::{
    decode_superblock, decode_superblock_at, max_nbuckets, pick_superblock_in_place, Superblock,
};
use emberkv_proto::{Hello, PROTO_VER};

use crate::sys;

/// Bytes in one GiB.
const GIB: f64 = 1_073_741_824.0;

/// How long opening a store keeps trying for a busy lock: after `kill -9` the
/// kernel can hold the file briefly for in-flight io_uring commands
/// (`docs/architecture.md` section 17).
pub const RETRY_FOR: Duration = Duration::from_secs(5);

/// Time between two tries of a lock.
pub const RETRY_STEP: Duration = Duration::from_millis(50);

/// Both superblocks, read together at the start of the file.
pub const SB_PAIR_LEN: usize = 2 * SB_SIZE as usize;

/// Prefix and suffix of the name of a shard file.
pub const SHARD_PREFIX: &str = "shard-";
pub const SHARD_SUFFIX: &str = ".dat";

/// Three decimal digits in each file name, starting at 000
/// (`docs/formats.md` section 8).
pub const MAX_SHARDS: u16 = 1000;

/// Path of the file of shard `shard_id`: `shard-000.dat`.
pub fn shard_path(dir: &Path, shard_id: u16) -> PathBuf {
    dir.join(shard_name(shard_id))
}

/// File name of shard `shard_id`: `shard-000.dat`.
pub fn shard_name(shard_id: u16) -> String {
    format!("{SHARD_PREFIX}{shard_id:03}{SHARD_SUFFIX}")
}

/// What opening a shard directory hands to the driver of one shard: the locked
/// file, the configuration of the shard and the `HELLO` answer, all taken from
/// the superblock.
#[derive(Debug)]
pub struct OpenedShard {
    pub file: File,
    pub cfg: ShardConfig,
    pub hello: Hello,
}

/// The paths of the `shard-*.dat` files in `dir`, sorted, names that are not
/// UTF-8 included.
pub fn list_shard_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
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

/// True when both handles refer to the same file (same device and inode).
pub fn same_file(a: &File, b: &File) -> bool {
    match (a.metadata(), b.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Error text when `path` is already locked by another process.
pub fn in_use(path: &Path) -> String {
    format!(
        "the store is in use: {} is locked by another process",
        path.display()
    )
}

/// Reads the two superblocks at `path` through a second, read-only handle,
/// returning `Ok(None)` when `path` no longer names the same inode as `file`.
pub fn read_if_same(file: &File, path: &Path) -> Result<Option<[u8; SB_PAIR_LEN]>, String> {
    let mut head = [0; SB_PAIR_LEN];
    let mut reader = match sys::open_regular_read(path) {
        Ok(reader) if same_file(file, &reader) => reader,
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            return Err(format!("cannot open {}: {e}", path.display()));
        }
        _ => return Ok(None),
    };
    reader
        .read_exact(&mut head)
        .map(|()| Some(head))
        .map_err(|e| format!("cannot read the superblocks of {}: {e}", path.display()))
}

/// Opens, locks and checks every shard of the store in `dir`; the result is in
/// `shard_id` order. Each exclusive lock stays with the `File` returned.
pub fn open_store(
    dir: &Path,
    ram_gb: f64,
    allow_buffered: bool,
    no_ttl_classes: bool,
) -> Result<Vec<OpenedShard>, String> {
    open_store_until(
        dir,
        ram_gb,
        allow_buffered,
        no_ttl_classes,
        Instant::now() + RETRY_FOR,
    )
}

/// Like [`open_store`], giving up on a busy lock at `deadline`. The whole store
/// is checked before anything is returned; an error releases every lock.
pub fn open_store_until(
    dir: &Path,
    ram_gb: f64,
    allow_buffered: bool,
    no_ttl_classes: bool,
    deadline: Instant,
) -> Result<Vec<OpenedShard>, String> {
    let shards = open_store_until_or_stop(
        dir,
        ram_gb,
        allow_buffered,
        no_ttl_classes,
        deadline,
        || false,
    )?;
    Ok(shards.expect("open_store_until never stops"))
}

/// Like [`open_store_until`], returning `Ok(None)` immediately (and releasing
/// every lock taken so far) as soon as `should_stop()` becomes true.
pub fn open_store_until_or_stop(
    dir: &Path,
    ram_gb: f64,
    allow_buffered: bool,
    no_ttl_classes: bool,
    deadline: Instant,
    mut should_stop: impl FnMut() -> bool,
) -> Result<Option<Vec<OpenedShard>>, String> {
    if should_stop() {
        return Ok(None);
    }
    let paths = list_shard_files(dir)?;
    if paths.is_empty() {
        return Err(format!(
            "{} holds no store (no {SHARD_PREFIX}*{SHARD_SUFFIX} file); run `emberkv-server format` first",
            dir.display()
        ));
    }
    if paths.len() > usize::from(MAX_SHARDS) {
        return Err(format!("too many shard files: {}", paths.len()));
    }
    let nshards = paths.len() as u16;
    // `as` saturates for a float, and NaN cannot get here.
    let total = (ram_gb * GIB / f64::from(SEG_SIZE)).floor() as u64;
    let ram_segs = u32::try_from(total / u64::from(nshards)).unwrap_or(u32::MAX);
    let mut shards = Vec::with_capacity(paths.len());
    let mut identity = None;
    for (id, path) in (0..nshards).zip(paths) {
        if should_stop() {
            return Ok(None);
        }
        let Some((file, head)) =
            lock_and_read_or_stop(&path, allow_buffered, deadline, &mut should_stop)?
        else {
            return Ok(None);
        };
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
        shards.push(opened(file, &sb, ram_segs, no_ttl_classes));
    }
    if should_stop() {
        return Ok(None);
    }
    if ram_segs < RAM_SEGS_MIN_SSD {
        return Err(format!(
            "--ram-gb {ram_gb} gives {ram_segs} RAM segments per shard, at least {RAM_SEGS_MIN_SSD} are needed"
        ));
    }
    Ok(Some(shards))
}

/// Opens `path` for the driver, takes its lock, and reads the two superblocks
/// through another, read-only `File`, returning `Ok(None)` immediately if
/// `should_stop()` becomes true.
///
/// The lock is taken on the very `File` that is returned. Once held, the file
/// must still be the one at `path`: if `format --force` replaced it while this
/// process waited, everything starts again, within the same `deadline`.
fn lock_and_read_or_stop(
    path: &Path,
    allow_buffered: bool,
    deadline: Instant,
    should_stop: &mut impl FnMut() -> bool,
) -> Result<Option<(File, [u8; SB_PAIR_LEN])>, String> {
    loop {
        if should_stop() {
            return Ok(None);
        }
        let mut retry = |why: String| -> Result<bool, String> {
            if should_stop() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Err(why);
            }
            thread::sleep(RETRY_STEP);
            Ok(should_stop())
        };
        let file = match sys::open_shard_file(path, allow_buffered) {
            Ok(f) => f,
            // Between `format --force` removing the old file and creating the new one.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if retry(format!("cannot open {}: {e}", path.display()))? {
                    return Ok(None);
                }
                continue;
            }
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                drop(file);
                if retry(in_use(path))? {
                    return Ok(None);
                }
                continue;
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
        let Some(head) = read_if_same(&file, path)? else {
            drop(file);
            if retry(format!(
                "{} was replaced while it was opened",
                path.display()
            ))? {
                return Ok(None);
            }
            continue;
        };
        if should_stop() {
            return Ok(None);
        }
        return Ok(Some((file, head)));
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
    let Some(sb) = pick_superblock_in_place(copy_a, copy_b) else {
        return Err(format!(
            "{}: no valid superblock (copy A: {}; copy B: {})",
            path.display(),
            why_invalid_at(copy_a, 0),
            why_invalid_at(copy_b, SB_SIZE)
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
    let max_buckets = max_nbuckets(sb.ssd_segs);
    if sb.nbuckets == 0 || sb.nbuckets > max_buckets {
        return Err(format!(
            "{}: superblock nbuckets {} is outside 1..={max_buckets} for {} segments",
            path.display(),
            sb.nbuckets,
            sb.ssd_segs
        ));
    }
    Ok(sb)
}

/// Why `copy` is not a valid superblock at `offset`, without any of its content.
fn why_invalid_at(copy: &[u8], offset: u64) -> String {
    match decode_superblock_at(copy, offset) {
        Ok(_) => "valid".to_string(),
        Err(RecordError::BadLimits) => match decode_superblock(copy) {
            Ok(_) => "sb_seq is 0 or in the wrong superblock copy".to_string(),
            Err(_) => {
                "seg_size or block differs from this build, or ssd_segs is too large".to_string()
            }
        },
        Err(e) => format!("{e:?}"),
    }
}

fn opened(file: File, sb: &Superblock, ram_segs: u32, no_ttl_classes: bool) -> OpenedShard {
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
            no_ttl_classes,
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("emberkv-uring-store-{name}-{}", std::process::id()));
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
    fn read_if_same_refuses_a_nonregular_replacement() {
        let tmp = TempDir::new("nonregular-replacement");
        let path = shard_path(&tmp.0, 0);
        fs::write(&path, [0; SB_PAIR_LEN]).unwrap();
        let file = File::open(&path).unwrap();
        file.try_lock().unwrap();
        fs::rename(&path, tmp.0.join("old-shard")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let err = read_if_same(&file, &path).unwrap_err();
        assert!(
            err.contains("shard-000.dat") && err.contains("not a regular file"),
            "{err}"
        );
    }

    #[test]
    fn open_store_until_or_stop_ends_lock_wait_when_stop_is_requested() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let tmp = TempDir::new("stop-lock-wait");
        let path = shard_path(&tmp.0, 0);
        fs::write(&path, vec![0u8; SB_PAIR_LEN]).expect("create shard file");
        let holder = File::open(&path).expect("open holder");
        holder.try_lock().expect("lock holder");

        // Already stopped before entering the retry loop.
        let got = open_store_until_or_stop(
            &tmp.0,
            1.0,
            true,
            false,
            Instant::now() + Duration::from_secs(60),
            || true,
        )
        .expect("stop is not an error");
        assert!(got.is_none());

        // Stop flips while waiting on the busy lock: must return Ok(None)
        // without waiting for the long deadline.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let dir = tmp.0.clone();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_bg = Arc::clone(&entered);
        let handle = thread::spawn(move || {
            open_store_until_or_stop(
                &dir,
                1.0,
                true,
                false,
                Instant::now() + Duration::from_secs(60),
                move || {
                    entered_bg.store(true, Ordering::Release);
                    stop_bg.load(Ordering::Acquire)
                },
            )
        });
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::Acquire) {
            assert!(Instant::now() < wait_deadline, "opener never entered loop");
            thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Release);
        let result = handle
            .join()
            .expect("opener thread panicked")
            .expect("stop during lock wait is not an error");
        assert!(result.is_none());
        drop(holder);
    }

    #[test]
    fn check_shard_refuses_swapped_superblocks_and_oversized_nbuckets() {
        use emberkv_core::superblock::{encode_superblock, max_nbuckets, Superblock};
        use emberkv_core::types::SegId;

        let tmp = TempDir::new("h4-h7");
        let path = shard_path(&tmp.0, 0);
        let ssd_segs = 16u32;
        let file_len = SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create");
        file.set_len(file_len).expect("size");

        let sb1 = Superblock {
            shard_id: 0,
            nshards: 1,
            store_id: [3; 16],
            hash_seed: 7,
            ssd_segs,
            nbuckets: 64,
            sb_seq: 1,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            ckpt_lsn: 0,
            wall_floor: 0,
            epoch: 0,
        };
        let sb2 = Superblock { sb_seq: 2, ..sb1 };
        let mut a = [0u8; SB_SIZE as usize];
        let mut b = [0u8; SB_SIZE as usize];
        encode_superblock(&sb1, &mut a);
        encode_superblock(&sb2, &mut b);

        // Normal order passes.
        let mut head = [0u8; SB_PAIR_LEN];
        head[..SB_SIZE as usize].copy_from_slice(&a);
        head[SB_SIZE as usize..].copy_from_slice(&b);
        assert!(check_shard(&path, &file, &head, 0, 1).is_ok());

        // Swapped superblocks are refused.
        let mut swapped = [0u8; SB_PAIR_LEN];
        swapped[..SB_SIZE as usize].copy_from_slice(&b);
        swapped[SB_SIZE as usize..].copy_from_slice(&a);
        let err = check_shard(&path, &file, &swapped, 0, 1).expect_err("swapped refused");
        assert!(err.contains("wrong superblock copy"), "{err}");

        // Oversized nbuckets is refused.
        let big = Superblock {
            nbuckets: max_nbuckets(ssd_segs) + 1,
            ..sb1
        };
        let big2 = Superblock { sb_seq: 2, ..big };
        encode_superblock(&big, &mut a);
        encode_superblock(&big2, &mut b);
        head[..SB_SIZE as usize].copy_from_slice(&a);
        head[SB_SIZE as usize..].copy_from_slice(&b);
        let err = check_shard(&path, &file, &head, 0, 1).expect_err("oversized nbuckets refused");
        assert!(err.contains("nbuckets"), "{err}");
    }
}

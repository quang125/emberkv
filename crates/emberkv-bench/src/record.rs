//! Compact, verifiable client-side record of confirmed durable writes for
//! long-running soak and crash-recovery checks (`docs/stages/stage-7.md` T-7.6).
//!
//! Each durable key `0..keys` occupies 4 bytes (`u32`) both in memory and on
//! disk:
//! - bits `0..31`: latest confirmed version (`0` = never confirmed,
//!   `1..=MAX_VERSION`).
//! - bit `31`: `in_flight` flag; when set, an update to `confirmed + 1` was
//!   sent and its outcome is unknown (e.g. the server was killed with `kill -9`
//!   while the PUT was in flight), so `attempted = confirmed + 1`.
//!
//! A 10-million-key record takes 40 MiB plus a 64-byte header and 4-byte body
//! CRC32C. Saves are atomic (`.tmp` + `sync_all` + `rename`) so an interrupted
//! save never damages an existing record file.
//!
//! A writer confirms versions in memory and saves them at the end, so a killed
//! writer would leave a file that silently misses confirmed writes. Therefore
//! the file is marked open ([`RecordTable::mark_open`]) before the first write
//! and unmarked only by the save that follows the last one. A marked file is
//! stale: nothing can be concluded from it. The limit of this scheme: the
//! record of a killed writer is lost as a whole, not repaired.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use emberkv_hash::{crc32c, xxh64};

use crate::workload::Rng;

/// Smallest value size supported by versioned records: 8-byte version plus
/// 8-byte keyed MAC (`xxh64`).
pub const MIN_RECORD_VALUE_SIZE: usize = 16;

/// Magic header identifying version 1 of the compact record format.
const MAGIC: &[u8; 8] = b"EKVREC01";

/// Size of the binary header in bytes.
const HEADER_LEN: usize = 64;

/// Header offset of the open-writer mark (4 bytes, 0 when the file is complete).
const OPEN_AT: usize = 44;

/// Header CRC32C covering `[0..40]` and `[44..HEADER_LEN]` (including `OPEN_AT`).
fn header_crc(hdr: &[u8; HEADER_LEN]) -> u32 {
    let mut crc = emberkv_hash::Crc32c::new();
    crc.update(&hdr[0..40]);
    crc.update(&hdr[44..HEADER_LEN]);
    crc.finish()
}

/// Number of striped per-key locks serializing concurrent durable operations on
/// the same key without distorting Zipf distributions.
const LOCK_STRIPES: usize = 4096;

/// High bit of a packed entry: an update to `confirmed + 1` is/was in flight.
const IN_FLIGHT_BIT: u32 = 1 << 31;

/// Mask of the 31-bit confirmed version number.
const VERSION_MASK: u32 = !IN_FLIGHT_BIT;

/// Largest representable version number (`2^31 - 1`).
pub const MAX_VERSION: u32 = VERSION_MASK;

/// Unpacks a raw entry into `(confirmed, attempted)` versions.
#[inline]
pub fn unpack_entry(raw: u32) -> (u32, u32) {
    let confirmed = raw & VERSION_MASK;
    let in_flight = (raw & IN_FLIGHT_BIT) != 0;
    let attempted = if in_flight {
        confirmed.saturating_add(1)
    } else {
        confirmed
    };
    (confirmed, attempted)
}

/// Packs `(confirmed, in_flight)` into one 32-bit entry.
#[inline]
pub fn pack_entry(confirmed: u32, in_flight: bool) -> u32 {
    debug_assert!(confirmed <= MAX_VERSION);
    if in_flight {
        confirmed | IN_FLIGHT_BIT
    } else {
        confirmed
    }
}

/// Builds the deterministic value of `key_id` at `version` (`>= 1`) for a
/// record seeded with `seed`.
///
/// Layout (`value_size >= MIN_RECORD_VALUE_SIZE`):
/// - `[0..8]`: `version` as little-endian `u64`
/// - `[8..16]`: `mac = xxh64(seed ^ version, &key_id.to_le_bytes())`
/// - `[16..value_size]`: deterministic byte stream seeded from `mac`
///
/// Because `mac` binds `(seed, key_id, version)`, a value from a different key,
/// a bit flip in the version bytes, or a bit flip in the body is detected as
/// [`VerifyOutcome::Wrong`] rather than misclassified as [`VerifyOutcome::Old`].
pub fn versioned_value(seed: u64, key_id: u64, version: u64, value_size: usize) -> Vec<u8> {
    assert!(
        value_size >= MIN_RECORD_VALUE_SIZE,
        "versioned_value requires value_size >= {MIN_RECORD_VALUE_SIZE}"
    );
    let mut buf = vec![0u8; value_size];
    buf[0..8].copy_from_slice(&version.to_le_bytes());
    let mac = xxh64(seed ^ version, &key_id.to_le_bytes());
    buf[8..16].copy_from_slice(&mac.to_le_bytes());
    if value_size > 16 {
        let mut rng = Rng(mac ^ 0xA5A5_5A5A_1234_5678);
        let mut offset = 16;
        while offset + 8 <= value_size {
            buf[offset..offset + 8].copy_from_slice(&rng.next_u64().to_le_bytes());
            offset += 8;
        }
        if offset < value_size {
            let tail = rng.next_u64().to_le_bytes();
            let rem = value_size - offset;
            buf[offset..].copy_from_slice(&tail[..rem]);
        }
    }
    buf
}

/// Classification of a single verified durable key against the client record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Value matches `confirmed` (or `attempted` if an update was in flight at
    /// crash time), or `NOT_FOUND` for a key with `confirmed == 0`.
    Ok,
    /// Key had `confirmed > 0`, but the server answered `NOT_FOUND`.
    Lost,
    /// Server returned a valid value for this key, but from an earlier version
    /// (`1 <= got_ver < confirmed`): a confirmed overwrite was lost.
    Old { got_ver: u64, confirmed: u64 },
    /// Wrong byte length, bad MAC/payload, another key's value, or impossible
    /// version (`0` or `> attempted`).
    Wrong { got_ver: Option<u64> },
}

/// Classifies the server's `GET` reply (`Some(bytes)` for `OK`, `None` for
/// `NOT_FOUND`) against the client record's `(confirmed, attempted)` versions.
pub fn classify_value(
    seed: u64,
    key_id: u64,
    value_size: usize,
    confirmed: u32,
    attempted: u32,
    got: Option<&[u8]>,
) -> VerifyOutcome {
    let confirmed_u64 = u64::from(confirmed);
    let attempted_u64 = u64::from(attempted);
    let Some(bytes) = got else {
        return if confirmed == 0 {
            VerifyOutcome::Ok
        } else {
            VerifyOutcome::Lost
        };
    };
    if bytes.len() != value_size || value_size < MIN_RECORD_VALUE_SIZE {
        return VerifyOutcome::Wrong { got_ver: None };
    }
    let got_ver = u64::from_le_bytes(bytes[0..8].try_into().expect("8-byte version"));
    if got_ver == 0 || got_ver > attempted_u64 {
        return VerifyOutcome::Wrong {
            got_ver: Some(got_ver),
        };
    }
    let expected = versioned_value(seed, key_id, got_ver, value_size);
    if bytes != expected.as_slice() {
        return VerifyOutcome::Wrong {
            got_ver: Some(got_ver),
        };
    }
    if got_ver < confirmed_u64 {
        return VerifyOutcome::Old {
            got_ver,
            confirmed: confirmed_u64,
        };
    }
    VerifyOutcome::Ok
}

/// Thread-safe compact ledger of durable keys `0..keys`.
pub struct RecordTable {
    keys: u64,
    key_size: usize,
    value_size: usize,
    seed: u64,
    total_confirmed: AtomicU64,
    entries: Vec<AtomicU32>,
    locks: Vec<Mutex<()>>,
    /// A writer may have confirmed writes that the file does not hold.
    open: AtomicBool,
}

impl RecordTable {
    /// Creates a fresh empty record for `keys` keys.
    pub fn new(keys: u64, key_size: usize, value_size: usize, seed: u64) -> Result<Self, String> {
        if keys == 0 {
            return Err("record keys must be at least 1".into());
        }
        if value_size < MIN_RECORD_VALUE_SIZE {
            return Err(format!(
                "record requires --value-size >= {MIN_RECORD_VALUE_SIZE}, got {value_size}"
            ));
        }
        let len = usize::try_from(keys).map_err(|_| format!("record keys {keys} exceeds usize"))?;
        let mut entries = Vec::with_capacity(len);
        for _ in 0..len {
            entries.push(AtomicU32::new(0));
        }
        let locks = (0..LOCK_STRIPES).map(|_| Mutex::new(())).collect();
        Ok(Self {
            keys,
            key_size,
            value_size,
            seed,
            total_confirmed: AtomicU64::new(0),
            entries,
            locks,
            open: AtomicBool::new(false),
        })
    }

    /// Marks the file at `path` as having an open writer, durably, before the
    /// writer sends its first request.
    pub fn mark_open(&self, path: &Path) -> Result<(), String> {
        self.open.store(true, Ordering::Release);
        self.save_atomic(path)
    }

    /// Ends the open state; the next save writes a complete record.
    pub fn close(&self) {
        self.open.store(false, Ordering::Release);
    }

    /// Loads a record and refuses a stale one.
    pub fn load_complete(path: &Path) -> Result<Self, String> {
        let rec = Self::load(path)?;
        if rec.open.load(Ordering::Acquire) {
            return Err(format!(
                "record {} is stale: its writer did not finish, so confirmed writes may be \
                 missing from it and nothing can be checked against it",
                path.display()
            ));
        }
        Ok(rec)
    }

    pub fn keys(&self) -> u64 {
        self.keys
    }

    pub fn key_size(&self) -> usize {
        self.key_size
    }

    pub fn value_size(&self) -> usize {
        self.value_size
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn total_confirmed(&self) -> u64 {
        self.total_confirmed.load(Ordering::Relaxed)
    }

    /// Acquires the stripe lock for `key_id`. Every durable operation on
    /// `key_id` holds this lock until its reply arrives so concurrent threads
    /// never race on the same key.
    pub fn lock_key(&self, key_id: u64) -> MutexGuard<'_, ()> {
        let stripe = (key_id as usize) & (LOCK_STRIPES - 1);
        self.locks[stripe]
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Reads `(confirmed, attempted)` for `key_id`.
    pub fn state(&self, key_id: u64) -> (u32, u32) {
        unpack_entry(self.entries[key_id as usize].load(Ordering::Acquire))
    }

    /// Promotes `confirmed` to `attempted` when a resumed run verified via GET
    /// that an interrupted in-flight write actually landed on the server.
    pub fn resolve_in_flight(&self, key_id: u64, landed: bool) {
        let raw = self.entries[key_id as usize].load(Ordering::Acquire);
        let (confirmed, attempted) = unpack_entry(raw);
        let next = if landed { attempted } else { confirmed };
        self.entries[key_id as usize].store(pack_entry(next, false), Ordering::Release);
        if landed && attempted > confirmed {
            self.total_confirmed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Starts a PUT on `key_id` (caller must hold [`Self::lock_key`]).
    /// Sets the `in_flight` bit and returns `(prev_confirmed, next_ver)`.
    pub fn begin_put(&self, key_id: u64) -> Result<(u32, u32), String> {
        let raw = self.entries[key_id as usize].load(Ordering::Acquire);
        let (confirmed, _) = unpack_entry(raw);
        if confirmed >= MAX_VERSION {
            return Err(format!(
                "key {key_id} reached maximum record version {MAX_VERSION}"
            ));
        }
        let next_ver = confirmed + 1;
        self.entries[key_id as usize].store(pack_entry(confirmed, true), Ordering::Release);
        Ok((confirmed, next_ver))
    }

    /// Marks the PUT of `next_ver` as confirmed (`OK` received from server).
    pub fn commit_put(&self, key_id: u64, next_ver: u32) {
        self.entries[key_id as usize].store(pack_entry(next_ver, false), Ordering::Release);
        self.total_confirmed.fetch_add(1, Ordering::Relaxed);
    }

    /// Clears `in_flight` when the server returned a clean error status (e.g.
    /// `ERR_FULL`), proving the write did not take effect.
    pub fn abort_put_rejected(&self, key_id: u64, prev_confirmed: u32) {
        self.entries[key_id as usize].store(pack_entry(prev_confirmed, false), Ordering::Release);
    }

    /// Counts how many keys currently have `confirmed > 0`.
    pub fn confirmed_key_count(&self) -> u64 {
        self.entries
            .iter()
            .filter(|e| (e.load(Ordering::Relaxed) & VERSION_MASK) > 0)
            .count() as u64
    }

    /// Loads a record file from `path`, verifying magic, header CRC, length,
    /// and body CRC.
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path)
            .map_err(|e| format!("cannot open record file {}: {e}", path.display()))?;
        let mut hdr = [0u8; HEADER_LEN];
        file.read_exact(&mut hdr)
            .map_err(|e| format!("cannot read record header {}: {e}", path.display()))?;
        if &hdr[0..8] != MAGIC {
            return Err(format!("invalid record magic in {}", path.display()));
        }
        let stored_hdr_crc = u32::from_le_bytes(hdr[40..44].try_into().expect("4-byte crc"));
        let calc_hdr_crc = header_crc(&hdr);
        if stored_hdr_crc != calc_hdr_crc {
            return Err(format!(
                "record header CRC mismatch in {} (stored {stored_hdr_crc:#x}, got {calc_hdr_crc:#x})",
                path.display()
            ));
        }
        let key_size = u32::from_le_bytes(hdr[8..12].try_into().expect("key_size")) as usize;
        let value_size = u32::from_le_bytes(hdr[12..16].try_into().expect("value_size")) as usize;
        let keys = u64::from_le_bytes(hdr[16..24].try_into().expect("keys"));
        let seed = u64::from_le_bytes(hdr[24..32].try_into().expect("seed"));
        let total_confirmed = u64::from_le_bytes(hdr[32..40].try_into().expect("total_confirmed"));

        if keys == 0 {
            return Err(format!("record file {} has keys=0", path.display()));
        }
        if value_size < MIN_RECORD_VALUE_SIZE {
            return Err(format!(
                "record file {} has value_size={value_size} < {MIN_RECORD_VALUE_SIZE}",
                path.display()
            ));
        }
        let n = usize::try_from(keys).map_err(|_| format!("keys {keys} exceeds usize"))?;
        let body_bytes = n
            .checked_mul(4)
            .ok_or_else(|| format!("record body size overflow for {keys} keys"))?;
        let mut body = vec![0u8; body_bytes];
        file.read_exact(&mut body)
            .map_err(|e| format!("truncated record body in {}: {e}", path.display()))?;
        let mut trailer = [0u8; 4];
        file.read_exact(&mut trailer)
            .map_err(|e| format!("missing record body CRC in {}: {e}", path.display()))?;
        let mut extra = [0u8; 1];
        if file
            .read(&mut extra)
            .map_err(|e| format!("cannot check EOF of {}: {e}", path.display()))?
            != 0
        {
            return Err(format!("unexpected trailing bytes in {}", path.display()));
        }
        let stored_body_crc = u32::from_le_bytes(trailer);
        let calc_body_crc = crc32c(&body);
        if stored_body_crc != calc_body_crc {
            return Err(format!(
                "record body CRC mismatch in {} (stored {stored_body_crc:#x}, got {calc_body_crc:#x})",
                path.display()
            ));
        }

        let mut entries = Vec::with_capacity(n);
        for chunk in body.as_chunks::<4>().0 {
            let v = u32::from_le_bytes(*chunk);
            entries.push(AtomicU32::new(v));
        }
        let locks = (0..LOCK_STRIPES).map(|_| Mutex::new(())).collect();
        Ok(Self {
            keys,
            key_size,
            value_size,
            seed,
            total_confirmed: AtomicU64::new(total_confirmed),
            entries,
            locks,
            open: AtomicBool::new(hdr[OPEN_AT..OPEN_AT + 4] != [0; 4]),
        })
    }

    /// Saves the record atomically to `path` via `<path>.tmp`, `sync_all`, and
    /// `rename`.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let tmp = tmp_path_for(path);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create parent dir {}: {e}", parent.display()))?;
            }
        }
        let write_res = (|| -> io::Result<()> {
            let mut file = File::create(&tmp)?;
            let mut hdr = [0u8; HEADER_LEN];
            hdr[0..8].copy_from_slice(MAGIC);
            hdr[8..12].copy_from_slice(&(self.key_size as u32).to_le_bytes());
            hdr[12..16].copy_from_slice(&(self.value_size as u32).to_le_bytes());
            hdr[16..24].copy_from_slice(&self.keys.to_le_bytes());
            hdr[24..32].copy_from_slice(&self.seed.to_le_bytes());
            hdr[32..40].copy_from_slice(&self.total_confirmed().to_le_bytes());
            let open = u32::from(self.open.load(Ordering::Acquire));
            hdr[OPEN_AT..OPEN_AT + 4].copy_from_slice(&open.to_le_bytes());
            let hdr_crc = header_crc(&hdr);
            hdr[40..44].copy_from_slice(&hdr_crc.to_le_bytes());
            file.write_all(&hdr)?;

            // Stream entries in 256 KiB chunks while computing incremental CRC32C.
            let mut hasher = emberkv_hash::Crc32c::new();
            let mut chunk_buf = Vec::with_capacity(65536 * 4);
            for chunk in self.entries.chunks(65536) {
                chunk_buf.clear();
                for entry in chunk {
                    chunk_buf.extend_from_slice(&entry.load(Ordering::Acquire).to_le_bytes());
                }
                hasher.update(&chunk_buf);
                file.write_all(&chunk_buf)?;
            }
            let body_crc = hasher.finish();
            file.write_all(&body_crc.to_le_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(format!("cannot write record file {}: {e}", tmp.display()));
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("cannot rename {} to {}: {e}", tmp.display(), path.display())
        })?;
        // The rename, and with it the open mark, must survive a power loss too.
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| format!("cannot sync {}: {e}", parent.display()))
    }

    /// Streams uniformly sampled confirmed key IDs (`confirmed > 0`) in
    /// ascending order using Knuth Algorithm S (`O(1)` extra memory).
    ///
    /// If `sample == 0` or `sample >= confirmed_key_count()`, yields every
    /// confirmed key.
    pub fn for_each_sampled_confirmed(
        &self,
        sample: u64,
        seed: u64,
        mut visit: impl FnMut(u64, u32, u32) -> Result<(), String>,
    ) -> Result<u64, String> {
        let total = self.confirmed_key_count();
        if total == 0 {
            return Ok(0);
        }
        let target = if sample == 0 || sample >= total {
            total
        } else {
            sample
        };
        let mut rng = Rng(seed ^ 0xD1B5_4A32_D192_ED03);
        let mut remaining_total = total;
        let mut remaining_need = target;
        let mut visited = 0u64;
        for (idx, entry) in self.entries.iter().enumerate() {
            let (confirmed, attempted) = unpack_entry(entry.load(Ordering::Acquire));
            if confirmed == 0 {
                continue;
            }
            if remaining_need == 0 {
                break;
            }
            let pick = if remaining_need >= remaining_total {
                true
            } else {
                rng.below(remaining_total) < remaining_need
            };
            remaining_total -= 1;
            if pick {
                remaining_need -= 1;
                visited += 1;
                visit(idx as u64, confirmed, attempted)?;
            }
        }
        Ok(visited)
    }
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn open_mark_is_covered_by_header_crc() {
        let path = temp_path("open-crc");
        let rec = RecordTable::new(4, 16, 64, 1).expect("new");
        rec.mark_open(&path).expect("mark open");
        let mut bytes = fs::read(&path).expect("read");
        // Flip the open mark from 1 to 0 as if a bit-flip cleared it on disk.
        bytes[OPEN_AT] ^= 0x01;
        fs::write(&path, &bytes).expect("write");
        let err = RecordTable::load_complete(&path)
            .err()
            .expect("corrupt open mark must fail");
        assert!(err.contains("header CRC"), "{err}");
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn a_record_whose_writer_did_not_finish_is_refused() {
        let path = temp_path("stale");
        let rec = RecordTable::new(4, 16, 64, 1).expect("new");
        rec.mark_open(&path).expect("mark");
        let (_, v) = rec.begin_put(0).expect("begin");
        rec.commit_put(0, v);
        // The writer dies here: nothing else reaches the file.
        let err = RecordTable::load_complete(&path).err().expect("stale");
        assert!(err.contains("stale"), "{err}");
        rec.save_atomic(&path).expect("periodic save");
        assert!(RecordTable::load_complete(&path).is_err(), "still open");
        rec.close();
        rec.save_atomic(&path).expect("final save");
        let loaded = RecordTable::load_complete(&path).expect("complete");
        assert_eq!(loaded.state(0), (1, 1));
    }

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "emberkv-bench-record-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::create_dir_all(&dir);
        dir.join("durable.rec")
    }

    #[test]
    fn versioned_value_is_deterministic_and_binds_key_version_and_seed() {
        let a = versioned_value(7, 42, 3, 64);
        let b = versioned_value(7, 42, 3, 64);
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        assert_ne!(a, versioned_value(7, 42, 4, 64));
        assert_ne!(a, versioned_value(7, 43, 3, 64));
        assert_ne!(a, versioned_value(8, 42, 3, 64));
        // Works at exact minimum size 16 and non-8-byte-aligned sizes.
        assert_eq!(versioned_value(1, 0, 1, 16).len(), 16);
        assert_eq!(versioned_value(1, 0, 1, 19).len(), 19);
    }

    #[test]
    fn classify_value_distinguishes_ok_lost_old_and_wrong() {
        let seed = 0x1234_5678;
        let key_id = 99;
        let val_sz = 128;

        // Unconfirmed key: NOT_FOUND is Ok.
        assert_eq!(
            classify_value(seed, key_id, val_sz, 0, 0, None),
            VerifyOutcome::Ok
        );
        // First write in flight, not confirmed: NOT_FOUND is Ok, v1 is Ok.
        let v1 = versioned_value(seed, key_id, 1, val_sz);
        assert_eq!(
            classify_value(seed, key_id, val_sz, 0, 1, None),
            VerifyOutcome::Ok
        );
        assert_eq!(
            classify_value(seed, key_id, val_sz, 0, 1, Some(&v1)),
            VerifyOutcome::Ok
        );

        // Confirmed v3, attempted v4 (in-flight write during crash).
        let v2 = versioned_value(seed, key_id, 2, val_sz);
        let v3 = versioned_value(seed, key_id, 3, val_sz);
        let v4 = versioned_value(seed, key_id, 4, val_sz);
        let v5 = versioned_value(seed, key_id, 5, val_sz);

        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&v3)),
            VerifyOutcome::Ok
        );
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&v4)),
            VerifyOutcome::Ok
        );
        // Missing confirmed key -> Lost.
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, None),
            VerifyOutcome::Lost
        );
        // Earlier valid version -> Old.
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&v2)),
            VerifyOutcome::Old {
                got_ver: 2,
                confirmed: 3
            }
        );
        // Impossible future version -> Wrong.
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&v5)),
            VerifyOutcome::Wrong { got_ver: Some(5) }
        );
        // Version 0 -> Wrong.
        let v0 = versioned_value(seed, key_id, 0, val_sz);
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&v0)),
            VerifyOutcome::Wrong { got_ver: Some(0) }
        );
        // Value belonging to another key at the same version -> Wrong.
        let other_key = versioned_value(seed, key_id + 1, 3, val_sz);
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&other_key)),
            VerifyOutcome::Wrong { got_ver: Some(3) }
        );
        // Single bit flip in body -> Wrong.
        let mut flipped_body = v3.clone();
        flipped_body[40] ^= 0x01;
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&flipped_body)),
            VerifyOutcome::Wrong { got_ver: Some(3) }
        );
        // Single bit flip in version field turning 3 into 2 -> MAC mismatch -> Wrong (not Old!).
        let mut flipped_ver = v3.clone();
        flipped_ver[0] = 2;
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&flipped_ver)),
            VerifyOutcome::Wrong { got_ver: Some(2) }
        );
        // Wrong length -> Wrong.
        assert_eq!(
            classify_value(seed, key_id, val_sz, 3, 4, Some(&v3[..64])),
            VerifyOutcome::Wrong { got_ver: None }
        );
    }

    #[test]
    fn record_file_roundtrip_and_crc_checks() {
        let path = temp_path("roundtrip");
        let rec = RecordTable::new(1000, 16, 64, 0xCAFE).expect("new");
        {
            let _g = rec.lock_key(0);
            let (_, v) = rec.begin_put(0).expect("begin");
            rec.commit_put(0, v);
        }
        {
            let _g = rec.lock_key(500);
            let (_, v1) = rec.begin_put(500).expect("begin");
            rec.commit_put(500, v1);
            let (_, v2) = rec.begin_put(500).expect("begin");
            rec.commit_put(500, v2);
            let _ = rec.begin_put(500).expect("begin in-flight");
        }
        {
            let _g = rec.lock_key(999);
            let (prev, _) = rec.begin_put(999).expect("begin");
            rec.abort_put_rejected(999, prev);
        }
        rec.save_atomic(&path).expect("save");
        let loaded = RecordTable::load(&path).expect("load");
        assert_eq!(loaded.keys(), 1000);
        assert_eq!(loaded.key_size(), 16);
        assert_eq!(loaded.value_size(), 64);
        assert_eq!(loaded.seed(), 0xCAFE);
        assert_eq!(loaded.total_confirmed(), 3);
        assert_eq!(loaded.confirmed_key_count(), 2);
        assert_eq!(loaded.state(0), (1, 1));
        assert_eq!(loaded.state(500), (2, 3));
        assert_eq!(loaded.state(999), (0, 0));

        // Header corruption rejected.
        let mut bytes = fs::read(&path).expect("read");
        bytes[10] ^= 0xFF;
        fs::write(&path, &bytes).expect("write bad hdr");
        assert!(RecordTable::load(&path)
            .err()
            .expect("hdr crc err")
            .contains("header CRC"));

        // Body corruption rejected.
        rec.save_atomic(&path).expect("resave");
        let mut bytes = fs::read(&path).expect("read");
        bytes[HEADER_LEN + 8] ^= 0x01;
        fs::write(&path, &bytes).expect("write bad body");
        assert!(RecordTable::load(&path)
            .err()
            .expect("body crc err")
            .contains("body CRC"));

        // Truncated file rejected.
        bytes.truncate(HEADER_LEN + 10);
        fs::write(&path, &bytes).expect("write truncated");
        assert!(RecordTable::load(&path).is_err());

        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn record_table_concurrent_updates_preserve_exact_counts() {
        let rec = Arc::new(RecordTable::new(128, 16, 32, 9).expect("new"));
        thread::scope(|s| {
            for t in 0..8u64 {
                let rec = Arc::clone(&rec);
                s.spawn(move || {
                    for i in 0..200u64 {
                        let k = (t * 7 + i) % 128;
                        let _g = rec.lock_key(k);
                        let (prev, next) = rec.begin_put(k).expect("begin");
                        assert_eq!(next, prev + 1);
                        rec.commit_put(k, next);
                    }
                });
            }
        });
        assert_eq!(rec.total_confirmed(), 8 * 200);
        let sum_versions: u64 = (0..128).map(|k| u64::from(rec.state(k).0)).sum();
        assert_eq!(sum_versions, 8 * 200);
    }

    #[test]
    fn knuth_sample_selects_exact_distinct_count_in_ascending_order() {
        let rec = RecordTable::new(500, 16, 32, 1).expect("new");
        for k in (0..500u64).step_by(2) {
            let _g = rec.lock_key(k);
            let (_, v) = rec.begin_put(k).expect("begin");
            rec.commit_put(k, v);
        }
        assert_eq!(rec.confirmed_key_count(), 250);

        let mut picked = Vec::new();
        let n = rec
            .for_each_sampled_confirmed(50, 123, |k, c, a| {
                assert_eq!((c, a), (1, 1));
                assert_eq!(k % 2, 0);
                picked.push(k);
                Ok(())
            })
            .expect("sample");
        assert_eq!(n, 50);
        assert_eq!(picked.len(), 50);
        assert!(picked.windows(2).all(|w| w[0] < w[1]));

        // sample = 0 selects all confirmed keys.
        let mut all = Vec::new();
        let n_all = rec
            .for_each_sampled_confirmed(0, 123, |k, _, _| {
                all.push(k);
                Ok(())
            })
            .expect("all");
        assert_eq!(n_all, 250);
        assert_eq!(all.len(), 250);
    }
}

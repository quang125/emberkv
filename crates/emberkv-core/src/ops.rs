//! Request handling (`docs/architecture.md` section 9), the table of waiting
//! operations (section 9.5), the key lock table (section 6.3) and the
//! "recently evicted" filter (section 8.5).
//!
//! Every request goes through the same checks, in this order: length limits,
//! group, shard, the key lock, and only then the operation. A PUT or DELETE of
//! the cache group never waits for I/O: it is answered within the `handle` call
//! that runs it. A GET that has to read the SSD holds its key lock from its
//! first `Read` until its reply. A durable PUT or DELETE holds its key lock from
//! the append of its record until its reply, which comes after the `SyncDone`
//! that covers the record and after every `Read` that looks for the key's old
//! record. Requests on the same lock wait behind it.

use core::ops::ControlFlow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoError, Op, Phase, Response};
use crate::commit::D0Record;
use crate::consts::{GHOST_SLOTS, KEY_MAX, KEY_MIN, REC_ALIGN, SEG_SIZE, VAL_MAX};
use crate::index::{IndexFull, Probe, SlotLoc};
use crate::io::IoPurpose;
use crate::ram::{Area, OwnedRec, HOT_ENTRY_FREQ, HOT_ENTRY_NEW_FREQ};
use crate::record::{encoded_len, RecordRef, RecordSpec};
use crate::segtab::{cold_range, decode_cold, SegState, SegTab};
use crate::shard::Shard;
use crate::types::{span_of, Addr, Class, KeyHash, Lsn, SegId, Slot, Stream, Time};

// ---------------------------------------------------------------------------
// Key locks (`docs/architecture.md` section 6.3)
// ---------------------------------------------------------------------------

/// Id of an entry of the pending-operation table: a 32-bit slab index plus a
/// 32-bit generation, so a stale id never names a reused entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OpId {
    pub index: u32,
    pub gen: u32,
}

/// Position of the primary bucket in a packed lock key.
const LOCK_BUCKET_SHIFT: u32 = u32::BITS;
/// Position of the tag in a packed lock key; the group code sits below it.
const LOCK_TAG_SHIFT: u32 = u8::BITS;

/// The lock key of a key: (primary bucket, tag, group) packed into a `u64`.
pub fn lock_key(bucket: u32, tag: u16, class: Class) -> u64 {
    (u64::from(bucket) << LOCK_BUCKET_SHIFT)
        | (u64::from(tag) << LOCK_TAG_SHIFT)
        | u64::from(class.code())
}

/// The key lock table: for each held lock, the operations queued behind it,
/// in arrival order. A lock is held while its key is in the map.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyLocks {
    pub queues: BTreeMap<u64, VecDeque<OpId>>,
}

impl KeyLocks {
    /// An empty table.
    pub fn new() -> KeyLocks {
        KeyLocks::default()
    }

    /// True while some operation holds the lock `key`.
    pub fn is_held(&self, key: u64) -> bool {
        self.queues.contains_key(&key)
    }

    /// Takes the free lock `key`; nothing is queued behind it yet.
    pub(crate) fn hold(&mut self, key: u64) {
        self.queues.entry(key).or_default();
    }

    /// Queues `op` behind the held lock `key`.
    fn enqueue(&mut self, key: u64, op: OpId) {
        self.queues.entry(key).or_default().push_back(op);
    }

    /// Frees the lock `key` and returns the operations queued behind it.
    fn release(&mut self, key: u64) -> VecDeque<OpId> {
        self.queues.remove(&key).unwrap_or_default()
    }

    /// Puts back what `release` returned, behind the operation that holds the
    /// lock `key` now.
    fn requeue(&mut self, key: u64, ops: VecDeque<OpId>) {
        self.queues.entry(key).or_default().extend(ops);
    }
}

// ---------------------------------------------------------------------------
// Waiting operations (`docs/architecture.md` section 9.5)
// ---------------------------------------------------------------------------

/// A request that reached the shard. `conn` is `None` once the connection has
/// closed: the operation runs on, without a reply.
#[derive(Debug, Clone)]
pub struct Request {
    pub conn: Option<u64>,
    pub req_id: u32,
    pub op: Op,
    /// When the request reached the shard, with store time in `wall_s`.
    pub arrived: Time,
}

/// The check of a durable write that looks for the key's old record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verify {
    /// `waiting` reads are still out; `found` is the candidate that matched the
    /// key. `damaged` are the ones that cannot be read, each a candidate of the
    /// key lock: what they are is not known before the last read is back.
    Pending {
        waiting: u32,
        found: Option<Addr>,
        damaged: Vec<Addr>,
    },
    /// The key's old record, if it has one.
    Done { old: Option<Addr> },
}

/// A durable PUT or DELETE whose record is in the D0 log.
#[derive(Debug, Clone)]
pub struct WriteDur {
    pub conn: Option<u64>,
    pub req_id: u32,
    pub probe: Probe,
    pub key: Vec<u8>,
    pub is_delete: bool,
    pub lsn: Lsn,
    pub new_addr: Addr,
    /// `span` of the record at `new_addr`, for its slot.
    pub span: u8,
    pub verify: Verify,
    /// The commit that covers `lsn` is over.
    pub committed: bool,
    pub arrived: Time,
}

/// An operation that waits.
#[derive(Debug, Clone)]
pub enum Pending {
    /// Queued behind a key lock.
    Queued(Request),
    /// A GET that reads cold candidates (from stage 4).
    GetCold {
        conn: Option<u64>,
        req_id: u32,
        probe: Probe,
        key: Vec<u8>,
        /// The candidate being read.
        cur: Addr,
        /// `cur` is being read for the second time.
        reread: bool,
        /// Some candidate was still damaged after its second read.
        bad_seen: bool,
        arrived: Time,
    },
    WriteDur(WriteDur),
    /// A D0 record applied during recovery that waits for its verification.
    /// `is_delete` also stands for a record that had expired.
    Replay {
        probe: Probe,
        key: Vec<u8>,
        is_delete: bool,
        lsn: Lsn,
        new_addr: Addr,
        /// `span` of the record at `new_addr`, for its slot.
        span: u8,
        verify: Verify,
    },
}

/// One entry of the slab. `gen` grows each time the entry is released.
#[derive(Debug, Clone, Default)]
struct OpEntry {
    gen: u32,
    op: Option<Pending>,
}

/// Slab of the waiting operations.
#[derive(Debug, Clone, Default)]
pub struct OpTable {
    entries: Vec<OpEntry>,
    /// Indexes of `entries` that hold nothing.
    free: Vec<u32>,
}

impl OpTable {
    /// An empty table.
    pub fn new() -> OpTable {
        OpTable::default()
    }

    /// Adds `op` and returns its id.
    pub fn insert(&mut self, op: Pending) -> OpId {
        let index = self.free.pop().unwrap_or_else(|| {
            // As many entries as operations waiting at once, far below 2^32.
            let index = self.entries.len() as u32;
            self.entries.push(OpEntry::default());
            index
        });
        let entry = &mut self.entries[index as usize];
        entry.op = Some(op);
        OpId {
            index,
            gen: entry.gen,
        }
    }

    /// The operation `id`; `None` when `id` is not waiting.
    pub fn get(&self, id: OpId) -> Option<&Pending> {
        let entry = self.entries.get(usize::try_from(id.index).ok()?)?;
        entry.op.as_ref().filter(|_| entry.gen == id.gen)
    }

    /// Mutable `get`.
    pub fn get_mut(&mut self, id: OpId) -> Option<&mut Pending> {
        let entry = self.entries.get_mut(usize::try_from(id.index).ok()?)?;
        entry.op.as_mut().filter(|_| entry.gen == id.gen)
    }

    /// Takes the operation `id` out; `None` when `id` is not waiting.
    pub fn remove(&mut self, id: OpId) -> Option<Pending> {
        self.get(id)?;
        let entry = self.entries.get_mut(usize::try_from(id.index).ok()?)?;
        entry.gen = entry.gen.wrapping_add(1);
        self.free.push(id.index);
        entry.op.take()
    }

    /// Operations waiting.
    pub fn len(&self) -> usize {
        self.entries.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The waiting operations, in table order.
    pub fn iter(&self) -> impl Iterator<Item = &Pending> {
        self.entries.iter().filter_map(|e| e.op.as_ref())
    }

    /// Mutable `iter`.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Pending> {
        self.entries.iter_mut().filter_map(|e| e.op.as_mut())
    }
}

// ---------------------------------------------------------------------------
// "Recently evicted" filter (`docs/architecture.md` section 8.5)
// ---------------------------------------------------------------------------

/// Value stored for "empty".
const GHOST_EMPTY: u32 = 0;
/// Stored instead of a computed value of 0, which would read as empty.
const GHOST_ZERO_STAND_IN: u32 = 1;
/// Position of the tag in a stored value; `hs` fills the bits below it.
const GHOST_TAG_SHIFT: u32 = u16::BITS;

/// `GHOST_SLOTS` values: slot `hm % GHOST_SLOTS` holds `(tag << 16) | hs` of
/// the last key recorded there. It only affects performance, never correctness.
#[derive(Clone, PartialEq, Eq)]
pub struct Ghost {
    slots: Vec<u32>,
    /// False until at least one key has been inserted; lets `contains` return
    /// `false` in O(1) without reading the 4 MiB table while empty.
    non_empty: bool,
}

impl std::fmt::Debug for Ghost {
    /// The slots in use, not the whole array.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let used = if self.non_empty {
            self.slots.iter().filter(|&&v| v != GHOST_EMPTY).count()
        } else {
            0
        };
        f.debug_struct("Ghost").field("used", &used).finish()
    }
}

impl Default for Ghost {
    fn default() -> Ghost {
        Ghost::new()
    }
}

impl Ghost {
    /// An empty filter.
    pub fn new() -> Ghost {
        Ghost {
            slots: vec![GHOST_EMPTY; GHOST_SLOTS as usize],
            non_empty: false,
        }
    }

    /// Record that the key with hash `h` was evicted. Written by eviction (`ram`).
    pub fn insert(&mut self, h: KeyHash) {
        let pos = Ghost::pos(h);
        if let Some(slot) = self.slots.get_mut(pos) {
            *slot = Ghost::value(h);
            self.non_empty = true;
        }
    }

    /// True when the slot of `h` holds the value of `h`.
    #[inline]
    pub fn contains(&self, h: KeyHash) -> bool {
        if !self.non_empty {
            return false;
        }
        self.slots.get(Ghost::pos(h)) == Some(&Ghost::value(h))
    }

    /// Non-binding prefetch hint for the slot of `h` when the filter is non-empty.
    #[inline]
    pub(crate) fn prefetch(&self, h: KeyHash) {
        if !self.non_empty {
            return;
        }
        if let Some(slot) = self.slots.get(Ghost::pos(h)) {
            emberkv_buf::prefetch_read(slot);
        }
    }

    fn pos(h: KeyHash) -> usize {
        // The remainder is below GHOST_SLOTS, which is a u32.
        (h.hm() % GHOST_SLOTS) as usize
    }

    fn value(h: KeyHash) -> u32 {
        let v = (u32::from(h.tag()) << GHOST_TAG_SHIFT) | u32::from(h.hs());
        if v == GHOST_EMPTY {
            GHOST_ZERO_STAND_IN
        } else {
            v
        }
    }
}

// ---------------------------------------------------------------------------
// Expiry (`docs/architecture.md` section 9, opening paragraph)
// ---------------------------------------------------------------------------

/// `expire_at` of a PUT that reached the shard at store time `wall`:
/// `wall + ttl_s` (saturating) when `ttl_s > 0`, otherwise 0 (never).
pub fn expire_at(wall: u32, ttl_s: u32) -> u32 {
    if ttl_s > 0 {
        wall.saturating_add(ttl_s)
    } else {
        0
    }
}

/// True when a record with `expire_at` has expired at store time `wall`.
pub fn is_expired(expire_at: u32, wall: u32) -> bool {
    expire_at != 0 && expire_at <= wall
}

// ---------------------------------------------------------------------------
// Request handling
// ---------------------------------------------------------------------------

/// A key that passed `check_request`: its hash and group.
#[derive(Debug, Clone, Copy)]
struct Checked {
    h: KeyHash,
    class: Class,
}

/// A durable write whose record has just been appended to D0.
struct Started {
    probe: Probe,
    is_delete: bool,
    lsn: Lsn,
    addr: Addr,
    span: u8,
    /// What is known of the key's old record, and the cold candidates to read.
    verify: Verify,
    reads: Vec<(Addr, u8)>,
}

/// What the candidates of a key say about its old record before any `Read`.
enum OldRecord {
    /// Its record is in RAM. The key has one slot (INV-8), so no other
    /// candidate is this key.
    InRam(Addr),
    /// No candidate in RAM is the key. The cold ones, with the span of their
    /// slot, and the damaged ones may be, both in traversal order.
    Unknown {
        cold: Vec<(Addr, u8)>,
        damaged: Vec<Addr>,
    },
}

/// What a candidate slot holds, judged by comparing keys on the record
/// (`docs/architecture.md` section 6.2: key bytes and group bit).
enum Candidate<'a> {
    /// The validated record of the key being looked up.
    Same(RecordRef<'a>),
    /// The record of another key with the same tag, or a slot that is skipped
    /// because its record cannot be read.
    Other,
    /// The record is not in RAM (a shard with a file only, from stage 4).
    Cold,
    /// A durable record in the image of an SSD segment that does not decode. As
    /// a candidate that is still damaged after its re-read, and with no `Read`
    /// to issue (`docs/architecture.md` section 18, the image built from the SSD).
    Damaged,
}

/// Result of matching a cache slot's key for PUT overwrite or DELETE.
enum CacheMatch {
    /// Same cache key in RAM, carrying its encoded `total_len`.
    Same(u32),
    /// Cold cache slot on SSD (dropped on overwrite/delete per D-13).
    Cold,
    /// Another key or unreadable record.
    Other,
}

/// What a `Read` of a cold candidate brought.
enum ColdRead<'a> {
    /// `ReadDone` carried an error.
    Failed,
    /// The buffer is not the length asked for, or holds no valid record there.
    Invalid,
    /// A valid record of the key looked up.
    Match(RecordRef<'a>),
    /// A valid record of another key.
    Other,
}

impl Shard {
    /// Stage-1 batch prefetch helper: hashes a ready keyed request and
    /// prefetches its primary index bucket (and ghost slot for cache PUT).
    /// Returns the computed `(KeyHash, Class)` when the request passes static
    /// checks, so Stage 2 and execution reuse it without re-hashing.
    pub(crate) fn prefetch_op_stage1(&self, op: &Op) -> Option<(KeyHash, Class, bool)> {
        let (class, key, value, is_get, is_cache_put) = match op {
            Op::Stats => return None,
            Op::Get { class, key } => (*class, key.as_slice(), &[][..], true, false),
            Op::Delete { class, key } => (*class, key.as_slice(), &[][..], false, false),
            Op::Put {
                class, key, value, ..
            } => (
                *class,
                key.as_slice(),
                value.as_slice(),
                false,
                *class == Class::Cache,
            ),
        };
        let checked = self.check_request(class, key, value).ok()?;
        self.index.prefetch_primary(checked.h.hm());
        if is_cache_put {
            self.ghost.prefetch(checked.h);
        }
        Some((checked.h, class, is_get))
    }

    /// Stage-2 batch prefetch helper: inspects the primary bucket for `(h, class)`
    /// and prefetches its first overflow bucket and candidate RAM records.
    pub(crate) fn prefetch_op_stage2(&self, h: KeyHash, class: Class, is_get: bool) {
        let probe = probe_of(h, class);
        self.index.prefetch_candidates(probe, |slot| {
            self.segs.prefetch_record(slot.addr(), is_get);
        });
    }

    /// Runs one request that reached a `Ready` shard: answers it, or queues it
    /// behind the lock of its key, or (a durable write) starts it and leaves it
    /// waiting for its commit. `now` carries store time in `wall_s`. Reuses
    /// `prehashed` when already computed by `handle_batch` for the exact same
    /// `(class, key)`.
    pub(crate) fn submit_request_with_hash(
        &mut self,
        conn: u64,
        req_id: u32,
        op: Op,
        prehashed: Option<(KeyHash, Class)>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let req = Request {
            conn: Some(conn),
            req_id,
            op,
            arrived: now,
        };
        if matches!(req.op, Op::Stats) {
            self.refresh_gauges();
            let resp = Response::Stats(self.stats.render());
            return reply(req.conn, req_id, resp, out);
        }
        let checked = match prehashed {
            Some((h, class)) => Checked { h, class },
            None => match self.check_op(&req.op) {
                Ok(checked) => checked,
                Err(resp) => return reply(req.conn, req_id, resp, out),
            },
        };
        if self.wait.is_empty() && self.locks.queues.is_empty() {
            return self.start(checked, req, now, out);
        }
        let lock = self.lock_of(checked);
        let is_write = is_durable_write(&req.op);
        if !self.wait.is_empty() && self.wait.has(lock) {
            if is_write && self.wait.is_full() {
                self.stats.full_ssd += 1;
                return reply(req.conn, req_id, Response::ErrFull, out);
            }
            let id = self.ops.insert(Pending::Queued(req));
            self.wait.queue(lock, id, is_write);
        } else if !self.locks.queues.is_empty() && self.locks.is_held(lock) {
            let id = self.ops.insert(Pending::Queued(req));
            self.locks.enqueue(lock, id);
        } else {
            self.start(checked, req, now, out);
        }
    }

    /// Runs a checked, keyed request from the start. The lock of its key is free.
    fn start(&mut self, checked: Checked, req: Request, now: Time, out: &mut Vec<Action>) {
        // The deadline counts from the arrival, also for a request that has
        // been queued (section 6.3).
        let arrived_wall = req.arrived.wall_s;
        let h = checked.h;
        if matches!(req.op, Op::Get { .. }) {
            return self.get(h, req, now, out);
        }
        let is_delete = matches!(req.op, Op::Delete { .. });
        if checked.class == Class::Durable && self.must_wait_for_space(is_delete) {
            let lock = self.lock_of(checked);
            return self.wait_for_space(lock, req);
        }
        let resp = match (req.op, checked.class) {
            (Op::Stats | Op::Get { .. }, _) => return, // Answered on arrival, or above.
            (
                Op::Put {
                    key, value, ttl_s, ..
                },
                Class::Cache,
            ) => self.put_cache(h, &key, &value, expire_at(arrived_wall, ttl_s), now, out),
            (Op::Delete { key, .. }, Class::Cache) => self.delete_cache(h, &key),
            (
                Op::Put {
                    key, value, ttl_s, ..
                },
                Class::Durable,
            ) => {
                let rec = D0Record {
                    expire_at: expire_at(arrived_wall, ttl_s),
                    tombstone: false,
                    key: &key,
                    value: &value,
                };
                match self.start_durable(checked, &rec, now, out) {
                    Some(started) => {
                        let (conn, req_id, arrived) = (req.conn, req.req_id, req.arrived);
                        return self.wait_durable(started, conn, req_id, key, arrived, out);
                    }
                    None => Response::ErrFull,
                }
            }
            (Op::Delete { key, .. }, Class::Durable) => {
                let rec = D0Record {
                    expire_at: 0,
                    tombstone: true,
                    key: &key,
                    value: &[],
                };
                match self.start_durable(checked, &rec, now, out) {
                    Some(started) => {
                        let (conn, req_id, arrived) = (req.conn, req.req_id, req.arrived);
                        return self.wait_durable(started, conn, req_id, key, arrived, out);
                    }
                    None => Response::ErrFull,
                }
            }
        };
        reply(req.conn, req.req_id, resp, out);
    }

    /// Runs `op` although its key lock is held. The tests of the cache group
    /// hold locks by hand, with no operation that would release them.
    #[cfg(test)]
    pub(crate) fn run_past_lock(
        &mut self,
        conn: u64,
        req_id: u32,
        op: Op,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let now = self.store_time(now);
        let req = Request {
            conn: Some(conn),
            req_id,
            op,
            arrived: now,
        };
        match self.check_op(&req.op) {
            Ok(checked) => self.start(checked, req, now, out),
            Err(resp) => reply(req.conn, req_id, resp, out),
        }
    }

    /// `check_request` for the key and value of `op`, which is not `Stats`.
    fn check_op(&self, op: &Op) -> Result<Checked, Response> {
        match op {
            Op::Stats => Err(Response::ErrBadRequest), // Not reached: it has no key.
            Op::Get { class, key } | Op::Delete { class, key } => {
                self.check_request(*class, key, &[])
            }
            Op::Put {
                class, key, value, ..
            } => self.check_request(*class, key, value),
        }
    }

    /// The checks every keyed request passes, in order: length limits, group,
    /// shard. Returns the hashed key, or the error reply.
    fn check_request(&self, class: Class, key: &[u8], value: &[u8]) -> Result<Checked, Response> {
        if key.len() < KEY_MIN {
            return Err(Response::ErrBadRequest);
        }
        if key.len() > KEY_MAX || value.len() > VAL_MAX {
            return Err(Response::ErrTooLarge);
        }
        // A RAM-only store has no durable group.
        if class == Class::Durable && self.cfg.ram_only {
            return Err(Response::ErrBadRequest);
        }
        let h = key_hash_of(self.cfg.hash_seed, class, key);
        if self.cfg.nshards > 1 && h.shard(self.cfg.nshards) != self.cfg.shard_id {
            return Err(Response::ErrWrongShard);
        }
        Ok(Checked { h, class })
    }

    /// The lock key of a checked key.
    fn lock_of(&self, key: Checked) -> u64 {
        lock_key(key.h.bucket(self.cfg.nbuckets), key.h.tag(), key.class)
    }

    /// Compares the key on the record of `slot` with `key` (bytes and group).
    fn candidate(&self, slot: Slot, class: Class, key: &[u8]) -> Candidate<'_> {
        match self.segs.read(slot.addr()) {
            None if !self.cfg.ram_only && !slot.addr().seg().is_ram_only() => Candidate::Cold,
            // No index slot points at a delete record (`finish_durable`,
            // `install_replayed`, `put_cache`), and no SSD segment holds a hot
            // copy (`D0Log::append`, `admit_cache`, `reinsert`).
            Some(Ok(rec))
                if rec.tombstone || (rec.home.is_some() && !slot.addr().seg().is_ram_only()) =>
            {
                if class != Class::Durable || slot.addr().seg().is_ram_only() {
                    Candidate::Other
                } else if self.is_ahead_of_replay(slot.addr()) {
                    Candidate::Cold
                } else {
                    Candidate::Damaged
                }
            }
            Some(Ok(rec)) if rec.class == class && rec.key == key => Candidate::Same(rec),
            // Only an image read from the SSD can be damaged: the image of a
            // RAM-only segment is written by this shard.
            Some(Err(_)) if class == Class::Durable && !slot.addr().seg().is_ram_only() => {
                if self.is_ahead_of_replay(slot.addr()) {
                    Candidate::Cold
                } else {
                    Candidate::Damaged
                }
            }
            // A record that does not decode is not the key's record. In a
            // RAM-only shard every record is in RAM, so a slot with no RAM
            // image is a fault of the store, like one that does not decode:
            // both are skipped and left in place, and `check_invariants`
            // reports them (INV-7, T-2.6). Stage 2 spec, T-2.4 contract.
            Some(_) | None => Candidate::Other,
        }
    }

    /// A slot of a checkpoint may point at a record the replay has not come to
    /// yet, in the segment it is walking. The walk has not looked at those bytes,
    /// so damage there may be one bad read: the record is read by itself, like a
    /// record of the segments that follow.
    fn is_ahead_of_replay(&self, addr: Addr) -> bool {
        self.phase == Phase::Booting
            && self
                .segs
                .meta(addr.seg())
                .is_some_and(|m| addr.offset() >= m.fill)
    }

    /// Key/class match for cache overwrite or delete on RAM-only segments
    /// without computing CRC32C over the discarded value (`docs/architecture.md`
    /// section 9.2). SSD-backed images still run full `candidate`.
    fn cache_overwrite_match(&self, slot: Slot, key: &[u8]) -> CacheMatch {
        if slot.addr().seg().is_ram_only() {
            return match self.segs.read_unchecked_crc(slot.addr()) {
                Some(Ok(rec))
                    if !rec.tombstone
                        && rec.home.is_none()
                        && rec.class == Class::Cache
                        && rec.key == key =>
                {
                    CacheMatch::Same(rec.total_len)
                }
                _ => CacheMatch::Other,
            };
        }
        match self.candidate(slot, Class::Cache, key) {
            Candidate::Same(rec) => CacheMatch::Same(rec.total_len),
            Candidate::Cold => CacheMatch::Cold,
            Candidate::Other | Candidate::Damaged => CacheMatch::Other,
        }
    }

    /// GET (`docs/architecture.md` section 9.1, steps 1 to 4). Answers at once,
    /// or leaves a `GetCold` that holds the key lock while its `Read` is out.
    fn get(&mut self, h: KeyHash, req: Request, now: Time, out: &mut Vec<Action>) {
        let Request {
            conn,
            req_id,
            op,
            arrived,
        } = req;
        let Op::Get { class, key } = op else {
            return; // Not reached: `start` routes only GETs here.
        };
        let durable = class == Class::Durable;
        if durable {
            self.stats.get_durable += 1;
        } else {
            self.stats.get_cache += 1;
        }
        let probe = probe_of(h, class);
        let mut damaged_count = 0u64;
        let mut first_cold = None;
        enum Hit {
            Expired {
                addr: Addr,
                total_len: u32,
                home: Option<Addr>,
            },
            Value {
                loc: SlotLoc,
                value: Vec<u8>,
            },
        }
        let hit = self.index.for_each_candidate(probe, |loc, slot| {
            match self.candidate(slot, class, &key) {
                Candidate::Same(rec) => {
                    let addr = slot.addr();
                    if is_expired(rec.expire_at, now.wall_s) {
                        return ControlFlow::Break(Hit::Expired {
                            addr,
                            total_len: rec.total_len,
                            home: rec.home,
                        });
                    }
                    return ControlFlow::Break(Hit::Value {
                        loc,
                        value: rec.value.to_vec(),
                    });
                }
                Candidate::Damaged => {
                    damaged_count += 1;
                }
                Candidate::Cold => {
                    first_cold.get_or_insert(slot);
                }
                Candidate::Other => {}
            }
            ControlFlow::Continue(())
        });
        let bad_seen = damaged_count > 0;
        if bad_seen {
            self.stats.err_corrupt += damaged_count;
        }
        if let ControlFlow::Break(hit) = hit {
            match hit {
                Hit::Expired {
                    addr,
                    total_len,
                    home,
                } => {
                    self.unlink_record_len(probe, addr, total_len, home);
                    return self.answer_miss(conn, req_id, class, out);
                }
                Hit::Value { loc, value } => {
                    self.index.bump_freq_at(loc);
                    if durable {
                        self.stats.hit_ram_durable += 1;
                    } else {
                        self.stats.hit_ram_cache += 1;
                    }
                    return reply(conn, req_id, Response::Value(value), out);
                }
            }
        }
        let Some(first) = first_cold else {
            if bad_seen {
                return reply(conn, req_id, Response::ErrCorrupt, out);
            }
            return self.answer_miss(conn, req_id, class, out);
        };
        let lock = lock_key(h.bucket(self.cfg.nbuckets), h.tag(), class);
        self.locks.hold(lock);
        let op = self.ops.insert(Pending::GetCold {
            conn,
            req_id,
            probe,
            key,
            cur: first.addr(),
            reread: false,
            bad_seen,
            arrived,
        });
        self.holders.insert(lock, op);
        self.issue_get_read(op, first, out);
    }

    /// Counts a GET of `class` answered `NOT_FOUND`.
    fn count_miss(&mut self, class: Class) {
        if class == Class::Durable {
            self.stats.miss_durable += 1;
        } else {
            self.stats.miss_cache += 1;
        }
    }

    /// Counts a miss of `class` and answers `NOT_FOUND`.
    fn answer_miss(&mut self, conn: Option<u64>, req_id: u32, class: Class, out: &mut Vec<Action>) {
        self.count_miss(class);
        reply(conn, req_id, Response::NotFound, out);
    }

    /// True when the record of `slot` is on the SSD and not in RAM.
    fn is_cold(&self, slot: Slot) -> bool {
        !self.cfg.ram_only
            && self
                .segs
                .meta(slot.addr().seg())
                .is_none_or(|m| m.image.is_none())
    }

    /// Issues the `Read` of the record `slot` points at, for the GET `op`.
    fn issue_get_read(&mut self, op: OpId, slot: Slot, out: &mut Vec<Action>) {
        let (offset, len) = cold_range(slot.addr(), slot.span());
        let io = self.io.alloc(IoPurpose::GetRead { op });
        self.stats.ssd_reads_get += 1;
        out.push(Action::Read { io, offset, len });
    }

    /// What the `Read` of the candidate at `addr`, whose slot has `span`, says
    /// about `key` of `class`.
    fn judge_read<'a>(
        &self,
        result: &'a Result<AlignedBuf, IoError>,
        addr: Addr,
        span: u8,
        class: Class,
        key: &[u8],
    ) -> ColdRead<'a> {
        let Ok(buf) = result else {
            return ColdRead::Failed;
        };
        if buf.len() != cold_range(addr, span).1 as usize {
            return ColdRead::Invalid;
        }
        match decode_cold(buf.as_slice(), addr, self.segs.record_crc()) {
            Err(_) => ColdRead::Invalid,
            // No slot points at a delete record, and SSD segments hold no hot copies.
            Ok(rec) if rec.tombstone || rec.home.is_some() => ColdRead::Invalid,
            Ok(rec) if rec.class == class && rec.key == key => ColdRead::Match(rec),
            Ok(_) => ColdRead::Other,
        }
    }

    /// A `Read` of the GET `op` completed (`docs/architecture.md` section 9.1,
    /// steps 5 to 9, and section 18).
    pub(crate) fn get_read_done(
        &mut self,
        op: OpId,
        result: Result<AlignedBuf, IoError>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let Some(Pending::GetCold {
            probe,
            key,
            cur,
            reread,
            ..
        }) = self.ops.get(op)
        else {
            return;
        };
        let (probe, cur, reread) = (*probe, *cur, *reread);
        let durable = probe.class == Class::Durable;
        self.expect_slot(probe, cur, "a GET read came back");
        // The lock keeps the slot of `cur` in place (INV-24).
        let Some(slot) = self.index.find_slot(probe, cur) else {
            return self.next_cold(op, false, now, out);
        };
        let read = self.judge_read(&result, cur, slot.span(), probe.class, key);
        match read {
            ColdRead::Failed | ColdRead::Invalid if !reread => {
                if let Some(Pending::GetCold { reread, .. }) = self.ops.get_mut(op) {
                    *reread = true;
                }
                self.stats.read_retries += 1;
                self.issue_get_read(op, slot, out);
            }
            ColdRead::Failed | ColdRead::Invalid => {
                if matches!(read, ColdRead::Failed) {
                    self.stats.err_read += 1;
                } else {
                    self.stats.err_corrupt += 1;
                }
                // Losing a cache record is allowed: its slot goes, and the GET
                // goes on as if there were none. A durable one keeps its slot.
                if durable {
                    if let Some(Pending::GetCold { bad_seen, .. }) = self.ops.get_mut(op) {
                        *bad_seen = true;
                    }
                }
                self.next_cold(op, !durable, now, out);
            }
            ColdRead::Match(rec) => {
                let resp = if is_expired(rec.expire_at, now.wall_s) {
                    self.unlink(probe, cur);
                    self.count_miss(probe.class);
                    Response::NotFound
                } else {
                    self.index.bump_freq(probe, cur);
                    if slot.freq().saturating_add(1) >= HOT_ENTRY_FREQ {
                        // A durable record gets a hot copy; a cache record moves.
                        let home = durable.then_some(cur);
                        let owned = OwnedRec::copy(&rec, home, std::mem::take(&mut self.copy_buf));
                        self.copy_to_hot(probe, cur, &owned, HOT_ENTRY_NEW_FREQ, now);
                        self.copy_buf = owned.data;
                    }
                    if durable {
                        self.stats.hit_ssd_durable += 1;
                    } else {
                        self.stats.hit_ssd_cache += 1;
                    }
                    Response::Value(rec.value.to_vec())
                };
                self.finish_get(op, resp, now, out);
            }
            ColdRead::Other => self.next_cold(op, false, now, out),
        }
    }

    /// Step 7 of section 9.1 for the GET `op`: reads the first cold candidate
    /// that follows the slot at `cur` in the traversal order, or ends the GET
    /// when there is none. With `drop_cur` the slot at `cur` is removed, after
    /// the search, which needs it.
    fn next_cold(&mut self, op: OpId, drop_cur: bool, now: Time, out: &mut Vec<Action>) {
        let Some(Pending::GetCold {
            probe,
            cur,
            bad_seen,
            ..
        }) = self.ops.get(op)
        else {
            return;
        };
        let (probe, cur, bad_seen) = (*probe, *cur, *bad_seen);
        let mut after_cur = false;
        let mut next = None;
        for slot in self.index.candidates(probe).iter() {
            if after_cur && self.is_cold(slot) {
                next = Some(slot);
                break;
            }
            after_cur |= slot.addr() == cur;
        }
        if drop_cur {
            self.unlink(probe, cur);
        }
        match next {
            Some(slot) => {
                if let Some(Pending::GetCold { cur, reread, .. }) = self.ops.get_mut(op) {
                    *cur = slot.addr();
                    *reread = false;
                }
                self.issue_get_read(op, slot, out);
            }
            None if bad_seen => self.finish_get(op, Response::ErrCorrupt, now, out),
            None => {
                self.count_miss(probe.class);
                self.finish_get(op, Response::NotFound, now, out);
            }
        }
    }

    /// Ends the GET `op` with `resp`: removes it, replies (unless its
    /// connection is gone), then releases its key lock, which runs the requests
    /// queued behind it.
    fn finish_get(&mut self, op: OpId, resp: Response, now: Time, out: &mut Vec<Action>) {
        let Some(Pending::GetCold {
            conn,
            req_id,
            probe,
            key,
            ..
        }) = self.ops.remove(op)
        else {
            return;
        };
        reply(conn, req_id, resp, out);
        let h = key_hash_of(self.cfg.hash_seed, probe.class, &key);
        let lock = lock_key(h.bucket(self.cfg.nbuckets), h.tag(), probe.class);
        self.release_lock(lock, now, out);
    }

    /// PUT in the cache group (`docs/architecture.md` section 9.2). Emits only
    /// what the emergency eviction does, and nothing when it refuses the PUT.
    fn put_cache(
        &mut self,
        h: KeyHash,
        key: &[u8],
        value: &[u8],
        expire_at: u32,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Response {
        let spec = RecordSpec {
            lsn: 0,
            epoch: self.epoch,
            expire_at,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key,
            value,
        };
        let len = encoded_len(key.len(), value.len(), false);
        let probe = probe_of(h, Class::Cache);
        // A refused PUT leaves no trace (D-22), so everything that can refuse
        // it runs before anything changes. Single read-only chain walk: find
        // the old slot of the key in RAM and note whether any cold cache slots
        // or duplicate matches require a follow-up pass.
        let mut confirmed: Option<(SlotLoc, Addr, u32)> = None;
        let mut has_cold = false;
        let mut dup_match = false;
        let _ = self.index.for_each_candidate(probe, |loc, slot| {
            match self.cache_overwrite_match(slot, key) {
                CacheMatch::Same(old_len) => {
                    if confirmed.is_none() {
                        confirmed = Some((loc, slot.addr(), old_len));
                    } else {
                        dup_match = true;
                    }
                }
                CacheMatch::Cold => has_cold = true,
                CacheMatch::Other => {}
            }
            ControlFlow::<()>::Continue(())
        });
        let overwrite = confirmed.is_some();
        // On a file-backed store, a new RAM-only cache slot in an overflow
        // bucket counts toward checkpoint size N (formats.md section 9.2) and
        // must not raise reserves into space needed by durable commands or
        // checkpoints.
        if !overwrite && self.cache_overflow_exceeds_reserve(probe) {
            return Response::ErrFull;
        }
        // Step 1, the space. No room: plan urgent eviction read-only before
        // changing the shard. None: the write is refused.
        let ram_eviction = if self.has_room(len) {
            None
        } else {
            match self.plan_ram_eviction(now) {
                Some(plan) => Some(plan),
                None => {
                    if !self.cfg.ram_only
                        && self.has_evictable_segment()
                        && self.urgent_evict_failed.is_none()
                    {
                        self.urgent_evict_failed = Some(format!(
                            "INV-23: at {} ns, plan_ram_eviction returned None while an evictable segment existed (cache PUT refused for lack of RAM)",
                            now.mono_ns
                        ));
                    }
                    return Response::ErrFull;
                }
            }
        };
        // Fast path: no eviction ran, no cold cache slots to purge (D-13), and
        // no duplicate slot to clean up. Update the known slot location directly
        // without walking the bucket chain again.
        if ram_eviction.is_none() && !has_cold && !dup_match {
            let held = placeholder();
            let held_loc = if overwrite {
                None
            } else {
                match self.index.insert_returning_loc(probe, held, 0, 0) {
                    Ok(loc) => Some(loc),
                    Err(IndexFull) => return Response::ErrFull,
                }
            };
            let Some(addr) = self.append_new(&spec, now, false) else {
                if !overwrite {
                    self.index.remove(probe, held);
                }
                if self.urgent_evict_failed.is_none() {
                    self.urgent_evict_failed = Some(format!(
                        "INV-23: at {} ns, planned=false, yet cache PUT was refused with ERR_FULL for lack of RAM (free={}, reserve={})",
                        now.mono_ns,
                        self.segs.ram_free(),
                        self.keeps_live()
                    ));
                }
                return Response::ErrFull;
            };
            let span = span_of(addr.offset(), len);
            let freq = u8::from(self.ghost.contains(h));
            if let Some((loc, old, old_len)) = confirmed {
                if self
                    .index
                    .replace_at_with_freq(probe, loc, old, addr, span, freq)
                {
                    self.debit_record_len(old, old_len, None, Class::Cache);
                } else {
                    self.note_missing(probe, old, "a cache slot to replace");
                }
            } else if let Some(loc) = held_loc {
                self.index
                    .replace_at_with_freq(probe, loc, held, addr, span, freq);
            }
            self.raise_live(addr.seg());
            self.credit_ram_record_len(addr, len, Class::Cache);
            self.stats.put_cache += 1;
            self.stats.client_bytes_cache += (key.len() + value.len()) as u64;
            return Response::Ok;
        }
        // Then the new slot, before the record exists, so at a placeholder
        // address. On `IndexFull` the index is unchanged (D-22) and nothing
        // else has changed yet: the emergency eviction has not run. From here
        // on the PUT goes through.
        let held = placeholder();
        if !overwrite && self.index.insert(probe, held, 0, 0).is_err() {
            return Response::ErrFull;
        }
        let confirmed = confirmed
            .filter(|_| ram_eviction.is_none())
            .map(|(_, old, _)| old);
        let plan_used = ram_eviction.is_some();
        let use_reserve = ram_eviction.as_ref().is_some_and(|p| p.use_reserve);
        if let Some(plan) = ram_eviction {
            self.run_ram_eviction(plan, now, out);
        }
        let Some(addr) = self.append_new(&spec, now, use_reserve) else {
            // Not reached: there was room, or the eviction freed a segment.
            // The new slot does not stay.
            if !overwrite {
                self.index.remove(probe, held);
            }
            if self.urgent_evict_failed.is_none() {
                self.urgent_evict_failed = Some(format!(
                    "INV-23: at {} ns, planned={plan_used}, yet cache PUT was refused with ERR_FULL for lack of RAM (free={}, reserve={})",
                    now.mono_ns,
                    self.segs.ram_free(),
                    self.keeps_live()
                ));
            }
            return Response::ErrFull;
        };
        let span = span_of(addr.offset(), len);
        // After the eviction, which may just have put the key in the filter.
        let freq = u8::from(self.ghost.contains(h));

        // Step 2: the slot of the key's old record takes the new address; every
        // cold cache slot with the tag goes (D-13).
        let mut replaced = false;
        for slot in self.index.candidates(probe).iter() {
            let old = slot.addr();
            if old == held {
                continue;
            }
            if Some(old) != confirmed {
                match self.cache_overwrite_match(slot, key) {
                    CacheMatch::Same(_) => {}
                    CacheMatch::Cold => {
                        self.unlink_record(probe, old, None);
                        continue;
                    }
                    CacheMatch::Other => continue,
                }
            }
            // Cache records never have a home. A second matching slot is
            // removed if the index was already inconsistent.
            if replaced {
                self.unlink_record(probe, old, None);
            } else {
                if self.index.replace_with_freq(probe, old, addr, span, freq) {
                    self.debit_record(old, None, Class::Cache);
                } else {
                    self.note_missing(probe, old, "a cache slot to replace");
                }
                replaced = true;
            }
        }
        if !overwrite {
            // The new slot gets the record's address. The eviction only drops
            // or moves records, so it made no record of the key, and no slot
            // was repointed above.
            self.index.replace_with_freq(probe, held, addr, span, freq);
        } else if !replaced {
            // The emergency eviction dropped the key's old record, and its
            // slot with it. That left room in the chain: `remove` empties the
            // slot and gives an emptied overflow bucket to the free list,
            // where `insert` takes one first (section 6.1). So this insert
            // does not fail; if it did, the record would stay unreferenced.
            if self.index.insert(probe, addr, span, freq).is_err() {
                return Response::ErrFull;
            }
        }
        self.raise_live(addr.seg());
        self.credit_ram_record_len(addr, len, Class::Cache);

        self.stats.put_cache += 1;
        // Lengths are at most KEY_MAX + VAL_MAX, far below u64::MAX.
        self.stats.client_bytes_cache += (key.len() + value.len()) as u64;
        Response::Ok
    }

    /// DELETE in the cache group (`docs/architecture.md` section 9.4).
    fn delete_cache(&mut self, h: KeyHash, key: &[u8]) -> Response {
        let probe = probe_of(h, Class::Cache);
        let mut inline = [None; 8];
        let mut inline_len = 0usize;
        let mut extra = Vec::new();
        let _ = self.index.for_each_candidate(probe, |_, slot| {
            let old = slot.addr();
            match self.cache_overwrite_match(slot, key) {
                CacheMatch::Same(len) => {
                    let item = (old, Some(len));
                    if inline_len < inline.len() {
                        inline[inline_len] = Some(item);
                        inline_len += 1;
                    } else {
                        extra.push(item);
                    }
                }
                CacheMatch::Cold => {
                    let item = (old, None);
                    if inline_len < inline.len() {
                        inline[inline_len] = Some(item);
                        inline_len += 1;
                    } else {
                        extra.push(item);
                    }
                }
                CacheMatch::Other => {}
            }
            ControlFlow::<()>::Continue(())
        });
        for &(old, len) in inline[..inline_len].iter().flatten().chain(&extra) {
            match len {
                Some(len) => self.unlink_record_len(probe, old, len, None),
                None => self.unlink_record(probe, old, None),
            }
        }
        self.stats.delete_cache += 1;
        Response::Ok
    }

    /// True when inserting a new cache slot for `probe` would push the
    /// checkpoint size `N` up into SSD reserves needed by durable commands,
    /// the cleaner, or checkpoints (`docs/architecture.md` sections 7.2, 9.2).
    fn cache_overflow_exceeds_reserve(&mut self, probe: Probe) -> bool {
        if self.segs.ssd_segs() == 0 || !self.index.would_grow_overflow(probe) {
            return false;
        }
        self.note_index_size();
        let now = self.segs.ckpt_segs_needed();
        let next = self
            .segs
            .ckpt_segs_max_for_overflow(self.index.overflow_slots().saturating_add(1));
        if next <= now {
            return false;
        }
        let reserve_ckpt = SegTab::reserve_ckpt_for_segs(next);
        let reserve_cache = SegTab::reserve_cache_for_segs(next);
        self.segs.ssd_free() <= reserve_ckpt || self.segs.ssd_free_counted() <= reserve_cache
    }

    /// Starts a durable PUT or DELETE (`docs/architecture.md` sections 9.3 and
    /// 9.4, steps 1 and 2): takes the key lock, appends the record to D0 and
    /// looks for the key's old record among the candidates in RAM. `None` when the
    /// write is refused with `ERR_FULL`: nothing was appended or emitted, no LSN
    /// taken and the lock is free.
    ///
    /// Once the record is in the log it reaches the disk and comes back at the
    /// next recovery, so everything that can refuse the write runs before.
    fn start_durable(
        &mut self,
        checked: Checked,
        rec: &D0Record,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Option<Started> {
        self.note_index_size();
        let reserve = if rec.tombstone {
            self.segs.reserve_delete()
        } else {
            self.segs.reserve_put()
        };
        if self.segs.ssd_free_counted() <= reserve {
            self.stats.full_ssd += 1;
            return None;
        }
        // A successful slot probe can reserve an overflow page. Plan urgent
        // eviction read-only first, so a RAM refusal leaves the index alone.
        let len = encoded_len(rec.key.len(), rec.value.len(), false);
        let ram_eviction = if !self.d0_needs_segment(len) || self.ram_available() > 0 {
            None
        } else {
            match self.plan_ram_eviction(now) {
                Some(plan) => Some(plan),
                None => {
                    if self.has_evictable_segment() && self.urgent_evict_failed.is_none() {
                        let kind = if rec.tombstone { "DELETE" } else { "PUT" };
                        self.urgent_evict_failed = Some(format!(
                            "INV-23: at {} ns, plan_ram_eviction returned None while an evictable segment existed (durable {kind} refused for lack of RAM)",
                            now.mono_ns
                        ));
                    }
                    return None;
                }
            }
        };
        let probe = probe_of(checked.h, Class::Durable);
        // An old record that is cold is not known yet, so it does not count: a
        // full index then refuses a PUT that might have replaced its slot.
        if !rec.tombstone
            && self.find_in_ram(probe, rec.key).is_none()
            && !self.index_has_room(probe)
        {
            return None;
        }
        let plan_used = ram_eviction.is_some();
        let use_reserve = ram_eviction.as_ref().is_some_and(|p| p.use_reserve);
        if let Some(plan) = ram_eviction {
            self.run_ram_eviction(plan, now, out);
        }
        let lock = self.lock_of(checked);
        self.locks.hold(lock);
        let Some((lsn, addr)) = self.append_d0(rec, now, use_reserve) else {
            // Not reached: D0 had room, or urgent eviction freed a RAM segment.
            self.locks.release(lock);
            if self.urgent_evict_failed.is_none() {
                let kind = if rec.tombstone { "DELETE" } else { "PUT" };
                self.urgent_evict_failed = Some(format!(
                    "INV-23: at {} ns, planned={plan_used}, yet durable {kind} was refused with ERR_FULL for lack of RAM (free={}, reserve={})",
                    now.mono_ns,
                    self.segs.ram_free(),
                    self.keeps_live()
                ));
            }
            return None;
        };
        if rec.tombstone {
            self.stats.delete_durable += 1;
        } else {
            self.stats.put_durable += 1;
            // Lengths are at most KEY_MAX + VAL_MAX, far below u64::MAX.
            self.stats.client_bytes_durable += (rec.key.len() + rec.value.len()) as u64;
        }
        // After the eviction, which may change where a record is; from here on
        // the lock keeps the answer true until the install (INV-24).
        let (verify, reads) = self.begin_verify(probe, rec.key);
        Some(Started {
            probe,
            is_delete: rec.tombstone,
            lsn,
            addr,
            span: span_of(addr.offset(), len),
            verify,
            reads,
        })
    }

    /// Leaves a durable write waiting for its commit and for the reads of its
    /// verification, which it issues; `finish_durable` ends it.
    fn wait_durable(
        &mut self,
        started: Started,
        conn: Option<u64>,
        req_id: u32,
        key: Vec<u8>,
        arrived: Time,
        out: &mut Vec<Action>,
    ) {
        let id = self.ops.insert(Pending::WriteDur(WriteDur {
            conn,
            req_id,
            probe: started.probe,
            key,
            is_delete: started.is_delete,
            lsn: started.lsn,
            new_addr: started.addr,
            span: started.span,
            verify: started.verify,
            committed: false,
            arrived,
        }));
        self.committing.push_back((started.lsn, id));
        let lock = self.probe_lock(started.probe);
        self.holders.insert(lock, id);
        self.submit_verify(id, &started.reads, out);
    }

    /// Compares `key` with the candidates of `probe` that are in RAM.
    fn old_record(&self, probe: Probe, key: &[u8]) -> OldRecord {
        let (mut cold, mut damaged) = (Vec::new(), Vec::new());
        let found = self.index.for_each_candidate(probe, |_, slot| {
            match self.candidate(slot, probe.class, key) {
                Candidate::Same(_) => return ControlFlow::Break(slot.addr()),
                Candidate::Cold => cold.push((slot.addr(), slot.span())),
                Candidate::Damaged => damaged.push(slot.addr()),
                Candidate::Other => {}
            }
            ControlFlow::Continue(())
        });
        match found {
            ControlFlow::Break(addr) => OldRecord::InRam(addr),
            ControlFlow::Continue(()) => OldRecord::Unknown { cold, damaged },
        }
    }

    /// Number of `Read`s `begin_verify` would ask for. Changes nothing.
    pub(crate) fn verify_reads_needed(&self, probe: Probe, key: &[u8]) -> usize {
        match self.old_record(probe, key) {
            OldRecord::InRam(_) => 0,
            OldRecord::Unknown { cold, .. } => cold.len(),
        }
    }

    /// Step 2 of section 9.3: looks at the candidates of `probe` now. Returns
    /// the state of the verification and the cold candidates to read, in
    /// traversal order. The caller holds the key lock, or lets no other operation
    /// run before the install. Emits nothing.
    pub(crate) fn begin_verify(&mut self, probe: Probe, key: &[u8]) -> (Verify, Vec<(Addr, u8)>) {
        let (cold, damaged) = match self.old_record(probe, key) {
            OldRecord::InRam(addr) => return (Verify::Done { old: Some(addr) }, Vec::new()),
            OldRecord::Unknown { cold, damaged } => (cold, damaged),
        };
        self.stats.err_corrupt += damaged.len() as u64;
        let verify = if cold.is_empty() {
            self.end_verify(probe, None, damaged)
        } else {
            Verify::Pending {
                // One per slot of a bucket chain, far below 2^32.
                waiting: cold.len() as u32,
                found: None,
                damaged,
            }
        };
        (verify, cold)
    }

    /// The end of a verification: every candidate of `probe` is known, `found`
    /// matched the key and `damaged` cannot be read (section 9.3, D-27). With a
    /// match the damaged ones are other keys (INV-8) and stay. Without one, any
    /// of them may be the old record, so none may survive: the one with the
    /// smallest address stands for it, the slots of the others go now. The
    /// result does not depend on the order in which the reads came back.
    fn end_verify(&mut self, probe: Probe, found: Option<Addr>, mut damaged: Vec<Addr>) -> Verify {
        if found.is_some() {
            return Verify::Done { old: found };
        }
        damaged.sort_unstable();
        for &addr in damaged.iter().skip(1) {
            // The operation holds the lock of this slot (section 6.3).
            self.unlink(probe, addr);
        }
        Verify::Done {
            old: damaged.first().copied(),
        }
    }

    /// The verification of the operation `op`, if it has one.
    fn verify_mut(&mut self, op: OpId) -> Option<&mut Verify> {
        match self.ops.get_mut(op)? {
            Pending::WriteDur(WriteDur { verify, .. }) | Pending::Replay { verify, .. } => {
                Some(verify)
            }
            Pending::Queued(_) | Pending::GetCold { .. } => None,
        }
    }

    /// Issues the `Read`s that `begin_verify` asked for, for the operation `op`.
    pub(crate) fn submit_verify(&mut self, op: OpId, reads: &[(Addr, u8)], out: &mut Vec<Action>) {
        for &(addr, span) in reads {
            self.issue_verify_read(op, addr, span, false, out);
        }
    }

    fn issue_verify_read(
        &mut self,
        op: OpId,
        addr: Addr,
        span: u8,
        reread: bool,
        out: &mut Vec<Action>,
    ) {
        if matches!(self.ops.get(op), Some(Pending::Replay { .. })) {
            self.stats.recover_verify_reads += 1;
        } else {
            self.stats.ssd_reads_verify += 1;
        }
        let (offset, len) = cold_range(addr, span);
        let io = self.io.alloc(IoPurpose::VerifyRead {
            op,
            addr,
            span,
            reread,
        });
        out.push(Action::Read { io, offset, len });
    }

    /// The `Read` of the candidate at `addr` completed for `op`, a durable write
    /// or a replayed record (`docs/architecture.md` sections 9.3 and 18). A
    /// candidate that is damaged twice is remembered until the last read is back
    /// (`end_verify`): a failed read never fails the operation.
    #[allow(clippy::too_many_arguments)] // The fields of `IoPurpose::VerifyRead`.
    pub(crate) fn verify_read_done(
        &mut self,
        op: OpId,
        addr: Addr,
        span: u8,
        reread: bool,
        result: Result<AlignedBuf, IoError>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let (probe, key, verify, replay) = match self.ops.get(op) {
            Some(Pending::WriteDur(write)) => (write.probe, &write.key, &write.verify, false),
            Some(Pending::Replay {
                probe, key, verify, ..
            }) => (*probe, key, verify, true),
            _ => return,
        };
        if matches!(verify, Verify::Done { .. }) {
            return; // Not reached: `waiting` counts this read.
        }
        let (is_match, is_damaged) = match self.judge_read(&result, addr, span, probe.class, key) {
            ColdRead::Failed | ColdRead::Invalid if !reread => {
                self.stats.read_retries += 1;
                return self.issue_verify_read(op, addr, span, true, out);
            }
            ColdRead::Match(_) => (true, false),
            ColdRead::Other => (false, false),
            ColdRead::Failed => {
                self.stats.err_read += 1;
                (false, true)
            }
            ColdRead::Invalid => {
                self.stats.err_corrupt += 1;
                (false, true)
            }
        };
        // Before the address is saved, and before the write may end in this
        // call.
        self.expect_slot(probe, addr, "a verify read came back");
        let Some(Verify::Pending {
            waiting,
            found,
            damaged,
        }) = self.verify_mut(op)
        else {
            return; // Not reached, as above.
        };
        if is_match {
            *found = Some(addr);
        }
        if is_damaged {
            damaged.push(addr);
        }
        *waiting = waiting.saturating_sub(1);
        if *waiting == 0 {
            let (found, damaged) = (*found, std::mem::take(damaged));
            let done = self.end_verify(probe, found, damaged);
            if let Some(verify) = self.verify_mut(op) {
                *verify = done;
            }
        }
        if replay {
            self.replay_read_done(op, now, out);
        } else {
            self.finish_durable(op, now, out);
        }
    }

    /// Ends the replayed record `op` if its verification is over: install, then
    /// release of the lock. Does nothing before that.
    pub(crate) fn finish_replayed(
        &mut self,
        op: OpId,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Result<(), IndexFull> {
        let old = match self.ops.get(op) {
            Some(Pending::Replay {
                verify: Verify::Done { old },
                ..
            }) => *old,
            _ => return Ok(()),
        };
        let Some(Pending::Replay {
            probe,
            key,
            is_delete,
            lsn,
            new_addr,
            span,
            ..
        }) = self.ops.remove(op)
        else {
            return Ok(());
        };
        self.install_replayed(probe, old, new_addr, (!is_delete).then_some(span))?;
        self.install.mark_installed(lsn);
        let h = key_hash_of(self.cfg.hash_seed, probe.class, &key);
        let lock = lock_key(h.bucket(self.cfg.nbuckets), h.tag(), probe.class);
        self.release_lock(lock, now, out);
        Ok(())
    }

    /// Installs the replayed record at `addr` over the key's old record: `span`
    /// is for its slot, `None` when it only takes the old one away. A slot that
    /// is at `addr` already stays as it is.
    pub(crate) fn install_replayed(
        &mut self,
        probe: Probe,
        old: Option<Addr>,
        addr: Addr,
        span: Option<u8>,
    ) -> Result<(), IndexFull> {
        if old == Some(addr) {
            return Ok(());
        }
        self.install(probe, old, span.map(|span| (addr, span)))
    }

    /// True when a D0 record of `len` bytes goes to a new segment.
    pub(crate) fn d0_needs_segment(&self, len: u32) -> bool {
        let open = self.d0.as_ref().and_then(|d0| d0.open_seg());
        let fill = open.and_then(|seg| self.segs.meta(seg)).map(|m| m.fill);
        !fill
            .and_then(|fill| fill.checked_add(len))
            .is_some_and(|end| end <= SEG_SIZE)
    }

    /// `D0Log::append`, and what the shard keeps of it: the segment it sealed,
    /// if any, and the number of records waiting for a commit.
    pub(crate) fn append_d0(
        &mut self,
        rec: &D0Record,
        now: Time,
        use_reserve: bool,
    ) -> Option<(Lsn, Addr)> {
        self.note_index_size();
        let len = encoded_len(rec.key.len(), rec.value.len(), false);
        if self.d0_needs_segment(len) && !use_reserve && self.ram_available() == 0 {
            return None;
        }
        let d0 = self.d0.as_mut()?;
        let before = d0.open_seg();
        let appended = d0.append(&mut self.segs, rec, now)?;
        self.install.issue(appended.0, appended.1);
        self.d0_unsubmitted += 1;
        if d0.open_seg() != before {
            self.stats.segs_opened += 1;
            self.d0_closing.extend(before);
            // Its last commit may be over already.
            self.queue_durable_d0();
        }
        Some(appended)
    }

    /// True when the index can take one more slot for `probe`. The slot is
    /// taken and given back at once: a durable slot exists only from the
    /// install on (INV-18).
    fn index_has_room(&mut self, probe: Probe) -> bool {
        let held = placeholder();
        let room = self.index.insert(probe, held, 0, 0).is_ok();
        if room {
            self.index.remove(probe, held);
        }
        room
    }

    /// Address of the record of `key` in RAM that a slot of `probe` points at.
    pub(crate) fn find_in_ram(&self, probe: Probe, key: &[u8]) -> Option<Addr> {
        match self.index.for_each_candidate(probe, |_, slot| {
            if matches!(self.candidate(slot, probe.class, key), Candidate::Same(_)) {
                ControlFlow::Break(slot.addr())
            } else {
                ControlFlow::Continue(())
            }
        }) {
            ControlFlow::Break(addr) => Some(addr),
            ControlFlow::Continue(()) => None,
        }
    }

    /// Ends the durable writes covered by `durable_lsn`, in LSN order: install,
    /// reply, release of the lock, which runs the requests queued behind it.
    pub(crate) fn complete_durable(&mut self, durable_lsn: Lsn, now: Time, out: &mut Vec<Action>) {
        while let Some(&(lsn, id)) = self.committing.front() {
            // A queued write that runs meanwhile gets an LSN past `durable_lsn`.
            if lsn > durable_lsn || self.phase == Phase::Stopped {
                return;
            }
            self.committing.pop_front();
            if let Some(Pending::WriteDur(write)) = self.ops.get_mut(id) {
                write.committed = true;
            }
            self.finish_durable(id, now, out);
        }
    }

    /// Steps 3 to 5 of section 9.3 for operation `id`, once it is both
    /// committed and verified; nothing before that.
    fn finish_durable(&mut self, id: OpId, now: Time, out: &mut Vec<Action>) {
        let old = match self.ops.get(id) {
            Some(Pending::WriteDur(WriteDur {
                committed: true,
                verify: Verify::Done { old },
                ..
            })) => *old,
            _ => return,
        };
        let Some(Pending::WriteDur(write)) = self.ops.remove(id) else {
            return;
        };
        let new = (!write.is_delete).then_some((write.new_addr, write.span));
        if self.install(write.probe, old, new).is_err() {
            // `start_durable` found room, and slots added since took it. The
            // record is durable, so ERR_FULL would be a lie (INV-6), and so
            // would OK, as GET would not find it. Stop without an answer:
            // recovery starts with no cache slot in the index.
            self.fail("no index slot left for a committed record", out);
            return;
        }
        self.install.mark_installed(write.lsn);
        if write.is_delete && old.is_some() {
            self.wait.reset_progress();
        }
        reply(write.conn, write.req_id, Response::Ok, out);
        let checked = Checked {
            h: key_hash_of(self.cfg.hash_seed, Class::Durable, &write.key),
            class: Class::Durable,
        };
        self.release_lock(self.lock_of(checked), now, out);
    }

    /// Step 4 of section 9.3, or its counterpart for DELETE (section 9.4): the
    /// slot at `old` takes the address and span `new`, or goes away without
    /// one; without `old`, a slot is added for `new`. The read counter starts
    /// at 0. On `Err` nothing has changed.
    pub(crate) fn install(
        &mut self,
        probe: Probe,
        old: Option<Addr>,
        new: Option<(Addr, u8)>,
    ) -> Result<(), IndexFull> {
        match (old, new) {
            (Some(old), Some((addr, span))) => {
                self.replace_record_with_freq(probe, old, addr, span, 0);
            }
            (None, Some((addr, span))) => self.index.insert(probe, addr, span, 0)?,
            (Some(old), None) => self.unlink(probe, old),
            (None, None) => {}
        }
        if let Some((addr, _)) = new {
            self.raise_live(addr.seg());
        }
        Ok(())
    }

    /// The SSD original of a hot copy, while its RAM image still exists.
    pub(crate) fn home_of(&self, addr: Addr) -> Option<Addr> {
        hot_home(&self.segs, addr)
    }

    /// The key lock that covers `probe`.
    pub(crate) fn probe_lock(&self, probe: Probe) -> u64 {
        let bucket = KeyHash(u64::from(probe.hm) << u16::BITS).bucket(self.cfg.nbuckets);
        lock_key(bucket, probe.tag, probe.class)
    }

    /// INV-24, where an operation relies on an address it saved: a slot that
    /// should be there is not.
    fn note_missing(&self, probe: Probe, addr: Addr, what: &str) {
        let _ = self.lock_violation.set(format!(
            "INV-24: missing slot at {addr:?} for key lock {:#x}: {what}",
            self.probe_lock(probe)
        ));
    }

    /// INV-24: `addr` is about to be used or saved by the holder of the lock of
    /// `probe`, so the index must still have it.
    fn expect_slot(&self, probe: Probe, addr: Addr, what: &str) {
        if self.index.find_slot(probe, addr).is_none() {
            self.note_missing(probe, addr, what);
        }
    }

    /// Removes the slot and accounts for the record and its original.
    pub(crate) fn unlink(&mut self, probe: Probe, addr: Addr) {
        let home = self.home_of(addr);
        self.unlink_record(probe, addr, home);
    }

    pub(crate) fn unlink_record_len(
        &mut self,
        probe: Probe,
        addr: Addr,
        len: u32,
        home: Option<Addr>,
    ) {
        if self.index.remove(probe, addr) {
            self.debit_record_len(addr, len, home, probe.class);
        } else {
            self.note_missing(probe, addr, "a slot to remove");
        }
    }

    fn unlink_record(&mut self, probe: Probe, addr: Addr, home: Option<Addr>) {
        if self.index.remove(probe, addr) {
            self.debit_record(addr, home, probe.class);
        } else {
            self.note_missing(probe, addr, "a slot to remove");
        }
    }

    /// Replaces a slot with a different logical record and sets its frequency.
    fn replace_record_with_freq(&mut self, probe: Probe, old: Addr, new: Addr, span: u8, freq: u8) {
        let home = self.home_of(old);
        if self.index.replace_with_freq(probe, old, new, span, freq) {
            self.debit_record(old, home, probe.class);
        } else {
            self.note_missing(probe, old, "a slot to replace");
        }
    }

    /// Removes the unlocked slots selected by a RAM sweep and returns the
    /// offsets that are still pinned by a key lock.
    pub(crate) fn unlink_where(&mut self, hit: impl Fn(Addr) -> bool) -> BTreeSet<u32> {
        let mut left = BTreeSet::new();
        let mut removed = Vec::new();
        let (locks, segs) = (&self.locks, &self.segs);
        self.index.remove_where(|bucket, slot| {
            let addr = slot.addr();
            if !hit(addr) {
                return false;
            }
            if locks.is_held(lock_key(bucket, slot.tag(), slot.class())) {
                left.insert(addr.offset());
                return false;
            }
            removed.push((addr, hot_home(segs, addr), slot.class()));
            true
        });
        for (addr, home, class) in removed {
            self.debit_record(addr, home, class);
        }
        left
    }

    fn debit_record(&mut self, addr: Addr, home: Option<Addr>, class: Class) {
        self.debit_ram_record(addr, class);
        self.lower_live(addr.seg());
        if let Some(home) = home {
            self.lower_live(home.seg());
        }
    }

    fn debit_record_len(&mut self, addr: Addr, len: u32, home: Option<Addr>, class: Class) {
        self.debit_ram_record_len(addr, len, class);
        self.lower_live(addr.seg());
        if let Some(home) = home {
            self.lower_live(home.seg());
        }
    }

    /// Releases a key lock and runs the requests queued behind it, in arrival
    /// order, until one of them holds the lock again (section 6.3).
    fn release_lock(&mut self, lock: u64, now: Time, out: &mut Vec<Action>) {
        if let Some(holder) = self.holders.remove(&lock) {
            if self.ops.get(holder).is_some() {
                let _ = self.lock_violation.set(format!(
                    "INV-24: key lock {lock:#x} released while its holder still waits"
                ));
            }
        }
        let waiting = self.locks.release(lock);
        self.run_behind(lock, waiting, now, out);
    }

    /// Runs the queued requests `waiting` of lock `lock`, which is free, until
    /// one of them holds it or waits for space; the rest stay behind that one.
    pub(crate) fn run_behind(
        &mut self,
        lock: u64,
        mut waiting: VecDeque<OpId>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        loop {
            if self.wait.has(lock) {
                for id in waiting {
                    let Some(Pending::Queued(req)) = self.ops.get(id) else {
                        continue;
                    };
                    let is_write = is_durable_write(&req.op);
                    if is_write && self.wait.is_full() {
                        self.stats.full_ssd += 1;
                        reply(req.conn, req.req_id, Response::ErrFull, out);
                        self.ops.remove(id);
                    } else {
                        self.wait.queue(lock, id, is_write);
                    }
                }
                return;
            }
            if self.locks.is_held(lock) {
                if !waiting.is_empty() {
                    self.locks.requeue(lock, waiting);
                }
                return;
            }
            let Some(id) = waiting.pop_front() else {
                return;
            };
            if let Some(Pending::Queued(req)) = self.ops.remove(id) {
                self.run_queued(req, now, out);
            }
        }
    }

    /// Runs a request again from the start (section 6.3). The lock of its key is
    /// free.
    pub(crate) fn run_queued(&mut self, req: Request, now: Time, out: &mut Vec<Action>) {
        match self.check_op(&req.op) {
            Ok(checked) => self.start(checked, req, now, out),
            // Not reached: the request passed the same checks on arrival.
            Err(resp) => reply(req.conn, req.req_id, resp, out),
        }
    }

    /// The connection `conn` is gone: its waiting operations run to their end
    /// without a reply (section 9.5).
    pub(crate) fn forget_conn(&mut self, conn: u64) {
        for op in self.ops.iter_mut() {
            let of_op = match op {
                Pending::Queued(req) => &mut req.conn,
                Pending::GetCold { conn, .. } => conn,
                Pending::WriteDur(write) => &mut write.conn,
                Pending::Replay { .. } => continue,
            };
            if *of_op == Some(conn) {
                *of_op = None;
            }
        }
    }

    /// True when `append_new` finds room for a record of `len` bytes: it fits
    /// in the open `RAM_NEW` segment, or a RAM segment is free. Changes nothing.
    pub(crate) fn has_room(&self, len: u32) -> bool {
        let fits_open = self
            .open_new
            .and_then(|seg| self.segs.meta(seg))
            .is_some_and(|meta| {
                meta.state == SegState::Open
                    && meta
                        .fill
                        .checked_add(len)
                        .is_some_and(|end| end <= SEG_SIZE)
            });
        // While fit-mode compaction is active, one free segment is kept for
        // copies (D-43, D-44).
        fits_open || self.ram_available() > 0
    }

    /// Appends `spec` to the open `RAM_NEW` segment. When the record does not
    /// fit, opens another segment, then seals the old one and queues it in the
    /// new area. `None` when no RAM segment is free; the open segment is then
    /// left as it was. `put_cache` runs the emergency eviction (section 8.1)
    /// before it calls this.
    fn append_new(&mut self, spec: &RecordSpec, now: Time, use_reserve: bool) -> Option<Addr> {
        if let Some(seg) = self.open_new {
            if let Some(addr) = self.segs.append(seg, spec) {
                return Some(addr);
            }
        }
        if !use_reserve && self.ram_available() == 0 {
            return None;
        }
        let fresh = self.segs.alloc_ram(Stream::RamNew, now)?;
        if let Some(full) = self.open_new.replace(fresh) {
            self.segs.seal(full);
            self.queue_ram(Area::New, full);
        }
        // A fresh segment holds any record within the limits.
        self.segs.append(fresh, spec)
    }

    /// A slot now points at a record of `seg`.
    pub(crate) fn raise_live(&mut self, seg: SegId) {
        self.segs.raise_live(seg);
    }

    /// A slot no longer points at a record of `seg`.
    pub(crate) fn lower_live(&mut self, seg: SegId) {
        self.segs.lower_live(seg);
    }
}

fn hot_home(segs: &SegTab, addr: Addr) -> Option<Addr> {
    if segs.meta(addr.seg())?.stream != Stream::RamHot {
        return None;
    }
    segs.read(addr)?.ok()?.home
}

fn is_durable_write(op: &Op) -> bool {
    matches!(
        op,
        Op::Put {
            class: Class::Durable,
            ..
        } | Op::Delete {
            class: Class::Durable,
            ..
        }
    )
}

/// Emits a reply, unless the connection has closed (`conn` is `None`).
fn reply(conn: Option<u64>, req_id: u32, resp: Response, out: &mut Vec<Action>) {
    if let Some(conn) = conn {
        out.push(Action::Reply { conn, req_id, resp });
    }
}

/// Address of a new slot until its record is written (`put_cache`), and of the
/// slot `index_has_room` takes and gives back: offset `SEG_SIZE - REC_ALIGN` of
/// segment 0. In a store with a file segment 0 is a real segment, so it is the
/// offset alone that keeps the address apart: a record is longer than
/// `REC_ALIGN` bytes and ends within its segment, so none starts there, and no
/// other slot ever has this address. The slot never outlives the call that
/// added it, and nothing in between reads a record through it.
fn placeholder() -> Addr {
    // Both parts are in range; `NONE` is never returned.
    Addr::new(SegId(0), SEG_SIZE - REC_ALIGN).unwrap_or(Addr::NONE)
}

/// The key hash of `key` in `class` (`docs/formats.md` section 2).
pub fn key_hash_of(seed: u64, class: Class, key: &[u8]) -> KeyHash {
    KeyHash(emberkv_hash::key_hash(seed, class.code(), key))
}

/// The index probe of a key hash in `class`.
pub fn probe_of(h: KeyHash, class: Class) -> Probe {
    Probe {
        hm: h.hm(),
        tag: h.tag(),
        class,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::api::{Action, Event};
    use crate::consts::{RAM_SEGS_MIN, RAM_SEG_BASE, SEG_HDR};
    use crate::segtab::SegState;
    use crate::shard::testkit::*;
    use crate::stats::Stats;

    fn hash(key: &[u8]) -> KeyHash {
        key_hash_of(SEED, Class::Cache, key)
    }

    /// The slots of the probe of `key`, in traversal order.
    fn slots_of(rig: &Rig, key: &[u8]) -> Vec<Slot> {
        let probe = probe_of(hash(key), Class::Cache);
        rig.shard.index.candidates(probe).iter().collect()
    }

    /// The one slot whose record holds `key`; panics if there are several.
    fn slot_of(rig: &Rig, key: &[u8]) -> Option<Slot> {
        let found: Vec<Slot> = slots_of(rig, key)
            .into_iter()
            .filter(|s| matches!(rig.shard.segs.read(s.addr()), Some(Ok(r)) if r.key == key))
            .collect();
        assert!(found.len() <= 1, "INV-8: {} slots for {key:?}", found.len());
        found.first().copied()
    }

    /// RAM segment ids in use, smallest first.
    fn segs_in_use(rig: &Rig) -> Vec<SegId> {
        (0..rig.shard.cfg.ram_segs)
            .map(|i| SegId(RAM_SEG_BASE + i))
            .filter(|&s| rig.shard.segs.meta(s).is_some())
            .collect()
    }

    fn rec_live(rig: &Rig, seg: SegId) -> u32 {
        rig.shard.segs.meta(seg).expect("segment in use").rec_live
    }

    fn value(n: usize, fill: u8) -> Vec<u8> {
        vec![fill; n]
    }

    fn durable_get(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Durable,
            key: key.to_vec(),
        }
    }

    /// Two different keys whose hashes fall in the same bucket with the same
    /// tag, found by trying `key-0`, `key-1`, ... with the test seed.
    fn colliding_pair(nbuckets: u32) -> (Vec<u8>, Vec<u8>) {
        let mut seen: BTreeMap<(u32, u16), Vec<u8>> = BTreeMap::new();
        for i in 0u32.. {
            let key = format!("key-{i}").into_bytes();
            let h = hash(&key);
            if let Some(first) = seen.insert((h.bucket(nbuckets), h.tag()), key.clone()) {
                return (first, key);
            }
        }
        unreachable!("the key space is not exhausted")
    }

    // Acceptance 1.
    #[test]
    fn second_put_wins_and_leaves_one_slot() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"alpha", b"one", 0), Response::Ok);
        assert_eq!(rig.put(b"alpha", b"two!", 0), Response::Ok);
        assert_eq!(rig.get(b"alpha"), Response::Value(b"two!".to_vec()));
        assert_eq!(rig.shard.index.used_slots(), 1);
    }

    // Acceptance 2.
    #[test]
    fn delete_then_get_is_not_found() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"alpha", b"one", 0), Response::Ok);
        assert_eq!(rig.put(b"beta", b"two", 0), Response::Ok);
        assert_eq!(rig.del(b"alpha"), Response::Ok);
        assert_eq!(rig.get(b"alpha"), Response::NotFound);
        assert_eq!(rig.get(b"beta"), Response::Value(b"two".to_vec()));
        assert_eq!(rig.shard.index.used_slots(), 1);
        let seg = segs_in_use(&rig)[0];
        assert_eq!(rec_live(&rig, seg), 1);
    }

    // Acceptance 2.
    #[test]
    fn delete_of_a_missing_key_is_ok() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.del(b"ghost"), Response::Ok);
        assert_eq!(rig.put(b"alpha", b"one", 0), Response::Ok);
        assert_eq!(rig.del(b"alpha"), Response::Ok);
        assert_eq!(rig.del(b"alpha"), Response::Ok);
        assert_eq!(rig.shard.index.used_slots(), 0);
        assert_eq!(rig.shard.stats.delete_cache, 3);
    }

    // Acceptance 3.
    #[test]
    fn ttl_expires_at_put_time_plus_ttl_and_drops_the_slot() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"k", b"v", 10), Response::Ok);
        let seg = segs_in_use(&rig)[0];
        assert_eq!(rec_live(&rig, seg), 1);
        rig.now = at(1009);
        assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
        assert_eq!(rig.shard.index.used_slots(), 1);
        rig.now = at(1010);
        assert_eq!(rig.get(b"k"), Response::NotFound);
        assert_eq!(rig.shard.index.used_slots(), 0);
        assert_eq!(slots_of(&rig, b"k"), Vec::<Slot>::new());
        assert_eq!(rec_live(&rig, seg), 0);
        assert_eq!(rig.shard.stats.miss_cache, 1);
        assert_eq!(rig.shard.stats.hit_ram_cache, 1);
    }

    #[test]
    fn expiry_arithmetic_matches_section_9() {
        assert_eq!(expire_at(1000, 10), 1010);
        assert_eq!(expire_at(1000, 0), 0);
        assert_eq!(expire_at(u32::MAX - 5, 10), u32::MAX);
        assert!(!is_expired(1010, 1009));
        assert!(is_expired(1010, 1010));
        assert!(is_expired(1010, 1011));
        assert!(!is_expired(0, u32::MAX));
    }

    #[test]
    fn put_stores_expire_at_from_store_time_saturating() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(u32::MAX - 5);
        assert_eq!(rig.put(b"k", b"v", 10), Response::Ok);
        let slot = slot_of(&rig, b"k").expect("slot");
        let rec = rig
            .shard
            .segs
            .read(slot.addr())
            .expect("image")
            .expect("valid");
        assert_eq!(rec.expire_at, u32::MAX);
        assert_eq!(rec.lsn, 0);
        assert_eq!(rec.epoch, 0);
        assert_eq!(rec.class, Class::Cache);
        assert!(!rec.tombstone);
        assert_eq!(rec.home, None);
    }

    // Acceptance 4.
    #[test]
    fn same_bucket_same_tag_keys_stay_apart() {
        let (a, b) = colliding_pair(cfg(RAM_SEGS_MIN).nbuckets);
        assert_ne!(a, b);
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(&a, b"value-a", 0), Response::Ok);
        // Only a is stored: a GET of b sees a's slot and must not return it.
        assert_eq!(rig.get(&b), Response::NotFound);
        assert_eq!(rig.del(&b), Response::Ok);
        assert_eq!(rig.get(&a), Response::Value(b"value-a".to_vec()));

        assert_eq!(rig.put(&b, b"value-b", 0), Response::Ok);
        assert_eq!(
            slots_of(&rig, &a).len(),
            2,
            "both keys share probe candidates"
        );
        assert_eq!(slots_of(&rig, &b).len(), 2);
        assert_eq!(rig.get(&a), Response::Value(b"value-a".to_vec()));
        assert_eq!(rig.get(&b), Response::Value(b"value-b".to_vec()));

        assert_eq!(rig.put(&a, b"value-a2", 0), Response::Ok);
        assert_eq!(rig.get(&b), Response::Value(b"value-b".to_vec()));
        assert_eq!(rig.get(&a), Response::Value(b"value-a2".to_vec()));
        assert_eq!(rig.put(&b, b"value-b2", 0), Response::Ok);
        assert_eq!(rig.get(&a), Response::Value(b"value-a2".to_vec()));
        assert_eq!(rig.get(&b), Response::Value(b"value-b2".to_vec()));
        assert_eq!(rig.shard.index.used_slots(), 2);

        assert_eq!(rig.del(&a), Response::Ok);
        assert_eq!(rig.get(&a), Response::NotFound);
        assert_eq!(rig.get(&b), Response::Value(b"value-b2".to_vec()));
    }

    // Acceptance 5.
    #[test]
    fn durable_commands_are_refused_and_leave_the_cache_key_alone() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"shared", b"cache", 0), Response::Ok);
        let before = rig.shard.stats.clone();
        assert_eq!(
            rig.req(Op::Put {
                class: Class::Durable,
                key: b"shared".to_vec(),
                value: b"durable".to_vec(),
                ttl_s: 0,
            }),
            Response::ErrBadRequest
        );
        assert_eq!(rig.req(durable_get(b"shared")), Response::ErrBadRequest);
        assert_eq!(
            rig.req(Op::Delete {
                class: Class::Durable,
                key: b"shared".to_vec(),
            }),
            Response::ErrBadRequest
        );
        assert_eq!(rig.shard.stats, before, "refused commands count nothing");
        assert_eq!(rig.get(b"shared"), Response::Value(b"cache".to_vec()));
        assert_eq!(rig.shard.index.used_slots(), 1);
    }

    // Acceptance 6.
    #[test]
    fn length_limits() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let long_key = vec![b'k'; KEY_MAX + 1];
        let max_key = vec![b'k'; KEY_MAX];
        for op in [
            Op::Get {
                class: Class::Cache,
                key: Vec::new(),
            },
            Op::Delete {
                class: Class::Cache,
                key: Vec::new(),
            },
            Op::Put {
                class: Class::Cache,
                key: Vec::new(),
                value: b"v".to_vec(),
                ttl_s: 0,
            },
        ] {
            assert_eq!(rig.req(op), Response::ErrBadRequest);
        }
        assert_eq!(rig.get(&long_key), Response::ErrTooLarge);
        assert_eq!(rig.del(&long_key), Response::ErrTooLarge);
        assert_eq!(rig.put(&long_key, b"v", 0), Response::ErrTooLarge);
        assert_eq!(
            rig.put(b"k", &value(VAL_MAX + 1, 1), 0),
            Response::ErrTooLarge
        );
        assert_eq!(rig.shard.index.used_slots(), 0);
        assert_eq!(rig.shard.segs.ram_used(), 0, "nothing was appended");

        // The limits themselves are accepted.
        assert_eq!(rig.put(&max_key, &value(VAL_MAX, 2), 0), Response::Ok);
        assert_eq!(rig.get(&max_key), Response::Value(value(VAL_MAX, 2)));
        assert_eq!(rig.put(b"k", b"", 0), Response::Ok);
        assert_eq!(rig.get(b"k"), Response::Value(Vec::new()));
    }

    // Acceptance 6: the checks run in the order lengths, group, shard.
    #[test]
    fn checks_run_lengths_then_group_then_shard() {
        let mut c = cfg(RAM_SEGS_MIN);
        c.nshards = 2;
        c.shard_id = 0;
        let foreign = (0u32..)
            .map(|i| format!("f-{i}").into_bytes())
            .find(|k| hash(k).shard(2) == 1)
            .expect("some key belongs to shard 1");
        let own = (0u32..)
            .map(|i| format!("o-{i}").into_bytes())
            .find(|k| hash(k).shard(2) == 0)
            .expect("some key belongs to shard 0");
        let mut rig = Rig::new(c);

        // Empty key with a too-long value: the empty key is checked first.
        assert_eq!(
            rig.req(Op::Put {
                class: Class::Cache,
                key: Vec::new(),
                value: value(VAL_MAX + 1, 0),
                ttl_s: 0,
            }),
            Response::ErrBadRequest
        );
        // Too long and durable: lengths before group.
        assert_eq!(
            rig.req(durable_get(&vec![b'k'; KEY_MAX + 1])),
            Response::ErrTooLarge
        );
        assert_eq!(
            rig.req(Op::Put {
                class: Class::Durable,
                key: foreign.clone(),
                value: value(VAL_MAX + 1, 0),
                ttl_s: 0,
            }),
            Response::ErrTooLarge
        );
        // Durable and foreign: group before shard.
        assert_eq!(rig.req(durable_get(&foreign)), Response::ErrBadRequest);
        // Cache and foreign.
        assert_eq!(rig.get(&foreign), Response::ErrWrongShard);
        assert_eq!(rig.put(&foreign, b"v", 0), Response::ErrWrongShard);
        assert_eq!(rig.del(&foreign), Response::ErrWrongShard);
        assert_eq!(rig.shard.index.used_slots(), 0);
        // Own keys work.
        assert_eq!(rig.put(&own, b"v", 0), Response::Ok);
        assert_eq!(rig.get(&own), Response::Value(b"v".to_vec()));
    }

    // Acceptance 7.
    #[test]
    fn every_request_gets_exactly_one_reply() {
        let mut shard = {
            let mut out = Vec::new();
            let s = crate::shard::Shard::open(cfg(RAM_SEGS_MIN), at(1000), &mut out);
            assert!(out.is_empty());
            s
        };
        const REQUESTS: u32 = 4000;
        let big = value(VAL_MAX, 7);
        let mut ops = Vec::new();
        for i in 0..REQUESTS {
            let key = format!("k-{}", i % 40).into_bytes();
            ops.push(match i % 9 {
                0..=2 => Op::Put {
                    class: Class::Cache,
                    key,
                    value: big.clone(),
                    ttl_s: i % 3,
                },
                3 | 4 => Op::Get {
                    class: Class::Cache,
                    key,
                },
                5 => Op::Delete {
                    class: Class::Cache,
                    key,
                },
                6 => Op::Stats,
                7 => durable_get(&key),
                _ => Op::Get {
                    class: Class::Cache,
                    key: Vec::new(),
                },
            });
        }
        // Every request in one batch of handle calls, as a control layer may do.
        let mut out = Vec::new();
        for (i, op) in ops.into_iter().enumerate() {
            let req_id = u32::try_from(i).expect("small");
            let now = at(1000 + req_id / 100);
            shard.handle(
                now,
                Event::Request {
                    conn: u64::from(req_id % 4),
                    req_id,
                    op,
                },
                &mut out,
            );
        }
        let replies = out.len();
        // The tick adds no reply; it may ask to be woken for eviction.
        shard.tick(at(2000), &mut out);
        assert!(out[replies..]
            .iter()
            .all(|a| matches!(a, Action::WakeAt { .. })));
        let mut seen = vec![0u32; REQUESTS as usize];
        let mut full = 0;
        for a in &out[..replies] {
            let Action::Reply { conn, req_id, resp } = a else {
                panic!("unexpected action {a:?}");
            };
            assert_eq!(*conn, u64::from(req_id % 4));
            seen[*req_id as usize] += 1;
            if *resp == Response::ErrFull {
                full += 1;
            }
        }
        assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
        // The mix writes far more than RAM without a tick; emergency eviction
        // (T-2.5) keeps every PUT going.
        assert_eq!(full, 0);
        assert!(shard.evict.walked > 0, "RAM was overrun");
    }

    // Acceptance 8.
    #[test]
    fn overwrites_lower_rec_live_of_old_segments() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let v = value(8000, 3);
        assert_eq!(rig.put(b"other", b"x", 0), Response::Ok);
        assert_eq!(rig.put(b"k", &v, 0), Response::Ok);
        let first = segs_in_use(&rig)[0];
        assert_eq!(rec_live(&rig, first), 2);
        assert_eq!(rig.put(b"k", &v, 0), Response::Ok);
        assert_eq!(
            rec_live(&rig, first),
            2,
            "one old record dead, one new live"
        );
        assert_eq!(rig.shard.segs.meta(first).expect("in use").rec_total, 3);

        // Enough overwrites to fill three segments.
        for _ in 0..300 {
            assert_eq!(rig.put(b"k", &v, 0), Response::Ok);
        }
        let segs = segs_in_use(&rig);
        assert_eq!(segs.len(), 3, "{segs:?}");
        let current = slot_of(&rig, b"k").expect("slot").addr().seg();
        assert_eq!(Some(current), rig.shard.open_new);
        assert_eq!(rec_live(&rig, first), 1, "only `other` is still live there");
        for &seg in &segs[1..] {
            let expected = u32::from(seg == current);
            assert_eq!(rec_live(&rig, seg), expected, "{seg:?}");
            if seg != current {
                assert!(rig.shard.segs.meta(seg).expect("in use").rec_total > 100);
            }
        }
        let total: u32 = segs.iter().map(|&s| rec_live(&rig, s)).sum();
        assert_eq!(u64::from(total), rig.shard.index.used_slots());
    }

    #[test]
    fn full_segment_is_sealed_and_queued_in_the_new_area() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let v = value(VAL_MAX, 1);
        let mut i = 0u32;
        while rig.shard.segs.ram_used() < 2 {
            assert_eq!(rig.put(format!("k{i}").as_bytes(), &v, 0), Response::Ok);
            i += 1;
        }
        let segs = segs_in_use(&rig);
        assert_eq!(segs.len(), 2);
        let first = rig.shard.segs.meta(segs[0]).expect("in use");
        assert_eq!(first.state, SegState::Sealed);
        assert_eq!(first.stream, Stream::RamNew);
        assert_eq!(
            rig.shard.segs.meta(segs[1]).expect("in use").state,
            SegState::Open
        );
        assert_eq!(rig.shard.open_new, Some(segs[1]));
        let mut queue = rig.shard.new_area.clone();
        assert_eq!(queue.pop_front(), Some(segs[0]));
        assert!(queue.is_empty());
        // Every key written so far is still readable.
        for j in 0..i {
            assert_eq!(
                rig.get(format!("k{j}").as_bytes()),
                Response::Value(v.clone())
            );
        }
    }

    /// Holds the key lock of `key` (cache group), as a waiting operation
    /// would from stage 3, so eviction cannot free its segment.
    fn hold_lock(rig: &mut Rig, key: &[u8]) {
        let h = hash(key);
        let lk = lock_key(h.bucket(rig.shard.cfg.nbuckets), h.tag(), Class::Cache);
        rig.shard.locks.queues.insert(lk, VecDeque::new());
    }

    // With eviction (T-2.5), RAM is full only when no segment can be freed:
    // every key written holds its lock here.
    #[test]
    fn put_without_a_free_segment_is_err_full_and_changes_nothing() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let v = value(VAL_MAX, 9);
        assert_eq!(rig.put(b"keep", b"old", 0), Response::Ok);
        hold_lock(&mut rig, b"keep");
        let mut i = 0u32;
        loop {
            let k = format!("fill{i}").into_bytes();
            match rig.put(&k, &v, 0) {
                Response::Ok => i += 1,
                Response::ErrFull => break,
                other => panic!("{other:?}"),
            }
            hold_lock(&mut rig, &k);
            assert!(i < 10_000, "RAM never filled");
        }
        assert_eq!(rig.shard.segs.ram_used(), RAM_SEGS_MIN);
        let before = snapshot(&rig);
        assert_eq!(rig.put(b"keep", &v, 0), Response::ErrFull);
        assert_eq!(rig.put(b"new", &v, 0), Response::ErrFull);
        assert!(snapshot(&rig) == before, "ERR_FULL changed the shard");
        assert_eq!(rig.get(b"keep"), Response::Value(b"old".to_vec()));
        assert_eq!(rig.get(b"new"), Response::NotFound);
        // DELETE and GET still work when RAM is full.
        assert_eq!(rig.del(b"keep"), Response::Ok);
        assert_eq!(rig.get(b"keep"), Response::NotFound);
    }

    /// Everything a PUT can change that a test can see: the whole index
    /// (through its `Debug` form: buckets, overflow pages, free list), counters,
    /// every segment entry (image bytes included), open segments, both area
    /// queues, eviction state, the "recently evicted" filter, the lock table
    /// and the wall floor. The segment counter of `SegTab` is private; the
    /// two-shard tests see it through the next segment opened.
    fn snapshot(rig: &Rig) -> impl PartialEq {
        let metas: Vec<_> = (0..rig.shard.cfg.ram_segs)
            .map(|i| rig.shard.segs.meta(SegId(RAM_SEG_BASE + i)).cloned())
            .collect();
        (
            (
                format!("{:?}", rig.shard.index),
                rig.shard.stats.clone(),
                metas,
            ),
            (rig.shard.open_new, rig.shard.new_area.clone()),
            (rig.shard.open_hot, rig.shard.hot_area.clone()),
            (
                rig.shard.evict.clone(),
                rig.shard.ghost.clone(),
                rig.shard.locks.clone(),
            ),
            rig.shard.wall_floor,
        )
    }

    // Review T-2.4 #1: a PUT refused with ERR_FULL leaves no trace. Two shards
    // get the same writes; one also gets a PUT too large for the space left in
    // its open segment, while no segment is free. Both must then answer the
    // next small PUT the same way, and the small PUT fits in the open segment.
    // With eviction (T-2.5) no segment can be freed only because every key
    // written holds its lock, so emergency eviction is tried and fails.
    #[test]
    fn err_full_put_does_not_change_the_next_put() {
        let mut probe = Rig::new(cfg(RAM_SEGS_MIN));
        let mut control = Rig::new(cfg(RAM_SEGS_MIN));
        let v = value(VAL_MAX, 4);
        // 127 records of 8232 bytes per segment, 8 segments: RAM is full, and
        // the open segment keeps 3048 bytes.
        for i in 0..1016 {
            let k = format!("k{i}").into_bytes();
            assert_eq!(probe.put(&k, &v, 0), Response::Ok);
            assert_eq!(control.put(&k, &v, 0), Response::Ok);
            hold_lock(&mut probe, &k);
            hold_lock(&mut control, &k);
        }
        assert_eq!(probe.shard.segs.ram_free(), 0);
        let open = probe.shard.open_new.expect("open segment");
        let fill = probe.shard.segs.meta(open).expect("in use").fill;
        assert_eq!(crate::consts::SEG_SIZE - fill, 3048);

        let before = snapshot(&probe);
        assert_eq!(probe.put(b"big", &v, 0), Response::ErrFull);
        assert!(snapshot(&probe) == before, "ERR_FULL changed the shard");
        assert!(snapshot(&probe) == snapshot(&control));

        assert_eq!(probe.put(b"s", b"v", 0), Response::Ok);
        assert_eq!(control.put(b"s", b"v", 0), Response::Ok);
        assert_eq!(probe.shard.open_new, Some(open));
        assert_eq!(probe.get(b"s"), Response::Value(b"v".to_vec()));
        assert_eq!(control.get(b"s"), Response::Value(b"v".to_vec()));
        assert_eq!(probe.get(b"big"), Response::NotFound);
        assert_eq!(control.get(b"big"), Response::NotFound);
        assert!(snapshot(&probe) == snapshot(&control));
    }

    // Review T-2.4 #3: routing uses the configured hash seed. The key belongs
    // to shard 0 under seed 7 and to shard 1 under the test seed, and the
    // other key the other way round.
    #[test]
    fn routing_uses_the_configured_hash_seed() {
        const OTHER_SEED: u64 = 7;
        let shard_under = |seed: u64, k: &[u8]| key_hash_of(seed, Class::Cache, k).shard(2);
        let find = |own: u16| {
            (0u32..)
                .map(|i| format!("r-{i}").into_bytes())
                .find(|k| shard_under(OTHER_SEED, k) == own && shard_under(SEED, k) != own)
                .expect("such a key exists")
        };
        let mine = find(0);
        let theirs = find(1);
        let mut c = cfg(RAM_SEGS_MIN);
        c.hash_seed = OTHER_SEED;
        c.nshards = 2;
        c.shard_id = 0;
        let mut rig = Rig::new(c);
        assert_eq!(rig.put(&mine, b"v", 0), Response::Ok);
        assert_eq!(rig.get(&mine), Response::Value(b"v".to_vec()));
        assert_eq!(rig.put(&theirs, b"v", 0), Response::ErrWrongShard);
        assert_eq!(rig.get(&theirs), Response::ErrWrongShard);
        // The slot sits where the seed-7 hash puts it.
        let probe = probe_of(key_hash_of(OTHER_SEED, Class::Cache, &mine), Class::Cache);
        assert_eq!(rig.shard.index.candidates(probe).len(), 1);
    }

    // Acceptance 9.
    #[test]
    fn stats_counts_and_lists_names_in_order() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"key", b"value", 0), Response::Ok);
        assert_eq!(rig.get(b"key"), Response::Value(b"value".to_vec()));
        assert_eq!(rig.get(b"absent"), Response::NotFound);
        // Refused requests are not counted.
        assert_eq!(rig.req(durable_get(b"key")), Response::ErrBadRequest);
        assert_eq!(rig.get(b""), Response::ErrBadRequest);

        let Response::Stats(text) = rig.req(Op::Stats) else {
            panic!("STATS must answer with text");
        };
        let lines: Vec<(&str, u64)> = text
            .lines()
            .map(|l| {
                let (name, v) = l.split_once('=').expect("name=value");
                (name, v.parse().expect("decimal"))
            })
            .collect();
        let names: Vec<&str> = lines.iter().map(|l| l.0).collect();
        assert_eq!(
            names,
            [
                "get_cache",
                "get_durable",
                "put_cache",
                "put_durable",
                "delete_cache",
                "delete_durable",
                "hit_ram_cache",
                "hit_ram_durable",
                "hit_ssd_cache",
                "hit_ssd_durable",
                "miss_cache",
                "miss_durable",
                "client_bytes_cache",
                "client_bytes_durable",
                "ssd_bytes_d0",
                "ssd_bytes_d1",
                "ssd_bytes_d2",
                "ssd_bytes_c",
                "ssd_bytes_ckpt",
                "segs_opened",
                "segs_freed",
                "segs_free",
                "ram_segs_used",
                "full_ssd",
                "segs_pending",
                "ram_drop_cold",
                "ram_drop_expired",
                "ram_drop_short_ttl",
                "ram_drop_no_space",
                "ram_to_hot",
                "ram_to_ssd",
                "cseg_freed_expired",
                "cseg_freed_evicted",
                "cseg_reinsert_bytes",
                "clean_segs",
                "clean_read_bytes",
                "clean_copy_bytes",
                "clean_quarantined",
                "commits",
                "commit_records",
                "commit_pad_bytes",
                "ssd_reads_get",
                "ssd_reads_verify",
                "ssd_reads_bg",
                "read_retries",
                "err_corrupt",
                "err_read",
                "index_used_slots",
                "index_overflow_buckets",
                "index_bytes",
                "ckpt_count",
                "ckpt_aborted",
                "recover_replayed",
                "recover_verify_reads",
                "recover_ckpt_us",
                "recover_replay_us",
                "recover_total_us",
                "space_waits",
            ]
        );
        let get = |n: &str| lines.iter().find(|l| l.0 == n).expect("listed").1;
        assert_eq!(get("put_cache"), 1);
        assert_eq!(get("hit_ram_cache"), 1);
        assert_eq!(get("miss_cache"), 1);
        assert_eq!(get("get_cache"), 2);
        assert_eq!(get("delete_cache"), 0);
        assert_eq!(get("client_bytes_cache"), 8);
        assert_eq!(get("ram_segs_used"), 1);
        assert_eq!(get("index_used_slots"), 1);
        assert_eq!(get("index_overflow_buckets"), 0);
        assert_eq!(get("index_bytes"), 64 * 64);
        assert_eq!(get("ram_drop_cold"), 0);
        // The struct and the text agree.
        assert_eq!(text, rig.shard.stats().render());
    }

    #[test]
    fn stats_gauges_follow_the_structures() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(
            *rig.shard.stats(),
            Stats {
                index_bytes: 64 * 64,
                ..Stats::default()
            }
        );
        // Enough keys in one bucket chain to need an overflow bucket.
        let mut c = cfg(RAM_SEGS_MIN);
        c.nbuckets = 1;
        let mut rig1 = Rig::new(c);
        for i in 0..8u32 {
            assert_eq!(rig1.put(format!("k{i}").as_bytes(), b"v", 0), Response::Ok);
        }
        let s = rig1.shard.stats();
        assert_eq!(s.index_used_slots, 8);
        assert_eq!(s.index_overflow_buckets, 1);
        assert_eq!(s.index_bytes, rig1.shard.index.memory_bytes());
        assert_eq!(s.ram_segs_used, 1);
        assert_eq!(rig.put(b"a", b"b", 0), Response::Ok);
        assert_eq!(rig.shard.stats().index_used_slots, 1);
        assert_eq!(rig.del(b"a"), Response::Ok);
        assert_eq!(rig.shard.stats().index_used_slots, 0);
    }

    // Acceptance 14.
    #[test]
    fn overwrite_resets_freq_to_zero() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"v1", 0), Response::Ok);
        assert_eq!(slot_of(&rig, b"k").expect("slot").freq(), 0);
        for expected in 1..=3u8 {
            assert_eq!(rig.get(b"k"), Response::Value(b"v1".to_vec()));
            assert_eq!(slot_of(&rig, b"k").expect("slot").freq(), expected);
        }
        assert_eq!(rig.put(b"k", b"v2", 0), Response::Ok);
        let slot = slot_of(&rig, b"k").expect("slot");
        assert_eq!(slot.freq(), 0);
        assert_eq!(rig.get(b"k"), Response::Value(b"v2".to_vec()));
    }

    #[test]
    fn get_saturates_freq_at_freq_max() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        for _ in 0..6 {
            assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
        }
        assert_eq!(
            slot_of(&rig, b"k").expect("slot").freq(),
            crate::consts::FREQ_MAX
        );
    }

    // Section 8.2: a key in the "recently evicted" filter starts at freq 1,
    // both for a new slot and for an overwritten one.
    #[test]
    fn ghost_hit_gives_freq_one() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.shard.ghost.insert(hash(b"back"));
        assert_eq!(rig.put(b"back", b"v1", 0), Response::Ok);
        assert_eq!(slot_of(&rig, b"back").expect("slot").freq(), 1);
        for _ in 0..3 {
            assert_eq!(rig.get(b"back"), Response::Value(b"v1".to_vec()));
        }
        assert_eq!(rig.put(b"back", b"v2", 0), Response::Ok);
        assert_eq!(slot_of(&rig, b"back").expect("slot").freq(), 1);
        // A key not in the filter still starts at 0.
        assert_eq!(rig.put(b"fresh", b"v", 0), Response::Ok);
        assert_eq!(slot_of(&rig, b"fresh").expect("slot").freq(), 0);
    }

    #[test]
    fn ghost_follows_section_8_5() {
        let mut g = Ghost::new();
        let h = KeyHash(0x1234_5678_9ABC_DEF0);
        assert!(!g.contains(h));
        g.insert(h);
        assert!(g.contains(h));
        assert_eq!(Ghost::pos(h), (0x5678_9ABC_u32 % GHOST_SLOTS) as usize);
        assert_eq!(Ghost::value(h), 0xDEF0_1234);
        // Same position, other tag: a miss, and an insert overwrites.
        let other = KeyHash(0x1234_5678_9ABC_DEF1);
        assert_eq!(Ghost::pos(other), Ghost::pos(h));
        assert!(!g.contains(other));
        g.insert(other);
        assert!(g.contains(other));
        assert!(!g.contains(h));
        // Same position as hm + GHOST_SLOTS.
        let wrapped = KeyHash(h.0 + (u64::from(GHOST_SLOTS) << 16));
        assert_eq!(Ghost::pos(wrapped), Ghost::pos(h));
        // tag = 0 and hs = 0 is stored as 1 and still found.
        let zero = KeyHash(0x0000_0000_0042_0000);
        assert_eq!(Ghost::value(zero), 1);
        assert!(!g.contains(zero));
        g.insert(zero);
        assert!(g.contains(zero));
    }

    // Section 6.2 and D-13: in a shard with files, a cache slot whose record
    // is not in RAM is dropped by a PUT or DELETE with the same tag, without a
    // read. (A GET reads it: `cstream::write_tests`.) `Rig` opens only RAM-only
    // shards, so the flag is turned off after `open`.
    #[test]
    fn cold_cache_slots_with_the_tag_are_removed_by_writes() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.shard.cfg.ram_only = false;
        let probe = probe_of(hash(b"k"), Class::Cache);
        let cold = Addr::new(SegId(5), SEG_HDR).expect("valid address");
        rig.shard.index.insert(probe, cold, 0, 0).expect("room");
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        assert_eq!(slots_of(&rig, b"k").len(), 1);
        assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));

        rig.shard.index.insert(probe, cold, 0, 0).expect("room");
        assert_eq!(rig.del(b"k"), Response::Ok);
        assert_eq!(rig.shard.index.used_slots(), 0);
    }

    // Stage 2 spec, T-2.4: in a RAM-only shard a candidate for which
    // `SegTab::read` returns `None` (no RAM image) or `Err` (does not decode)
    // is skipped by GET, PUT and DELETE: never dropped, never counted, never a
    // panic. `check_invariants` reports it (T-2.6).
    #[test]
    fn unreadable_candidates_are_skipped_in_a_ram_only_shard() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"seed", b"x", 0), Response::Ok);
        let open = rig.shard.open_new.expect("open segment");
        let mut unreadable = vec![
            // A free RAM segment: no image, `None`.
            Addr::new(SegId(RAM_SEG_BASE + 3), SEG_HDR).expect("valid address"),
            // An id outside the RAM table: `None`.
            Addr::new(SegId(5), SEG_HDR).expect("valid address"),
            // Zeroed bytes at the end of the open segment: `Err`.
            Addr::new(open, crate::consts::SEG_SIZE - crate::consts::REC_ALIGN)
                .expect("valid address"),
        ];
        assert!(rig.shard.segs.read(unreadable[0]).is_none());
        assert!(rig.shard.segs.read(unreadable[1]).is_none());
        assert!(matches!(rig.shard.segs.read(unreadable[2]), Some(Err(_))));
        let probe = probe_of(hash(b"k"), Class::Cache);
        for &a in &unreadable {
            rig.shard.index.insert(probe, a, 0, 0).expect("room");
        }
        unreadable.sort();
        let addrs = |rig: &Rig| {
            let mut v: Vec<Addr> = slots_of(rig, b"k").iter().map(|s| s.addr()).collect();
            v.sort();
            v
        };

        assert_eq!(rig.get(b"k"), Response::NotFound);
        assert_eq!(addrs(&rig), unreadable, "GET keeps them");
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        let new = slot_of(&rig, b"k").expect("slot").addr();
        let mut with_new = unreadable.clone();
        with_new.push(new);
        with_new.sort();
        assert_eq!(addrs(&rig), with_new, "PUT keeps them");
        assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
        assert_eq!(rig.put(b"k", b"w", 0), Response::Ok);
        assert_eq!(rig.get(b"k"), Response::Value(b"w".to_vec()));
        assert_eq!(rig.del(b"k"), Response::Ok);
        assert_eq!(addrs(&rig), unreadable, "DELETE keeps them");
        assert_eq!(rig.get(b"k"), Response::NotFound);
        assert_eq!(rec_live(&rig, open), 1, "only the seed's slot points here");
    }

    // The address a new slot holds until its record is written can never be
    // the address of a record: no record fits at that offset. Segment 0 is a
    // real segment in a store with a file, so only the offset tells.
    #[test]
    fn placeholder_is_never_a_record_address() {
        let p = placeholder();
        assert!(!p.is_none());
        assert!(!p.seg().is_ram_only());
        assert!(p.offset() + encoded_len(KEY_MIN, 0, false) > SEG_SIZE);
    }

    /// A rig whose index has one primary bucket and may not add an overflow
    /// bucket: `PRIMARY_SLOTS` slots in all.
    fn tiny_index_rig() -> Rig {
        let mut c = cfg(RAM_SEGS_MIN);
        c.nbuckets = 1;
        let mut rig = Rig::new(c);
        rig.shard.index.limit_overflow_for_test(0);
        rig
    }

    /// Slots of a primary bucket (word 7 is the chain link).
    const PRIMARY_SLOTS: u32 = 7;

    // D-22: a PUT that needs a new slot when the index has none left
    // (`IndexFull`) gets ERR_FULL and changes nothing; the record fits in the
    // open segment. An overwrite needs no new slot and still works.
    #[test]
    fn index_full_put_is_err_full_and_changes_nothing() {
        let mut rig = tiny_index_rig();
        for i in 0..PRIMARY_SLOTS {
            assert_eq!(rig.put(format!("k{i}").as_bytes(), b"v", 0), Response::Ok);
        }
        assert_eq!(rig.shard.index.used_slots(), u64::from(PRIMARY_SLOTS));
        // A ghost hit would give the new slot freq 1: the filter is read too.
        rig.shard.ghost.insert(hash(b"new"));
        let before = snapshot(&rig);
        assert_eq!(rig.put(b"new", b"v", 0), Response::ErrFull);
        assert!(snapshot(&rig) == before, "IndexFull changed the shard");
        assert_eq!(rig.get(b"new"), Response::NotFound);

        assert_eq!(rig.put(b"k3", b"v2", 0), Response::Ok, "overwrite");
        assert_eq!(rig.get(b"k3"), Response::Value(b"v2".to_vec()));
        assert_eq!(rig.shard.index.used_slots(), u64::from(PRIMARY_SLOTS));
        // A free slot makes room again.
        assert_eq!(rig.del(b"k0"), Response::Ok);
        assert_eq!(rig.put(b"new", b"v", 0), Response::Ok);
        assert_eq!(rig.get(b"new"), Response::Value(b"v".to_vec()));
    }

    // D-22: a PUT refused for want of RAM, whose key would need a new
    // overflow bucket, leaves the index exactly as it was: the slot is not
    // taken (and given back) before the space is known. With eviction
    // (T-2.5) RAM stays full only when no segment can be freed: every key
    // written holds its lock. The keys fill whole buckets of one chain.
    #[test]
    fn ram_full_put_needing_an_overflow_bucket_changes_nothing() {
        let mut c = cfg(RAM_SEGS_MIN);
        c.nbuckets = 1;
        let mut rig = Rig::new(c);
        let v = value(VAL_MAX, 7);
        let key = |i: u32| format!("f{i:04}").into_bytes();
        let rec = encoded_len(5, VAL_MAX, false);
        let total = RAM_SEGS_MIN * ((crate::consts::SEG_SIZE - SEG_HDR) / rec);
        let keys = (total - 1) / PRIMARY_SLOTS * PRIMARY_SLOTS;
        for i in 0..keys {
            assert_eq!(rig.put(&key(i), &v, 0), Response::Ok);
            hold_lock(&mut rig, &key(i));
        }
        // Overwrites need no slot: they use up the rest of RAM.
        while rig.shard.has_room(rec) {
            assert_eq!(rig.put(&key(0), &v, 0), Response::Ok);
        }
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert!(rig.shard.urgent_victim().is_none());
        assert_eq!(rig.shard.index.used_slots(), u64::from(keys));
        assert_eq!(rig.shard.index.overflow_buckets(), keys / PRIMARY_SLOTS - 1);
        let before = snapshot(&rig);
        assert_eq!(rig.put(b"fnew_", &v, 0), Response::ErrFull);
        assert!(snapshot(&rig) == before, "ERR_FULL changed the index");
    }

    // D-22, the other order: the record of the refused PUT would open a new
    // segment. No segment is opened, sealed or queued and the segment counter
    // does not move: the next PUT that opens a segment is the same on a shard
    // that never saw the refused PUT.
    #[test]
    fn index_full_put_that_needs_a_new_segment_leaves_no_trace() {
        let mut probe = tiny_index_rig();
        let mut control = tiny_index_rig();
        let v = value(VAL_MAX, 4);
        let big = encoded_len(3, VAL_MAX, false);
        let room = |rig: &Rig| {
            let open = rig.shard.open_new.expect("open segment");
            crate::consts::SEG_SIZE - rig.shard.segs.meta(open).expect("in use").fill
        };
        for rig in [&mut probe, &mut control] {
            for i in 0..PRIMARY_SLOTS {
                assert_eq!(rig.put(format!("k{i}").as_bytes(), &v, 0), Response::Ok);
            }
            while room(rig) >= big {
                assert_eq!(rig.put(b"k0", &v, 0), Response::Ok);
            }
            assert!(rig.shard.segs.ram_free() > 0, "RAM is not the reason");
        }
        let open = probe.shard.open_new;
        assert!(snapshot(&probe) == snapshot(&control));

        assert_eq!(probe.put(b"new", &v, 0), Response::ErrFull);
        assert!(
            snapshot(&probe) == snapshot(&control),
            "IndexFull left a trace"
        );
        assert_eq!(probe.shard.open_new, open);

        // The next PUT opens a segment on both shards, with the same id,
        // header and sequence number.
        assert_eq!(probe.put(b"k1", &v, 0), Response::Ok);
        assert_eq!(control.put(b"k1", &v, 0), Response::Ok);
        assert_ne!(probe.shard.open_new, open);
        assert!(snapshot(&probe) == snapshot(&control));
    }

    /// Fills the RAM of a `tiny_index_rig` without ticks, so nothing is
    /// evicted on the way: `first` gets one record at the start, then the
    /// other primary keys are written over and over. Every queued segment is
    /// then free to evict; the oldest holds the live record of `first`.
    fn fill_tiny_rig(rig: &mut Rig, first: &[u8], v: &[u8]) {
        let rec = encoded_len(2, v.len(), false);
        assert_eq!(rig.put_no_tick(first, v, 0), Response::Ok);
        let mut i = 1;
        while rig.shard.has_room(rec) {
            assert_eq!(
                rig.put_no_tick(format!("k{i}").as_bytes(), v, 0),
                Response::Ok
            );
            i = (i % (PRIMARY_SLOTS - 1)) + 1;
        }
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert_eq!(rig.shard.index.used_slots(), u64::from(PRIMARY_SLOTS));
    }

    // T-2.5 with D-22: RAM is full but emergency eviction could free a
    // segment, and the index has no slot for the new key. The PUT is refused
    // before the eviction runs, so it leaves no trace: the shard equals one
    // that never saw it, and stays equal through the next PUT, which evicts.
    #[test]
    fn index_full_put_skips_the_emergency_eviction_and_leaves_no_trace() {
        let v = value(VAL_MAX, 5);
        let mut probe = tiny_index_rig();
        probe.shard.evict.keep_off = true;
        let mut control = tiny_index_rig();
        control.shard.evict.keep_off = true;
        fill_tiny_rig(&mut probe, b"k0", &v);
        fill_tiny_rig(&mut control, b"k0", &v);
        assert!(probe.shard.urgent_victim().is_some());
        let walked = probe.shard.evict.walked;
        assert!(snapshot(&probe) == snapshot(&control));

        assert_eq!(probe.put_no_tick(b"new", &v, 0), Response::ErrFull);
        assert_eq!(probe.shard.evict.walked, walked, "no segment was walked");
        assert!(
            snapshot(&probe) == snapshot(&control),
            "IndexFull left a trace"
        );

        assert_eq!(probe.put_no_tick(b"k3", &v, 0), Response::Ok);
        assert_eq!(control.put_no_tick(b"k3", &v, 0), Response::Ok);
        assert!(probe.shard.evict.walked > walked, "the overwrite evicted");
        assert!(snapshot(&probe) == snapshot(&control));
        assert_eq!(probe.get(b"new"), Response::NotFound);
    }

    // T-2.5: the emergency eviction run by an overwrite drops the key's old
    // record and its slot (freq 0, section 8.3). The PUT still stores the key,
    // in the slot the eviction freed, with freq 1 from the filter (section 8.2).
    #[test]
    fn overwrite_whose_old_record_the_emergency_eviction_drops_keeps_the_key() {
        let v = value(VAL_MAX, 6);
        let mut rig = tiny_index_rig();
        rig.shard.evict.keep_off = true;
        fill_tiny_rig(&mut rig, b"k0", &v);
        let old = slot_of(&rig, b"k0").expect("slot");
        assert_eq!(old.freq(), 0);
        let seg = old.addr().seg();
        assert_eq!(
            rig.shard.urgent_victim(),
            Some(crate::ram::Urgent::Queued(crate::ram::Area::New, seg))
        );
        let seq = rig.shard.segs.meta(seg).expect("in use").seg_seq;

        let w = value(VAL_MAX, 9);
        assert_eq!(rig.put_no_tick(b"k0", &w, 0), Response::Ok);
        // The segment was freed and opened again for the new record.
        assert_ne!(rig.shard.segs.meta(seg).expect("in use").seg_seq, seq);
        assert_eq!(rig.shard.open_new, Some(seg));
        let new = slot_of(&rig, b"k0").expect("slot");
        assert_eq!(new.freq(), 1, "ghost hit");
        assert_eq!(rig.shard.index.used_slots(), u64::from(PRIMARY_SLOTS));
        assert_eq!(rig.get(b"k0"), Response::Value(w));
    }

    // Section 6.2: "compare keys" compares the group bit of the record too. A
    // cache slot pointing at a durable record with the same key bytes is not
    // the cache key's record.
    #[test]
    fn key_compare_includes_the_record_group() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"seed", b"x", 0), Response::Ok);
        let seg = rig.shard.open_new.expect("open segment");
        let durable = RecordSpec {
            lsn: 1,
            epoch: 0,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: b"k",
            value: b"durable",
        };
        let addr = rig.shard.segs.append(seg, &durable).expect("room");
        let probe = probe_of(hash(b"k"), Class::Cache);
        rig.shard.index.insert(probe, addr, 0, 0).expect("room");

        assert_eq!(rig.get(b"k"), Response::NotFound);
        assert_eq!(rig.put(b"k", b"cache", 0), Response::Ok);
        let slots = slots_of(&rig, b"k");
        assert_eq!(slots.len(), 2, "the durable record's slot was not replaced");
        assert!(slots.iter().any(|s| s.addr() == addr));
        assert_eq!(rig.get(b"k"), Response::Value(b"cache".to_vec()));
        assert_eq!(rig.del(b"k"), Response::Ok);
        assert_eq!(slots_of(&rig, b"k").len(), 1, "DELETE also leaves it");
    }

    // A second slot for the same key (INV-8 forbids it) is removed by the next
    // PUT rather than repointed, so the PUT leaves one slot.
    #[test]
    fn put_heals_a_duplicate_slot_for_the_key() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"v1", 0), Response::Ok);
        let first = slot_of(&rig, b"k").expect("slot");
        let probe = probe_of(hash(b"k"), Class::Cache);
        rig.shard
            .index
            .insert(probe, first.addr(), first.span(), 0)
            .expect("room");
        assert_eq!(slots_of(&rig, b"k").len(), 2);
        assert_eq!(rig.put(b"k", b"v2", 0), Response::Ok);
        assert_eq!(slots_of(&rig, b"k").len(), 1);
        assert_eq!(rig.get(b"k"), Response::Value(b"v2".to_vec()));
    }

    #[test]
    fn lock_key_packs_bucket_tag_and_group() {
        let base = lock_key(7, 0x1234, Class::Cache);
        assert_eq!(base, (7 << 32) | (0x1234 << 8));
        assert_eq!(lock_key(7, 0x1234, Class::Durable), base | 1);
        assert_ne!(lock_key(8, 0x1234, Class::Cache), base);
        assert_ne!(lock_key(7, 0x1235, Class::Cache), base);
        assert_eq!(
            lock_key(u32::MAX, u16::MAX, Class::Durable),
            (u64::from(u32::MAX) << 32) | (0xFFFF << 8) | 1
        );
        let mut locks = KeyLocks::new();
        assert!(!locks.is_held(base));
        locks.queues.insert(base, VecDeque::new());
        assert!(locks.is_held(base));
        assert!(!locks.is_held(base | 1));
        let id = OpId { index: 1, gen: 2 };
        locks.queues.entry(base).or_default().push_back(id);
        assert_eq!(locks.queues[&base].front(), Some(&id));
    }
}

/// The durable group: T-3.3. The test feeds `WriteDone` and `SyncDone` itself.
#[cfg(test)]
mod durable_tests {
    use super::*;
    use crate::api::{Event, IoError};
    use crate::consts::{BLOCK, RAM_FREE_MIN, RAM_SEGS_MIN_SSD, SEG_HDR};
    use crate::record::{walk_segment, WalkStop};
    use crate::segtab::SegImage;
    use crate::shard::testkit::*;

    fn value_of(text: &str) -> Response {
        Response::Value(text.as_bytes().to_vec())
    }

    fn cput(key: &[u8], value: &[u8]) -> Op {
        Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s: 0,
        }
    }

    fn cget(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    /// The records of the D0 segments with an image, in segment order:
    /// (lsn, epoch, tombstone, expire_at, key).
    fn d0_records(rig: &D0Rig) -> Vec<(Lsn, u32, bool, u32, Vec<u8>)> {
        let mut found = Vec::new();
        for seg in rig.shard.segs.ssd_ids_in_use() {
            let meta = rig.shard.segs.meta(seg).expect("in use");
            let Some(image) = &meta.image else { continue };
            let crc = rig.shard.segs.record_crc();
            let stop = walk_segment(image.bytes(), SEG_HDR, crc, |_, r| {
                found.push((r.lsn, r.epoch, r.tombstone, r.expire_at, r.key.to_vec()));
                true
            });
            assert_eq!(stop, WalkStop::End);
        }
        found
    }

    /// Takes free SSD segments away until `left` remain.
    fn leave_free(rig: &mut D0Rig, left: u32) {
        rig.leave_free(left);
    }

    /// Both epochs a segment header can take are the shard's (review T-3.1).
    fn assert_one_epoch(rig: &mut D0Rig) {
        assert_eq!(rig.shard.epoch, EPOCH);
        let seg = rig.shard.segs.alloc_ram(Stream::RamNew, rig.now);
        let Some(seg) = seg else { return };
        let image = rig.shard.segs.meta(seg).and_then(|m| m.image.as_ref());
        let header = crate::record::decode_seg_header(image.expect("image").bytes());
        assert_eq!(header.map(|h| h.epoch), Ok(EPOCH));
        rig.shard.segs.free_ram(seg);
    }

    // Acceptance 1.
    #[test]
    fn put_is_answered_once_and_only_after_sync_done() {
        let mut rig = D0Rig::new();
        let id = rig.send(dput(b"k", b"v", 0));
        assert!(rig.replies.is_empty());
        assert!(rig.io.is_empty(), "handle alone starts no commit");
        rig.tick();
        assert!(matches!(rig.io.front(), Some(Io::Write { .. })));
        assert!(rig.replies.is_empty());
        // No slot before the commit is over (INV-18).
        assert_eq!(rig.shard.index.used_slots(), 0);
        assert!(rig.step(), "WriteDone");
        assert!(matches!(rig.io.front(), Some(Io::Sync { .. })));
        assert!(rig.replies.is_empty());
        assert_eq!(rig.shard.index.used_slots(), 0);
        assert!(rig.step(), "SyncDone");
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert_eq!(rig.shard.index.used_slots(), 1);
        assert!(!rig.step());
        assert!(rig.replies.is_empty());
        assert_eq!(rig.req(dget(b"k")), value_of("v"));
        assert!(rig.shard.ops.is_empty() && rig.shard.locks.queues.is_empty());
    }

    // Acceptance 2, and the order of a longer queue with writes in it.
    #[test]
    fn requests_on_a_held_key_wait_and_run_in_arrival_order() {
        let mut rig = D0Rig::new();
        let a = rig.send(dput(b"k", b"one", 0));
        rig.tick();
        let b = rig.send(dget(b"k"));
        let c = rig.send_on(CONN + 1, dput(b"k", b"two", 0));
        let d = rig.send(dget(b"k"));
        let e = rig.send(ddel(b"k"));
        let f = rig.send(dget(b"k"));
        let g = rig.send(dput(b"k", b"three", 0));
        let h = rig.send(dget(b"k"));
        assert!(rig.replies.is_empty());
        assert_eq!(rig.next_lsn(), 2, "a queued write has no LSN yet");
        // A request on another key does not wait.
        let other = rig.send(dget(b"other"));
        assert_eq!(rig.take_replies(), [(other, Response::NotFound)]);
        rig.step();
        rig.step();
        // The first commit: the PUT, then the GET behind it, no further.
        assert_eq!(
            rig.take_replies(),
            [(a, Response::Ok), (b, value_of("one"))]
        );
        rig.settle();
        assert_eq!(
            rig.take_replies(),
            [
                (c, Response::Ok),
                (d, value_of("two")),
                (e, Response::Ok),
                (f, Response::NotFound),
                (g, Response::Ok),
                (h, value_of("three")),
            ]
        );
        assert!(rig.shard.ops.is_empty() && rig.shard.locks.queues.is_empty());
    }

    // Acceptance 3.
    #[test]
    fn two_puts_on_a_key_leave_the_second_value_and_one_slot() {
        let mut rig = D0Rig::new();
        let a = rig.send(dput(b"k", b"first", 0));
        let b = rig.send(dput(b"k", b"second", 0));
        rig.settle();
        assert_eq!(rig.take_replies(), [(a, Response::Ok), (b, Response::Ok)]);
        assert_eq!(rig.req(dget(b"k")), value_of("second"));
        assert_eq!(rig.shard.index.used_slots(), 1);
        let live = rig.shard.segs.meta(SegId(0)).expect("open").rec_live;
        assert_eq!(live, 1);
    }

    // The install puts the read counter back to 0.
    #[test]
    fn install_resets_freq() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"1", 0)), Response::Ok);
        assert_eq!(rig.req(dget(b"k")), value_of("1"));
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"k"), Class::Durable);
        let freq = |rig: &D0Rig| {
            rig.shard
                .index
                .candidates(probe)
                .iter()
                .next()
                .map(Slot::freq)
        };
        assert_eq!(freq(&rig), Some(1));
        // Not even a hit in the "recently evicted" filter counts here.
        rig.shard
            .ghost
            .insert(key_hash_of(SEED, Class::Durable, b"k"));
        assert_eq!(rig.req(dput(b"k", b"2", 0)), Response::Ok);
        assert_eq!(freq(&rig), Some(0));
    }

    // Acceptance 4, and what arrives during a commit goes in the next one.
    #[test]
    fn puts_of_different_keys_share_a_commit() {
        let mut rig = D0Rig::new();
        for k in [b"a", b"b", b"c"] {
            rig.send(dput(k, b"v", 0));
        }
        rig.tick();
        assert_eq!(rig.io.len(), 1, "one Write");
        let late = rig.send(dput(b"d", b"v", 0));
        rig.tick();
        assert_eq!(rig.io.len(), 1, "one commit at a time");
        assert_eq!(rig.shard.stats.commits, 1);
        assert_eq!(rig.shard.stats.commit_records, 3);
        rig.step();
        // The next commit starts within the `handle` of `SyncDone`.
        let Some(Io::Sync { io, covers }) = rig.io.pop_front() else {
            panic!("no Sync");
        };
        rig.disk.unsynced.retain(|b| !covers.contains(b));
        rig.event(Event::SyncDone { io, result: Ok(()) });
        assert_eq!(rig.take_replies().len(), 3);
        assert_eq!(rig.io.len(), 1);
        assert_eq!(rig.shard.stats.commits, 2);
        rig.settle();
        assert_eq!(rig.take_replies(), [(late, Response::Ok)]);
        assert_eq!(rig.shard.stats.commit_records, 4);
    }

    // Acceptance 5 and 6.
    #[test]
    fn delete_is_logged_and_ok_whether_or_not_the_key_exists() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"v", 0)), Response::Ok);
        assert_eq!(rig.req(ddel(b"k")), Response::Ok);
        assert_eq!(rig.req(dget(b"k")), Response::NotFound);
        assert_eq!(rig.req(ddel(b"never")), Response::Ok);
        assert_eq!(
            d0_records(&rig),
            [
                (1, EPOCH, false, 0, b"k".to_vec()),
                (2, EPOCH, true, 0, b"k".to_vec()),
                (3, EPOCH, true, 0, b"never".to_vec()),
            ]
        );
        assert_eq!(rig.shard.index.used_slots(), 0);
        let stats = &rig.shard.stats;
        assert_eq!((stats.put_durable, stats.delete_durable), (1, 2));
        assert_eq!((stats.get_durable, stats.miss_durable), (1, 1));
        assert_eq!(rig.shard.segs.meta(SegId(0)).expect("open").rec_live, 0);
    }

    // Acceptance 7, and a cache command does not wait for a durable one.
    #[test]
    fn the_groups_are_two_name_spaces_with_their_own_locks() {
        let mut rig = D0Rig::new();
        let d = rig.send(dput(b"k", b"durable", 0));
        rig.tick();
        let c = rig.send(cput(b"k", b"cache"));
        let g = rig.send(cget(b"k"));
        assert_eq!(
            rig.take_replies(),
            [(c, Response::Ok), (g, value_of("cache"))]
        );
        rig.settle();
        assert_eq!(rig.take_replies(), [(d, Response::Ok)]);
        assert_eq!(rig.req(dget(b"k")), value_of("durable"));
        assert_eq!(rig.req(cget(b"k")), value_of("cache"));
        // The cache record carries the epoch of the run.
        let probe = probe_of(key_hash_of(SEED, Class::Cache, b"k"), Class::Cache);
        let slot = rig
            .shard
            .index
            .candidates(probe)
            .iter()
            .next()
            .expect("slot");
        let rec = rig
            .shard
            .segs
            .read(slot.addr())
            .expect("image")
            .expect("valid");
        assert_eq!(rec.epoch, EPOCH);
        // Deleting one leaves the other.
        assert_eq!(rig.req(ddel(b"k")), Response::Ok);
        assert_eq!(rig.req(cget(b"k")), value_of("cache"));
    }

    // Acceptance 8, for a waiting write and for a queued one.
    #[test]
    fn a_closed_connection_gets_no_reply_but_its_writes_go_through() {
        let mut rig = D0Rig::new();
        rig.send_on(8, dput(b"k", b"one", 0));
        rig.send_on(8, dput(b"k", b"two", 0));
        let other = rig.send_on(9, dput(b"j", b"kept", 0));
        rig.tick();
        rig.event(Event::ConnClosed { conn: 8 });
        rig.settle();
        assert_eq!(rig.take_replies(), [(other, Response::Ok)]);
        assert_eq!(rig.req(dget(b"k")), value_of("two"));
        assert_eq!(rig.shard.stats.put_durable, 3);
    }

    // Acceptance 9.
    #[test]
    fn free_segments_at_the_reserve_refuse_durable_writes() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"v", 0)), Response::Ok);
        let put_level = rig.shard.segs.reserve_put();
        assert_eq!(put_level, 14);
        leave_free(&mut rig, put_level + 1);
        assert_eq!(rig.req(dput(b"k", b"w", 0)), Response::Ok);
        assert_eq!(rig.shard.stats.full_ssd, 0);
        leave_free(&mut rig, put_level);
        let lsn = rig.next_lsn();
        // Refused within `handle`.
        let id = rig.send(dput(b"k", b"x", 0));
        assert_eq!(rig.take_replies(), [(id, Response::ErrFull)]);
        assert_eq!(rig.next_lsn(), lsn);
        assert_eq!(d0_records(&rig).len(), 2);
        assert_eq!(rig.shard.stats.full_ssd, 1);
        assert_eq!(rig.shard.stats.put_durable, 2);
        assert!(rig.shard.locks.queues.is_empty());
        assert_eq!(rig.req(dget(b"k")), value_of("w"));
        assert_eq!(rig.req(ddel(b"k")), Response::Ok);
        leave_free(&mut rig, put_level - 1);
        assert_eq!(rig.req(ddel(b"k")), Response::Ok);
        assert_eq!(rig.shard.stats.full_ssd, 1);
        let lsn = rig.next_lsn();
        assert_eq!(rig.shard.segs.reserve_delete(), put_level - 2);
        leave_free(&mut rig, put_level - 2);
        assert_eq!(rig.req(ddel(b"k")), Response::ErrFull);
        assert_eq!(rig.next_lsn(), lsn);
        assert_eq!(rig.shard.stats.full_ssd, 2);
        assert_eq!(rig.shard.stats.delete_durable, 2);
        assert!(rig.shard.locks.queues.is_empty());
        assert_eq!(rig.req(dget(b"k")), Response::NotFound);
    }

    // The threshold applies when the write starts, not when it arrives, and a
    // refusal in the queue lets the next request run.
    #[test]
    fn a_queued_write_is_refused_when_its_turn_comes() {
        let mut rig = D0Rig::new();
        let a = rig.send(dput(b"k", b"one", 0));
        let b = rig.send(dput(b"k", b"two", 0));
        let c = rig.send(dget(b"k"));
        rig.tick();
        let level = rig.shard.segs.reserve_put();
        leave_free(&mut rig, level);
        rig.settle();
        assert_eq!(
            rig.take_replies(),
            [
                (a, Response::Ok),
                (b, Response::ErrFull),
                (c, value_of("one"))
            ]
        );
        assert!(rig.shard.ops.is_empty() && rig.shard.locks.queues.is_empty());
    }

    // Acceptance 10.
    #[test]
    fn ttl_expires() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"v", 5)), Response::Ok);
        rig.now = at(1004);
        assert_eq!(rig.req(dget(b"k")), value_of("v"));
        rig.now = at(1005);
        assert_eq!(rig.req(dget(b"k")), Response::NotFound);
        // The slot went with it.
        assert_eq!(rig.shard.index.used_slots(), 0);
    }

    // Acceptance 11.
    #[test]
    fn stage43_full_of_uncommitted_d0_refuses_only_writes_needing_a_segment() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let big = vec![7u8; VAL_MAX];
        let refused = (0..)
            .find_map(|i| {
                let key = format!("key{i:05}");
                let lsn = rig.next_lsn();
                let id = rig.send(dput(key.as_bytes(), &big, 0));
                let replies = rig.take_replies();
                if replies.is_empty() {
                    return None;
                }
                assert_eq!(replies, [(id, Response::ErrFull)]);
                assert_eq!(rig.next_lsn(), lsn);
                Some(key)
            })
            .unwrap();
        assert_eq!(rig.shard.segs.ram_used(), RAM_SEGS_MIN_SSD);
        assert_eq!(rig.shard.d0_closing.len(), RAM_SEGS_MIN_SSD as usize - 1);
        assert!(rig.shard.new_area.is_empty());
        assert!(rig.shard.segs.ssd_free() > rig.shard.segs.reserve_put());
        assert_eq!(rig.shard.stats.full_ssd, 0);
        let id = rig.send(cput(b"cache", b"v"));
        assert_eq!(rig.take_replies(), [(id, Response::ErrFull)]);
        // The open segment can still accept a small record without eviction.
        let id = rig.send(ddel(refused.as_bytes()));
        assert!(rig.take_replies().is_empty());
        assert!(rig.next_lsn() > 1);
        rig.settle();
        let replies = rig.take_replies();
        assert!(replies.iter().all(|(_, resp)| *resp == Response::Ok));
        assert!(replies.contains(&(id, Response::Ok)));
        assert_one_epoch(&mut rig);
        rig.unchecked = false;
        assert_eq!(rig.req(dget(refused.as_bytes())), Response::NotFound);
        rig.check();
    }

    #[test]
    fn durable_put_refused_for_ram_does_not_allocate_index_overflow() {
        let mut config = cfg(RAM_SEGS_MIN_SSD);
        config.nbuckets = 2;
        let mut rig = D0Rig::with(config, SSD_SEGS);
        let key_in = |bucket| {
            (0u32..).map(|i| format!("key-{i:05}")).filter(move |key| {
                key_hash_of(SEED, Class::Durable, key.as_bytes()).bucket(2) == bucket
            })
        };

        // Fill one primary bucket. The other remains empty while it receives
        // enough uncommitted writes to consume all the RAM.
        let mut target_keys = key_in(0);
        for key in target_keys.by_ref().take(crate::consts::SLOTS_PER_BUCKET) {
            assert_eq!(rig.req(dput(key.as_bytes(), b"v", 0)), Response::Ok);
        }
        let initial_bytes = rig.shard.index.memory_bytes();
        let big = vec![7; VAL_MAX];
        let mut tags = std::collections::BTreeSet::new();
        rig.unchecked = true;
        for key in key_in(1) {
            if !tags.insert(key_hash_of(SEED, Class::Durable, key.as_bytes()).tag()) {
                continue;
            }
            let req = rig.send(dput(key.as_bytes(), &big, 0));
            let replies = rig.take_replies();
            if !replies.is_empty() {
                assert_eq!(replies, [(req, Response::ErrFull)]);
                break;
            }
        }
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert!(rig.shard.new_area.is_empty());
        assert!(rig.shard.segs.ssd_free() > rig.shard.segs.reserve_put());
        assert_eq!(rig.shard.index.memory_bytes(), initial_bytes);
        let before = rig.next_lsn();
        let key = target_keys.next().unwrap();
        let req = rig.send(dput(key.as_bytes(), &big, 0));
        assert_eq!(rig.take_replies(), [(req, Response::ErrFull)]);
        assert_eq!(rig.next_lsn(), before);
        assert_eq!(rig.shard.index.memory_bytes(), initial_bytes);
        rig.check();
    }

    // RAM full of cache records: the PUT that needs a segment evicts one
    // (section 8.1), and the cache PUTs before left no placeholder in segment 0.
    #[test]
    fn a_durable_put_takes_ram_from_the_cache() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let big = vec![7u8; VAL_MAX];
        let mut i = 0u32;
        // No tick, so nothing is evicted ahead of need.
        while rig.shard.segs.ram_free() > 0 {
            rig.send(cput(format!("c{i}").as_bytes(), &big));
            i += 1;
        }
        rig.take_replies();
        let before = rig.shard.index.used_slots();
        let id = rig.send(dput(b"k", b"v", 0));
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert!(rig.shard.index.used_slots() < before);
        rig.unchecked = false;
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert_eq!(rig.req(dget(b"k")), value_of("v"));
        rig.shard
            .index
            .for_each_slot(|_, s| assert_ne!(s.addr(), placeholder()));
    }

    // Acceptance 12.
    #[test]
    fn the_deadline_counts_from_the_arrival_not_from_the_run() {
        let mut rig = D0Rig::new();
        rig.now = at(1000);
        rig.send(dput(b"k", b"one", 0));
        rig.tick();
        rig.send(dput(b"k", b"two", 10));
        rig.now = at(1100);
        rig.settle();
        assert_eq!(rig.take_replies().len(), 2);
        let recs = d0_records(&rig);
        assert_eq!((recs[1].0, recs[1].3), (2, 1010));
        rig.now = at(1101);
        assert_eq!(rig.req(dget(b"k")), Response::NotFound);
    }

    // The deadline uses store time, and a queued GET the time of its reply.
    #[test]
    fn a_queued_get_checks_the_deadline_when_it_is_answered() {
        let mut rig = D0Rig::new();
        rig.now = at(2000);
        assert_eq!(rig.req(dget(b"k")), Response::NotFound);
        rig.now = at(1500); // The clock goes back; store time does not.
        rig.send(dput(b"k", b"v", 10));
        let get = rig.send(dget(b"k"));
        rig.tick();
        rig.now = at(2010);
        rig.settle();
        assert_eq!(rig.take_replies()[1], (get, Response::NotFound));
        assert_eq!(d0_records(&rig)[0].3, 2010);
    }

    // Acceptance 13.
    #[test]
    fn shutdown_finishes_what_arrived_before_it() {
        let mut rig = D0Rig::new();
        let put = rig.send(dput(b"k", b"v", 0));
        rig.tick();
        let get = rig.send(dget(b"k"));
        // A write that is not even in a commit yet, and one still queued.
        let late = rig.send(dput(b"j", b"w", 0));
        let queued = rig.send(ddel(b"j"));
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        let refused = rig.send(dget(b"k"));
        assert_eq!(rig.take_replies(), [(refused, Response::ErrShuttingDown)]);
        rig.event(Event::Shutdown);
        rig.step();
        assert!(rig.others.is_empty(), "{:?}", rig.others);
        rig.step();
        assert_eq!(
            rig.take_replies(),
            [(put, Response::Ok), (get, value_of("v"))]
        );
        assert_eq!(rig.shard.phase(), Phase::Draining);
        rig.settle();
        assert_eq!(
            rig.take_replies(),
            [(late, Response::Ok), (queued, Response::Ok)]
        );
        assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
        assert_eq!(rig.shard.phase(), Phase::Stopped);
        rig.event(Event::Shutdown);
        rig.tick();
        assert_eq!(rig.others.len(), 1);
    }

    #[test]
    fn shutdown_of_an_idle_file_shard_waits_for_its_checkpoint() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"v", 0)), Response::Ok);
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(rig.others.is_empty());
        rig.settle();
        assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
    }

    // Acceptance 14, and a completion of the wrong kind.
    #[test]
    fn a_failed_write_or_sync_is_fatal() {
        for (steps, wrong_kind) in [(0, false), (1, false), (0, true), (1, true)] {
            let mut rig = D0Rig::new();
            rig.send(dput(b"k", b"v", 0));
            rig.send(dget(b"k"));
            rig.tick();
            for _ in 0..steps {
                rig.step();
            }
            let result = if wrong_kind {
                Ok(())
            } else {
                Err(IoError::Os(5))
            };
            let ev = match rig.io.pop_front() {
                Some(Io::Write { io, .. }) if !wrong_kind => Event::WriteDone { io, result },
                Some(Io::Sync { io, .. }) if wrong_kind => Event::WriteDone { io, result },
                Some(Io::Write { io, .. } | Io::Sync { io, .. }) => Event::SyncDone { io, result },
                _ => panic!("no write or sync after {steps} steps"),
            };
            rig.unchecked = true;
            rig.event(ev);
            assert!(
                matches!(rig.others.as_slice(), [Action::Fatal { .. }]),
                "{:?}",
                rig.others
            );
            assert_eq!(rig.shard.phase(), Phase::Stopped);
            rig.send(dget(b"k"));
            rig.settle();
            assert!(rig.replies.is_empty(), "{:?}", rig.replies);
            assert_eq!(rig.others.len(), 1);
        }
    }

    // Completions of ids the shard does not wait for change nothing.
    #[test]
    fn unknown_completions_are_ignored() {
        let mut rig = D0Rig::new();
        let id = rig.send(dput(b"k", b"v", 0));
        rig.tick();
        for result in [Ok(()), Err(IoError::Os(5))] {
            let io = crate::api::IoId(999);
            rig.event(Event::SyncDone {
                io,
                result: result.clone(),
            });
            rig.event(Event::WriteDone { io, result });
        }
        assert!(rig.replies.is_empty() && rig.others.is_empty());
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
    }

    // Acceptance 15.
    #[test]
    fn stage43_durable_d0_image_is_evicted_without_a_write() {
        let mut rig = D0Rig::new();
        let big = vec![3u8; VAL_MAX];
        rig.fill_first_segment();
        let origin = SegId(0);
        let before = rig.shard.segs.meta(origin).unwrap().clone();
        assert!(matches!(before.image, Some(SegImage::Frozen(_))));
        assert_eq!(rig.shard.new_area.ids(), [origin]);
        while rig.shard.segs.ram_free() >= RAM_FREE_MIN {
            let seg = rig.shard.segs.alloc_ram(Stream::RamNew, rig.now).unwrap();
            rig.shard.segs.seal(seg);
            rig.shard.new_area.push_back(seg);
        }
        let before_stats = rig.shard.stats.clone();
        while rig.shard.segs.meta(origin).unwrap().image.is_some() {
            let mut out = Vec::new();
            rig.shard.tick(rig.now, &mut out);
            assert!(out
                .iter()
                .all(|action| matches!(action, Action::WakeAt { .. })));
            assert!(!rig.shard.new_area.ids().contains(&origin));
            assert!(rig.shard.segs.ram_free() >= RAM_FREE_MIN || rig.shard.eviction_pending());
        }
        let after = rig.shard.segs.meta(origin).unwrap();
        assert_eq!(
            (after.state, after.durable, after.rec_live),
            (SegState::Sealed, before.durable, before.rec_live)
        );
        assert_eq!(rig.shard.stats.ram_drop_cold, before_stats.ram_drop_cold);
        assert_eq!(
            rig.shard.stats.ram_drop_expired,
            before_stats.ram_drop_expired
        );
        assert_eq!(
            rig.req(dget(b"fill0000")),
            Response::Value(vec![9; big.len()])
        );
        rig.check();
    }

    // Section 10.3: a sealed segment waits for the sync that covers its end,
    // unless its last commit was over before it was sealed.
    #[test]
    fn a_sealed_segment_joins_the_new_area_once_durable() {
        let mut rig = D0Rig::new();
        let big = vec![3u8; VAL_MAX];
        let mut i = 0u32;
        // One batch over two segments: segment 0 is sealed before any commit.
        while rig.shard.d0.as_ref().and_then(|d| d.open_seg()) != Some(SegId(1)) {
            rig.send(dput(format!("a{i}").as_bytes(), &big, 0));
            i += 1;
        }
        assert_eq!(rig.shard.d0_closing, [SegId(0)]);
        rig.tick();
        assert_eq!(rig.io.len(), 2, "two Writes");
        rig.step();
        rig.step();
        assert!(rig.shard.new_area.is_empty());
        rig.step();
        assert_eq!(rig.shard.new_area.ids(), [SegId(0)]);
        assert!(rig.shard.d0_closing.is_empty());
        assert_eq!(rig.take_replies().len(), i as usize);
        // Segment 1 is durable to its last byte when a record that does not
        // fit seals it.
        while rig.shard.d0.as_ref().and_then(|d| d.open_seg()) == Some(SegId(1)) {
            rig.settle();
            rig.send(dput(format!("a{i}").as_bytes(), &big, 0));
            i += 1;
        }
        assert_eq!(rig.shard.new_area.ids(), [SegId(0), SegId(1)]);
        assert!(rig.shard.d0_closing.is_empty());
        rig.settle();
        assert_eq!(rig.shard.stats.segs_opened, 3);
    }

    #[test]
    fn stage43_a_queue_of_only_d0_images_has_an_eviction_victim() {
        let mut rig = D0Rig::new();
        rig.fill_first_segment();
        let origin = SegId(0);
        let victim = rig
            .shard
            .urgent_victim()
            .expect("a sealed, durable D0 image");
        assert_eq!(
            victim,
            crate::ram::Urgent::Queued(crate::ram::Area::New, origin)
        );
        rig.shard.evict_urgent(victim, rig.now, &mut Vec::new());
        assert!(rig.shard.new_area.is_empty());
        assert!(rig.shard.segs.meta(origin).unwrap().image.is_none());
        assert_eq!(
            rig.req(dget(b"fill0000")),
            Response::Value(vec![9; VAL_MAX])
        );
        rig.check();
    }

    // Acceptance 16.
    #[test]
    fn stats_count_the_durable_group() {
        let mut rig = D0Rig::new();
        rig.send(dput(b"key", b"value", 0));
        rig.tick();
        let Some(Io::Write { data, .. }) = rig.io.front() else {
            panic!("no Write");
        };
        let written = data.len() as u64;
        rig.settle();
        rig.take_replies();
        assert_eq!(rig.req(dget(b"key")), value_of("value"));
        let Response::Stats(text) = rig.req(Op::Stats) else {
            panic!("no text");
        };
        let get = |name: &str| -> u64 {
            let line = text
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{name}=")));
            line.expect(name).parse().expect("decimal")
        };
        assert_eq!(get("put_durable"), 1);
        assert_eq!(get("commits"), 1);
        assert_eq!(get("commit_records"), 1);
        assert_eq!(get("ssd_bytes_d0"), written);
        assert_eq!(written, u64::from(BLOCK));
        let rec = u64::from(encoded_len(3, 5, false));
        let header = u64::from(SEG_HDR);
        assert_eq!(get("commit_pad_bytes"), written - header - rec);
        assert_eq!(get("client_bytes_durable"), 8);
        assert_eq!(get("hit_ram_durable"), 1);
        assert_eq!(get("get_durable"), 1);
        assert_eq!(get("segs_opened"), 1);
        assert_eq!(get("segs_freed"), 0);
        assert_eq!(get("segs_free"), u64::from(SSD_SEGS) - 2);
        assert_eq!((get("put_cache"), get("get_cache")), (0, 0));
        // The second commit has no segment header in it.
        assert_eq!(rig.req(dput(b"key", b"value", 0)), Response::Ok);
        assert_eq!(
            rig.shard.stats.commit_pad_bytes,
            2 * u64::from(BLOCK) - header - 2 * rec
        );
    }

    /// A rig whose index holds seven slots in all.
    fn tiny_index() -> D0Rig {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 1;
        let mut rig = D0Rig::with(c, SSD_SEGS);
        rig.shard.index.limit_overflow_for_test(0);
        rig
    }

    // D-22 for the durable group: with no slot left the PUT is refused before
    // its record is in the log, so recovery cannot bring it back (INV-6).
    #[test]
    fn a_full_index_refuses_the_put_before_the_append() {
        let mut rig = tiny_index();
        for k in 0..7u8 {
            assert_eq!(rig.req(dput(&[k], b"v", 0)), Response::Ok);
        }
        let lsn = rig.next_lsn();
        assert_eq!(rig.req(dput(b"new", b"v", 0)), Response::ErrFull);
        assert_eq!(rig.next_lsn(), lsn);
        assert!(rig.shard.locks.queues.is_empty());
        assert_eq!(rig.shard.stats.full_ssd, 0);
        // An overwrite and a DELETE need no slot.
        assert_eq!(rig.req(dput(&[3], b"w", 0)), Response::Ok);
        assert_eq!(rig.req(ddel(&[4])), Response::Ok);
        assert_eq!(rig.req(dput(b"new", b"v", 0)), Response::Ok);
    }

    // The last slot can go to another write while the commit runs. The record is
    // then durable: neither OK nor ERR_FULL is true, so the shard stops.
    #[test]
    fn a_slot_lost_during_the_commit_is_fatal_and_not_a_false_reply() {
        let mut rig = tiny_index();
        for k in 0..6u8 {
            assert_eq!(rig.req(dput(&[k], b"v", 0)), Response::Ok);
        }
        let a = rig.send(dput(b"a", b"v", 0));
        rig.send(dput(b"b", b"v", 0));
        rig.unchecked = true;
        rig.settle();
        assert_eq!(rig.take_replies(), [(a, Response::Ok)]);
        assert!(matches!(rig.others.as_slice(), [Action::Fatal { .. }]));
        assert!(rig.io.is_empty());
    }

    // Two keys with the same bucket and tag share a lock but not a record.
    #[test]
    fn keys_with_the_same_tag_do_not_replace_each_other() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 1;
        let mut seen: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
        let mut i = 0u32;
        let (a, b) = loop {
            let key = format!("key-{i}").into_bytes();
            let tag = key_hash_of(SEED, Class::Durable, &key).tag();
            if let Some(first) = seen.insert(tag, key.clone()) {
                break (first, key);
            }
            i += 1;
        };
        let mut rig = D0Rig::with(c, SSD_SEGS);
        rig.send(dput(&a, b"va", 0));
        rig.send(dput(&b, b"vb", 0));
        assert_eq!(rig.next_lsn(), 2, "the second waits for the lock");
        rig.settle();
        rig.take_replies();
        assert_eq!(rig.req(dget(&a)), value_of("va"));
        assert_eq!(rig.req(dget(&b)), value_of("vb"));
        assert_eq!(rig.req(ddel(&a)), Response::Ok);
        assert_eq!(rig.req(dget(&a)), Response::NotFound);
        assert_eq!(rig.req(dget(&b)), value_of("vb"));
    }

    #[test]
    fn op_table_ids_are_not_reused() {
        let mut t = OpTable::new();
        let queued = || {
            Pending::Queued(Request {
                conn: None,
                req_id: 0,
                op: Op::Stats,
                arrived: at(0),
            })
        };
        let a = t.insert(queued());
        let b = t.insert(queued());
        assert_eq!(t.len(), 2);
        assert!(t.remove(a).is_some());
        assert!(t.remove(a).is_none() && t.get(a).is_none());
        let c = t.insert(queued());
        assert_ne!(a, c);
        assert!(t.get_mut(a).is_none() && t.get(b).is_some() && t.get(c).is_some());
        assert_eq!(t.iter().count(), 2);
    }
}

// T-4.1: GET of a record that is only on the SSD. The records of the first D0
// segment are made cold with `D0Rig::go_cold`; the disk is a `MemDisk`.
#[cfg(test)]
mod cold_tests {
    use std::collections::BTreeMap;

    use emberkv_buf::AlignedBuf;

    use super::*;
    use crate::api::{DiskView, Event, IoError, IoId};
    use crate::consts::{
        BLOCK, RAM_FREE_MIN, RAM_SEGS_MIN_SSD, REC_HDR, SEG_BASE, SEG_HDR, VAL_MAX,
    };
    use crate::record::{encode, encoded_len, RecordSpec};
    use crate::segtab::{ssd_offset, SegImage};
    use crate::shard::testkit::*;
    use crate::stats::Stats;
    use crate::types::span_of;

    /// Offset of the first byte of the key in a record that is not a hot copy.
    const KEY_AT: usize = REC_HDR as usize;

    fn value_of(text: &[u8]) -> Response {
        Response::Value(text.to_vec())
    }

    fn probe(key: &[u8]) -> Probe {
        probe_of(key_hash_of(SEED, Class::Durable, key), Class::Durable)
    }

    /// The lock key of `key` in the durable group.
    fn lock_of_key(rig: &D0Rig, key: &[u8]) -> u64 {
        let h = key_hash_of(SEED, Class::Durable, key);
        lock_key(h.bucket(rig.shard.cfg.nbuckets), h.tag(), Class::Durable)
    }

    /// The slots of the probe of `key`, in traversal order.
    fn slots(rig: &D0Rig, key: &[u8]) -> Vec<Slot> {
        rig.shard.index.candidates(probe(key)).iter().collect()
    }

    /// `n` keys of the durable group with the same bucket and tag, found by
    /// trying `ck-0`, `ck-1`, ...
    fn colliding(n: usize) -> Vec<Vec<u8>> {
        let nbuckets = cfg(RAM_SEGS_MIN_SSD).nbuckets;
        let mut seen: BTreeMap<(u32, u16), Vec<Vec<u8>>> = BTreeMap::new();
        for i in 0u32.. {
            let key = format!("ck-{i}").into_bytes();
            let h = key_hash_of(SEED, Class::Durable, &key);
            let group = seen.entry((h.bucket(nbuckets), h.tag())).or_default();
            group.push(key);
            if group.len() == n {
                return group.clone();
            }
        }
        unreachable!("the key space is not exhausted")
    }

    /// A durable PUT; returns the slot the new record got.
    fn put(rig: &mut D0Rig, key: &[u8], value: &[u8], ttl_s: u32) -> Slot {
        let before = slots(rig, key);
        assert_eq!(rig.req(dput(key, value, ttl_s)), Response::Ok);
        let added: Vec<Slot> = slots(rig, key)
            .into_iter()
            .filter(|s| !before.contains(s))
            .collect();
        assert_eq!(added.len(), 1, "one new slot: {added:?}");
        added[0]
    }

    /// Offset the next D0 record gets.
    fn next_offset(rig: &D0Rig) -> u32 {
        let open = rig.shard.d0.as_ref().and_then(|d0| d0.open_seg());
        open.and_then(|seg| rig.shard.segs.meta(seg))
            .map_or(SEG_HDR, |meta| meta.fill)
    }

    /// A durable PUT of `key` that starts `residue` bytes into a block: the
    /// write goes in one commit with a PUT of filler that ends there. A commit
    /// ends at a block, so the next record of another commit starts at one.
    fn put_at(rig: &mut D0Rig, key: &[u8], value: &[u8], residue: u32) -> Slot {
        let at = next_offset(rig);
        assert_eq!(at % BLOCK, 0, "a commit has ended");
        let pad = format!("pad{at:07}");
        let size = (0..=VAL_MAX)
            .find(|&v| (at + encoded_len(pad.len(), v, false)) % BLOCK == residue)
            .expect("a value size reaches every residue");
        let before = slots(rig, key);
        let ids = [
            rig.send(dput(pad.as_bytes(), &vec![1u8; size], 0)),
            rig.send(dput(key, value, 0)),
        ];
        rig.settle();
        let replies = rig.take_replies();
        assert_eq!(replies, [(ids[0], Response::Ok), (ids[1], Response::Ok)]);
        let added: Vec<Slot> = slots(rig, key)
            .into_iter()
            .filter(|s| !before.contains(s))
            .collect();
        assert_eq!(added.len(), 1, "one new slot: {added:?}");
        added[0]
    }

    /// A rig whose first D0 segment, with the PUTs `puts` in front, is cold.
    fn cold_rig(puts: &[(&[u8], &[u8], u32)]) -> D0Rig {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        for &(key, value, ttl_s) in puts {
            put(&mut rig, key, value, ttl_s);
        }
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();
        rig
    }

    /// The one read in flight, checked against the geometry of the record at
    /// `addr` of `total` bytes; returns its id.
    fn expect_read(rig: &D0Rig, addr: Addr, total: u32) -> IoId {
        let reads = rig.reads();
        assert_eq!(reads.len(), 1, "{reads:?}");
        let (io, offset, len) = reads[0];
        let start = addr.offset() / BLOCK * BLOCK;
        assert_eq!(
            offset,
            SEG_BASE + u64::from(addr.seg().0) * u64::from(SEG_SIZE) + u64::from(start)
        );
        let blocks = (addr.offset() % BLOCK + total).div_ceil(BLOCK);
        assert_eq!(len, blocks * BLOCK, "length of the read");
        io
    }

    fn read_of(rig: &D0Rig, slot: Slot, key: &[u8], value_len: usize) -> IoId {
        expect_read(rig, slot.addr(), encoded_len(key.len(), value_len, false))
    }

    /// What the disk holds for the read in flight, with a byte of the key of
    /// the record at `addr` flipped.
    fn damaged(rig: &D0Rig, addr: Addr) -> AlignedBuf {
        let (_, offset, len) = rig.reads()[0];
        let mut buf = rig.disk_buf(offset, len);
        buf.as_mut_slice()[(addr.offset() % BLOCK) as usize + KEY_AT] ^= 0xFF;
        buf
    }

    /// Damages the record at `addr` on the disk itself.
    fn damage_on_disk(rig: &mut D0Rig, addr: Addr) {
        rig.disk.flip(
            SEG_BASE
                + u64::from(addr.seg().0) * u64::from(SEG_SIZE)
                + u64::from(addr.offset())
                + KEY_AT as u64,
        );
    }

    fn stats(rig: &D0Rig) -> Stats {
        rig.shard.stats().clone()
    }

    // Acceptance 1.
    #[test]
    fn a_cold_get_is_one_read_of_the_blocks_of_the_record() {
        let mut rig = cold_rig(&[(b"alpha", b"the value", 0)]);
        let slot = slots(&rig, b"alpha")[0];
        assert_eq!(slot.addr().offset(), 64, "the first record of the segment");
        let id = rig.send(dget(b"alpha"));
        let io = read_of(&rig, slot, b"alpha", 9);
        assert!(rig.replies.is_empty(), "no reply before the read is done");
        // The lock and the operation wait for the read.
        assert!(rig.shard.locks.is_held(lock_of_key(&rig, b"alpha")));
        assert_eq!(rig.shard.ops.len(), 1);
        let mid = stats(&rig);
        assert_eq!((mid.get_durable, mid.ssd_reads_get), (1, 1));
        assert_eq!((mid.hit_ssd_durable, mid.miss_durable), (0, 0));

        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"the value"))]);
        let end = stats(&rig);
        assert_eq!((end.get_durable, end.ssd_reads_get), (1, 1));
        assert_eq!(end.hit_ssd_durable, 1);
        assert_eq!((end.hit_ram_durable, end.miss_durable), (0, 0));
        assert_eq!((end.read_retries, end.err_corrupt, end.err_read), (0, 0, 0));
        assert!(rig.reads().is_empty() && rig.shard.ops.is_empty());
        assert!(!rig.shard.locks.is_held(lock_of_key(&rig, b"alpha")));
        // The read counter went up, and the slot is where it was.
        let after = slots(&rig, b"alpha")[0];
        assert_eq!((after.addr(), after.freq()), (slot.addr(), 1));
        // The id of the read is dead now.
        rig.event(Event::ReadDone {
            io,
            result: Ok(rig.disk_buf(SEG_BASE, BLOCK)),
        });
        assert!(rig.replies.is_empty());
        assert_eq!(stats(&rig), end);
        rig.check();
    }

    // Acceptance 2: records over two, three and four blocks.
    #[test]
    fn a_record_over_two_three_or_four_blocks_is_one_read() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let big = vec![0xB1u8; VAL_MAX];
        let small = vec![0xA0u8; 300];
        let tiny = vec![0xC2u8; 10];
        // (key, value, residue the record starts at, blocks it covers)
        let cases: [(&[u8], &[u8], u32, u32); 4] = [
            (b"one-block", &tiny, 64, 1),
            (b"two-blocks", &small, 4000, 2),
            (b"three-blocks", &big, 1000, 3),
            (b"four-blocks", &big, 4080, 4),
        ];
        let mut placed = Vec::new();
        for &(key, value, residue, blocks) in &cases {
            let slot = if residue == SEG_HDR {
                put(&mut rig, key, value, 0)
            } else {
                put_at(&mut rig, key, value, residue)
            };
            assert_eq!(slot.addr().offset() % BLOCK, residue, "{key:?}");
            assert_eq!(u32::from(slot.span()) + 1, blocks, "span of {key:?}");
            placed.push(slot);
        }
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();

        for (&(key, value, _, blocks), slot) in cases.iter().zip(placed) {
            let id = rig.send(dget(key));
            let io = read_of(&rig, slot, key, value.len());
            assert_eq!(rig.reads()[0].2, blocks * BLOCK, "{key:?}");
            let before = rig.shard.stats().ssd_reads_get;
            rig.step();
            assert_eq!(rig.take_replies(), [(id, value_of(value))], "{key:?}");
            assert_eq!(rig.shard.stats().ssd_reads_get, before, "one read: {io:?}");
        }
        let end = stats(&rig);
        assert_eq!((end.ssd_reads_get, end.hit_ssd_durable), (4, 4));
        assert_eq!(end.read_retries, 0);
    }

    // Acceptance 3: a key that is not stored, with the tag of a cold slot.
    #[test]
    fn an_absent_key_with_the_tag_of_a_cold_slot_is_one_read_then_not_found() {
        let keys = colliding(2);
        let mut rig = cold_rig(&[(&keys[0], b"present", 0)]);
        let id = rig.send(dget(&keys[1]));
        read_of(&rig, slots(&rig, &keys[1])[0], &keys[0], 7);
        rig.step();
        assert_eq!(rig.take_replies(), [(id, Response::NotFound)]);
        let s = stats(&rig);
        assert_eq!(
            (s.ssd_reads_get, s.miss_durable, s.hit_ssd_durable),
            (1, 1, 0)
        );
        assert_eq!((s.err_corrupt, s.err_read, s.read_retries), (0, 0, 0));
        assert!(rig.shard.ops.is_empty());
        assert!(!rig.shard.locks.is_held(lock_of_key(&rig, &keys[1])));
        // The cold slot was left alone, and so is its read counter.
        let slot = slots(&rig, &keys[0])[0];
        assert_eq!(slot.freq(), 0);
        rig.check();
    }

    // Acceptance 4: two cold keys with the same bucket and tag. The GET of
    // each reads the cold candidates in traversal order until the key matches.
    #[test]
    fn two_cold_keys_with_one_tag_each_get_their_own_value() {
        let (mut rig, order, _) = two_cold_keys();
        assert_ne!(order[0].value, order[1].value);
        for pass in 0..2 {
            for (at, target) in order.iter().enumerate() {
                let before = stats(&rig);
                let id = rig.send(dget(&target.key));
                // Only the second GET of the second key skips the first
                // candidate: that slot was just promoted to RAM.
                let first = usize::from(pass == 1 && at == 1);
                let candidate = &order[first];
                read_of(&rig, candidate.slot, &candidate.key, candidate.value.len());
                if first != at {
                    rig.step();
                    assert!(rig.replies.is_empty(), "the first candidate is not the key");
                    read_of(&rig, target.slot, &target.key, target.value.len());
                }
                rig.step();
                assert_eq!(rig.take_replies(), [(id, value_of(&target.value))]);
                let after = stats(&rig);
                assert_eq!(
                    after.ssd_reads_get - before.ssd_reads_get,
                    (at - first) as u64 + 1
                );
                assert_eq!(after.hit_ssd_durable - before.hit_ssd_durable, 1);
                assert_eq!((after.read_retries, after.err_corrupt), (0, 0));
                assert!(rig.shard.ops.is_empty() && rig.reads().is_empty());
            }
        }
        let before = stats(&rig);
        for target in &order {
            assert_eq!(rig.req(dget(&target.key)), value_of(&target.value));
        }
        let after = stats(&rig);
        assert_eq!(after.ssd_reads_get, before.ssd_reads_get);
        assert_eq!(after.hit_ram_durable - before.hit_ram_durable, 2);
        rig.check();
    }

    // Acceptance 5: requests on the lock of a GET that waits for its read.
    #[test]
    fn requests_on_the_lock_of_a_waiting_get_run_in_order() {
        let keys = colliding(3);
        let mut rig = cold_rig(&[(&keys[0], b"zero", 0), (&keys[1], b"one", 0)]);
        // Same bucket and tag, so the same lock; the third key is not stored.
        let a = rig.send(dget(&keys[0]));
        let b = rig.send(dget(&keys[1]));
        let c = rig.send(dput_of(&keys[2], b"two"));
        let d = rig.send(dget(&keys[2]));
        let e = rig.send(dget(&keys[0]));
        let other = rig.send(dget(b"unrelated"));
        assert_eq!(rig.take_replies(), [(other, Response::NotFound)]);
        assert_eq!(
            rig.reads().len(),
            1,
            "one read for the GET that holds the lock"
        );
        assert_eq!(
            rig.shard.stats().get_durable,
            2,
            "queued requests are not counted yet"
        );
        let mut replies = Vec::new();
        while rig.step() {
            replies.extend(rig.take_replies());
            // Only the operation at the head of the line has reads in flight: one
            // for a GET, one per cold candidate for a write.
            let count =
                |f: fn(IoPurpose) -> bool| rig.shard.io.purposes().filter(|&p| f(p)).count();
            let gets = count(|p| matches!(p, IoPurpose::GetRead { .. }));
            let verifies = count(|p| matches!(p, IoPurpose::VerifyRead { .. }));
            assert!(gets <= 1 && verifies <= 2 && (gets == 0 || verifies == 0));
        }
        assert_eq!(
            replies,
            [
                (a, value_of(b"zero")),
                (b, value_of(b"one")),
                (c, Response::Ok),
                (d, value_of(b"two")),
                (e, value_of(b"zero")),
            ]
        );
        assert!(rig.shard.ops.is_empty() && rig.shard.locks.queues.is_empty());
        rig.check();
    }

    // Acceptance 5: the next GET can reply immediately when the lock is released.
    #[test]
    fn a_cold_get_replies_before_a_queued_ram_hit() {
        let keys = colliding(2);
        let mut rig = cold_rig(&[(&keys[0], b"cold", 0)]);
        put(&mut rig, &keys[1], b"in RAM", 0);

        let cold = rig.send(dget(&keys[0]));
        let warm = rig.send(dget(&keys[1]));
        assert!(rig.take_replies().is_empty());
        assert_eq!(rig.reads().len(), 1);
        assert!(rig.step());
        assert_eq!(
            rig.take_replies(),
            [(cold, value_of(b"cold")), (warm, value_of(b"in RAM"))]
        );
        assert_idle(&rig);
    }

    fn dput_of(key: &[u8], value: &[u8]) -> Op {
        dput(key, value, 0)
    }

    /// A hot copy of the durable record `key` is added by hand to a sealed
    /// RAM_HOT segment at the end of the hot area; `home` stands for the
    /// address of the original. Returns the segment and the slot.
    fn add_hot_copy(rig: &mut D0Rig, key: &[u8], value: &[u8], home: Addr) -> (SegId, Slot) {
        let seg = rig
            .shard
            .segs
            .alloc_ram(Stream::RamHot, rig.now)
            .expect("a RAM segment");
        let spec = RecordSpec {
            lsn: 7,
            epoch: EPOCH,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: Some(home),
            key,
            value,
        };
        let addr = rig.shard.segs.append(seg, &spec).expect("room");
        let span = span_of(addr.offset(), encoded_len(key.len(), value.len(), true));
        rig.shard
            .index
            .insert(probe(key), addr, span, 0)
            .expect("room");
        rig.shard.raise_live(seg);
        rig.shard.segs.seal(seg);
        rig.shard.hot_area.push_back(seg);
        let slot = slots(rig, key)
            .into_iter()
            .find(|s| s.addr() == addr)
            .expect("the slot");
        (seg, slot)
    }

    // Acceptance 6: eviction meets a record of the key of a GET that waits.
    #[test]
    fn eviction_leaves_a_record_of_the_locked_key_until_the_get_has_replied() {
        let keys = colliding(2);
        let mut rig = cold_rig(&[(&keys[0], b"cold value", 0), (&keys[1], b"hot value", 0)]);
        let [cold, home] = slots(&rig, &keys[0])[..] else {
            panic!("two colliding records");
        };
        // Promote just the other key, whose slot shares the GET's lock.
        for _ in 0..2 {
            assert_eq!(rig.req(dget(&keys[1])), value_of(b"hot value"));
        }
        let hot = seal_hot(&mut rig);
        let copy = slots(&rig, &keys[1])
            .into_iter()
            .find(|s| s.addr().seg() == hot)
            .expect("the hot slot");
        rig.shard.index.set_freq(probe(&keys[1]), copy.addr(), 0);
        let copy = copy.with_freq(0);
        while rig.shard.segs.ram_free() >= RAM_FREE_MIN {
            let seg = rig
                .shard
                .segs
                .alloc_ram(Stream::RamHot, rig.now)
                .expect("a RAM segment");
            rig.shard.segs.seal(seg);
            rig.shard.hot_area.push_back(seg);
        }
        assert_eq!(rig.shard.hot_area.ids()[0], hot);
        assert!(rig.shard.eviction_pending());
        let drops = rig.shard.stats().ram_drop_cold;
        let seq = rig.shard.segs.meta(hot).expect("in use").seg_seq;

        let id = rig.send(dget(&keys[0]));
        assert_eq!(rig.reads().len(), 1);
        // The ticks walk the hot segment and leave the record: its lock is held.
        for _ in 0..3 {
            rig.tick();
            assert_eq!(slots(&rig, &keys[1]).len(), 2, "both slots stay");
            assert!(slots(&rig, &keys[1]).contains(&copy));
            assert!(slots(&rig, &keys[1]).contains(&cold));
            let meta = rig.shard.segs.meta(hot).expect("the segment is kept");
            assert_eq!(meta.seg_seq, seq);
            assert_eq!(rig.shard.stats().ram_drop_cold, drops);
            assert_eq!(rig.shard.evict.parked.len(), 1);
            assert!(rig.replies.is_empty());
        }
        // The read is done: the reply comes out, the lock is released, and
        // the segment is still there until the next tick.
        let (io, offset, len) = rig.reads()[0];
        rig.io.pop_front();
        rig.event(Event::ReadDone {
            io,
            result: Ok(rig.disk_buf(offset, len)),
        });
        assert_eq!(rig.take_replies(), [(id, value_of(b"cold value"))]);
        assert!(!rig.shard.locks.is_held(lock_of_key(&rig, &keys[0])));
        assert!(rig.shard.segs.meta(hot).is_some(), "freed at the next tick");
        rig.tick();
        assert!(rig.shard.segs.meta(hot).is_none());
        assert!(rig.shard.evict.parked.is_empty());
        assert_eq!(slots(&rig, &keys[1]), [cold.with_freq(1), home]);
        assert_eq!(rig.shard.stats().ram_drop_cold, drops);
        assert_eq!(rig.req(dget(&keys[1])), value_of(b"hot value"));
        rig.check();
    }

    /// All RAM is used, and a tick stopped inside segment 0 after leaving the
    /// locked record of an uncommitted DELETE behind. Returns the DELETE's id.
    fn half_walked_rig() -> (D0Rig, u32) {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        put(&mut rig, b"locked", b"old", 0);
        for i in 0..400u32 {
            rig.send(dput(format!("small{i:04}").as_bytes(), b"v", 0));
        }
        rig.settle();
        rig.take_replies();
        rig.fill_first_segment();
        fill_remaining_ram(&mut rig);
        let del = rig.send(ddel(b"locked"));
        rig.tick();
        let cur = rig.shard.evict.cursor.clone().expect("half walked");
        assert_eq!((cur.seg, cur.left.len(), cur.visited), (SegId(0), 1, 255));
        assert_eq!(rig.shard.segs.ram_free(), 0);
        (rig, del)
    }

    // Review of T-4.3, finding 1: the lock of a record left behind is free again
    // before the emergency eviction, which must free the segment, not park it.
    #[test]
    fn urgent_eviction_rechecks_the_records_left_behind() {
        let (mut rig, del) = half_walked_rig();
        // Commit the DELETE: events only, as a driver that has several completions.
        for _ in 0..2 {
            let io = rig.io.pop_front().expect("io");
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies(), [(del, Response::Ok)]);
        assert!(rig.shard.evict.cursor.is_some());
        let queued = rig.shard.new_area.len();
        let id = rig.send(Op::Put {
            class: Class::Cache,
            key: b"cache".to_vec(),
            value: vec![1],
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert!(queued > 1, "evictable segments were queued");
    }

    // Review of T-4.8, finding 3: each arm of `urgent_victim` and its priority
    // order (Cursor -> Parked -> Queued).
    #[test]
    fn urgent_victim_returns_parked_before_queued() {
        let (mut rig, del) = half_walked_rig();
        // Finish the walk while the lock is still held so SegId(0) is parked,
        // without starting any queued segment.
        let saved_new = std::mem::replace(&mut rig.shard.new_area, crate::segtab::Fifo::new());
        assert_eq!(rig.shard.evict_tick(10_000, rig.now, &mut Vec::new()), 0);
        rig.shard.new_area = saved_new;
        assert!(rig.shard.evict.cursor.is_none());
        assert_eq!(rig.shard.evict.parked.len(), 1);
        assert_eq!(rig.shard.evict.parked[0].seg, SegId(0));
        // While the lock is held, Parked(0) is blocked and Queued is chosen.
        assert!(matches!(
            rig.shard.urgent_victim(),
            Some(crate::ram::Urgent::Queued(..))
        ));
        // Release the lock with no tick in between; RAM is still full and queued
        // segments are also free. Parked(0) must be returned first.
        for _ in 0..2 {
            let io = rig.io.pop_front().expect("io");
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies(), [(del, Response::Ok)]);
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert!(rig.shard.new_area.len() > 1);
        assert_eq!(
            rig.shard.urgent_victim(),
            Some(crate::ram::Urgent::Parked(0))
        );
        assert!(rig.shard.has_evictable_segment());
    }

    #[test]
    fn urgent_victim_returns_cursor_before_parked_and_queued() {
        let (mut rig, del) = half_walked_rig();
        // Park another segment ahead of the queued segments so all three
        // candidate classes exist at once.
        let parked_seg = rig.shard.new_area.pop_front().expect("queued segment");
        rig.shard.evict.parked.push(crate::ram::Parked {
            seg: parked_seg,
            left: std::collections::BTreeSet::new(),
            swept: false,
            compact: false,
        });
        // Release the lock with no tick in between.
        for _ in 0..2 {
            let io = rig.io.pop_front().expect("io");
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies(), [(del, Response::Ok)]);
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert_eq!(rig.shard.urgent_victim(), Some(crate::ram::Urgent::Cursor));
        assert!(rig.shard.has_evictable_segment());
    }

    #[test]
    fn urgent_victim_returns_queued_hot_when_chosen() {
        let mut rig = cold_rig(&[(b"h", b"val", 0)]);
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"h")), value_of(b"val"));
        }
        let hot = seal_hot(&mut rig);
        rig.shard.hot_area.push_back(hot);
        fill_remaining_ram(&mut rig);
        // Ensure the new area is not over quota so `pick_area` chooses Hot.
        while rig.shard.new_area.len() > crate::ram::new_area_quota(rig.shard.cfg.ram_segs) as usize
        {
            let seg = rig.shard.new_area.pop_front().expect("new segment");
            // Keep ram_free at 0 by leaving the segment sealed but unqueued.
            let _ = seg;
        }
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert_eq!(
            rig.shard.urgent_victim(),
            Some(crate::ram::Urgent::Queued(crate::ram::Area::Hot, hot))
        );
        assert!(rig.shard.has_evictable_segment());
    }

    #[test]
    fn has_evictable_segment_is_false_when_all_segments_are_blocked() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let k = b"locked";
        put(&mut rig, k, b"old", 0);
        rig.fill_first_segment();
        fill_remaining_ram(&mut rig);
        // Lock one key in every queued segment? Easier: pop queues so none are
        // queued, leaving only locked SegId(0) in the cursor.
        rig.shard.new_area = crate::segtab::Fifo::new();
        rig.shard.hot_area = crate::segtab::Fifo::new();
        let del = rig.send(ddel(k));
        rig.shard.evict.cursor = Some(crate::ram::Cursor::new(SegId(0)));
        assert_eq!(rig.shard.urgent_victim(), None);
        assert!(!rig.shard.has_evictable_segment());
        // Once the lock clears, both agree again.
        let mut out = Vec::new();
        rig.shard.pump_commit(&mut out);
        rig.take_actions(out);
        for _ in 0..2 {
            let io = rig.io.pop_front().expect("io");
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies(), [(del, Response::Ok)]);
        assert_eq!(rig.shard.urgent_victim(), Some(crate::ram::Urgent::Cursor));
        assert!(rig.shard.has_evictable_segment());
    }

    fn cache_put(key: &[u8], v: &[u8]) -> Op {
        Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: v.to_vec(),
            ttl_s: 0,
        }
    }

    fn cache_get(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    // Same finding: the refused PUT also lost the old value of its key (D-22).
    #[test]
    fn a_put_that_evicts_the_cursor_segment_keeps_its_key() {
        let mut rig = cold_rig(&[(b"key", b"old", 0)]);
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"key")), value_of(b"old"));
        }
        assert_eq!(rig.req(cache_put(b"c", b"1")), Response::Ok);
        for _ in 0..2 {
            assert_eq!(rig.req(cache_get(b"c")), value_of(b"1"));
        }
        let new = rig.shard.open_new.take().unwrap();
        rig.shard.segs.seal(new);
        rig.shard.new_area.push_back(new);
        rig.shard.evict_urgent(
            crate::ram::Urgent::Queued(crate::ram::Area::New, new),
            rig.now,
            &mut Vec::new(),
        );
        let hot = seal_hot(&mut rig);
        // Two reads less for the cache record: it leaves RAM at the next eviction.
        let h = key_hash_of(SEED, Class::Cache, b"c");
        let p = probe_of(h, Class::Cache);
        let at = rig.shard.index.candidates(p).iter().next().unwrap().addr();
        assert_eq!(at.seg(), hot);
        rig.shard.index.set_freq(p, at, 0);
        fill_remaining_ram(&mut rig);
        rig.shard.hot_area.pop_front();
        rig.shard.evict.cursor = Some(crate::ram::Cursor::new(hot));
        let del = rig.send(ddel(b"key"));
        rig.shard.evict_tick(1, rig.now, &mut Vec::new());
        assert_eq!(rig.shard.evict.cursor.as_ref().unwrap().left.len(), 1);
        let mut out = Vec::new();
        rig.shard.pump_commit(&mut out);
        rig.take_actions(out);
        for _ in 0..2 {
            let io = rig.io.pop_front().expect("io");
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies(), [(del, Response::Ok)]);
        let put = rig.send(cache_put(b"c", b"2"));
        let get = rig.send(cache_get(b"c"));
        assert_eq!(
            rig.take_replies(),
            [(put, Response::Ok), (get, value_of(b"2"))]
        );
    }

    // Emergency eviction inside a durable write may move the key's own old record.
    #[test]
    fn urgent_eviction_may_move_the_old_record_of_the_write() {
        let mut rig = cold_rig(&[(b"key", b"old", 0)]);
        let home = slots(&rig, b"key")[0];
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"key")), value_of(b"old"));
        }
        let copy = assert_copy(&rig, b"key", home, 1);
        rig.shard.index.set_freq(probe(b"key"), copy.addr(), 0);
        let big = vec![1u8; VAL_MAX];
        let mut i = 0u32;
        while !rig.shard.d0_needs_segment(encoded_len(3, VAL_MAX, false)) {
            assert_eq!(
                rig.req(dput(format!("pad{i}").as_bytes(), &big, 0)),
                Response::Ok
            );
            i += 1;
        }
        let hot = seal_hot(&mut rig);
        rig.shard.new_area = crate::segtab::Fifo::new();
        while let Some(seg) = rig.shard.segs.alloc_ram(Stream::RamHot, rig.now) {
            rig.shard.segs.seal(seg);
            rig.shard.hot_area.push_back(seg);
        }
        rig.unchecked = true; // D0 images taken out of the queue by hand.
        let id = rig.send(dput(b"key", &big, 0));
        assert_ne!(
            rig.shard.segs.meta(hot).map(|m| m.stream),
            Some(Stream::RamHot)
        );
        assert_eq!(
            rig.shard
                .check_invariants(&rig.disk)
                .err()
                .filter(|e| e.contains("INV-24")),
            None
        );
        while let Some(io) = rig.io.pop_front() {
            let ev = rig.complete(io);
            rig.event(ev);
        }
        let mut out = Vec::new();
        rig.shard.pump_commit(&mut out);
        rig.take_actions(out);
        while let Some(io) = rig.io.pop_front() {
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert_eq!(slots(&rig, b"key").len(), 1);
        let get = rig.send(dget(b"key"));
        assert_eq!(rig.take_replies(), [(get, value_of(&big))]);
    }

    fn evict_first_d0(rig: &mut D0Rig) {
        rig.shard.evict_urgent(
            crate::ram::Urgent::Queued(crate::ram::Area::New, SegId(0)),
            rig.now,
            &mut Vec::new(),
        );
        assert!(rig.shard.segs.meta(SegId(0)).unwrap().image.is_none());
    }

    fn evict_first_hot(rig: &mut D0Rig) -> SegId {
        let seg = rig.shard.hot_area.ids()[0];
        rig.shard.evict_urgent(
            crate::ram::Urgent::Queued(crate::ram::Area::Hot, seg),
            rig.now,
            &mut Vec::new(),
        );
        assert!(rig.shard.segs.meta(seg).is_none());
        seg
    }

    fn seal_hot(rig: &mut D0Rig) -> SegId {
        let seg = rig.shard.open_hot.take().expect("a hot segment");
        rig.shard.segs.seal(seg);
        rig.shard.hot_area.push_back(seg);
        seg
    }

    fn stage43_live(rig: &D0Rig, seg: SegId) -> u32 {
        rig.shard.segs.meta(seg).unwrap().rec_live
    }

    fn assert_copy(rig: &D0Rig, key: &[u8], home: Slot, freq: u8) -> Slot {
        let [copy] = slots(rig, key)[..] else {
            panic!("expected one slot");
        };
        let rec = rig.shard.segs.read(copy.addr()).unwrap().unwrap();
        assert!(copy.addr().seg().is_ram_only());
        assert_eq!(rec.home, Some(home.addr()));
        assert_eq!(copy.freq(), freq);
        copy
    }

    // Acceptance 2: eviction promotes a frequently read D0 record and does
    // not debit the original, even if the record's TTL has just elapsed.
    #[test]
    fn stage43_d0_eviction_creates_a_hot_copy() {
        let mut rig = D0Rig::new();
        let home = put(&mut rig, b"hot", b"value", 1);
        let origin = home.addr().seg();
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"hot")), value_of(b"value"));
        }
        rig.fill_first_segment();
        let originals = stage43_live(&rig, origin);
        rig.now = at(1001);
        evict_first_d0(&mut rig);
        let copy = assert_copy(&rig, b"hot", home, 1);
        let rec = rig.shard.segs.read(copy.addr()).unwrap().unwrap();
        assert_eq!((rec.lsn, rec.epoch, rec.expire_at), (1, EPOCH, 1001));
        assert_eq!(stage43_live(&rig, origin), originals);
        assert_eq!(stage43_live(&rig, copy.addr().seg()), 1);
        assert_eq!(rig.shard.stats.ram_to_hot, 1);
        assert_eq!(rig.shard.stats.ram_drop_expired, 0);
        rig.check();

        assert_eq!(rig.req(dget(b"hot")), Response::NotFound);
        assert_eq!(stage43_live(&rig, origin), originals - 1);
        assert_eq!(stage43_live(&rig, copy.addr().seg()), 0);
    }

    // Acceptance 3 and 4, including the live-count effect of moving an
    // existing copy and the absence of a ghost entry on return to home.
    #[test]
    fn stage43_second_cold_get_promotes_and_hot_eviction_returns_home() {
        let mut rig = cold_rig(&[(b"hot", b"value", 0)]);
        let home = slots(&rig, b"hot")[0];
        let originals = stage43_live(&rig, home.addr().seg());
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"hot")), value_of(b"value"));
            assert_eq!(slots(&rig, b"hot")[0].freq(), 1);
        }
        let first = assert_copy(&rig, b"hot", home, 1);
        assert_eq!(rig.shard.stats.ssd_reads_get, 2);
        assert_eq!(rig.shard.stats.ram_to_hot, 0);
        assert_eq!(rig.req(dget(b"hot")), value_of(b"value"));
        assert_eq!(rig.shard.stats.ssd_reads_get, 2);

        let hash = key_hash_of(SEED, Class::Durable, b"hot");
        for freq in [1, 0] {
            seal_hot(&mut rig);
            evict_first_hot(&mut rig);
            let moved = assert_copy(&rig, b"hot", home, freq);
            assert_eq!(stage43_live(&rig, moved.addr().seg()), 1);
            assert_eq!(stage43_live(&rig, home.addr().seg()), originals);
            rig.check();
        }
        assert_eq!(slots(&rig, b"hot")[0].freq(), 0);
        seal_hot(&mut rig);
        evict_first_hot(&mut rig);
        assert_eq!(slots(&rig, b"hot"), [home]);
        assert_eq!(stage43_live(&rig, home.addr().seg()), originals);
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        assert!(!rig.shard.ghost.contains(hash));
        assert_eq!(rig.req(dget(b"hot")), value_of(b"value"));
        assert_eq!(rig.shard.stats.ssd_reads_get, 3);
        assert!(rig.shard.segs.meta(first.addr().seg()).is_none());
    }

    // Acceptance 5.
    #[test]
    fn stage43_overwrite_debits_hot_copy_and_original() {
        let mut rig = cold_rig(&[(b"key", b"old", 0)]);
        let home = slots(&rig, b"key")[0];
        let originals = stage43_live(&rig, home.addr().seg());
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"key")), value_of(b"old"));
        }
        let copy = assert_copy(&rig, b"key", home, 1);
        let new = put(&mut rig, b"key", b"new", 0);
        assert_eq!(slots(&rig, b"key"), [new]);
        assert_ne!(new.addr(), home.addr());
        assert!(!new.addr().seg().is_ram_only());
        assert_eq!(new.freq(), 0);
        assert_eq!(stage43_live(&rig, home.addr().seg()), originals - 1);
        assert_eq!(stage43_live(&rig, copy.addr().seg()), 0);
        assert_eq!(rig.req(dget(b"key")), value_of(b"new"));
    }

    fn restored_span(offset: u32, total: u32, span: u8) {
        let mut rig = D0Rig::new();
        let key = b"k";
        let value = vec![7; total as usize - REC_HDR as usize - key.len()];
        let pad = b"pad";
        let pad_len = offset - SEG_HDR - REC_HDR - pad.len() as u32;
        rig.send(dput(pad, &vec![0; pad_len as usize], 0));
        rig.send(dput(key, &value, 0));
        rig.settle();
        assert_eq!(rig.take_replies().len(), 2);
        let home = slots(&rig, key)[0];
        assert_eq!(home.addr().offset(), offset);
        assert_eq!(home.span(), span);
        rig.fill_first_segment();
        rig.go_cold(home.addr().seg());
        for _ in 0..2 {
            assert_eq!(rig.req(dget(key)), value_of(&value));
        }
        let copy = assert_copy(&rig, key, home, 1);
        assert_eq!(copy.addr().offset(), SEG_HDR);
        assert_eq!(
            rig.shard.segs.read(copy.addr()).unwrap().unwrap().total_len,
            total + 8
        );
        rig.shard.index.set_freq(probe(key), copy.addr(), 0);
        seal_hot(&mut rig);
        evict_first_hot(&mut rig);
        assert_eq!(slots(&rig, key), [home]);
        let req = rig.send(dget(key));
        expect_read(&rig, home.addr(), total);
        rig.settle();
        assert_eq!(rig.take_replies(), [(req, value_of(&value))]);
    }

    // Acceptance 7, both sides of a block boundary.
    #[test]
    fn stage43_demotion_restores_a_single_block_span() {
        restored_span(8096, 96, 0);
    }

    #[test]
    fn stage43_demotion_restores_a_two_block_span() {
        restored_span(4000, 200, 1);
    }

    fn fill_remaining_ram(rig: &mut D0Rig) {
        while rig.shard.segs.ram_free() > 0 {
            let seg = rig.shard.segs.alloc_ram(Stream::RamNew, rig.now).unwrap();
            rig.shard.segs.seal(seg);
            rig.shard.queue_ram(Area::New, seg);
        }
    }

    // Acceptance 8: a DELETE pins a hot slot through its commit.
    #[test]
    fn stage43_delete_pins_a_hot_copy_until_commit() {
        let mut rig = cold_rig(&[(b"key", b"old", 0)]);
        let home = slots(&rig, b"key")[0];
        let originals = stage43_live(&rig, home.addr().seg());
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"key")), value_of(b"old"));
        }
        let copy = assert_copy(&rig, b"key", home, 1);
        rig.shard.index.set_freq(probe(b"key"), copy.addr(), 0);
        let hot = seal_hot(&mut rig);
        fill_remaining_ram(&mut rig);
        // Put the hot segment into the current walk so the new-area quota
        // does not decide which segment this tick sees first.
        rig.shard.hot_area.pop_front();
        rig.shard.evict.cursor = Some(crate::ram::Cursor::new(hot));

        let id = rig.send(ddel(b"key"));
        let get = rig.send(dget(b"key"));
        rig.tick();
        assert_eq!(slots(&rig, b"key")[0].addr(), copy.addr());
        assert_eq!(rig.shard.evict.parked[0].seg, hot);
        assert!(rig.replies.is_empty());
        assert!(rig.step());
        assert_eq!(slots(&rig, b"key")[0].addr(), copy.addr());
        assert!(rig.step());
        assert_eq!(
            rig.take_replies(),
            [(id, Response::Ok), (get, Response::NotFound)]
        );
        assert_eq!(stage43_live(&rig, home.addr().seg()), originals - 1);
        assert!(
            rig.shard.segs.meta(hot).is_none(),
            "the tick after sync frees it"
        );
    }

    // Acceptance 8: urgent allocation skips a locked D0 image and uses
    // the next sealed segment, without changing the pending old address.
    #[test]
    fn stage43_urgent_eviction_skips_a_locked_d0_image() {
        let mut rig = D0Rig::new();
        let old = put(&mut rig, b"locked", b"old", 0);
        rig.fill_first_segment();
        let delete = rig.send(ddel(b"locked"));
        fill_remaining_ram(&mut rig);
        let ids = rig.shard.new_area.ids();
        assert_eq!(ids[0], old.addr().seg());
        let victim = ids[1];
        let seq = rig.shard.segs.meta(victim).unwrap().seg_seq;
        let cache = rig.send(Op::Put {
            class: Class::Cache,
            key: b"cache".to_vec(),
            value: vec![1],
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies(), [(cache, Response::Ok)]);
        assert_eq!(slots(&rig, b"locked"), [old]);
        assert!(rig
            .shard
            .segs
            .meta(old.addr().seg())
            .unwrap()
            .image
            .is_some());
        assert!(
            rig.shard.segs.meta(victim).unwrap().seg_seq > seq,
            "reused only the next image"
        );
        rig.settle();
        assert_eq!(rig.take_replies(), [(delete, Response::Ok)]);
        assert_eq!(rig.req(dget(b"locked")), Response::NotFound);
        rig.check();
    }

    // A malformed record may hide part of a D0 image from a walk, but a
    // later block is still inspected. The unvisited slot becomes cold.
    #[test]
    fn stage43_d0_walk_skips_damage_without_sweeping_its_slot() {
        let mut rig = D0Rig::new();
        let damaged = put(&mut rig, b"damaged", b"d", 0);
        let later = put(&mut rig, b"later", b"l", 0);
        assert_eq!(later.addr().offset(), BLOCK);
        rig.fill_first_segment();
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"later")), value_of(b"l"));
        }
        let meta = rig.shard.segs.meta_mut(damaged.addr().seg()).unwrap();
        let Some(SegImage::Frozen(image)) = &mut meta.image else {
            panic!("a frozen image");
        };
        std::rc::Rc::get_mut(image).unwrap().as_mut_slice()[damaged.addr().offset() as usize] ^= 1;
        rig.shard.new_area.pop_front();
        rig.shard.evict.cursor = Some(crate::ram::Cursor::new(damaged.addr().seg()));
        assert_eq!(rig.shard.evict_tick(1, rig.now, &mut Vec::new()), 0);
        let cursor = rig.shard.evict.cursor.as_ref().unwrap();
        assert_eq!((cursor.next, cursor.visited), (BLOCK, 0));
        rig.shard
            .evict_urgent(crate::ram::Urgent::Cursor, rig.now, &mut Vec::new());
        assert_copy(&rig, b"later", later, 1);
        assert_eq!(slots(&rig, b"damaged"), [damaged]);
        assert_eq!(rig.req(dget(b"damaged")), value_of(b"d"));
        rig.check();
    }

    // Acceptance 9: cold GET and D0 eviction can both proceed without a
    // destination, and hot eviction repoints its slot to the original.
    #[test]
    fn stage43_full_ram_skips_promotion_and_demotes_hot_records() {
        let mut rig = D0Rig::new();
        let cold = put(&mut rig, b"cold", b"c", 0);
        let hot = put(&mut rig, b"hot", b"h", 0);
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"hot")), value_of(b"h"));
        }
        let copy = assert_copy(&rig, b"hot", hot, 1);
        seal_hot(&mut rig);
        fill_remaining_ram(&mut rig);
        for _ in 0..2 {
            let req = rig.send(dget(b"cold"));
            let (io, offset, len) = rig.reads()[0];
            rig.io.pop_front();
            rig.event(Event::ReadDone {
                io,
                result: Ok(rig.disk_buf(offset, len)),
            });
            assert_eq!(rig.take_replies(), [(req, value_of(b"c"))]);
            assert_eq!(slots(&rig, b"cold")[0].addr(), cold.addr());
            assert!(rig.shard.open_hot.is_none());
        }
        assert_eq!(slots(&rig, b"hot")[0], copy);
        evict_first_hot(&mut rig);
        assert_eq!(slots(&rig, b"hot"), [hot]);
        rig.check();

        let mut rig = D0Rig::new();
        let home = put(&mut rig, b"hot", b"h", 0);
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"hot")), value_of(b"h"));
        }
        rig.fill_first_segment();
        fill_remaining_ram(&mut rig);
        evict_first_d0(&mut rig);
        assert_eq!(slots(&rig, b"hot")[0].addr(), home.addr());
        assert!(rig.shard.open_hot.is_none());
        assert_eq!(rig.shard.stats.ram_to_hot, 0);
        rig.check();
    }

    // Acceptance 10: both modes check the original on disk and the slot an
    // asynchronous operation has recorded under its lock.
    #[test]
    fn stage43_checks_hot_home_and_pending_candidate() {
        let mut rig = cold_rig(&[(b"key", b"value", 0)]);
        let home = slots(&rig, b"key")[0];
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"key")), value_of(b"value"));
        }
        let copy = assert_copy(&rig, b"key", home, 1);
        rig.check();
        let id = rig.send(ddel(b"key"));
        assert!(rig.shard.index.remove(probe(b"key"), copy.addr()));
        assert!(rig
            .shard
            .check_invariants(&rig.disk)
            .unwrap_err()
            .starts_with("INV-24:"));
        assert!(rig
            .shard
            .check_quick(&rig.disk)
            .unwrap_err()
            .starts_with("INV-24:"));
        rig.shard
            .index
            .insert(probe(b"key"), copy.addr(), copy.span(), copy.freq())
            .unwrap();
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);

        let mut rig = cold_rig(&[(b"key", b"value", 0)]);
        let home = slots(&rig, b"key")[0];
        for _ in 0..2 {
            assert_eq!(rig.req(dget(b"key")), value_of(b"value"));
        }
        rig.disk
            .flip(ssd_offset(home.addr().seg(), home.addr().offset()) + u64::from(REC_HDR));
        assert!(rig
            .shard
            .check_invariants(&rig.disk)
            .unwrap_err()
            .starts_with("INV-9:"));
        assert!(rig
            .shard
            .check_quick(&rig.disk)
            .unwrap_err()
            .starts_with("INV-9:"));
    }

    // Acceptance 7: a record that is not valid is read once more.
    #[test]
    fn a_damaged_read_is_read_again_once_and_a_good_one_answers() {
        let mut rig = cold_rig(&[(b"beta", b"beta value", 0)]);
        let slot = slots(&rig, b"beta")[0];
        let id = rig.send(dget(b"beta"));
        let first = read_of(&rig, slot, b"beta", 10);
        let bad = damaged(&rig, slot.addr());
        rig.read_done_at(0, Ok(bad));
        // The same read once more, with a new id, and nothing else.
        let again = read_of(&rig, slot, b"beta", 10);
        assert_ne!(first, again);
        assert!(rig.replies.is_empty());
        assert!(rig.shard.locks.is_held(lock_of_key(&rig, b"beta")));
        let mid = stats(&rig);
        assert_eq!((mid.read_retries, mid.ssd_reads_get), (1, 2));
        assert_eq!(
            (mid.err_corrupt, mid.err_read, mid.hit_ssd_durable),
            (0, 0, 0)
        );
        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"beta value"))]);
        let end = stats(&rig);
        assert_eq!(
            (end.read_retries, end.ssd_reads_get, end.hit_ssd_durable),
            (1, 2, 1)
        );
        assert_eq!((end.err_corrupt, end.err_read, end.miss_durable), (0, 0, 0));
        assert!(rig.reads().is_empty() && rig.shard.ops.is_empty());
        rig.check();
    }

    /// A stored cold key: the slot of its record, the key, its value.
    #[derive(Clone)]
    struct ColdKey {
        slot: Slot,
        key: Vec<u8>,
        value: Vec<u8>,
    }

    /// Three keys with one tag; the first two are cold. Returns the rig, the
    /// cold keys in the traversal order of their slots, and the third key,
    /// which is not stored.
    fn two_cold_keys() -> (D0Rig, Vec<ColdKey>, Vec<u8>) {
        let keys = colliding(3);
        let stored = [(&keys[0], b"value 0"), (&keys[1], b"value 1")];
        let rig = cold_rig(&[(stored[0].0, stored[0].1, 0), (stored[1].0, stored[1].1, 0)]);
        let mut placed: Vec<ColdKey> = Vec::new();
        for slot in slots(&rig, &keys[0]) {
            // Which key a slot holds is on the disk.
            let at = ssd_offset(slot.addr().seg(), slot.addr().offset()) + KEY_AT as u64;
            let on_disk = rig.disk.read_at(at, keys[0].len());
            let (key, value) = stored
                .iter()
                .find(|(k, _)| **k == on_disk)
                .expect("a stored key");
            placed.push(ColdKey {
                slot,
                key: (*key).clone(),
                value: value.to_vec(),
            });
        }
        assert_eq!(placed.len(), 2);
        (rig, placed, keys[2].clone())
    }

    // Acceptance 7, second part: still damaged after the second read.
    #[test]
    fn a_record_damaged_twice_is_left_alone_and_the_next_candidate_is_read() {
        let (mut rig, order, _) = two_cold_keys();
        let ColdKey {
            slot: first,
            key: first_key,
            ..
        } = order[0].clone();
        let ColdKey {
            slot: second,
            key: second_key,
            ..
        } = order[1].clone();
        damage_on_disk(&mut rig, first.addr());
        rig.unchecked = true;
        assert!(rig
            .shard
            .check_invariants(&rig.disk)
            .unwrap_err()
            .starts_with("INV-7"));
        assert!(rig
            .shard
            .check_quick(&rig.disk)
            .unwrap_err()
            .starts_with("INV-7"));
        let before = stats(&rig);

        // The key of the second candidate is found after the first, damaged.
        let id = rig.send(dget(&second_key));
        read_of(&rig, first, &first_key, 7);
        rig.step();
        assert_eq!(
            rig.reads().len(),
            1,
            "the second read of the first candidate"
        );
        assert_eq!(rig.shard.stats().read_retries, 1);
        rig.step();
        // Now the second candidate.
        read_of(&rig, second, &second_key, 7);
        assert!(rig.replies.is_empty());
        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"value 1"))]);
        let s = stats(&rig);
        assert_eq!(s.err_corrupt - before.err_corrupt, 1);
        assert_eq!(s.err_read - before.err_read, 0);
        assert_eq!(s.read_retries - before.read_retries, 1);
        assert_eq!(s.ssd_reads_get - before.ssd_reads_get, 3);
        assert_eq!(
            (s.hit_ssd_durable - before.hit_ssd_durable, s.miss_durable),
            (1, 0)
        );
        // The slot of the damaged record is still there, unchanged.
        assert!(slots(&rig, &first_key).contains(&first));

        // The key of the damaged record: the second candidate is no match.
        let id = rig.send(dget(&first_key));
        rig.step();
        rig.step();
        read_of(&rig, second, &second_key, 7);
        rig.step();
        assert_eq!(rig.take_replies(), [(id, Response::ErrCorrupt)]);
        let t = stats(&rig);
        assert_eq!(t.err_corrupt - s.err_corrupt, 1);
        assert_eq!(t.miss_durable, s.miss_durable, "ERR_CORRUPT is no miss");
        assert_eq!(t.hit_ssd_durable, s.hit_ssd_durable);
        assert!(slots(&rig, &first_key).contains(&first));
        assert!(!rig.shard.locks.is_held(lock_of_key(&rig, &first_key)));
        // The shard goes on: the good record is still there, and so is the lock table.
        assert_eq!(rig.req(dget(&second_key)), value_of(b"value 1"));
        assert_eq!(rig.shard.phase(), Phase::Ready);
    }

    // A key that is not stored: the damaged record makes the answer ERR_CORRUPT.
    #[test]
    fn an_absent_key_meets_a_damaged_record_and_gets_err_corrupt() {
        let (mut rig, order, absent) = two_cold_keys();
        let ColdKey {
            slot: first,
            key: first_key,
            ..
        } = order[0].clone();
        damage_on_disk(&mut rig, first.addr());
        rig.unchecked = true;
        let before = stats(&rig);
        let id = rig.send(dget(&absent));
        while !rig.shard.ops.is_empty() {
            assert!(rig.step());
        }
        assert_eq!(rig.take_replies(), [(id, Response::ErrCorrupt)]);
        let s = stats(&rig);
        // Two reads of the damaged candidate and one of the other one.
        assert_eq!(s.ssd_reads_get - before.ssd_reads_get, 3);
        assert_eq!(s.err_corrupt - before.err_corrupt, 1);
        assert_eq!((s.miss_durable, s.hit_ssd_durable), (0, 0));
        assert!(slots(&rig, &first_key).contains(&first));
    }

    // Acceptance 8: `ReadDone` with an error.
    // Each candidate has its own second read.
    #[test]
    fn every_candidate_gets_a_second_read_of_its_own() {
        let (mut rig, order, _) = two_cold_keys();
        let ColdKey {
            slot: first,
            key: first_key,
            ..
        } = order[0].clone();
        let ColdKey {
            slot: second,
            key: second_key,
            ..
        } = order[1].clone();
        let before = stats(&rig);
        let id = rig.send(dget(&second_key));
        for _ in 0..2 {
            read_of(&rig, first, &first_key, 7);
            rig.read_done_at(0, Err(IoError::Os(5)));
        }
        // The second candidate fails once, and is read again.
        read_of(&rig, second, &second_key, 7);
        rig.read_done_at(0, Err(IoError::Os(5)));
        read_of(&rig, second, &second_key, 7);
        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"value 1"))]);
        let end = stats(&rig);
        assert_eq!(end.read_retries - before.read_retries, 2);
        assert_eq!(end.err_read - before.err_read, 1);
        assert_eq!(end.ssd_reads_get - before.ssd_reads_get, 4);
    }

    #[test]
    fn a_read_that_fails_is_read_again_and_a_second_failure_is_err_read() {
        let (mut rig, order, absent) = two_cold_keys();
        let ColdKey {
            slot: first,
            key: first_key,
            ..
        } = order[0].clone();
        let ColdKey {
            slot: second,
            key: second_key,
            ..
        } = order[1].clone();
        let before = stats(&rig);
        let id = rig.send(dget(&second_key));
        read_of(&rig, first, &first_key, 7);
        rig.read_done_at(0, Err(IoError::Os(5)));
        read_of(&rig, first, &first_key, 7);
        let mid = stats(&rig);
        assert_eq!((mid.read_retries, mid.err_read, mid.err_corrupt), (1, 0, 0));
        rig.read_done_at(0, Err(IoError::ShortRead));
        let mid = stats(&rig);
        assert_eq!((mid.err_read - before.err_read, mid.err_corrupt), (1, 0));
        // On to the next candidate.
        read_of(&rig, second, &second_key, 7);
        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"value 1"))]);
        let end = stats(&rig);
        assert_eq!(end.ssd_reads_get - before.ssd_reads_get, 3);
        assert_eq!((end.err_read, end.err_corrupt, end.read_retries), (1, 0, 1));
        assert!(slots(&rig, &first_key).contains(&first), "the slot stays");

        // An error, then a record that is not valid: the second read decides.
        let id = rig.send(dget(&absent));
        read_of(&rig, first, &first_key, 7);
        rig.read_done_at(0, Err(IoError::Os(5)));
        let bad = damaged(&rig, first.addr());
        rig.read_done_at(0, Ok(bad));
        while !rig.shard.ops.is_empty() {
            assert!(rig.step());
        }
        assert_eq!(rig.take_replies(), [(id, Response::ErrCorrupt)]);
        let s = stats(&rig);
        assert_eq!((s.err_read, s.err_corrupt), (1, 1));
        // A record that is not valid, then an error.
        let id = rig.send(dget(&absent));
        let bad = damaged(&rig, first.addr());
        rig.read_done_at(0, Ok(bad));
        rig.read_done_at(0, Err(IoError::Os(5)));
        while !rig.shard.ops.is_empty() {
            assert!(rig.step());
        }
        assert_eq!(rig.take_replies(), [(id, Response::ErrCorrupt)]);
        let t = stats(&rig);
        assert_eq!((t.err_read, t.err_corrupt), (2, 1));
        assert_eq!(t.miss_durable, 0);
        rig.check();
    }

    // A buffer of another length than asked for is a damaged record, whatever
    // it holds, and is never read past its end.
    #[test]
    fn a_buffer_of_the_wrong_length_is_a_damaged_record() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        put(&mut rig, b"first", b"1", 0);
        let slot = put_at(&mut rig, b"straddle", &[5u8; 300], 4000);
        assert_eq!(slot.span(), 1);
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();
        let sizes = [BLOCK, BLOCK * 3, BLOCK * 5];
        for size in sizes {
            let id = rig.send(dget(b"straddle"));
            let (_, offset, len) = rig.reads()[0];
            assert_eq!(len, 2 * BLOCK);
            // A longer buffer starts with the right bytes; a shorter one has them cut.
            let good = rig.disk_buf(offset, len);
            for _ in 0..2 {
                let mut buf = AlignedBuf::zeroed(size as usize).expect("a buffer");
                let n = buf.len().min(good.len());
                buf.as_mut_slice()[..n].copy_from_slice(&good.as_slice()[..n]);
                rig.read_done_at(0, Ok(buf));
            }
            assert_eq!(
                rig.take_replies(),
                [(id, Response::ErrCorrupt)],
                "size {size}"
            );
            assert!(rig.reads().is_empty() && rig.shard.ops.is_empty());
        }
        let s = stats(&rig);
        assert_eq!(s.err_corrupt, sizes.len() as u64);
        assert_eq!(s.read_retries, sizes.len() as u64);
        assert_eq!((s.err_read, s.hit_ssd_durable, s.miss_durable), (0, 0, 0));
        // The record itself is fine.
        assert_eq!(rig.req(dget(b"straddle")), value_of(&[5u8; 300]));
    }

    // The deadline is judged when the read is done.
    #[test]
    fn a_cold_record_expires_by_the_clock_at_the_end_of_the_read() {
        let mut rig = cold_rig(&[(b"ttl-a", b"a", 5), (b"ttl-b", b"b", 5)]);
        let live_before = rig.shard.segs.meta(SegId(0)).expect("the segment").rec_live;
        let slots_before = rig.shard.index.used_slots();
        // Stored at 1000 with 5 s: expired from store time 1005.
        for (key, now, want_hit) in [(b"ttl-a", 1004, true), (b"ttl-b", 1005, false)] {
            let id = rig.send(dget(key));
            assert_eq!(rig.reads().len(), 1);
            rig.now = at(now);
            rig.step();
            let resp = if want_hit {
                value_of(&key[4..])
            } else {
                Response::NotFound
            };
            assert_eq!(rig.take_replies(), [(id, resp)], "{key:?} at {now}");
        }
        let s = stats(&rig);
        assert_eq!(
            (s.hit_ssd_durable, s.miss_durable, s.ssd_reads_get),
            (1, 1, 2)
        );
        // The expired record's slot is gone, and its segment counts one record less.
        assert!(slots(&rig, b"ttl-b").is_empty());
        assert_eq!(slots(&rig, b"ttl-a").len(), 1);
        let meta = rig.shard.segs.meta(SegId(0)).expect("the segment");
        assert_eq!(meta.rec_live, live_before - 1);
        assert_eq!(rig.shard.index.used_slots(), slots_before - 1);
        rig.check();
    }

    // A closed connection gets no reply; the GET runs to its end.
    #[test]
    fn a_closed_connection_gets_no_reply_but_the_get_finishes() {
        let mut rig = cold_rig(&[(b"gamma", b"g", 0)]);
        rig.send(dget(b"gamma"));
        rig.event(Event::ConnClosed { conn: CONN });
        assert!(rig.shard.locks.is_held(lock_of_key(&rig, b"gamma")));
        rig.step();
        assert!(rig.replies.is_empty());
        let s = stats(&rig);
        assert_eq!((s.hit_ssd_durable, s.ssd_reads_get), (1, 1));
        assert_eq!(slots(&rig, b"gamma")[0].freq(), 1);
        assert!(rig.shard.ops.is_empty() && !rig.shard.locks.is_held(lock_of_key(&rig, b"gamma")));
    }

    // `Shutdown` waits for the GET, which is answered.
    #[test]
    fn shutdown_waits_for_a_get_that_waits_for_its_read() {
        let mut rig = cold_rig(&[(b"delta", b"d", 0)]);
        let id = rig.send(dget(b"delta"));
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(rig.others.is_empty(), "{:?}", rig.others);
        rig.tick();
        assert!(rig.others.is_empty());
        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"d"))]);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(rig.others.is_empty());
        rig.settle();
        assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
        assert_eq!(rig.shard.phase(), Phase::Stopped);
    }

    // After `Fatal` nothing is processed, a `ReadDone` in flight included.
    #[test]
    fn a_read_done_after_fatal_is_ignored() {
        let mut rig = cold_rig(&[(b"epsilon", b"e", 0)]);
        rig.send(dget(b"epsilon"));
        rig.unchecked = true;
        let mut out = Vec::new();
        rig.shard.fail("test", &mut out);
        let before = stats(&rig);
        rig.step();
        assert!(rig.replies.is_empty());
        assert_eq!(stats(&rig), before);
        assert_eq!(rig.shard.phase(), Phase::Stopped);
    }

    // An id that is not waiting is ignored, a stale one too.
    #[test]
    fn a_read_done_with_an_unknown_id_changes_nothing() {
        let mut rig = cold_rig(&[(b"zeta", b"z", 0)]);
        let id = rig.send(dget(b"zeta"));
        let before = stats(&rig);
        for io in [IoId(u64::MAX), IoId(1 << 40), IoId(0xDEAD)] {
            rig.event(Event::ReadDone {
                io,
                result: Ok(rig.disk_buf(SEG_BASE, BLOCK)),
            });
            rig.event(Event::ReadDone {
                io,
                result: Err(IoError::Os(5)),
            });
        }
        assert!(rig.replies.is_empty());
        assert_eq!(stats(&rig), before);
        assert_eq!(rig.reads().len(), 1);
        rig.step();
        assert_eq!(rig.take_replies(), [(id, value_of(b"z"))]);
    }

    // A durable record in the image of an SSD segment that does not decode is
    // a candidate that is damaged, with no read to issue (section 18).
    #[test]
    fn a_damaged_record_in_the_image_of_an_ssd_segment_is_a_damaged_candidate() {
        let keys = colliding(2);
        let mut rig = D0Rig::new();
        let a = put(&mut rig, &keys[0], b"value a", 0);
        let b = put(&mut rig, &keys[1], b"value b", 0);
        let seg = a.addr().seg();
        let at = a.addr().offset() as usize + KEY_AT;
        let Some(SegImage::Mutable(buf)) =
            rig.shard.segs.meta_mut(seg).and_then(|m| m.image.as_mut())
        else {
            panic!("the open D0 segment has a mutable image");
        };
        buf.as_mut_slice()[at] ^= 0xFF;
        rig.unchecked = true;
        let order = slots(&rig, &keys[0]);
        let a_first = order[0] == a;
        let before = stats(&rig);

        assert_eq!(rig.req(dget(&keys[0])), Response::ErrCorrupt);
        assert!(rig.reads().is_empty(), "no read for an image in RAM");
        let s = stats(&rig);
        assert_eq!(s.err_corrupt - before.err_corrupt, 1);
        assert_eq!((s.miss_durable, s.hit_ram_durable), (0, 0));
        assert_eq!((s.ssd_reads_get, s.read_retries), (0, 0));

        // The other key is found; it counts the damaged one only when that
        // comes first in the traversal.
        assert_eq!(rig.req(dget(&keys[1])), value_of(b"value b"));
        let t = stats(&rig);
        assert_eq!(t.err_corrupt - s.err_corrupt, u64::from(a_first));
        assert_eq!(t.hit_ram_durable, 1);
        let addrs =
            |key: &[u8]| -> Vec<Addr> { slots(&rig, key).iter().map(|s| s.addr()).collect() };
        assert!(addrs(&keys[0]).contains(&a.addr()) && addrs(&keys[1]).contains(&b.addr()));
    }

    // Acceptance 7: damage found in RAM carries over to the cold scan.
    #[test]
    fn a_cold_get_preserves_damage_seen_in_an_ssd_image() {
        let keys = colliding(3);
        let mut rig = cold_rig(&[(&keys[0], b"cold", 0)]);
        let in_ram = put(&mut rig, &keys[1], b"in RAM", 0).addr();
        rig.unchecked = true;
        damage_image(&mut rig, in_ram);
        let before = stats(&rig);

        for (key, response) in [
            (&keys[2], Response::ErrCorrupt),
            (&keys[0], value_of(b"cold")),
        ] {
            let id = rig.send(dget(key));
            assert!(rig.take_replies().is_empty());
            assert_eq!(rig.reads().len(), 1);
            assert!(rig.step());
            assert_eq!(rig.take_replies(), [(id, response)]);
            assert!(rig.io.is_empty());
        }
        let after = stats(&rig);
        assert_eq!(after.err_corrupt - before.err_corrupt, 2);
        assert_eq!(after.hit_ssd_durable - before.hit_ssd_durable, 1);
        assert_eq!(after.miss_durable, before.miss_durable);
        assert_eq!(after.read_retries, before.read_retries);
        damage_image(&mut rig, in_ram);
        assert_idle(&rig);
    }

    // Acceptance 3: matching key bytes in another group are a nonmatch.
    #[test]
    fn a_cold_get_rejects_a_valid_record_of_the_wrong_class() {
        let key = b"alpha";
        let mut rig = cold_rig(&[(key, b"durable", 0)]);
        let slot = slots(&rig, key)[0];
        let before = stats(&rig);
        let id = rig.send(dget(key));
        read_of(&rig, slot, key, b"durable".len());
        let (_, _, len) = rig.reads()[0];
        let mut buf = AlignedBuf::zeroed(len as usize).expect("a read buffer");
        let spec = RecordSpec {
            lsn: 0,
            epoch: EPOCH,
            expire_at: 0,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key,
            value: b"cached!",
        };
        let at = (slot.addr().offset() % BLOCK) as usize;
        encode(
            &spec,
            rig.shard.segs.record_crc(),
            &mut buf.as_mut_slice()[at..],
        );
        rig.read_done_at(0, Ok(buf));

        assert_eq!(rig.take_replies(), [(id, Response::NotFound)]);
        assert_idle(&rig);
        let after = stats(&rig);
        assert_eq!(after.miss_durable - before.miss_durable, 1);
        assert_eq!(after.hit_ssd_durable, before.hit_ssd_durable);
        assert_eq!(after.read_retries, before.read_retries);
    }

    // The same damage in a RAM_HOT image is no damaged candidate: the record
    // is just not the key's.
    #[test]
    fn a_damaged_hot_copy_is_another_key_and_no_error() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let home = Addr::new(SegId(0), 64).expect("address");
        let (seg, slot) = add_hot_copy(&mut rig, b"hotkey", b"hot value", home);
        assert_eq!(rig.req(dget(b"hotkey")), value_of(b"hot value"));
        let at = slot.addr().offset() as usize + KEY_AT + 8;
        let Some(SegImage::Mutable(buf)) =
            rig.shard.segs.meta_mut(seg).and_then(|m| m.image.as_mut())
        else {
            panic!("the open segment has a mutable image");
        };
        buf.as_mut_slice()[at] ^= 0xFF;
        let before = stats(&rig);
        assert_eq!(rig.req(dget(b"hotkey")), Response::NotFound);
        let s = stats(&rig);
        assert_eq!(s.err_corrupt, before.err_corrupt);
        assert_eq!(s.miss_durable - before.miss_durable, 1);
        assert!(rig.reads().is_empty());
    }

    // From stage 5 a cache slot with no image points at a record on the SSD: a
    // GET reads it, as for the durable group.
    #[test]
    fn a_cache_slot_without_an_image_is_read() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(cput(b"cache-key", b"v")), Response::Ok);
        let get = || Op::Get {
            class: Class::Cache,
            key: b"cache-key".to_vec(),
        };
        assert_eq!(rig.req(get()), value_of(b"v"));
        // Read once, it goes to the stream without expiry when it leaves RAM.
        let seg = rig.shard.open_new.take().expect("open");
        rig.shard.segs.seal(seg);
        rig.shard.new_area.push_back(seg);
        let mut out = Vec::new();
        let victim = crate::ram::Urgent::Queued(crate::ram::Area::New, seg);
        rig.shard.evict_urgent(victim, rig.now, &mut out);
        rig.shard.flush_cache_seg(7, false, &mut out);
        rig.take_actions(out);
        rig.settle();
        let id = rig.send(get());
        assert_eq!(rig.reads().len(), 1);
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, value_of(b"v"))]);
        assert!(rig.shard.ops.is_empty());
        let s = stats(&rig);
        assert_eq!((s.hit_ssd_cache, s.ssd_reads_get), (1, 1));
        assert_eq!((s.miss_cache, s.hit_ssd_durable), (0, 0));
    }

    fn cput(key: &[u8], value: &[u8]) -> Op {
        Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s: 0,
        }
    }

    // `ssd_reads_get` is counted where the `Read` is issued, in the same step.
    #[test]
    fn the_read_counters_count_every_read_issued() {
        let (mut rig, order, absent) = two_cold_keys();
        let before = stats(&rig);
        rig.send(dget(&absent));
        let mut issued = 1u64;
        while !rig.shard.ops.is_empty() {
            let reads = rig.reads().len() as u64;
            assert_eq!(reads, 1, "at most one read per GET");
            assert_eq!(
                rig.shard.stats().ssd_reads_get - before.ssd_reads_get,
                issued
            );
            rig.step();
            issued += rig.reads().len() as u64;
        }
        assert_eq!(issued, order.len() as u64, "one read per cold candidate");
    }
    // --- T-4.2: the verification reads of durable writes ---------------------

    /// `n` keys with one tag, of which the first `stored` are cold, each in a
    /// block of its own of segment 0, with their address.
    fn cold_keys(stored: usize, n: usize) -> (D0Rig, Vec<Vec<u8>>, Vec<Addr>) {
        let keys = colliding(n);
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let puts = keys.iter().take(stored);
        let addrs = puts
            .map(|key| put(&mut rig, key, b"old", 0).addr())
            .collect();
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();
        (rig, keys, addrs)
    }

    /// Position in the queue of the read of the record at `addr`.
    fn read_pos(rig: &D0Rig, addr: Addr) -> usize {
        let at = cold_range(addr, 0).0;
        let found = rig
            .io
            .iter()
            .position(|io| matches!(io, Io::Read { offset, .. } if *offset == at));
        found.expect("a read of the record")
    }

    /// What the disk holds for the read of the record at `addr`, with a byte of
    /// its key flipped.
    fn bad_buf(rig: &D0Rig, addr: Addr) -> AlignedBuf {
        let (offset, len) = cold_range(addr, 0);
        let mut buf = rig.disk_buf(offset, len);
        buf.as_mut_slice()[(addr.offset() % BLOCK) as usize + KEY_AT] ^= 0xFF;
        buf
    }

    /// Completes every write and sync, and leaves the reads out.
    fn commit(rig: &mut D0Rig) {
        rig.tick();
        while let Some(at) = rig.io.iter().position(|io| !matches!(io, Io::Read { .. })) {
            rig.step_at(at);
        }
    }

    fn addrs(rig: &D0Rig, key: &[u8]) -> Vec<Addr> {
        slots(rig, key).iter().map(|s| s.addr()).collect()
    }

    fn live(rig: &D0Rig, seg: u32) -> u32 {
        rig.shard.segs.meta(SegId(seg)).expect("in use").rec_live
    }

    /// Nothing waits any more, and no lock is held.
    fn assert_idle(rig: &D0Rig) {
        assert!(rig.shard.ops.is_empty() && rig.io.is_empty());
        assert!(rig.shard.locks.queues.is_empty() && rig.shard.committing.is_empty());
        rig.check();
    }

    // Acceptance 1 and 2, with the read back before the commit and after it.
    #[test]
    fn a_put_over_a_cold_key_waits_for_its_read_and_its_commit() {
        for read_first in [true, false] {
            let (mut rig, keys, old) = cold_keys(1, 1);
            let before = live(&rig, 0);
            let id = rig.send(dput(&keys[0], b"new", 0));
            // The read is out in the call that appended the record.
            expect_read(&rig, old[0], encoded_len(keys[0].len(), 3, false));
            assert_eq!(rig.io.len(), 1, "the commit starts at the tick");
            assert_eq!(stats(&rig).ssd_reads_verify, 1);
            if read_first {
                rig.step();
                assert!(rig.reads().is_empty());
                assert!(rig.replies.is_empty(), "the record is not durable");
                assert_eq!(addrs(&rig, &keys[0]), old, "no slot before the sync");
                commit(&mut rig);
            } else {
                commit(&mut rig);
                assert!(rig.replies.is_empty(), "the old record is not known");
                assert_eq!(addrs(&rig, &keys[0]), old);
                assert!(rig.shard.locks.is_held(lock_of_key(&rig, &keys[0])));
                rig.step();
            }
            assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
            assert_idle(&rig);
            // One slot, of the new record, which is in RAM.
            let now = slots(&rig, &keys[0]);
            assert_eq!(now.len(), 1);
            assert_ne!(now[0].addr().seg(), SegId(0));
            assert_eq!(live(&rig, 0), before - 1);
            assert_eq!(rig.req(dget(&keys[0])), value_of(b"new"));
            let s = stats(&rig);
            assert_eq!((s.ssd_reads_verify, s.ssd_reads_get), (1, 0));
            assert_eq!((s.recover_verify_reads, s.ssd_reads_bg), (0, 0));
            assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (0, 0, 0));
        }
    }

    // Acceptance 3: the candidates are other keys, and stay.
    #[test]
    fn a_put_of_a_new_key_leaves_the_cold_keys_with_its_tag() {
        let (mut rig, keys, old) = cold_keys(2, 3);
        let before = live(&rig, 0);
        assert_eq!(rig.req(dput(&keys[2], b"new", 0)), Response::Ok);
        assert_eq!(stats(&rig).ssd_reads_verify, 2, "one read per candidate");
        assert_eq!(live(&rig, 0), before);
        assert_eq!(slots(&rig, &keys[0]).len(), 3);
        assert!(old.iter().all(|a| addrs(&rig, &keys[0]).contains(a)));
        for (key, value) in [(0, &b"old"[..]), (1, b"old"), (2, b"new")] {
            assert_eq!(rig.req(dget(&keys[key])), value_of(value));
        }
        assert_idle(&rig);
    }

    // Acceptance 4, for a key that is there and one that is not.
    #[test]
    fn a_delete_takes_the_slot_of_its_key_and_no_other() {
        for target in 0..3 {
            let (mut rig, keys, old) = cold_keys(2, 3);
            let before = live(&rig, 0);
            assert_eq!(rig.req(ddel(&keys[target])), Response::Ok);
            assert_eq!(stats(&rig).ssd_reads_verify, 2);
            let mut left = old.clone();
            if target < 2 {
                left.remove(target);
            }
            let mut now = addrs(&rig, &keys[0]);
            now.sort();
            assert_eq!(now, left);
            assert_eq!(live(&rig, 0) as usize, before as usize - (2 - left.len()));
            for (i, key) in keys.iter().enumerate() {
                let want = if i < 2 && i != target {
                    value_of(b"old")
                } else {
                    Response::NotFound
                };
                assert_eq!(rig.req(dget(key)), want);
            }
            assert_idle(&rig);
        }
    }

    // Acceptance 6, first part: the second read puts it right.
    #[test]
    fn a_verification_read_that_is_bad_once_is_done_again() {
        type Fault = fn(&D0Rig, Addr) -> Result<AlignedBuf, IoError>;
        let faults: [Fault; 4] = [
            |rig, addr| Ok(bad_buf(rig, addr)),
            |_, _| Err(IoError::Os(5)),
            // A buffer of another length is damaged, even with the record in it.
            |rig, addr| Ok(rig.disk_buf(cold_range(addr, 0).0, 2 * BLOCK)),
            |_, _| Ok(AlignedBuf::zeroed(BLOCK as usize).expect("a buffer")),
        ];
        for fault in faults {
            for commit_first in [false, true] {
                let (mut rig, keys, old) = cold_keys(2, 2);
                let id = rig.send(dput(&keys[0], b"new", 0));
                if commit_first {
                    commit(&mut rig);
                }
                let first = rig.reads();
                let result = fault(&rig, old[0]);
                let at = read_pos(&rig, old[0]);
                rig.read_done_at(at, result);
                let reads = rig.reads();
                assert_eq!(reads.len(), 2, "the same read once more");
                let of = |r: &(IoId, u64, u32)| (r.1, r.2);
                assert!(reads.iter().any(|r| of(r) == of(&first[0])));
                let s = stats(&rig);
                assert_eq!((s.read_retries, s.ssd_reads_verify), (1, 3));
                rig.settle();
                assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
                assert_eq!(rig.req(dget(&keys[0])), value_of(b"new"));
                assert_eq!(rig.req(dget(&keys[1])), value_of(b"old"));
                let s = stats(&rig);
                assert_eq!((s.read_retries, s.err_corrupt, s.err_read), (1, 0, 0));
                assert_eq!(s.ssd_reads_verify, 3);
                assert_idle(&rig);
            }
        }
    }

    // Acceptance 6, second part: damaged for good, the candidate is the old
    // record of the key, and the command still says OK.
    #[test]
    fn a_candidate_damaged_twice_is_replaced_or_removed() {
        for failed in [false, true] {
            for delete in [false, true] {
                let (mut rig, keys, old) = cold_keys(1, 1);
                let before = live(&rig, 0);
                let op = if delete {
                    ddel(&keys[0])
                } else {
                    dput(&keys[0], b"new", 0)
                };
                let id = rig.send(op);
                for _ in 0..2 {
                    let result = if failed {
                        Err(IoError::Os(5))
                    } else {
                        Ok(bad_buf(&rig, old[0]))
                    };
                    let at = read_pos(&rig, old[0]);
                    rig.read_done_at(at, result);
                }
                assert!(rig.reads().is_empty(), "no third read");
                rig.settle();
                assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
                let s = stats(&rig);
                assert_eq!((s.read_retries, s.ssd_reads_verify), (1, 2));
                let errors = (u64::from(!failed), u64::from(failed));
                assert_eq!((s.err_corrupt, s.err_read), errors);
                assert_eq!(live(&rig, 0), before - 1);
                let left = addrs(&rig, &keys[0]);
                assert_eq!(left.len(), usize::from(!delete));
                assert!(!left.contains(&old[0]));
                let want = if delete {
                    Response::NotFound
                } else {
                    value_of(b"new")
                };
                assert_eq!(rig.req(dget(&keys[0])), want);
                assert_idle(&rig);
            }
        }
    }

    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    // The three reads of one command come back in every order: candidate 1 is
    // the key, 0 is damaged for good, and 2 is another key or damaged too. By
    // INV-8 the damaged ones are other keys, so they keep their slots (D-27),
    // and can be read again later.
    #[test]
    fn a_match_keeps_the_damaged_candidates_in_every_order() {
        for order in ORDERS {
            for delete in [false, true] {
                for (commit_first, two) in [(false, false), (false, true), (true, false)] {
                    let what = format!("{order:?}, {two}, {delete}, {commit_first}");
                    let (mut rig, keys, old) = cold_keys(3, 3);
                    let before = live(&rig, 0);
                    let op = if delete {
                        ddel(&keys[1])
                    } else {
                        dput(&keys[1], b"new", 0)
                    };
                    let id = rig.send(op);
                    if commit_first {
                        commit(&mut rig);
                    }
                    for (n, &which) in order.iter().enumerate() {
                        assert_eq!(addrs(&rig, &keys[0]).len(), 3, "{what}: {n} reads");
                        assert!(rig.replies.is_empty(), "{what}: {n} reads");
                        if which == 0 || (which == 2 && two) {
                            for _ in 0..2 {
                                let at = read_pos(&rig, old[which]);
                                let bad = bad_buf(&rig, old[which]);
                                rig.read_done_at(at, Ok(bad));
                            }
                        } else {
                            let at = read_pos(&rig, old[which]);
                            rig.step_at(at);
                        }
                    }
                    assert_eq!(rig.replies.is_empty(), !commit_first, "{what}");
                    rig.settle();
                    assert_eq!(rig.take_replies(), [(id, Response::Ok)], "{what}");
                    let left = addrs(&rig, &keys[0]);
                    assert_eq!(left.len(), 3 - usize::from(delete), "{what}");
                    assert!(left.contains(&old[0]) && left.contains(&old[2]), "{what}");
                    assert!(!left.contains(&old[1]), "{what}");
                    assert_eq!(live(&rig, 0), before - 1, "{what}");
                    let s = stats(&rig);
                    let bad = 1 + u64::from(two);
                    assert_eq!((s.err_corrupt, s.read_retries), (bad, bad), "{what}");
                    rig.unchecked = true; // `assert_idle` checks the end.
                    let want = if delete {
                        Response::NotFound
                    } else {
                        value_of(b"new")
                    };
                    assert_eq!(rig.req(dget(&keys[1])), want, "{what}");
                    for other in [0, 2] {
                        assert_eq!(rig.req(dget(&keys[other])), value_of(b"old"), "{what}");
                    }
                    assert_idle(&rig);
                }
            }
        }
    }

    // No match and two damaged candidates: either may be the old record of the
    // key, so neither survives. Nothing goes before the last read is back, and
    // the order of the reads leaves no trace.
    #[test]
    fn without_a_match_every_damaged_candidate_goes_after_the_last_read() {
        for order in ORDERS {
            for delete in [false, true] {
                let what = format!("{order:?}, {delete}");
                let (mut rig, keys, old) = cold_keys(3, 4);
                let before = live(&rig, 0);
                let id = rig.send(if delete {
                    ddel(&keys[3])
                } else {
                    dput(&keys[3], b"new", 0)
                });
                for which in order {
                    assert_eq!(addrs(&rig, &keys[3]).len(), 3, "{what}");
                    assert_eq!(live(&rig, 0), before, "{what}");
                    if which == 2 {
                        let at = read_pos(&rig, old[2]);
                        rig.step_at(at);
                    } else {
                        for _ in 0..2 {
                            let at = read_pos(&rig, old[which]);
                            rig.read_done_at(at, Err(IoError::ShortRead));
                        }
                    }
                }
                // One stands for the old record until the install.
                assert_eq!(addrs(&rig, &keys[3]), [old[0], old[2]], "{what}");
                assert_eq!(live(&rig, 0), before - 1, "{what}");
                rig.settle();
                assert_eq!(rig.take_replies(), [(id, Response::Ok)], "{what}");
                let left = addrs(&rig, &keys[3]);
                assert_eq!(left.len(), 2 - usize::from(delete), "{what}");
                assert!(left.contains(&old[2]), "{what}");
                assert!(!left.contains(&old[0]) && !left.contains(&old[1]), "{what}");
                assert_eq!(live(&rig, 0), before - 2, "{what}");
                assert_eq!(stats(&rig).err_read, 2, "{what}");
                rig.unchecked = true; // `assert_idle` checks the end.
                let want = if delete {
                    Response::NotFound
                } else {
                    value_of(b"new")
                };
                assert_eq!(rig.req(dget(&keys[3])), want, "{what}");
                assert_eq!(rig.req(dget(&keys[2])), value_of(b"old"), "{what}");
                assert_idle(&rig);
            }
        }
    }

    // INV-8: the record of the key is in RAM, so no cold candidate is the key.
    #[test]
    fn a_match_in_ram_needs_no_read() {
        for op in [dput, |key: &[u8], _: &[u8], _: u32| ddel(key)] {
            let (mut rig, keys, old) = cold_keys(2, 3);
            assert_eq!(rig.req(dput(&keys[2], b"in RAM", 0)), Response::Ok);
            let before = stats(&rig).ssd_reads_verify;
            assert_eq!(rig.req(op(&keys[2], b"new", 0)), Response::Ok);
            assert_eq!(stats(&rig).ssd_reads_verify, before);
            assert!(old.iter().all(|a| addrs(&rig, &keys[2]).contains(a)));
            assert_idle(&rig);
        }
    }

    /// Damages the key of the record at `addr` in its image.
    fn damage_image(rig: &mut D0Rig, addr: Addr) {
        let meta = rig.shard.segs.meta_mut(addr.seg());
        let Some(SegImage::Mutable(buf)) = meta.and_then(|m| m.image.as_mut()) else {
            panic!("a mutable image");
        };
        buf.as_mut_slice()[addr.offset() as usize + KEY_AT] ^= 0xFF;
    }

    // Damaged records in an image count as read twice: no read, and the one with
    // the smallest address is the old record (D-27).
    #[test]
    fn damaged_candidates_in_an_image_are_old_records_without_a_read() {
        let keys = colliding(3);
        let mut rig = D0Rig::new();
        for key in &keys[..2] {
            put(&mut rig, key, b"old", 0);
        }
        rig.unchecked = true;
        let old = addrs(&rig, &keys[2]);
        for &addr in &old {
            damage_image(&mut rig, addr);
        }
        let before = live(&rig, 0);
        let id = rig.send(dput(&keys[2], b"new", 0));
        assert!(rig.reads().is_empty());
        assert_eq!(
            addrs(&rig, &keys[2]),
            old[..1],
            "the second one goes at once"
        );
        assert_eq!(live(&rig, 0), before - 1);
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert_eq!(slots(&rig, &keys[2]).len(), 1);
        let s = stats(&rig);
        assert_eq!((s.err_corrupt, s.ssd_reads_verify), (2, 0));
        assert_eq!(rig.req(dget(&keys[2])), value_of(b"new"));

        // Next to a match in RAM the damaged one is another key: it stays.
        let new = addrs(&rig, &keys[2])[0];
        assert_eq!(rig.req(dput(&keys[0], b"other", 0)), Response::Ok);
        damage_image(&mut rig, new);
        assert_eq!(rig.req(dput(&keys[0], b"again", 0)), Response::Ok);
        assert!(addrs(&rig, &keys[2]).contains(&new));
        assert_eq!(rig.req(dget(&keys[0])), value_of(b"again"));
    }

    // One damaged candidate in an image and a cold one: the cold one decides
    // whether the damaged one is another key and stays (D-27).
    #[test]
    fn a_cold_match_keeps_a_candidate_damaged_in_an_image() {
        for matches in [true, false] {
            let (mut rig, keys, old) = cold_keys(1, 3);
            let in_ram = put(&mut rig, &keys[1], b"in RAM", 0).addr();
            rig.unchecked = true;
            damage_image(&mut rig, in_ram);
            let before = stats(&rig);
            let target = if matches { &keys[0] } else { &keys[2] };
            let id = rig.send(dput(target, b"new", 0));
            assert_eq!(rig.reads().len(), 1);
            assert!(addrs(&rig, target).contains(&in_ram));
            rig.step();
            assert!(addrs(&rig, target).contains(&in_ram));
            rig.settle();
            assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
            let left = addrs(&rig, target);
            assert_eq!(left.contains(&in_ram), matches);
            assert_eq!(left.contains(&old[0]), !matches, "replaced or removed");
            assert_eq!(left.len(), 2);
            assert_eq!(stats(&rig).err_corrupt - before.err_corrupt, 1);
            assert_eq!(rig.req(dget(target)), value_of(b"new"));
        }
    }

    // T-4.3 next to D-27: the image of a remembered damaged record may go while
    // the operation waits, and its slot stays where it is, now of a cold record.
    // A record of the lock that can be read keeps the whole segment.
    #[test]
    fn an_eviction_leaves_the_slots_of_remembered_candidates() {
        for matches in [true, false] {
            for pinned in [false, true] {
                let what = format!("{matches}, {pinned}");
                let (mut rig, keys, old) = cold_keys(1, 4);
                let in_ram = put(&mut rig, &keys[1], b"in RAM", 0);
                let other = pinned.then(|| put(&mut rig, &keys[2], b"other", 0));
                let seg = in_ram.addr().seg();
                rig.shard
                    .index
                    .set_freq(probe(&keys[1]), in_ram.addr(), crate::consts::FREQ_MAX);
                rig.unchecked = true;
                damage_image(&mut rig, in_ram.addr());
                let target = if matches { &keys[0] } else { &keys[3] };
                let op = rig.send(dput(target, b"new", 0));
                // The segment gets full and durable while the read is out.
                let mut fills = 0;
                while !rig.shard.new_area.ids().contains(&seg) {
                    let key = format!("fill {fills}").into_bytes();
                    let id = rig.send(dput(&key, &[7; VAL_MAX], 0));
                    commit(&mut rig);
                    assert_eq!(rig.take_replies(), [(id, Response::Ok)], "{what}");
                    fills += 1;
                }
                rig.shard.evict_urgent(
                    crate::ram::Urgent::Queued(crate::ram::Area::New, seg),
                    rig.now,
                    &mut Vec::new(),
                );
                let image = rig.shard.segs.meta(seg).expect("in use").image.is_some();
                assert_eq!(image, pinned, "{what}");
                for addr in [in_ram.addr(), old[0]] {
                    assert!(addrs(&rig, target).contains(&addr), "{what}");
                }
                if !pinned {
                    // With the damaged image gone, the store is whole again.
                    rig.unchecked = false;
                    rig.check();
                }

                let id = rig.send(dget(target));
                rig.settle();
                assert_eq!(
                    rig.take_replies(),
                    [(op, Response::Ok), (id, value_of(b"new"))]
                );
                let left = addrs(&rig, target);
                assert_eq!(left.contains(&in_ram.addr()), matches, "{what}");
                assert_eq!(left.contains(&old[0]), !matches, "{what}");
                if let Some(other) = other {
                    assert!(left.contains(&other.addr()), "{what}");
                }
                if matches && !pinned {
                    // Only the image was damaged.
                    assert_eq!(rig.req(dget(&keys[1])), value_of(b"in RAM"));
                }
            }
        }
    }

    // INV-24 covers every candidate an operation remembers: a damaged one that
    // is not the only one, and damaged ones next to the match.
    #[test]
    fn the_check_wants_the_slot_of_every_damaged_candidate() {
        for matches in [false, true] {
            let (mut rig, keys, old) = cold_keys(4, 5);
            let target = if matches { &keys[2] } else { &keys[4] };
            rig.send(dput(target, b"new", 0));
            for addr in &old[..2] {
                for _ in 0..2 {
                    let at = read_pos(&rig, *addr);
                    rig.read_done_at(at, Err(IoError::ShortRead));
                }
            }
            // The read of old[3] stays out, so the operation keeps waiting.
            let at = read_pos(&rig, old[2]);
            rig.step_at(at);
            rig.check();
            let remembered = if matches { &old[..3] } else { &old[..2] };
            for addr in remembered {
                let p = probe(target);
                assert!(rig.shard.index.remove(p, *addr));
                for result in [
                    rig.shard.check_invariants(&rig.disk),
                    rig.shard.check_quick(&rig.disk),
                ] {
                    let text = result.expect_err("a slot is gone");
                    assert!(text.starts_with("INV-24:"), "{text}");
                }
                rig.shard.index.insert(p, *addr, 0, 0).expect("room");
            }
            rig.check();
        }
    }

    // A write that waits for its read does not hold up the ones behind it, in
    // the same commit or in later ones.
    #[test]
    fn a_waiting_verification_does_not_block_other_keys() {
        let (mut rig, keys, _) = cold_keys(1, 1);
        let slow = rig.send(dput(&keys[0], b"new", 0));
        let same = rig.send(dput(b"same commit", b"1", 0));
        commit(&mut rig);
        assert_eq!(rig.take_replies(), [(same, Response::Ok)]);
        let later = rig.send(dput(b"later commit", b"2", 0));
        commit(&mut rig);
        assert_eq!(rig.take_replies(), [(later, Response::Ok)]);
        assert!(rig.shard.committing.is_empty());
        rig.step();
        assert_eq!(rig.take_replies(), [(slow, Response::Ok)]);
        assert_idle(&rig);
    }

    // The lock is held from the append to the reply, and the queue behind it
    // runs in order; a second write of the key finds the first one in RAM.
    #[test]
    fn requests_behind_a_verification_run_in_order() {
        let (mut rig, keys, _) = cold_keys(1, 2);
        let a = rig.send(dput(&keys[0], b"1", 0));
        let b = rig.send(dget(&keys[0]));
        let c = rig.send(dput(&keys[0], b"2", 0));
        let d = rig.send(dget(&keys[0]));
        let e = rig.send(ddel(&keys[0]));
        let f = rig.send(dget(&keys[0]));
        commit(&mut rig);
        assert!(rig.replies.is_empty());
        assert_eq!(rig.reads().len(), 1);
        rig.settle();
        let ok = Response::Ok;
        assert_eq!(
            rig.take_replies(),
            [
                (a, ok.clone()),
                (b, value_of(b"1")),
                (c, ok.clone()),
                (d, value_of(b"2")),
                (e, ok),
                (f, Response::NotFound),
            ]
        );
        assert_eq!(stats(&rig).ssd_reads_verify, 1);
        assert_idle(&rig);
    }

    #[test]
    fn a_closed_connection_and_a_shutdown_let_the_verification_finish() {
        let (mut rig, keys, _) = cold_keys(2, 2);
        rig.send_on(CONN + 1, dput(&keys[0], b"new", 0));
        rig.event(Event::ConnClosed { conn: CONN + 1 });
        rig.settle();
        assert!(rig.replies.is_empty());
        assert_eq!(rig.req(dget(&keys[0])), value_of(b"new"));

        let id = rig.send(ddel(&keys[1]));
        rig.event(Event::Shutdown);
        commit(&mut rig);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(rig.others.is_empty() && rig.replies.is_empty());
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
        assert_eq!(slots(&rig, &keys[1]).len(), 1);
    }

    // A failed write stops the shard, reads in flight or not.
    #[test]
    fn a_failed_commit_is_fatal_while_a_verification_waits() {
        let (mut rig, keys, old) = cold_keys(1, 1);
        rig.send(dput(&keys[0], b"new", 0));
        rig.tick();
        rig.unchecked = true;
        let write = rig.io.iter().find_map(|io| match io {
            Io::Write { io, .. } => Some(*io),
            _ => None,
        });
        rig.event(Event::WriteDone {
            io: write.expect("the commit"),
            result: Err(IoError::Os(5)),
        });
        assert!(matches!(rig.others.as_slice(), [Action::Fatal { .. }]));
        let before = stats(&rig);
        let at = read_pos(&rig, old[0]);
        rig.step_at(at);
        assert_eq!((rig.others.len(), rig.replies.len()), (1, 0));
        assert_eq!(stats(&rig), before);
        assert_eq!(addrs(&rig, &keys[0]), old);
    }

    // With no slot left, a cold old record is not known to be there: the PUT is
    // refused before it leaves a trace. A DELETE needs no slot.
    #[test]
    fn a_full_index_refuses_a_put_over_a_cold_key() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 1;
        let mut rig = D0Rig::with(c, SSD_SEGS);
        rig.shard.index.limit_overflow_for_test(0);
        for k in 0..7u8 {
            assert_eq!(rig.req(dput(&[k], b"v", 0)), Response::Ok);
        }
        while rig.shard.new_area.is_empty() {
            assert_eq!(rig.req(dput(&[0], &[9; VAL_MAX], 0)), Response::Ok);
        }
        rig.go_cold(SegId(0));
        rig.tick();
        let (lsn, before) = (rig.next_lsn(), stats(&rig));
        assert_eq!(rig.req(dput(&[3], b"w", 0)), Response::ErrFull);
        assert_eq!(rig.next_lsn(), lsn);
        assert_eq!(stats(&rig), before);
        assert_idle(&rig);
        assert_eq!(rig.req(dput(&[0], b"in RAM", 0)), Response::Ok);
        assert_eq!(rig.req(ddel(&[4])), Response::Ok);
        assert_eq!(rig.req(dput(&[3], b"w", 0)), Response::Ok);
        assert_eq!(rig.req(dget(&[3])), value_of(b"w"));
        assert_idle(&rig);
    }

    // Architecture section 13.2 step 3: applied again, a record changes nothing.
    #[test]
    fn a_replayed_record_that_has_its_slot_changes_nothing() {
        let mut rig = D0Rig::new();
        let slot = put(&mut rig, b"key", b"v", 0);
        assert_eq!(rig.req(dget(b"key")), value_of(b"v"));
        let before = (slots(&rig, b"key"), live(&rig, 0));
        assert_eq!(before.0[0].freq(), 1);
        for span in [Some(slot.span()), None] {
            let old = Some(slot.addr());
            let done = rig
                .shard
                .install_replayed(probe(b"key"), old, slot.addr(), span);
            assert!(done.is_ok());
            assert_eq!((slots(&rig, b"key"), live(&rig, 0)), before);
        }
    }

    // `check` compares what the operations wait for with the reads in flight.
    #[test]
    fn a_miscounted_verification_is_an_error() {
        for wrong in [0, 1, 3] {
            let (mut rig, keys, _) = cold_keys(2, 3);
            rig.send(dput(&keys[2], b"new", 0));
            for op in rig.shard.ops.iter_mut() {
                if let Pending::WriteDur(write) = op {
                    let right = Verify::Pending {
                        waiting: 2,
                        found: None,
                        damaged: Vec::new(),
                    };
                    assert_eq!(write.verify, right);
                    write.verify = Verify::Pending {
                        waiting: wrong,
                        found: None,
                        damaged: Vec::new(),
                    };
                }
            }
            for result in [
                rig.shard.check_invariants(&rig.disk),
                rig.shard.check_quick(&rig.disk),
            ] {
                let text = result.expect_err("a wrong count");
                assert!(text.starts_with("INV-17: 2 verification"), "{text}");
            }
        }
    }

    // T-6.1 acceptance 3: ERR_FULL before an LSN creates no gap.
    #[test]
    fn err_full_before_lsn_leaves_no_gap_in_install_mark() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 1;
        // `reserve_put()` is 14; with 16 SSD segments (1 reserved for D0), 15 are free.
        let mut rig = D0Rig::with(c, 16);
        assert_eq!(rig.req(dput(b"a", b"1", 0)), Response::Ok);
        assert_eq!(rig.shard.install_mark(), 1);
        assert_eq!(rig.next_lsn(), 2);

        // SSD reserve reached: PUT gets ERR_FULL before taking an LSN.
        while rig.shard.segs.ssd_free() > rig.shard.segs.reserve_put() {
            let k = format!("f{}", rig.next_lsn());
            assert_eq!(rig.req(dput(k.as_bytes(), &[7; VAL_MAX], 0)), Response::Ok);
        }
        let (lsn_before, mark_before) = (rig.next_lsn(), rig.shard.install_mark());
        assert_eq!(rig.req(dput(b"refused", b"v", 0)), Response::ErrFull);
        assert_eq!(rig.next_lsn(), lsn_before);
        assert_eq!(rig.shard.install_mark(), mark_before);
        assert!(rig.shard.uninstalled_lsns().is_empty());

        // Index full: PUT gets ERR_FULL before taking an LSN.
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 1;
        let mut rig = D0Rig::with(c, SSD_SEGS);
        rig.shard.index.limit_overflow_for_test(0);
        for k in 0..7u8 {
            assert_eq!(rig.req(dput(&[k], b"v", 0)), Response::Ok);
        }
        assert_eq!(rig.req(dput(&[9], b"v", 0)), Response::ErrFull);
        assert_eq!(rig.next_lsn(), 8);
        assert_eq!(rig.shard.install_mark(), 7);
        assert!(rig.shard.uninstalled_lsns().is_empty());
        assert_eq!(rig.req(ddel(&[0])), Response::Ok);
        assert_eq!(rig.next_lsn(), 9);
        assert_eq!(rig.shard.install_mark(), 8);
        assert!(rig.shard.uninstalled_lsns().is_empty());
        assert_idle(&rig);
    }

    // T-6.1 acceptance 4: every issued LSN installs even after ConnClosed and
    // for a DELETE of an absent key.
    #[test]
    fn issued_lsns_install_after_conn_closed_and_for_absent_delete() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        // Three keys with distinct tags so they do not share a lock.
        let (k0, k1, k2) = (b"key-alpha", b"key-beta", b"key-gamma");
        assert_eq!(rig.req(dput(k0, b"old0", 0)), Response::Ok);
        assert_eq!(rig.req(dput(k1, b"old1", 0)), Response::Ok);
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();

        let mark0 = rig.shard.install_mark();
        let lsn_put = rig.next_lsn();
        rig.send_on(77, dput(k0, b"updated", 0));
        rig.event(Event::ConnClosed { conn: 77 });
        rig.send_on(88, ddel(k2)); // absent key
        rig.event(Event::ConnClosed { conn: 88 });
        rig.send_on(99, ddel(k1)); // existing key
        rig.event(Event::ConnClosed { conn: 99 });

        assert_eq!(rig.shard.uninstalled_lsns().len(), 3);
        assert_eq!(rig.shard.install_mark(), mark0);
        rig.settle();

        assert!(rig.replies.is_empty());
        assert_eq!(rig.shard.install_mark(), lsn_put + 2);
        assert!(rig.shard.uninstalled_lsns().is_empty());
        assert!(rig.shard.install.installed().is_empty());
        assert_eq!(rig.req(dget(k0)), value_of(b"updated"));
        assert_eq!(rig.req(dget(k1)), Response::NotFound);
        assert_eq!(rig.req(dget(k2)), Response::NotFound);
        assert_idle(&rig);
    }

    // T-6.1 acceptance 6: three waiting durable writes (LSN 5, 6, 7); install 5
    // and 7, smallest uninstalled entry is 6 with its exact D0 address; install
    // 6, table is empty.
    #[test]
    fn uninstalled_table_exposes_smallest_lsn_and_exact_d0_address() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        // Three distinct keys (distinct locks) all stored in segment 0, then made cold.
        let keys: [&[u8]; 3] = [b"alpha", b"beta", b"gamma"];
        let lock_of = |k: &[u8]| {
            let h = key_hash_of(SEED, Class::Durable, k);
            lock_key(h.bucket(rig.shard.cfg.nbuckets), h.tag(), Class::Durable)
        };
        assert_ne!(lock_of(keys[0]), lock_of(keys[1]));
        assert_ne!(lock_of(keys[1]), lock_of(keys[2]));
        assert_ne!(lock_of(keys[0]), lock_of(keys[2]));
        for k in keys {
            assert_eq!(rig.req(dput(k, b"old", 0)), Response::Ok);
        }
        rig.fill_first_segment();
        let target_base = rig.next_lsn();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();

        // Issue three durable writes on distinct keys, each waiting for one
        // verification read of segment 0.
        let (lsn5, lsn6, lsn7) = (target_base, target_base + 1, target_base + 2);
        rig.send(dput(keys[0], b"v5", 0));
        rig.send(dput(keys[1], b"v6", 0));
        rig.send(dput(keys[2], b"v7", 0));
        let addr_of_lsn = |rig: &D0Rig, want: Lsn| {
            rig.shard
                .ops
                .iter()
                .find_map(|op| match op {
                    Pending::WriteDur(w) if w.lsn == want => Some(w.new_addr),
                    _ => None,
                })
                .expect("waiting write")
        };
        let (a5, a6, a7) = (
            addr_of_lsn(&rig, lsn5),
            addr_of_lsn(&rig, lsn6),
            addr_of_lsn(&rig, lsn7),
        );
        assert!(!a5.seg().is_ram_only());
        assert!(!a6.seg().is_ram_only());
        assert!(!a7.seg().is_ram_only());
        assert_eq!(rig.shard.uninstalled_lsns().get(&lsn6), Some(&a6));

        // Commit all three so only their verification reads remain.
        commit(&mut rig);
        assert_eq!(rig.shard.install_mark(), lsn5 - 1);
        assert_eq!(rig.reads().len(), 3);

        // Install lsn5 (read 0), then lsn7 (now read 1, skipping lsn6 at read 0).
        rig.step_at(0);
        assert_eq!(rig.shard.install_mark(), lsn5);
        rig.step_at(1);
        assert_eq!(rig.shard.install_mark(), lsn5);
        assert_eq!(
            rig.shard.install.installed(),
            &std::collections::BTreeSet::from([lsn7])
        );
        assert_eq!(rig.shard.install.replay_point(), Some((lsn6, a6)));
        assert_eq!(
            rig.shard.uninstalled_lsns().first_key_value(),
            Some((&lsn6, &a6))
        );
        rig.check();

        // Install lsn6: table becomes empty and mark jumps to lsn7.
        rig.step_at(0);
        assert_eq!(rig.shard.install_mark(), lsn7);
        assert!(rig.shard.uninstalled_lsns().is_empty());
        assert!(rig.shard.install.installed().is_empty());
        assert_eq!(rig.shard.install.replay_point(), None);
        assert_idle(&rig);
    }

    // Prompt watch item: hot copy address is never stored in uninstalled table;
    // the table holds the D0 address where the record was written.
    #[test]
    fn uninstalled_address_is_always_d0_not_ram_hot() {
        let (mut rig, keys, _) = cold_keys(1, 2);
        // Promote keys[0] to RAM_HOT by reading it twice while cold.
        assert_eq!(rig.req(dget(&keys[0])), value_of(b"old"));
        assert_eq!(rig.req(dget(&keys[0])), value_of(b"old"));
        assert!(addrs(&rig, &keys[0])[0].seg().is_ram_only());
        assert!(rig.shard.uninstalled_lsns().is_empty());
        assert_eq!(rig.shard.install_mark(), rig.next_lsn() - 1);

        // Overwriting it records the new D0 address, not the RAM_HOT address.
        let lsn = rig.next_lsn();
        rig.send(dput(&keys[0], b"new", 0));
        let entry = rig
            .shard
            .uninstalled_lsns()
            .get(&lsn)
            .copied()
            .expect("uninstalled");
        assert!(!entry.seg().is_ram_only());
        rig.settle();
        assert!(rig.shard.uninstalled_lsns().is_empty());
        assert_eq!(rig.shard.install_mark(), lsn);
    }

    // Review of T-8.4, finding 4: during replay the bytes ahead of the cursor
    // are not checked yet, so what they say is read again before it counts.
    #[test]
    fn a_tombstone_ahead_of_the_replay_cursor_is_read_again_not_judged_damaged() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"v", 0)), Response::Ok);
        assert_eq!(rig.req(ddel(b"k")), Response::Ok);
        let mut found = None;
        for seg in rig.shard.segs.ssd_ids_in_use() {
            let Some(image) = &rig.shard.segs.meta(seg).expect("in use").image else {
                continue;
            };
            let crc = rig.shard.segs.record_crc();
            crate::record::walk_segment(image.bytes(), SEG_HDR, crc, |off, r| {
                if r.tombstone {
                    found = Some((seg, off));
                }
                true
            });
        }
        let (seg, off) = found.expect("the delete record");
        let addr = Addr::new(seg, off).expect("valid address");
        let slot = Slot::new(addr, 0, Class::Durable, 0, 1);
        rig.shard.phase = Phase::Booting;
        assert!(
            matches!(
                rig.shard.candidate(slot, Class::Durable, b"k"),
                Candidate::Damaged
            ),
            "behind the cursor"
        );
        rig.shard.segs.replayed_before(seg, off, 1, 0, 1);
        assert!(
            matches!(
                rig.shard.candidate(slot, Class::Durable, b"k"),
                Candidate::Cold
            ),
            "ahead of the cursor"
        );
    }
}

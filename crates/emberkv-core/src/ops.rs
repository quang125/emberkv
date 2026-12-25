//! Request handling (`docs/architecture.md` sections 9.1, 9.2 and 9.4, cache
//! group), the key lock table (section 6.3) and the "recently evicted" filter
//! (section 8.5).
//!
//! Every request goes through the same checks, in this order: length limits,
//! group, shard, and only then the operation. Cache-group commands never wait
//! for I/O, so each one is answered within the `handle` call that brought it.

use std::collections::{BTreeMap, VecDeque};

use crate::api::{Op, Response};
use crate::consts::{GHOST_SLOTS, KEY_MAX, KEY_MIN, REC_ALIGN, SEG_SIZE, VAL_MAX};
use crate::index::Probe;
use crate::record::{encoded_len, RecordSpec};
use crate::segtab::SegState;
use crate::shard::Shard;
use crate::types::{span_of, Addr, Class, KeyHash, SegId, Slot, Stream, Time};

// ---------------------------------------------------------------------------
// Key locks (`docs/architecture.md` section 6.3)
// ---------------------------------------------------------------------------

/// Id of an entry of the pending-operation table: a 32-bit slab index plus a
/// 32-bit generation, so a stale id never names a reused entry. The table
/// itself comes with T-3.3.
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
/// in arrival order. A lock is held while its key is in the map. In stage 2 no
/// operation holds a lock; holding, queueing and releasing come with T-3.3.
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
}

impl std::fmt::Debug for Ghost {
    /// The slots in use, not the whole array.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let used = self.slots.iter().filter(|&&v| v != GHOST_EMPTY).count();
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
        }
    }

    /// Record that the key with hash `h` was evicted. Written by eviction (`ram`).
    pub fn insert(&mut self, h: KeyHash) {
        let pos = Ghost::pos(h);
        if let Some(slot) = self.slots.get_mut(pos) {
            *slot = Ghost::value(h);
        }
    }

    /// True when the slot of `h` holds the value of `h`.
    pub fn contains(&self, h: KeyHash) -> bool {
        self.slots.get(Ghost::pos(h)) == Some(&Ghost::value(h))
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

/// What a candidate slot holds, judged by comparing keys on the record
/// (`docs/architecture.md` section 6.2: key bytes and group bit).
enum Candidate {
    /// The record of the key being looked up, with its expiry.
    Same { expire_at: u32 },
    /// The record of another key with the same tag, or a slot that is skipped
    /// because its record cannot be read.
    Other,
    /// The record is not in RAM (a shard with files only, from stage 5).
    Cold,
}

impl Shard {
    /// Runs one request that reached a `Ready` shard at `now`, whose store
    /// time is `wall`, and returns its reply.
    pub(crate) fn run_op(&mut self, now: Time, wall: u32, op: Op) -> Response {
        match op {
            Op::Stats => {
                self.refresh_gauges();
                Response::Stats(self.stats.render())
            }
            Op::Get { class, key } => match self.check_request(class, &key, &[]) {
                Ok(h) => self.get_cache(h, &key, wall),
                Err(resp) => resp,
            },
            Op::Put {
                class,
                key,
                value,
                ttl_s,
            } => match self.check_request(class, &key, &value) {
                Ok(h) => {
                    let clamped = Time {
                        mono_ns: now.mono_ns,
                        wall_s: wall,
                    };
                    self.put_cache(h, &key, &value, expire_at(wall, ttl_s), clamped)
                }
                Err(resp) => resp,
            },
            Op::Delete { class, key } => match self.check_request(class, &key, &[]) {
                Ok(h) => self.delete_cache(h, &key),
                Err(resp) => resp,
            },
        }
    }

    /// The checks every keyed request passes, in order: length limits, group,
    /// shard. Returns the key hash, or the error reply.
    fn check_request(&self, class: Class, key: &[u8], value: &[u8]) -> Result<KeyHash, Response> {
        if key.len() < KEY_MIN {
            return Err(Response::ErrBadRequest);
        }
        if key.len() > KEY_MAX || value.len() > VAL_MAX {
            return Err(Response::ErrTooLarge);
        }
        // Stage 2 runs only RAM-only stores, which have no durable group.
        if class == Class::Durable {
            return Err(Response::ErrBadRequest);
        }
        let h = key_hash_of(self.cfg.hash_seed, class, key);
        if self.cfg.nshards > 1 && h.shard(self.cfg.nshards) != self.cfg.shard_id {
            return Err(Response::ErrWrongShard);
        }
        Ok(h)
    }

    /// Compares the key on the record of `slot` with `key` (bytes and group).
    fn candidate(&self, slot: Slot, class: Class, key: &[u8]) -> Candidate {
        match self.segs.read(slot.addr()) {
            None if !self.cfg.ram_only => Candidate::Cold,
            Some(Ok(rec)) if rec.class == class && rec.key == key => Candidate::Same {
                expire_at: rec.expire_at,
            },
            // A record that does not decode is not the key's record. In a
            // RAM-only shard every record is in RAM, so a slot with no RAM
            // image is a fault of the store, like one that does not decode:
            // both are skipped and left in place, and `check_invariants`
            // reports them (INV-7, T-2.6). Stage 2 spec, T-2.4 contract.
            Some(_) | None => Candidate::Other,
        }
    }

    /// GET in the cache group (`docs/architecture.md` section 9.1, steps 1 to 3).
    fn get_cache(&mut self, h: KeyHash, key: &[u8], wall: u32) -> Response {
        self.stats.get_cache += 1;
        let probe = probe_of(h, Class::Cache);
        for slot in self.index.candidates(probe).iter() {
            let Candidate::Same { expire_at } = self.candidate(slot, Class::Cache, key) else {
                // Another key with the same tag, or (from stage 5) a cold
                // candidate, which a later stage reads.
                continue;
            };
            let addr = slot.addr();
            if is_expired(expire_at, wall) {
                self.index.remove(probe, addr);
                self.lower_live(addr.seg());
                break;
            }
            let Some(Ok(rec)) = self.segs.read(addr) else {
                break;
            };
            let value = rec.value.to_vec();
            self.index.bump_freq(probe, addr);
            self.stats.hit_ram_cache += 1;
            return Response::Value(value);
        }
        self.stats.miss_cache += 1;
        Response::NotFound
    }

    /// PUT in the cache group (`docs/architecture.md` section 9.2).
    fn put_cache(
        &mut self,
        h: KeyHash,
        key: &[u8],
        value: &[u8],
        expire_at: u32,
        now: Time,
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
        // it runs before anything changes. First, read only: whether a slot
        // of the tag holds the key (an overwrite repoints that slot and needs
        // no new one), and whether the record has room.
        let overwrite = self
            .index
            .candidates(probe)
            .iter()
            .any(|s| matches!(self.candidate(s, Class::Cache, key), Candidate::Same { .. }));
        // Step 1, the space. No room: emergency eviction (section 8.1) frees a
        // segment, but it changes the shard, so for now only the segment it
        // would free is found, read only. None: the write is refused.
        let urgent = if self.has_room(len) {
            None
        } else {
            match self.urgent_victim() {
                Some(victim) => Some(victim),
                None => return Response::ErrFull,
            }
        };
        // Then the new slot, before the record exists, so at a placeholder
        // address. On `IndexFull` the index is unchanged (D-22) and nothing
        // else has changed yet: the emergency eviction has not run. From here
        // on the PUT goes through.
        let held = placeholder();
        if !overwrite && self.index.insert(probe, held, 0, 0).is_err() {
            return Response::ErrFull;
        }
        if let Some(victim) = urgent {
            self.evict_urgent(victim, now);
        }
        let Some(addr) = self.append_new(&spec, now) else {
            // Not reached: there was room, or the eviction freed a segment.
            // The new slot does not stay.
            if !overwrite {
                self.index.remove(probe, held);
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
            match self.candidate(slot, Class::Cache, key) {
                Candidate::Same { .. } => {
                    if replaced {
                        // A second slot for the key (INV-8 says there is none) goes.
                        self.index.remove(probe, old);
                    } else {
                        self.index.replace(probe, old, addr, span);
                        replaced = true;
                    }
                    self.lower_live(old.seg());
                }
                Candidate::Cold => {
                    self.index.remove(probe, old);
                }
                Candidate::Other => {}
            }
        }
        if !overwrite {
            // The new slot gets the record's address. The eviction only drops
            // or moves records, so it made no record of the key, and no slot
            // was repointed above.
            self.index.replace(probe, held, addr, span);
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
        // `replace` keeps the old read counter; section 8.2 sets it.
        self.index.set_freq(probe, addr, freq);
        self.raise_live(addr.seg());

        self.stats.put_cache += 1;
        // Lengths are at most KEY_MAX + VAL_MAX, far below u64::MAX.
        self.stats.client_bytes_cache += (key.len() + value.len()) as u64;
        Response::Ok
    }

    /// DELETE in the cache group (`docs/architecture.md` section 9.4).
    fn delete_cache(&mut self, h: KeyHash, key: &[u8]) -> Response {
        let probe = probe_of(h, Class::Cache);
        for slot in self.index.candidates(probe).iter() {
            let old = slot.addr();
            match self.candidate(slot, Class::Cache, key) {
                Candidate::Same { .. } => {
                    self.index.remove(probe, old);
                    self.lower_live(old.seg());
                }
                Candidate::Cold => {
                    self.index.remove(probe, old);
                }
                Candidate::Other => {}
            }
        }
        self.stats.delete_cache += 1;
        Response::Ok
    }

    /// True when `append_new` finds room for a record of `len` bytes: it fits
    /// in the open `RAM_NEW` segment, or a RAM segment is free. Changes nothing.
    fn has_room(&self, len: u32) -> bool {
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
        fits_open || self.segs.ram_free() > 0
    }

    /// Appends `spec` to the open `RAM_NEW` segment. When the record does not
    /// fit, opens another segment, then seals the old one and queues it in the
    /// new area. `None` when no RAM segment is free; the open segment is then
    /// left as it was. `put_cache` runs the emergency eviction (section 8.1)
    /// before it calls this.
    fn append_new(&mut self, spec: &RecordSpec, now: Time) -> Option<Addr> {
        if let Some(seg) = self.open_new {
            if let Some(addr) = self.segs.append(seg, spec) {
                return Some(addr);
            }
        }
        let fresh = self.segs.alloc_ram(Stream::RamNew, now)?;
        if let Some(full) = self.open_new.replace(fresh) {
            self.segs.seal(full);
            self.new_area.push_back(full);
        }
        // A fresh segment holds any record within the limits.
        self.segs.append(fresh, spec)
    }

    /// A slot now points at a record of `seg`.
    pub(crate) fn raise_live(&mut self, seg: SegId) {
        if let Some(meta) = self.segs.meta_mut(seg) {
            meta.rec_live = meta.rec_live.saturating_add(1);
        }
    }

    /// A slot no longer points at a record of `seg`.
    pub(crate) fn lower_live(&mut self, seg: SegId) {
        if let Some(meta) = self.segs.meta_mut(seg) {
            meta.rec_live = meta.rec_live.saturating_sub(1);
        }
    }
}

/// Address of a new slot until its record is written (`put_cache`): offset
/// `SEG_SIZE - REC_ALIGN`, where no record can start because every record is
/// longer than `REC_ALIGN` bytes, in segment 0, which no RAM segment operation
/// touches. So no slot and no record ever has this address.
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
    fn put_then_get_returns_the_value() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"alpha", b"one", 0), Response::Ok);
        assert_eq!(rig.get(b"alpha"), Response::Value(b"one".to_vec()));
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

    #[test]
    fn get_of_a_missing_key_is_not_found() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.get(b"nothing"), Response::NotFound);
        assert_eq!(rig.put(b"alpha", b"one", 0), Response::Ok);
        assert_eq!(rig.get(b"alph"), Response::NotFound);
        assert_eq!(rig.get(b"alphaa"), Response::NotFound);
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
    fn ttl_zero_never_expires() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        rig.now = at(u32::MAX);
        assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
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

    #[test]
    fn single_shard_never_answers_wrong_shard() {
        let mut c = cfg(RAM_SEGS_MIN);
        c.nshards = 1;
        c.shard_id = 0;
        let mut rig = Rig::new(c);
        for i in 0..200u32 {
            let key = format!("s-{i}").into_bytes();
            assert_eq!(rig.put(&key, b"v", 0), Response::Ok);
        }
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
    fn stats_counts_and_lists_stage2_names_in_order() {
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
                "put_cache",
                "delete_cache",
                "hit_ram_cache",
                "miss_cache",
                "client_bytes_cache",
                "ram_segs_used",
                "ram_drop_cold",
                "ram_drop_expired",
                "ram_to_hot",
                "index_used_slots",
                "index_overflow_buckets",
                "index_bytes",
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
    // is not in RAM is dropped by a PUT or DELETE with the same tag, and
    // skipped by a GET. Stage 2 opens only RAM-only shards, so the flag is
    // turned off after `open`.
    #[test]
    fn cold_cache_slots_with_the_tag_are_removed_by_writes() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.shard.cfg.ram_only = false;
        let probe = probe_of(hash(b"k"), Class::Cache);
        let cold = Addr::new(SegId(5), SEG_HDR).expect("valid address");
        rig.shard.index.insert(probe, cold, 0, 0).expect("room");
        assert_eq!(rig.get(b"k"), Response::NotFound);
        assert_eq!(rig.shard.index.used_slots(), 1, "GET leaves a cold slot");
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
    // the address of a record: no record fits at that offset, and segment 0 is
    // not a RAM segment.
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
        let mut control = tiny_index_rig();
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

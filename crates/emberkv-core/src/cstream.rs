//! Cache streams on SSD (`docs/architecture.md` section 11).
//!
//! Task T-5.1 adds admission of cache records leaving RAM into the open
//! buffers of streams `C0..C7`. Flushing full buffers, cold cache reads,
//! whole-segment expiry and eviction follow in T-5.2 to T-5.4.

use crate::consts::{SEG_HDR, SEG_SIZE};
use crate::index::Probe;
use crate::ram::OwnedRec;
use crate::record::{encoded_len, RecordSpec};
use crate::shard::Shard;
use crate::types::{span_of, ttl_class, Addr, Class, KeyHash, SegId, Stream, Time};

/// Number of SSD cache streams (`C0`..`C7`).
pub const C_STREAMS: usize = 8;
/// Stream index used for records without expiry, and for all admitted records
/// when `ShardConfig::no_ttl_classes` is set.
pub(crate) const C_NO_EXPIRY: u8 = 7;

/// Per-shard state of the eight cache streams `C0..C7`.
#[derive(Debug, Default)]
pub struct CacheStreams {
    /// Open segment of each stream `C0..C7`. `None` when the stream holds no buffer.
    pub(crate) open: [Option<SegId>; C_STREAMS],
}

impl CacheStreams {
    /// Open segment of cache stream `class`; `None` when none is open or `class > 7`.
    pub fn open_seg(&self, class: u8) -> Option<SegId> {
        self.open.get(usize::from(class)).copied().flatten()
    }
}

impl Shard {
    /// Stream for a record at store time `wall`. `None` when less than `MIN_SSD_TTL` is left.
    pub(crate) fn cache_ttl_class(&self, expire_at: u32, wall: u32) -> Option<u8> {
        let class = if expire_at == 0 {
            ttl_class(None)
        } else {
            ttl_class(Some(expire_at.saturating_sub(wall)))
        };
        if class.is_some() && self.cfg.no_ttl_classes {
            Some(C_NO_EXPIRY)
        } else {
            class
        }
    }

    /// Moves a live cache record from RAM into a C stream, or drops it. Its lock is free
    /// and it is not expired. Never fails, never waits.
    pub(crate) fn admit_cache(
        &mut self,
        h: KeyHash,
        probe: Probe,
        addr: Addr,
        rec: &OwnedRec,
        now: Time,
    ) {
        let Some(class) = self.cache_ttl_class(rec.expire_at, now.wall_s) else {
            self.unlink(probe, addr);
            self.ghost.insert(h);
            self.stats.ram_drop_short_ttl += 1;
            return;
        };
        let (key, value) = rec.data.split_at(rec.key_len);
        let spec = RecordSpec {
            lsn: 0,
            epoch: self.epoch,
            expire_at: rec.expire_at,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key,
            value,
        };
        let Some(new) = self.append_cache(class, &spec, now) else {
            self.unlink(probe, addr);
            self.ghost.insert(h);
            self.stats.ram_drop_no_space += 1;
            return;
        };
        let total_len = encoded_len(key.len(), value.len(), false);
        self.index
            .replace(probe, addr, new, span_of(new.offset(), total_len));
        self.index.set_freq(probe, new, 0);
        self.lower_live(addr.seg());
        self.raise_live(new.seg());
        self.stats.ram_to_ssd += 1;
    }

    /// Appends to the open segment of `class`, opening one when there is none.
    /// `None`, and nothing changed for the record, when there is no room.
    pub(crate) fn append_cache(&mut self, class: u8, spec: &RecordSpec, now: Time) -> Option<Addr> {
        let idx = usize::from(class);
        if idx >= C_STREAMS {
            return None;
        }
        if let Some(seg) = self.cstreams.open[idx] {
            return self.segs.append(seg, spec);
        }
        // Do not open a segment for a record that would not fit in it.
        let total_len = encoded_len(spec.key.len(), spec.value.len(), spec.home.is_some());
        if SEG_HDR
            .checked_add(total_len)
            .is_none_or(|end| end > SEG_SIZE)
        {
            return None;
        }
        let seg = self.segs.alloc_ssd(Stream::C(class), now)?;
        self.cstreams.open[idx] = Some(seg);
        self.stats.segs_opened += 1;
        let addr = self.segs.append(seg, spec);
        debug_assert!(addr.is_some(), "fresh C segment must hold a valid record");
        addr
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Action, Machine, Op, Response};
    use crate::consts::{MIN_SSD_TTL, RAM_SEGS_MIN_SSD, VAL_MAX};
    use crate::ops::{key_hash_of, probe_of};
    use crate::ram::Area;
    use crate::segtab::SegState;
    use crate::shard::testkit::*;
    use crate::types::Slot;

    const BIG: usize = VAL_MAX;

    fn cput(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
        Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s,
        }
    }

    fn cget(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    fn cdel(key: &[u8]) -> Op {
        Op::Delete {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    fn hash(key: &[u8]) -> KeyHash {
        key_hash_of(SEED, Class::Cache, key)
    }

    fn slot_of(rig: &D0Rig, key: &[u8]) -> Option<Slot> {
        let probe = probe_of(hash(key), Class::Cache);
        rig.shard
            .index
            .candidates(probe)
            .iter()
            .find(|s| matches!(rig.shard.segs.read(s.addr()), Some(Ok(r)) if r.key == key))
    }

    fn seg_of(rig: &D0Rig, key: &[u8]) -> SegId {
        slot_of(rig, key).expect("slot present").addr().seg()
    }

    /// Seals `open_new`, puts it in the new area, and clears `open_new`.
    fn seal_open_new(rig: &mut D0Rig) -> SegId {
        let seg = rig.shard.open_new.take().expect("open_new");
        rig.shard.segs.seal(seg);
        rig.shard.new_area.push_back(seg);
        rig.check();
        seg
    }

    /// Evicts `seg` completely right now.
    fn evict_now(rig: &mut D0Rig, area: Area, seg: SegId) {
        let now = rig.now;
        rig.shard
            .evict_urgent(crate::ram::Urgent::Queued(area, seg), now);
        rig.check();
    }

    /// Fills `RAM_NEW` segments until `ram_free() == target`.
    fn fill_ram_to(rig: &mut D0Rig, next: &mut u32, target: u32) {
        let val = vec![7u8; BIG];
        // The full checks after every PUT would take most of the test's time.
        let unchecked = std::mem::replace(&mut rig.unchecked, true);
        while rig.shard.segs.ram_free() > target {
            let k = format!("fill-{next:05}");
            *next += 1;
            let id = rig.send(cput(k.as_bytes(), &val, 0));
            let replies = rig.take_replies();
            assert_eq!(replies, vec![(id, Response::Ok)]);
        }
        rig.unchecked = unchecked;
        rig.check();
    }

    #[test]
    fn admitted_records_of_several_blocks_get_the_span_of_their_new_place() {
        let mut rig = D0Rig::new();
        for i in 0..20u32 {
            let k = format!("big{i}");
            assert_eq!(
                rig.req(cput(k.as_bytes(), &vec![i as u8; 3_000], 3_600)),
                Response::Ok
            );
            // The first one is not read, so offsets in C1 differ from those in RAM_NEW.
            if i != 0 {
                rig.req(cget(k.as_bytes()));
            }
        }
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg); // runs `check`, which compares every span
        assert_eq!(rig.shard.stats().ram_to_ssd, 19);
    }

    #[test]
    fn open_seg_out_of_range_and_empty_stream_holds_no_buffer() {
        let rig = D0Rig::new();
        for c in 0..C_STREAMS as u8 {
            assert_eq!(rig.shard.cstreams().open_seg(c), None);
        }
        assert_eq!(rig.shard.cstreams().open_seg(8), None);
        assert_eq!(rig.shard.cstreams().open_seg(u8::MAX), None);
    }

    #[test]
    fn cache_ttl_class_boundaries_and_no_ttl_classes() {
        let mut rig = D0Rig::new();
        let wall = 1_000u32;
        assert_eq!(rig.shard.cache_ttl_class(0, wall), Some(7));
        assert_eq!(rig.shard.cache_ttl_class(wall + 599, wall), None);
        assert_eq!(rig.shard.cache_ttl_class(wall + 600, wall), Some(0));
        assert_eq!(rig.shard.cache_ttl_class(wall + 1_799, wall), Some(0));
        assert_eq!(rig.shard.cache_ttl_class(wall + 1_800, wall), Some(1));
        assert_eq!(rig.shard.cache_ttl_class(wall + 3_600, wall), Some(1));
        assert_eq!(rig.shard.cache_ttl_class(wall + 7_200, wall), Some(2));
        assert_eq!(rig.shard.cache_ttl_class(wall + 28_800, wall), Some(3));
        assert_eq!(rig.shard.cache_ttl_class(wall + 86_400, wall), Some(4));
        assert_eq!(rig.shard.cache_ttl_class(wall + 345_600, wall), Some(5));
        assert_eq!(rig.shard.cache_ttl_class(wall + 1_382_400, wall), Some(6));
        assert_eq!(rig.shard.cache_ttl_class(wall, wall), None);
        assert_eq!(rig.shard.cache_ttl_class(wall - 10, wall), None);

        rig.shard.cfg.no_ttl_classes = true;
        assert_eq!(rig.shard.cache_ttl_class(0, wall), Some(7));
        assert_eq!(rig.shard.cache_ttl_class(wall + 599, wall), None);
        assert_eq!(rig.shard.cache_ttl_class(wall + 600, wall), Some(7));
        assert_eq!(rig.shard.cache_ttl_class(wall + 3_600, wall), Some(7));
    }

    // Acceptance 1: freq=1 with 3600s left leaving RAM_NEW goes to C1, freq=0, ram_to_ssd += 1.
    #[test]
    fn ac1_new_area_freq1_ttl_3600_admitted_to_c1() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(cput(b"k1", b"val1", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"k1")), Response::Value(b"val1".to_vec()));
        let old_slot = slot_of(&rig, b"k1").expect("slot in RAM_NEW");
        assert_eq!(old_slot.freq(), 1);
        let old_seg = old_slot.addr().seg();
        assert!(old_seg.is_ram_only());

        let before_opened = rig.shard.stats().segs_opened;
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        let meta = rig.shard.segs.meta(c1).expect("C1 meta");
        assert_eq!(meta.stream, Stream::C(1));
        assert_eq!(meta.state, SegState::Open);
        assert_eq!(meta.rec_total, 1);
        assert_eq!(meta.rec_live, 1);
        assert_eq!(rig.shard.stats().segs_opened, before_opened + 1);
        assert_eq!(rig.shard.stats().ram_to_ssd, 1);

        let new_slot = slot_of(&rig, b"k1").expect("slot in C1");
        assert_eq!(new_slot.addr().seg(), c1);
        assert_ne!(new_slot.addr(), old_slot.addr());
        assert_eq!(new_slot.freq(), 0);
        // Only C1 holds a buffer.
        for c in 0..C_STREAMS as u8 {
            if c != 1 {
                assert_eq!(rig.shard.cstreams().open_seg(c), None);
            }
        }
    }

    // Acceptance 2: freq=1 with 599s left is dropped (ram_drop_short_ttl += 1);
    // without an expiry it goes to C7.
    #[test]
    fn ac2_new_area_freq1_short_ttl_dropped_and_no_expiry_to_c7() {
        let mut rig = D0Rig::new();
        assert_eq!(
            rig.req(cput(b"short", b"v1", MIN_SSD_TTL - 1)),
            Response::Ok
        );
        assert_eq!(rig.req(cget(b"short")), Response::Value(b"v1".to_vec()));
        assert_eq!(rig.req(cput(b"forever", b"v2", 0)), Response::Ok);
        assert_eq!(rig.req(cget(b"forever")), Response::Value(b"v2".to_vec()));

        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        assert_eq!(slot_of(&rig, b"short"), None);
        assert!(rig.shard.ghost.contains(hash(b"short")));
        assert_eq!(rig.shard.stats().ram_drop_short_ttl, 1);
        assert_eq!(rig.shard.stats().ram_drop_cold, 0);

        let c7 = rig.shard.cstreams().open_seg(7).expect("C7 open");
        let slot = slot_of(&rig, b"forever").expect("forever in C7");
        assert_eq!(slot.addr().seg(), c7);
        assert_eq!(slot.freq(), 0);
        assert_eq!(rig.shard.stats().ram_to_ssd, 1);
        assert_eq!(rig.shard.segs.meta(c7).expect("meta").max_expire, 0);
    }

    // Acceptance 3: freq=0 leaving RAM_NEW is always dropped cold, whatever its TTL.
    #[test]
    fn ac3_new_area_freq0_always_dropped_cold() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(cput(b"cold_ttl", b"v1", 86_400)), Response::Ok);
        assert_eq!(rig.req(cput(b"cold_inf", b"v2", 0)), Response::Ok);

        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        assert_eq!(slot_of(&rig, b"cold_ttl"), None);
        assert_eq!(slot_of(&rig, b"cold_inf"), None);
        assert!(rig.shard.ghost.contains(hash(b"cold_ttl")));
        assert!(rig.shard.ghost.contains(hash(b"cold_inf")));
        assert_eq!(rig.shard.stats().ram_drop_cold, 2);
        assert_eq!(rig.shard.stats().ram_to_ssd, 0);
        assert_eq!(rig.shard.stats().ram_drop_short_ttl, 0);
        for c in 0..C_STREAMS as u8 {
            assert_eq!(rig.shard.cstreams().open_seg(c), None);
        }
    }

    // Acceptance 4: admitted record not yet on SSD is served by GET without a Read.
    #[test]
    fn ac4_admitted_record_served_by_get_without_read() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(cput(b"k", b"payload", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"k")), Response::Value(b"payload".to_vec()));
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        assert_eq!(seg_of(&rig, b"k"), c1);

        let reads_before = rig.shard.stats().ssd_reads_get;
        let hits_before = rig.shard.stats().hit_ram_cache;
        let id = rig.send(cget(b"k"));
        assert!(rig.reads().is_empty(), "no Read may be emitted");
        assert_eq!(
            rig.take_replies(),
            vec![(id, Response::Value(b"payload".to_vec()))]
        );
        assert_eq!(rig.shard.stats().ssd_reads_get, reads_before);
        assert_eq!(rig.shard.stats().hit_ram_cache, hits_before + 1);
    }

    // Acceptance 5a: no free SSD segment above RESERVE_PUT -> dropped with ram_drop_no_space.
    #[test]
    fn ac5_no_ssd_above_reserve_put_drops_with_no_space() {
        // 11 SSD segments: D0 reserves 1, leaving exactly `reserve_put()` (10) free.
        let mut rig = D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 11);
        let reserve = rig.shard.segs.reserve_put();
        assert_eq!(rig.shard.segs.ssd_free(), reserve);

        // Put and read once so freq=1, TTL=3600 -> wants C1.
        assert_eq!(rig.req(cput(b"k", b"v", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"k")), Response::Value(b"v".to_vec()));
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        assert_eq!(slot_of(&rig, b"k"), None);
        assert!(rig.shard.ghost.contains(hash(b"k")));
        assert_eq!(rig.shard.stats().ram_drop_no_space, 1);
        assert_eq!(rig.shard.stats().ram_to_ssd, 0);
        assert_eq!(rig.shard.cstreams().open_seg(1), None);
        assert_eq!(rig.shard.segs.ssd_free(), reserve);
    }

    // Acceptance 5b: ram_free == 0 drops record needing a new C buffer,
    // still admits into an already-open C buffer with room, and frees the victim.
    #[test]
    fn ac5_ram_free_zero_drops_new_stream_but_uses_open_buffer() {
        let mut rig = D0Rig::new();
        // First open C1 with one record.
        assert_eq!(rig.req(cput(b"seed_c1", b"s", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"seed_c1")), Response::Value(b"s".to_vec()));
        let first_seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, first_seg);
        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        assert_eq!(rig.shard.cstreams().open_seg(7), None);

        // Put two freq=1 records in a victim segment: one for C1 (open), one for C7 (closed).
        assert_eq!(rig.req(cput(b"to_c1", b"v1", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"to_c1")), Response::Value(b"v1".to_vec()));
        assert_eq!(rig.req(cput(b"no_c7", b"v2", 0)), Response::Ok);
        assert_eq!(rig.req(cget(b"no_c7")), Response::Value(b"v2".to_vec()));
        let victim = seal_open_new(&mut rig);

        // Fill RAM completely so ram_free() == 0.
        let mut next = 0u32;
        fill_ram_to(&mut rig, &mut next, 0);
        assert_eq!(rig.shard.segs.ram_free(), 0);

        // Evict victim urgently with ram_free == 0: victim is freed!
        let now = rig.now;
        rig.shard
            .evict_urgent(crate::ram::Urgent::Queued(Area::New, victim), now);
        rig.check();

        assert_eq!(rig.shard.segs.ram_free(), 1, "victim must be freed");
        assert_eq!(
            seg_of(&rig, b"to_c1"),
            c1,
            "open C1 buffer still took record"
        );
        assert_eq!(
            slot_of(&rig, b"no_c7"),
            None,
            "C7 could not open at ram_free=0"
        );
        assert!(rig.shard.ghost.contains(hash(b"no_c7")));
        assert_eq!(rig.shard.stats().ram_drop_no_space, 1);
        assert_eq!(rig.shard.cstreams().open_seg(7), None);
    }

    // Acceptance 5c: open C buffer without room returns None and does not open another segment.
    #[test]
    fn ac5_full_open_c_buffer_returns_none_without_opening_another() {
        let mut rig = D0Rig::new();
        let val = vec![3u8; BIG];
        let spec = RecordSpec {
            lsn: 0,
            epoch: EPOCH,
            expire_at: rig.now.wall_s + 3_600,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: b"fillkey",
            value: &val,
        };
        let mut first_seg = None;
        let mut count = 0u32;
        while let Some(addr) = rig.shard.append_cache(1, &spec, rig.now) {
            first_seg = Some(addr.seg());
            count += 1;
        }
        assert!(count > 0);
        let opened = rig.shard.stats().segs_opened;
        assert_eq!(rig.shard.cstreams().open_seg(1), first_seg);
        assert_eq!(rig.shard.append_cache(1, &spec, rig.now), None);
        assert_eq!(rig.shard.stats().segs_opened, opened);
        rig.check();
    }

    // Acceptance 6: max_expire equals latest expiry; C7 has max_expire = 0.
    #[test]
    fn ac6_segment_max_expire_tracks_latest_and_c7_is_zero() {
        let mut rig = D0Rig::new();
        let base = rig.now.wall_s;
        for (k, ttl) in [
            (&b"a"[..], 2_000u32),
            (b"b", 5_000),
            (b"c", 3_000),
            (b"inf", 0),
        ] {
            assert_eq!(rig.req(cput(k, b"v", ttl)), Response::Ok);
            assert_eq!(rig.req(cget(k)), Response::Value(b"v".to_vec()));
        }
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        let c7 = rig.shard.cstreams().open_seg(7).expect("C7 open");
        assert_eq!(
            rig.shard.segs.meta(c1).expect("C1").max_expire,
            base + 5_000
        );
        assert_eq!(rig.shard.segs.meta(c7).expect("C7").max_expire, 0);
    }

    // Acceptance 7: freq=0 leaving RAM_HOT with >= MIN_SSD_TTL or no expiry is admitted;
    // with less than MIN_SSD_TTL left it is dropped.
    #[test]
    fn ac7_hot_area_freq0_admitted_or_dropped_short_ttl() {
        let mut rig = D0Rig::new();
        for (k, ttl) in [
            (&b"hot_ok"[..], 3_600u32),
            (b"hot_inf", 0),
            (b"hot_short", MIN_SSD_TTL - 1),
        ] {
            assert_eq!(rig.req(cput(k, b"v", ttl)), Response::Ok);
            // Two GETs -> freq=2 -> copied to RAM_HOT with freq=1.
            assert_eq!(rig.req(cget(k)), Response::Value(b"v".to_vec()));
            assert_eq!(rig.req(cget(k)), Response::Value(b"v".to_vec()));
        }
        // Evict RAM_NEW -> all 3 move to RAM_HOT with freq=1.
        let new_seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, new_seg);
        let hot1 = rig.shard.open_hot.take().expect("open_hot");
        rig.shard.segs.seal(hot1);
        rig.shard.hot_area.push_back(hot1);
        // Evict RAM_HOT #1 -> copied inside RAM_HOT with freq=0.
        evict_now(&mut rig, Area::Hot, hot1);
        assert_eq!(slot_of(&rig, b"hot_ok").expect("ok").freq(), 0);
        assert_eq!(slot_of(&rig, b"hot_inf").expect("inf").freq(), 0);
        assert_eq!(slot_of(&rig, b"hot_short").expect("short").freq(), 0);

        let hot2 = rig.shard.open_hot.take().expect("open_hot 2");
        rig.shard.segs.seal(hot2);
        rig.shard.hot_area.push_back(hot2);
        // Evict RAM_HOT #2 -> freq=0 admitted or dropped short TTL.
        evict_now(&mut rig, Area::Hot, hot2);

        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        let c7 = rig.shard.cstreams().open_seg(7).expect("C7 open");
        assert_eq!(seg_of(&rig, b"hot_ok"), c1);
        assert_eq!(seg_of(&rig, b"hot_inf"), c7);
        assert_eq!(slot_of(&rig, b"hot_short"), None);
        assert!(rig.shard.ghost.contains(hash(b"hot_short")));
        assert_eq!(rig.shard.stats().ram_to_ssd, 2);
        assert_eq!(rig.shard.stats().ram_drop_short_ttl, 1);
    }

    // Acceptance 8: freq=2 in RAM_NEW and freq=1 in RAM_HOT with no hot segment
    // available but open C buffer has room -> admitted with freq=0.
    #[test]
    fn ac8_no_hot_segment_admits_freq2_from_new_and_freq1_from_hot() {
        let mut rig = D0Rig::new();
        // Open C1 buffer first so it has room when ram_free == 0.
        assert_eq!(rig.req(cput(b"seed", b"s", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"seed")), Response::Value(b"s".to_vec()));
        let s0 = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, s0);
        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");

        // Record A: move to RAM_HOT with freq=1.
        assert_eq!(rig.req(cput(b"from_hot", b"vh", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"from_hot")), Response::Value(b"vh".to_vec()));
        assert_eq!(rig.req(cget(b"from_hot")), Response::Value(b"vh".to_vec()));
        let s1 = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, s1);
        let hot_victim = rig.shard.open_hot.take().expect("open_hot");
        rig.shard.segs.seal(hot_victim);
        rig.shard.hot_area.push_back(hot_victim);
        assert_eq!(slot_of(&rig, b"from_hot").expect("hot").freq(), 1);

        // Record B: in RAM_NEW with freq=2.
        assert_eq!(rig.req(cput(b"from_new", b"vn", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"from_new")), Response::Value(b"vn".to_vec()));
        assert_eq!(rig.req(cget(b"from_new")), Response::Value(b"vn".to_vec()));
        let new_victim = seal_open_new(&mut rig);
        assert_eq!(slot_of(&rig, b"from_new").expect("new").freq(), 2);

        // Fill RAM completely and make sure no open_hot exists.
        assert_eq!(rig.shard.open_hot, None);
        let mut next = 0u32;
        fill_ram_to(&mut rig, &mut next, 0);
        assert_eq!(rig.shard.segs.ram_free(), 0);

        evict_now(&mut rig, Area::New, new_victim);
        let slot_new = slot_of(&rig, b"from_new").expect("admitted from new");
        assert_eq!(slot_new.addr().seg(), c1);
        assert_eq!(slot_new.freq(), 0);

        // Fill the freed RAM slot again so hot_victim also sees no hot segment.
        fill_ram_to(&mut rig, &mut next, 0);
        assert_eq!(rig.shard.open_hot, None);
        assert_eq!(rig.shard.segs.ram_free(), 0);

        evict_now(&mut rig, Area::Hot, hot_victim);
        let slot_hot = slot_of(&rig, b"from_hot").expect("admitted from hot");
        assert_eq!(slot_hot.addr().seg(), c1);
        assert_eq!(slot_hot.freq(), 0);
        assert_eq!(rig.shard.stats().ram_to_ssd, 3);
    }

    // Acceptance 9: no_ttl_classes sends 3600s and no-expiry to C7, drops 599s;
    // ram_only never admits (ram_to_ssd stays 0).
    #[test]
    fn ac9_no_ttl_classes_and_ram_only() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.no_ttl_classes = true;
        let mut rig = D0Rig::with(c, SSD_SEGS);
        for (k, ttl) in [
            (&b"t3600"[..], 3_600u32),
            (b"tinf", 0),
            (b"t599", MIN_SSD_TTL - 1),
        ] {
            assert_eq!(rig.req(cput(k, b"v", ttl)), Response::Ok);
            assert_eq!(rig.req(cget(k)), Response::Value(b"v".to_vec()));
        }
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        let c7 = rig.shard.cstreams().open_seg(7).expect("C7 open");
        assert_eq!(rig.shard.cstreams().open_seg(1), None);
        assert_eq!(seg_of(&rig, b"t3600"), c7);
        assert_eq!(seg_of(&rig, b"tinf"), c7);
        assert_eq!(slot_of(&rig, b"t599"), None);
        assert_eq!(rig.shard.stats().ram_drop_short_ttl, 1);
        assert_eq!(rig.shard.stats().ram_to_ssd, 2);

        // ram_only: freq=1 with 3600s left is dropped cold, ram_to_ssd stays 0.
        let mut ram_rig = Rig::new(cfg(RAM_SEGS_MIN_SSD));
        assert_eq!(ram_rig.req(cput(b"k", b"v", 3_600)), Response::Ok);
        assert_eq!(ram_rig.req(cget(b"k")), Response::Value(b"v".to_vec()));
        let rseg = ram_rig.shard.open_new.take().expect("open_new");
        ram_rig.shard.segs.seal(rseg);
        ram_rig.shard.new_area.push_back(rseg);
        let now = ram_rig.now;
        ram_rig
            .shard
            .evict_urgent(crate::ram::Urgent::Queued(Area::New, rseg), now);
        assert_eq!(ram_rig.shard.stats().ram_to_ssd, 0);
        assert_eq!(ram_rig.shard.stats().ram_drop_cold, 1);
        assert_eq!(ram_rig.shard.cstreams().open_seg(1), None);
        let mut out = Vec::new();
        Machine::tick(&mut ram_rig.shard, now, &mut out);
        assert!(out.iter().all(|a| !matches!(a, Action::Write { .. })));
    }

    // Acceptance 10: PUT and DELETE of a key in an open C buffer leave no slot
    // pointing at the old record, lower rec_live, and GET sees new value or NOT_FOUND.
    #[test]
    fn ac10_put_and_delete_on_open_c_buffer_leave_no_old_slot() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(cput(b"upd", b"old", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"upd")), Response::Value(b"old".to_vec()));
        assert_eq!(rig.req(cput(b"del", b"gone", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"del")), Response::Value(b"gone".to_vec()));
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);

        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        assert_eq!(rig.shard.segs.meta(c1).expect("C1").rec_live, 2);
        let old_upd = slot_of(&rig, b"upd").expect("upd in C1").addr();
        let old_del = slot_of(&rig, b"del").expect("del in C1").addr();
        assert_eq!(old_upd.seg(), c1);
        assert_eq!(old_del.seg(), c1);

        // Overwrite `upd`
        assert_eq!(rig.req(cput(b"upd", b"new", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"upd")), Response::Value(b"new".to_vec()));
        assert_eq!(rig.shard.segs.meta(c1).expect("C1").rec_live, 1);
        let upd_probe = probe_of(hash(b"upd"), Class::Cache);
        assert!(rig
            .shard
            .index
            .candidates(upd_probe)
            .iter()
            .all(|s| s.addr() != old_upd));
        assert_ne!(seg_of(&rig, b"upd"), c1);

        // Delete `del`
        assert_eq!(rig.req(cdel(b"del")), Response::Ok);
        assert_eq!(rig.req(cget(b"del")), Response::NotFound);
        assert_eq!(rig.shard.segs.meta(c1).expect("C1").rec_live, 0);
        let del_probe = probe_of(hash(b"del"), Class::Cache);
        assert!(rig
            .shard
            .index
            .candidates(del_probe)
            .iter()
            .all(|s| s.addr() != old_del));
    }
}

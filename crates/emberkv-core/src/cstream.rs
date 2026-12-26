//! Cache streams on SSD (`docs/architecture.md` section 11).
//!
//! Cache records leaving RAM are appended to the open buffers of the streams
//! `C0..C7`. A full buffer is closed and becomes one `Write` of the whole
//! segment, without a sync; when RAM runs out, the fullest buffer is closed
//! early. The image stays in RAM until the `WriteDone`, and serves GETs until
//! then: before it, the disk does not hold the records. Whole-segment expiry
//! and eviction follow in T-5.3 and T-5.4.
//!
//! A C segment in use is in exactly one place: `open`, `writing` or `closed`.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::api::{Action, IoBuf};
use crate::consts::{BLOCK, KEY_MIN, REC_ALIGN, REC_HDR, SEG_HDR, SEG_SIZE};
use crate::index::Probe;
use crate::io::IoPurpose;
use crate::ram::OwnedRec;
use crate::record::{encoded_len, RecordSpec};
use crate::segtab::{ssd_offset, SegImage};
use crate::shard::Shard;
use crate::types::{span_of, ttl_class, Addr, Class, KeyHash, SegId, Stream, Time};

/// Number of SSD cache streams (`C0`..`C7`).
pub const C_STREAMS: usize = 8;
/// Stream index used for records without expiry, and for all admitted records
/// when `ShardConfig::no_ttl_classes` is set.
pub(crate) const C_NO_EXPIRY: u8 = 7;
/// Length of the shortest record: a segment with less room than this is full.
const REC_MIN: u32 = (REC_HDR + KEY_MIN as u32).next_multiple_of(REC_ALIGN);

/// Per-shard state of the eight cache streams `C0..C7`.
#[derive(Debug, Default)]
pub struct CacheStreams {
    /// Open segment of each stream `C0..C7`. `None` when the stream holds no buffer.
    pub(crate) open: [Option<SegId>; C_STREAMS],
    /// Closed segments whose `WriteDone` has not come: their image is `Frozen`.
    pub(crate) writing: BTreeSet<SegId>,
    /// Written segments, without an image, by `seg_seq`: the first is the oldest.
    pub(crate) closed: BTreeMap<u64, SegId>,
    /// The entries of `closed` in `C0..C6` with an expiry, by
    /// `(max_expire, seg_seq)`: the first expires first.
    pub(crate) expiry: BTreeSet<(u32, u64, SegId)>,
}

impl CacheStreams {
    /// Open segment of cache stream `class`; `None` when none is open or `class > 7`.
    pub fn open_seg(&self, class: u8) -> Option<SegId> {
        self.open.get(usize::from(class)).copied().flatten()
    }

    /// True when some stream holds an open buffer.
    pub(crate) fn any_open(&self) -> bool {
        self.open.iter().any(Option::is_some)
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
    /// and it is not expired. Never fails, never waits. The `Write` of a buffer
    /// it fills goes to `out`.
    pub(crate) fn admit_cache(
        &mut self,
        h: KeyHash,
        probe: Probe,
        addr: Addr,
        rec: &OwnedRec,
        now: Time,
        out: &mut Vec<Action>,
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
        let Some(new) = self.append_cache(class, &spec, now, out) else {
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

    /// Appends to the open segment of `class`, opening one when there is none. A
    /// segment without room for the record is closed and written, and the record
    /// goes to a new one; a segment the record fills is closed at once. `None`,
    /// and nothing changed for the record, when no segment can be had.
    pub(crate) fn append_cache(
        &mut self,
        class: u8,
        spec: &RecordSpec,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Option<Addr> {
        let idx = usize::from(class);
        // Do not open a segment for a record that would not fit in it.
        let total_len = encoded_len(spec.key.len(), spec.value.len(), spec.home.is_some());
        let fits_empty = SEG_HDR
            .checked_add(total_len)
            .is_some_and(|end| end <= SEG_SIZE);
        if idx >= C_STREAMS || !fits_empty {
            return None;
        }
        let in_open = self.cstreams.open[idx].and_then(|seg| self.segs.append(seg, spec));
        let addr = match in_open {
            Some(addr) => addr,
            None => {
                self.flush_cache_seg(class, true, out);
                let seg = self.segs.alloc_ssd(Stream::C(class), now)?;
                self.cstreams.open[idx] = Some(seg);
                self.stats.segs_opened += 1;
                let addr = self.segs.append(seg, spec);
                debug_assert!(addr.is_some(), "fresh C segment must hold a valid record");
                addr?
            }
        };
        let fill = self.segs.meta(addr.seg()).map_or(0, |m| m.fill);
        if SEG_SIZE.saturating_sub(fill) < REC_MIN {
            self.flush_cache_seg(class, true, out);
        }
        Some(addr)
    }

    /// Closes the open segment of `class` and emits its `Write`: of the whole
    /// segment when it is `full`, else up to the end of the block that holds the
    /// last record. Nothing to do when none is open.
    pub(crate) fn flush_cache_seg(&mut self, class: u8, full: bool, out: &mut Vec<Action>) {
        let open = self.cstreams.open.get_mut(usize::from(class));
        let Some(seg) = open.and_then(Option::take) else {
            return;
        };
        self.segs.seal(seg);
        let Some(meta) = self.segs.meta_mut(seg) else {
            return; // Not reached: an open segment is in use.
        };
        let buf = match meta.image.take() {
            Some(SegImage::Mutable(buf)) => Rc::new(buf),
            Some(SegImage::Frozen(buf)) => buf,
            None => return, // Not reached: an open segment has an image.
        };
        let len = if full {
            SEG_SIZE
        } else {
            meta.fill.next_multiple_of(BLOCK)
        };
        meta.image = Some(SegImage::Frozen(Rc::clone(&buf)));
        meta.flushed = len;
        let seg_seq = meta.seg_seq;
        self.cstreams.writing.insert(seg);
        self.stats.ssd_bytes_c += u64::from(len);
        let io = self.io.alloc(IoPurpose::CacheWrite { seg, seg_seq });
        out.push(Action::Write {
            io,
            offset: ssd_offset(seg, 0),
            buf: IoBuf::Shared { buf, start: 0, len },
        });
    }

    /// Closes early the open C segment with the largest `fill` (equal: the lower
    /// class). False when none is open.
    pub(crate) fn flush_fullest_open_cache(&mut self, out: &mut Vec<Action>) -> bool {
        let mut fullest: Option<(u32, u8)> = None;
        for (class, seg) in (0..).zip(self.cstreams.open) {
            let Some(meta) = seg.and_then(|seg| self.segs.meta(seg)) else {
                continue;
            };
            if fullest.is_none_or(|(fill, _)| meta.fill > fill) {
                fullest = Some((meta.fill, class));
            }
        }
        let Some((_, class)) = fullest else {
            return false;
        };
        self.flush_cache_seg(class, false, out);
        true
    }

    /// The `Write` of `seg` in its use `seg_seq` is done: the disk holds its
    /// records, so its image goes and the segment is closed. A completion for
    /// another use of the segment is ignored.
    pub(crate) fn cache_write_done(&mut self, seg: SegId, seg_seq: u64) {
        let Some(meta) = self.segs.meta(seg).filter(|m| m.seg_seq == seg_seq) else {
            return;
        };
        let (stream, max_expire) = (meta.stream, meta.max_expire);
        if !self.cstreams.writing.remove(&seg) {
            return;
        }
        let dropped = self.segs.drop_image(seg);
        debug_assert!(dropped, "a written C segment must have a frozen image");
        self.cstreams.closed.insert(seg_seq, seg);
        if stream != Stream::C(C_NO_EXPIRY) && max_expire != 0 {
            self.cstreams.expiry.insert((max_expire, seg_seq, seg));
        }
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
        let mut out = Vec::new();
        rig.shard
            .evict_urgent(crate::ram::Urgent::Queued(area, seg), now, &mut out);
        rig.take_actions(out);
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
        rig.shard.evict_urgent(
            crate::ram::Urgent::Queued(Area::New, victim),
            now,
            &mut Vec::new(),
        );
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
        ram_rig.shard.evict_urgent(
            crate::ram::Urgent::Queued(Area::New, rseg),
            now,
            &mut Vec::new(),
        );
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

/// T-5.2: writing the closed segments, and cache records read back from the SSD.
#[cfg(test)]
mod write_tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::api::{DiskView, Event, IoError, Op, Phase, Response};
    use crate::consts::{KEY_MAX, RAM_SEGS_MIN_SSD, VAL_MAX};
    use crate::ops::{key_hash_of, lock_key, probe_of};
    use crate::ram::{Area, Urgent};
    use crate::record::{decode_seg_header, walk_segment, WalkStop};
    use crate::segtab::SegState;
    use crate::shard::testkit::*;
    use crate::stats::Stats;
    use crate::types::Slot;

    /// A TTL of class C1.
    const TTL_C1: u32 = 3_600;

    /// A record of a test: key, value, TTL.
    type Rec<'a> = (&'a [u8], &'a [u8], u32);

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

    fn value_of(v: &[u8]) -> Response {
        Response::Value(v.to_vec())
    }

    fn probe(key: &[u8]) -> Probe {
        probe_of(key_hash_of(SEED, Class::Cache, key), Class::Cache)
    }

    /// The slots of the probe of `key`, in traversal order.
    fn slots(rig: &D0Rig, key: &[u8]) -> Vec<Slot> {
        rig.shard.index.candidates(probe(key)).iter().collect()
    }

    /// The one slot of the probe of `key`.
    fn slot(rig: &D0Rig, key: &[u8]) -> Slot {
        let found = slots(rig, key);
        assert_eq!(found.len(), 1, "{found:?}");
        found[0]
    }

    fn live(rig: &D0Rig, seg: SegId) -> u32 {
        rig.shard.segs.meta(seg).expect("in use").rec_live
    }

    fn stats(rig: &D0Rig) -> Stats {
        rig.shard.stats().clone()
    }

    fn has_image(rig: &D0Rig, seg: SegId) -> bool {
        rig.shard.segs.meta(seg).expect("in use").image.is_some()
    }

    /// The writes in flight, in submission order: offset and data.
    fn writes(rig: &D0Rig) -> Vec<(u64, Vec<u8>)> {
        let writes = rig.io.iter().filter_map(|io| match io {
            Io::Write { offset, data, .. } => Some((*offset, data.clone())),
            _ => None,
        });
        writes.collect()
    }

    /// Sends `op`, which is answered at once, without a tick.
    fn now(rig: &mut D0Rig, op: Op) -> Response {
        let id = rig.send(op);
        let mut replies = rig.take_replies();
        assert_eq!(replies.len(), 1, "{replies:?}");
        let (of, resp) = replies.remove(0);
        assert_eq!(of, id);
        resp
    }

    /// `n` cache keys with the same bucket and tag.
    fn colliding(n: usize) -> Vec<Vec<u8>> {
        let nbuckets = cfg(RAM_SEGS_MIN_SSD).nbuckets;
        let mut seen: BTreeMap<(u32, u16), Vec<Vec<u8>>> = BTreeMap::new();
        for i in 0u32.. {
            let key = format!("ck-{i}").into_bytes();
            let h = key_hash_of(SEED, Class::Cache, &key);
            let group = seen.entry((h.bucket(nbuckets), h.tag())).or_default();
            group.push(key);
            if group.len() == n {
                return group.clone();
            }
        }
        unreachable!("the key space is not exhausted")
    }

    /// Appends one record of `total` bytes, which no slot points at, to the
    /// stream `class`, and hands its actions to the rig.
    fn append_unowned(rig: &mut D0Rig, class: u8, total: u32) -> Option<Addr> {
        let key = b"u";
        let len = (total - REC_HDR) as usize - key.len();
        let value = vec![0x5Au8; len.min(VAL_MAX)];
        assert_eq!(encoded_len(key.len(), value.len(), false), total);
        let spec = RecordSpec {
            lsn: 0,
            epoch: EPOCH,
            expire_at: rig.now.wall_s + TTL_C1,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key,
            value: &value,
        };
        let mut out = Vec::new();
        let addr = rig.shard.append_cache(class, &spec, rig.now, &mut out);
        rig.take_actions(out);
        addr
    }

    /// Fills the buffer of `class` until exactly `leave` bytes are free.
    fn fill_c(rig: &mut D0Rig, class: u8, leave: u32) -> SegId {
        let longest = encoded_len(1, VAL_MAX, false);
        let unchecked = std::mem::replace(&mut rig.unchecked, true);
        let mut seg = rig.shard.cstreams.open_seg(class);
        let mut fill = seg.map_or(SEG_HDR, |s| rig.shard.segs.meta(s).expect("open").fill);
        while fill < SEG_SIZE - leave {
            let room = SEG_SIZE - leave - fill;
            let mut total = room.min(longest);
            if (1..REC_MIN).contains(&(room - total)) {
                total -= REC_MIN;
            }
            seg = Some(append_unowned(rig, class, total).expect("room").seg());
            fill += total;
        }
        rig.unchecked = unchecked;
        rig.check();
        seg.expect("a segment")
    }

    /// Seals the open `RAM_NEW` segment and evicts it.
    fn evict_new(rig: &mut D0Rig) {
        let seg = rig.shard.open_new.take().expect("open_new");
        rig.shard.segs.seal(seg);
        rig.shard.new_area.push_back(seg);
        let mut out = Vec::new();
        let victim = Urgent::Queued(Area::New, seg);
        rig.shard.evict_urgent(victim, rig.now, &mut out);
        rig.take_actions(out);
    }

    /// Stores the records in RAM, reads each once, and evicts them to the C
    /// streams: with `freq` 0, in open buffers. Completes no I/O.
    fn admit(rig: &mut D0Rig, recs: &[Rec]) {
        for &(key, value, ttl_s) in recs {
            assert_eq!(now(rig, cput(key, value, ttl_s)), Response::Ok);
            assert_eq!(now(rig, cget(key)), value_of(value));
        }
        evict_new(rig);
    }

    /// Closes every open C buffer early. The writes stay in flight.
    fn flush_all(rig: &mut D0Rig) {
        let mut out = Vec::new();
        while rig.shard.flush_fullest_open_cache(&mut out) {}
        rig.take_actions(out);
    }

    /// A rig with the records on the SSD only.
    fn cold_rig(recs: &[Rec]) -> D0Rig {
        let mut rig = D0Rig::new();
        admit(&mut rig, recs);
        flush_all(&mut rig);
        rig.settle();
        for &(key, ..) in recs {
            for s in slots(&rig, key) {
                assert!(!has_image(&rig, s.addr().seg()));
            }
        }
        rig
    }

    // Acceptance 1 and 4: a buffer with less room than the smallest record is
    // closed at once: one `Write` of the whole segment, no `Sync`. What it
    // wrote is a segment that can be walked, of the right stream.
    #[test]
    fn a_full_buffer_is_one_write_of_the_whole_segment_and_no_sync() {
        for leave in [0, REC_MIN - REC_ALIGN] {
            let mut rig = D0Rig::new();
            let seg = fill_c(&mut rig, 3, leave + REC_MIN);
            assert!(rig.io.is_empty(), "a record still fits");
            assert_eq!(rig.shard.cstreams.open_seg(3), Some(seg));
            let before = stats(&rig);
            append_unowned(&mut rig, 3, REC_MIN).expect("fits");

            assert_eq!(rig.shard.cstreams.open_seg(3), None, "closed at once");
            let written = writes(&rig);
            assert_eq!((written.len(), rig.io.len()), (1, 1), "one Write, no Sync");
            assert_eq!(written[0].0, ssd_offset(seg, 0));
            assert_eq!(written[0].1.len(), SEG_SIZE as usize);
            let s = stats(&rig);
            assert_eq!(s.ssd_bytes_c - before.ssd_bytes_c, u64::from(SEG_SIZE));
            assert_eq!(s.ssd_bytes_d0, before.ssd_bytes_d0);
            let meta = rig.shard.segs.meta(seg).expect("in use");
            assert_eq!(meta.state, SegState::Sealed);
            assert_eq!((meta.flushed, meta.durable), (SEG_SIZE, 0));
            assert_eq!(meta.fill, SEG_SIZE - leave, "the end of the records");
            assert!(matches!(meta.image, Some(SegImage::Frozen(_))));

            let rec_total = meta.rec_total;
            rig.settle();
            assert!(rig.others.is_empty(), "{:?}", rig.others);
            let bytes = rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE);
            let header = decode_seg_header(bytes.as_slice()).expect("a valid header");
            assert_eq!((header.stream, header.seg_id), (Stream::C(3), seg));
            let mut seen = 0;
            let crc = rig.shard.segs.record_crc();
            let stop = walk_segment(bytes.as_slice(), SEG_HDR, crc, |_, rec| {
                assert_eq!((rec.class, rec.home), (Class::Cache, None));
                seen += 1;
                true
            });
            assert!(matches!(stop, WalkStop::End));
            assert_eq!(seen, rec_total);
        }
    }

    // Acceptance 1: a record that does not fit closes the buffer too, and goes
    // to the next segment.
    #[test]
    fn a_record_that_does_not_fit_closes_the_buffer_and_opens_another() {
        let mut rig = D0Rig::new();
        let first = fill_c(&mut rig, 1, 2_000);
        assert!(rig.io.is_empty());
        let opened = stats(&rig).segs_opened;
        admit(&mut rig, &[(b"k", &[3; 3_000], 2_000)]);
        let second = slot(&rig, b"k").addr().seg();
        assert_ne!(second, first);
        assert_eq!(rig.shard.cstreams.open_seg(1), Some(second));
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([first]));
        let written = writes(&rig);
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].1.len(), SEG_SIZE as usize);
        assert_eq!(stats(&rig).segs_opened, opened + 1);
        assert_eq!(stats(&rig).ssd_bytes_c, u64::from(SEG_SIZE));
        // The record that did not fit counts for the new segment only.
        let expire = |seg| rig.shard.segs.meta(seg).expect("in use").max_expire;
        assert_eq!(expire(first), rig.now.wall_s + TTL_C1);
        assert_eq!(expire(second), rig.now.wall_s + 2_000);
        assert_eq!((live(&rig, first), live(&rig, second)), (0, 1));
    }

    // Acceptance 3, and T-5.1 acceptance 5 for a full buffer: with no segment
    // to be had the record is dropped and the full buffer is written anyway.
    // The stream then holds no buffer.
    #[test]
    fn a_full_buffer_is_written_even_when_no_new_segment_can_be_had() {
        // 12 SSD segments, one of them reserved by D0: one above the reserve.
        let mut rig = D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 12);
        let seg = fill_c(&mut rig, 1, 2_000);
        assert_eq!(rig.shard.segs.ssd_free(), rig.shard.segs.reserve_put());
        admit(&mut rig, &[(b"k", &[3; 3_000], TTL_C1)]);
        assert_eq!(slots(&rig, b"k"), []);
        assert_eq!(stats(&rig).ram_drop_no_space, 1);
        assert_eq!(rig.shard.cstreams.open, [None; C_STREAMS]);
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([seg]));
        assert_eq!(writes(&rig).len(), 1);
        rig.settle();
        assert_eq!(rig.shard.cstreams.closed.len(), 1);
        // Nothing is left to flush, and flushing it again is a no-op.
        let mut out = Vec::new();
        rig.shard.flush_cache_seg(1, true, &mut out);
        rig.shard.flush_cache_seg(u8::MAX, true, &mut out);
        assert!(!rig.shard.flush_fullest_open_cache(&mut out));
        assert!(out.is_empty());
    }

    // Acceptance 3: many records of several TTL classes; `D0Rig::check` asserts
    // after every step that each segment is in one place and its stream right.
    #[test]
    fn each_stream_has_at_most_one_open_segment() {
        let mut rig = D0Rig::new();
        for round in 0..3 {
            for class in [0, 4, 7] {
                fill_c(&mut rig, class, 1_000);
                append_unowned(&mut rig, class, 2_000).expect("a new segment");
            }
            assert_eq!(rig.shard.cstreams.writing.len(), 3 * (round + 1));
            for class in 0..C_STREAMS as u8 {
                let open = rig.shard.cstreams.open_seg(class);
                assert_eq!(open.is_some(), [0, 4, 7].contains(&class));
            }
        }
        rig.settle();
        assert_eq!(rig.shard.cstreams.closed.len(), 9);
        // C7 is not in the expiry order.
        assert_eq!(rig.shard.cstreams.expiry.len(), 6);
    }

    // Acceptance 2: until the `WriteDone` the image serves GETs, and is what an
    // overwrite and a delete look at; after it the record is read from the SSD.
    #[test]
    fn the_image_lives_until_the_write_is_done() {
        let mut rig = D0Rig::new();
        let recs: [Rec; 3] = [
            (b"stay", b"v-stay", TTL_C1),
            (b"put", b"v-put", TTL_C1),
            (b"del", b"v-del", TTL_C1),
        ];
        admit(&mut rig, &recs);
        flush_all(&mut rig);
        let seg = slot(&rig, b"stay").addr().seg();
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([seg]));
        let ram_used = rig.shard.segs.ram_used();
        let before = stats(&rig);

        // While it is being written: no `Read`, the image is looked at.
        assert_eq!(now(&mut rig, cget(b"stay")), value_of(b"v-stay"));
        assert_eq!(now(&mut rig, cput(b"put", b"new", TTL_C1)), Response::Ok);
        assert_eq!(now(&mut rig, cdel(b"del")), Response::Ok);
        assert!(rig.reads().is_empty());
        let open_new = rig.shard.open_new;
        assert_eq!(Some(slot(&rig, b"put").addr().seg()), open_new);
        assert_eq!(slots(&rig, b"del"), []);
        assert_eq!(live(&rig, seg), 1);
        for _ in 0..3 {
            rig.tick();
        }
        assert!(has_image(&rig, seg), "no WriteDone yet");
        let s = stats(&rig);
        assert_eq!(s.hit_ram_cache, before.hit_ram_cache + 1);
        assert_eq!((s.hit_ssd_cache, s.ssd_reads_get), (0, 0));

        // The `WriteDone`.
        assert!(rig.step());
        assert!(!has_image(&rig, seg));
        // The PUT opened a RAM segment, the write gave one back.
        assert_eq!(rig.shard.segs.ram_used(), ram_used);
        let seq = rig.shard.segs.meta(seg).expect("in use").seg_seq;
        assert_eq!(rig.shard.cstreams.closed, BTreeMap::from([(seq, seg)]));
        assert!(rig.shard.cstreams.writing.is_empty());

        rig.send(cget(b"stay"));
        assert_eq!(rig.reads().len(), 1);
        assert!(rig.take_replies().is_empty());
        rig.settle();
        assert_eq!(rig.take_replies()[0].1, value_of(b"v-stay"));
        let s = stats(&rig);
        assert_eq!((s.hit_ssd_cache, s.ssd_reads_get), (1, 1));
        assert_eq!(s.hit_ssd_durable, 0);
        assert_eq!(s.hit_ram_cache, before.hit_ram_cache + 1);

        // An expired record whose segment is being written goes at the GET.
        admit(&mut rig, &[(b"exp", b"v-exp", 601)]);
        flush_all(&mut rig);
        let seg = slot(&rig, b"exp").addr().seg();
        rig.now = at(rig.now.wall_s + 601);
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([seg]));
        assert_eq!(now(&mut rig, cget(b"exp")), Response::NotFound);
        assert_eq!(live(&rig, seg), 0);
    }

    // Acceptance 5. The first GET leaves the record cold, the second moves it to
    // the hot area, the third finds it in RAM.
    #[test]
    fn the_second_cold_get_promotes_the_record() {
        let mut rig = cold_rig(&[(b"k", b"payload", TTL_C1), (b"other", b"o", TTL_C1)]);
        let seg = slot(&rig, b"k").addr().seg();
        assert_eq!((slot(&rig, b"k").freq(), live(&rig, seg)), (0, 2));

        assert_eq!(rig.req(cget(b"k")), value_of(b"payload"));
        let s = slot(&rig, b"k");
        assert_eq!((s.addr().seg(), s.freq()), (seg, 1));
        assert_eq!(live(&rig, seg), 2);

        assert_eq!(rig.req(cget(b"k")), value_of(b"payload"));
        let s = slot(&rig, b"k");
        assert_eq!(Some(s.addr().seg()), rig.shard.open_hot);
        assert_eq!(s.freq(), 1);
        let rec = rig.shard.segs.read(s.addr()).expect("in RAM");
        let rec = rec.expect("valid");
        assert_eq!((rec.class, rec.home), (Class::Cache, None));
        assert_eq!((rec.key, rec.value), (&b"k"[..], &b"payload"[..]));
        assert_eq!(rec.expire_at, rig.now.wall_s + TTL_C1);
        assert_eq!(live(&rig, seg), 1, "the SSD record is garbage");
        assert_eq!(stats(&rig).ram_to_hot, 0);

        assert_eq!(rig.req(cget(b"k")), value_of(b"payload"));
        let s = stats(&rig);
        assert_eq!((s.ssd_reads_get, s.hit_ssd_cache), (2, 2));
        // Two hits before the eviction, by `admit`, and this one.
        assert_eq!(s.hit_ram_cache, 3);
    }

    // Architecture section 8.1: with no hot segment to be had, the record stays
    // cold and the value is still returned.
    #[test]
    fn a_promotion_without_ram_leaves_the_slot_cold() {
        let mut rig = cold_rig(&[(b"k", b"payload", TTL_C1)]);
        assert_eq!(rig.req(cget(b"k")), value_of(b"payload"));
        // Segments in no place: `check` would call them leaked.
        rig.unchecked = true;
        while rig.shard.segs.alloc_ram(Stream::RamNew, rig.now).is_some() {}
        let before = slot(&rig, b"k");
        let id = rig.send(cget(b"k"));
        let io = rig.io.pop_front().expect("the read");
        let ev = rig.complete(io);
        rig.event(ev);
        assert_eq!(rig.take_replies(), [(id, value_of(b"payload"))]);
        let after = slot(&rig, b"k");
        assert_eq!((after.addr(), after.freq()), (before.addr(), 2));
        assert_eq!(live(&rig, after.addr().seg()), 1);
        assert_eq!(stats(&rig).hit_ssd_cache, 2);
    }

    // Acceptance 6: PUT and DELETE read nothing and drop every cold slot of the
    // tag (D-13).
    #[test]
    fn put_and_delete_drop_the_cold_slots_of_the_tag_without_a_read() {
        let keys = colliding(3);
        for delete in [false, true] {
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &b"old"[..], TTL_C1)).collect();
            let mut rig = cold_rig(&recs);
            let seg = slots(&rig, &keys[0])[0].addr().seg();
            assert_eq!((slots(&rig, &keys[0]).len(), live(&rig, seg)), (3, 3));
            let (op, want) = if delete {
                (cdel(&keys[1]), Response::NotFound)
            } else {
                (cput(&keys[1], b"new", 0), value_of(b"new"))
            };
            assert_eq!(now(&mut rig, op), Response::Ok);
            assert!(rig.io.is_empty());
            assert_eq!(slots(&rig, &keys[1]).len(), usize::from(!delete));
            assert_eq!(live(&rig, seg), 0);
            assert_eq!(rig.req(cget(&keys[1])), want);
            assert_eq!(rig.req(cget(&keys[0])), Response::NotFound);
            assert_eq!(stats(&rig).ssd_reads_get, 0);
        }
    }

    /// What a read of a cold record may bring that is no use.
    #[derive(Clone, Copy, Debug)]
    enum Bad {
        Error,
        Flipped,
        Short,
        Long,
    }

    /// Ends the read in flight, of the record at `at`, with a bad result.
    fn end_badly(rig: &mut D0Rig, at: Addr, bad: Bad) {
        let (_, offset, len) = rig.reads()[0];
        let result = match bad {
            Bad::Error => Err(IoError::Os(5)),
            Bad::Flipped => {
                let mut buf = rig.disk_buf(offset, len);
                buf.as_mut_slice()[(at.offset() % BLOCK + REC_HDR) as usize] ^= 1;
                Ok(buf)
            }
            Bad::Short => Ok(rig.disk_buf(offset, len - BLOCK)),
            Bad::Long => Ok(rig.disk_buf(offset, len + BLOCK)),
        };
        rig.read_done_at(0, result);
    }

    // Acceptance 7, one bad read: read again once, and the value comes.
    #[test]
    fn a_bad_read_of_a_cache_record_is_repeated_once() {
        for bad in [Bad::Error, Bad::Flipped, Bad::Short, Bad::Long] {
            // Two blocks, so that there is a shorter read.
            let value = [7u8; 5_000];
            let mut rig = cold_rig(&[(b"k", &value, TTL_C1)]);
            let at = slot(&rig, b"k").addr();
            rig.send(cget(b"k"));
            let first = rig.reads()[0];
            end_badly(&mut rig, at, bad);
            let again = rig.reads();
            assert_eq!(again.len(), 1, "{bad:?}");
            assert_eq!((again[0].1, again[0].2), (first.1, first.2));
            rig.settle();
            assert_eq!(rig.take_replies()[0].1, value_of(&value), "{bad:?}");
            let s = stats(&rig);
            assert_eq!((s.read_retries, s.ssd_reads_get), (1, 2));
            assert_eq!((s.err_read, s.err_corrupt, s.hit_ssd_cache), (0, 0, 1));
        }
    }

    // Acceptance 7, two bad reads: the slot goes, the GET is a miss and never
    // `ERR_CORRUPT`. The kind of the second failure is counted, once.
    #[test]
    fn a_cache_record_that_stays_bad_is_dropped_and_the_get_misses() {
        for (first, second, err_read) in [
            (Bad::Error, Bad::Error, 1),
            (Bad::Flipped, Bad::Error, 1),
            (Bad::Error, Bad::Flipped, 0),
            (Bad::Flipped, Bad::Long, 0),
        ] {
            let mut rig = cold_rig(&[(b"k", b"v", TTL_C1), (b"other", b"o", TTL_C1)]);
            let at = slot(&rig, b"k").addr();
            rig.send(cget(b"k"));
            end_badly(&mut rig, at, first);
            assert_eq!(slot(&rig, b"k").addr(), at, "kept until the second read");
            end_badly(&mut rig, at, second);
            assert_eq!(rig.take_replies()[0].1, Response::NotFound);
            assert_eq!(slots(&rig, b"k"), []);
            assert_eq!(live(&rig, at.seg()), 1);
            let s = stats(&rig);
            assert_eq!((s.read_retries, s.ssd_reads_get), (1, 2));
            assert_eq!((s.err_read, s.err_corrupt), (err_read, 1 - err_read));
            assert_eq!((s.miss_cache, s.miss_durable, s.hit_ssd_cache), (1, 0, 0));
            // No slot is left, so the next GET reads nothing.
            assert_eq!(now(&mut rig, cget(b"k")), Response::NotFound);
        }
    }

    // Acceptance 7 and section 9.1 step 7: the candidates after a dropped one
    // are still found, wherever the bad one stands in the chain.
    #[test]
    fn the_candidates_after_a_dropped_one_are_still_read() {
        let keys = colliding(3);
        for bad_at in [vec![0], vec![1], vec![0, 1], vec![0, 1, 2]] {
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &k[..], TTL_C1)).collect();
            let mut rig = cold_rig(&recs);
            let order = slots(&rig, &keys[0]);
            // Ask for the key of the last slot in traversal order.
            let last = order[2].addr();
            let key_at = ssd_offset(last.seg(), last.offset()) + u64::from(REC_HDR);
            let on_disk = |k: &Vec<u8>| rig.disk.read_at(key_at, k.len()) == *k;
            let wanted = keys.iter().find(|k| on_disk(k)).expect("one of the keys");
            rig.send(cget(wanted));
            for (i, s) in order.iter().enumerate() {
                if bad_at.contains(&i) {
                    end_badly(&mut rig, s.addr(), Bad::Flipped);
                    end_badly(&mut rig, s.addr(), Bad::Flipped);
                } else {
                    rig.step();
                }
            }
            let want = if bad_at.contains(&2) {
                Response::NotFound
            } else {
                value_of(wanted)
            };
            assert_eq!(rig.take_replies()[0].1, want, "{bad_at:?}");
            assert!(rig.shard.ops.is_empty() && rig.io.is_empty());
            let left: Vec<Addr> = slots(&rig, wanted).iter().map(|s| s.addr()).collect();
            let kept = (0..3).filter(|i| !bad_at.contains(i));
            assert_eq!(left, kept.map(|i| order[i].addr()).collect::<Vec<_>>());
            assert_eq!(stats(&rig).err_corrupt, bad_at.len() as u64);
        }
    }

    // Section 9.1 step 8: a record that expires while the GET waits is a miss,
    // and its slot goes.
    #[test]
    fn a_cache_record_that_expires_during_the_read_is_a_miss() {
        let mut rig = cold_rig(&[(b"k", b"v", 700)]);
        let seg = slot(&rig, b"k").addr().seg();
        rig.send(cget(b"k"));
        rig.now = at(rig.now.wall_s + 700);
        rig.settle();
        assert_eq!(rig.take_replies()[0].1, Response::NotFound);
        assert_eq!((slots(&rig, b"k").len(), live(&rig, seg)), (0, 0));
        let s = stats(&rig);
        assert_eq!((s.miss_cache, s.miss_durable, s.hit_ssd_cache), (1, 0, 0));
    }

    /// Runs `op(0)`, `op(1)`, ..., PUTs of full-size values under short keys,
    /// until no RAM segment is free and the open one has no room for another.
    fn fill_ram(rig: &mut D0Rig, op: impl Fn(u32) -> Op) {
        let unchecked = std::mem::replace(&mut rig.unchecked, true);
        for i in 0.. {
            assert_eq!(now(rig, op(i)), Response::Ok);
            let open = rig.shard.open_new.expect("open");
            let fill = rig.shard.segs.meta(open).expect("open").fill;
            let full = SEG_SIZE - fill < encoded_len(1, VAL_MAX, false);
            if full && rig.shard.segs.ram_free() == 0 {
                break;
            }
        }
        rig.unchecked = unchecked;
        rig.check();
    }

    /// Overwrites one key: all its records but the last are garbage.
    fn fill_op(_: u32) -> Op {
        cput(b"fill", &[7; VAL_MAX], 0)
    }

    /// Everything a refused PUT could change, but the images.
    fn trace(rig: &D0Rig) -> String {
        let s = &rig.shard;
        let mut all: Vec<(u32, Slot)> = Vec::new();
        s.index.for_each_slot(|b, slot| all.push((b, slot)));
        let in_use = [s.segs.ram_ids_in_use(), s.segs.ssd_ids_in_use()].concat();
        let metas = in_use.into_iter().map(|id| {
            let m = s.segs.meta(id).expect("in use");
            (id, m.state, m.fill, m.flushed, m.rec_live, m.rec_total)
        });
        format!(
            "{all:?} {:?} {:?} {:?} {:?} {}",
            metas.collect::<Vec<_>>(),
            s.stats,
            s.cstreams,
            s.evict,
            s.io.len()
        )
    }

    // Acceptance 8. Every queued record is pinned by its lock, so eviction can
    // free nothing: the fullest C buffer is written early, and only that one
    // until its `WriteDone`. A PUT meanwhile is refused and leaves no trace.
    #[test]
    fn with_no_ram_to_free_the_fullest_buffer_is_written_early_one_at_a_time() {
        let mut rig = D0Rig::new();
        admit(&mut rig, &[(b"c1", &[1; 100], TTL_C1), (b"c7", &[7; 9], 0)]);
        // C1 and C2 tie below C7 for the largest fill.
        let c1 = fill_c(&mut rig, 1, 600_000);
        let c2 = fill_c(&mut rig, 2, 600_000);
        let c7 = fill_c(&mut rig, 7, 500_000);
        fill_ram(&mut rig, |i| cput(&i.to_le_bytes(), &[7; VAL_MAX], 0));
        for i in 0..5_000u32 {
            let h = key_hash_of(SEED, Class::Cache, &i.to_le_bytes());
            let bucket = h.bucket(rig.shard.cfg.nbuckets);
            rig.shard
                .locks
                .hold(lock_key(bucket, h.tag(), Class::Cache));
        }
        assert_eq!(rig.shard.urgent_victim(), None);

        let refused = |rig: &mut D0Rig| {
            let before = trace(rig);
            for op in [
                cput(b"no room", &[1; VAL_MAX], 0),
                dput(b"no room", b"v", 0),
                ddel(b"no room"),
            ] {
                assert_eq!(now(rig, op), Response::ErrFull);
                assert_eq!(trace(rig), before);
            }
        };
        rig.unchecked = true;
        refused(&mut rig);
        let before = stats(&rig).ssd_bytes_c;
        rig.tick();
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([c7]));
        let (offset, data) = writes(&rig).remove(0);
        let fill = SEG_SIZE - 500_000;
        assert_ne!(fill % BLOCK, 0);
        assert_eq!(offset, ssd_offset(c7, 0));
        assert_eq!(data.len() as u32, fill.next_multiple_of(BLOCK));
        assert_eq!(stats(&rig).ssd_bytes_c - before, data.len() as u64);
        let meta = rig.shard.segs.meta(c7).expect("in use");
        assert_eq!((meta.fill, meta.flushed), (fill, data.len() as u32));
        for _ in 0..40 {
            rig.tick();
        }
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([c7]));
        assert_eq!(rig.io.len(), 1, "one buffer at a time");
        refused(&mut rig);
        rig.check();

        // The `WriteDone` frees one segment, which a PUT then takes.
        assert!(rig.step());
        assert_eq!(rig.shard.segs.ram_free(), 1);
        assert!(rig.io.is_empty());
        let put = cput(b"room", &[1; VAL_MAX], 0);
        assert_eq!(now(&mut rig, put), Response::Ok);
        assert_eq!(rig.shard.segs.ram_free(), 0);
        // Full again: C1 and C2 tie, the lower class goes first.
        rig.tick();
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([c1]));
        assert_eq!(rig.shard.cstreams.open_seg(2), Some(c2));
        rig.check();
        // A segment written early reads back like any other.
        assert_eq!(slot(&rig, b"c7").addr().seg(), c7);
        rig.send(cget(b"c7"));
        rig.settle();
        assert_eq!(rig.take_replies()[0].1, value_of(&[7; 9]));
        rig.check();
    }

    // Acceptance 8, the other direction: while a queued segment can be freed, no
    // buffer is closed early.
    #[test]
    fn no_buffer_is_closed_early_while_eviction_can_free_a_segment() {
        let mut rig = D0Rig::new();
        admit(&mut rig, &[(b"c1", b"v", TTL_C1)]);
        fill_ram(&mut rig, fill_op);
        assert!(rig.shard.urgent_victim().is_some());
        // Too short a walk to free one, so RAM stays full.
        let mut out = Vec::new();
        assert_eq!(rig.shard.evict_tick(1, rig.now, &mut out), 0);
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert!(out.is_empty());
        assert!(rig.shard.cstreams.open_seg(1).is_some());
    }

    // D-22: the emergency eviction of a PUT fills a C buffer, so an accepted PUT
    // emits its `Write`; the same PUT refused by the index emits nothing.
    #[test]
    fn a_put_refused_by_the_index_emits_no_cache_write() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 1;
        let mut rig = D0Rig::with(c, SSD_SEGS);
        rig.shard.index.limit_overflow_for_test(0);
        let c1 = fill_c(&mut rig, 1, 2_000);
        // Read once: the eviction admits it to C1, where it does not fit.
        assert_eq!(now(&mut rig, cput(b"a", &[1; 3_000], TTL_C1)), Response::Ok);
        assert_eq!(now(&mut rig, cget(b"a")), value_of(&[1; 3_000]));
        fill_ram(&mut rig, fill_op);
        for k in 0..5u8 {
            // 7 slots in all, which is one bucket. These records are small.
            assert_eq!(now(&mut rig, cput(&[k], b"", 0)), Response::Ok);
        }
        assert_eq!(rig.shard.segs.ram_free(), 0);
        assert!(rig.shard.urgent_victim().is_some());
        for op in [cput(b"new", &[7; VAL_MAX], 0), dput(b"new", b"v", 0)] {
            let before = trace(&rig);
            assert_eq!(now(&mut rig, op), Response::ErrFull);
            assert_eq!(trace(&rig), before);
            assert!(rig.io.is_empty());
        }
        assert_eq!(now(&mut rig, fill_op(0)), Response::Ok);
        assert_eq!(writes(&rig).len(), 1);
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([c1]));
        assert_eq!(stats(&rig).ram_drop_no_space, 1);
    }

    // The emergency eviction of a PUT moves the old record of its own key into a
    // buffer that this fills: the PUT finds it in the image being written.
    #[test]
    fn a_put_replaces_its_old_record_in_a_buffer_it_has_just_closed() {
        let mut rig = D0Rig::new();
        let old = [1; 3_000];
        let c1 = fill_c(&mut rig, 1, encoded_len(1, old.len(), false));
        assert_eq!(now(&mut rig, cput(b"a", &old, TTL_C1)), Response::Ok);
        assert_eq!(now(&mut rig, cget(b"a")), value_of(&old));
        fill_ram(&mut rig, fill_op);
        let new = [2; VAL_MAX];
        assert_eq!(now(&mut rig, cput(b"a", &new, TTL_C1)), Response::Ok);
        assert_eq!(stats(&rig).ram_to_ssd, 1);
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([c1]));
        assert_eq!(live(&rig, c1), 0);
        assert_eq!(Some(slot(&rig, b"a").addr().seg()), rig.shard.open_new);
        rig.settle();
        assert_eq!(rig.req(cget(b"a")), value_of(&new));
    }

    // Acceptance 9.
    #[test]
    fn a_failed_cache_write_is_fatal() {
        for error in [IoError::Os(5), IoError::ShortRead] {
            let mut rig = D0Rig::new();
            admit(&mut rig, &[(b"k", b"v", TTL_C1)]);
            flush_all(&mut rig);
            let Some(Io::Write { io, .. }) = rig.io.pop_front() else {
                panic!("the cache write");
            };
            let result = Err(error);
            rig.event(Event::WriteDone { io, result });
            assert!(matches!(&rig.others[..], [Action::Fatal { .. }]));
            assert_eq!(rig.shard.phase(), Phase::Stopped);
            assert!(rig.io.is_empty(), "no retry");
        }
    }

    // Acceptance 9: a second `WriteDone` with the id, and one for another use of
    // the segment, change nothing.
    #[test]
    fn a_stale_write_done_changes_nothing() {
        let mut rig = D0Rig::new();
        admit(&mut rig, &[(b"k", b"v", TTL_C1)]);
        flush_all(&mut rig);
        let seg = slot(&rig, b"k").addr().seg();
        let seq = rig.shard.segs.meta(seg).expect("in use").seg_seq;
        let stale = |rig: &mut D0Rig, seg, seg_seq| {
            rig.tick(); // Brings the gauges up to date.
            let before = trace(rig);
            let io = rig.shard.io.alloc(IoPurpose::CacheWrite { seg, seg_seq });
            rig.event(Event::WriteDone { io, result: Ok(()) });
            assert_eq!(trace(rig), before, "{seg:?} {seg_seq}");
        };
        // While the write is in flight, one that belongs to an older use.
        stale(&mut rig, seg, seq - 1);
        assert!(has_image(&rig, seg), "its own write is still out");

        let Some(Io::Write { io, .. }) = rig.io.front().cloned() else {
            panic!("the cache write");
        };
        assert!(rig.step());
        assert!(!has_image(&rig, seg));
        let before = trace(&rig);
        rig.event(Event::WriteDone { io, result: Ok(()) });
        assert_eq!(trace(&rig), before, "the same id again");
        stale(&mut rig, seg, seq);
        stale(&mut rig, seg, seq + 1);
        stale(&mut rig, SegId(60), seq);
        // Segment 0 belongs to D0.
        stale(&mut rig, SegId(0), 0);
        assert!(rig.others.is_empty(), "{:?}", rig.others);
    }

    // Acceptance 11: what waits behind a cold GET runs after its reply, in the
    // order of arrival, on what the GET left: a promoted record, or none.
    #[test]
    fn requests_behind_a_cold_get_run_after_its_reply() {
        let mut rig = cold_rig(&[(b"k", b"old", TTL_C1)]);
        let seg = slot(&rig, b"k").addr().seg();
        let ids = [
            rig.send(cget(b"k")),
            rig.send(cget(b"k")), // The second hit: promotes.
            rig.send(cput(b"k", b"new", 0)),
            rig.send(cget(b"k")),
            rig.send(cdel(b"k")),
            rig.send(cget(b"k")),
        ];
        assert!(rig.take_replies().is_empty(), "all wait");
        assert_eq!(rig.reads().len(), 1);
        rig.settle();
        let want = [
            value_of(b"old"),
            value_of(b"old"),
            Response::Ok,
            value_of(b"new"),
            Response::Ok,
            Response::NotFound,
        ];
        let want: Vec<_> = ids.into_iter().zip(want).collect();
        assert_eq!(rig.take_replies(), want);
        assert_eq!((slots(&rig, b"k").len(), live(&rig, seg)), (0, 0));
        assert_eq!(stats(&rig).ssd_reads_get, 2);
        assert!(rig.shard.locks.queues.is_empty());

        // The same with a record that stays bad: the queued GET finds no slot.
        let mut rig = cold_rig(&[(b"k", b"old", TTL_C1)]);
        let at = slot(&rig, b"k").addr();
        let ids = [rig.send(cget(b"k")), rig.send(cget(b"k"))];
        rig.send_on(9, cput(b"k", b"new", 0));
        end_badly(&mut rig, at, Bad::Error);
        // The connection of the PUT goes: it runs all the same, unanswered.
        rig.event(Event::ConnClosed { conn: 9 });
        end_badly(&mut rig, at, Bad::Error);
        let want: Vec<_> = ids.iter().map(|&id| (id, Response::NotFound)).collect();
        assert_eq!(rig.take_replies(), want);
        assert_eq!(rig.req(cget(b"k")), value_of(b"new"));
    }

    // Section 6.3: eviction, and a write that ends meanwhile, leave the slot of a
    // waiting GET alone (INV-24).
    #[test]
    fn a_waiting_cold_get_keeps_its_slot_while_segments_are_written() {
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C1)]);
        let before = slot(&rig, b"k");
        rig.send(cget(b"k"));
        for i in 0..4u8 {
            admit(&mut rig, &[(&[i], &[i; 2_000], TTL_C1)]);
        }
        flush_all(&mut rig);
        assert_eq!(rig.io.len(), 2);
        assert!(rig.step_at(1), "the write ends first");
        assert_eq!(slot(&rig, b"k"), before);
        rig.settle();
        assert_eq!(rig.take_replies()[0].1, value_of(b"v"));
    }

    // A cache write beside a commit does not hold it back: the `Sync` comes while
    // the cache write is in flight (section 4.1).
    #[test]
    fn a_commit_does_not_wait_for_a_cache_write() {
        let mut rig = D0Rig::new();
        admit(&mut rig, &[(b"k", b"v", TTL_C1)]);
        flush_all(&mut rig);
        let id = rig.send(dput(b"k", b"durable", 0));
        rig.tick();
        while rig.io.len() > 1 {
            rig.step_at(1);
        }
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert!(matches!(rig.io[0], Io::Write { .. }), "still in flight");
        assert_eq!(rig.shard.cstreams.writing.len(), 1);
        rig.settle();
        assert_eq!(rig.req(cget(b"k")), value_of(b"v"));
    }

    // A clean shutdown waits for a cold GET and not for a cache write.
    #[test]
    fn shutdown_waits_for_the_cold_get_and_not_for_the_cache_write() {
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C1)]);
        admit(&mut rig, &[(b"w", b"w", TTL_C1)]);
        flush_all(&mut rig);
        let id = rig.send(cget(b"k"));
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(rig.step_at(1), "the read");
        assert_eq!(rig.take_replies(), [(id, value_of(b"v"))]);
        assert_eq!(rig.shard.phase(), Phase::Stopped);
        assert_eq!(rig.io.len(), 1, "the cache write is still out");
        while rig.step() {}
        assert!(matches!(&rig.others[..], [Action::Stopped]));
    }

    // Records of the limit sizes come back from the SSD.
    #[test]
    fn records_of_every_size_come_back_from_the_ssd() {
        let long_key = vec![b'L'; KEY_MAX];
        let recs: [Rec; 4] = [
            (b"s", b"", 0),
            (&long_key, &[1; VAL_MAX], 0),
            (b"mid", &[2; 4_096], 0),
            (b"end", &[3; VAL_MAX], 0),
        ];
        let mut rig = cold_rig(&recs);
        for (key, value, _) in recs {
            assert_eq!(rig.req(cget(key)), value_of(value));
        }
        assert_eq!(stats(&rig).hit_ssd_cache, 4);
    }
}

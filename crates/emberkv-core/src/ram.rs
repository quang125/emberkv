//! RAM areas and eviction from RAM (`docs/architecture.md` section 8).
//!
//! Sealed `RAM_NEW` segments wait in the new area and sealed `RAM_HOT`
//! segments in the hot area, two FIFO queues. When free RAM segments run low,
//! eviction takes the oldest segment of one area and walks its records by the
//! rule of `docs/formats.md` section 7.4: a live record is dropped, or copied
//! to the open `RAM_HOT` segment when it has been read often enough. Durable
//! records keep an original on SSD. A hot copy can move back to its `home`
//! when it leaves RAM.
//!
//! The walk of a segment can span several ticks (`Cursor`). A live record whose
//! key lock is held is left in place (section 6.3); a walked segment that still
//! holds such records is parked (`Parked`) and examined again later, and is
//! freed only once every one of them has been handled.
//!
//! Emergency eviction (a PUT with no free RAM segment) is split in two: a
//! read-only search for a segment that can be freed whole, skipping the ones
//! that cannot, and the eviction of that segment. The PUT runs the second
//! only once nothing can refuse it any more, so a refused PUT has no effect.
//!
//! The new area also holds the images of D0 segments that are sealed and
//! durable (section 10.3). Eviction walks those images tolerantly, then drops
//! them and leaves the SSD segment in place.

use std::collections::BTreeSet;
use std::rc::Rc;

use crate::api::Action;
use crate::consts::{
    BLOCK, NEW_AREA_PCT, RAM_FIT_PCT, RAM_FIT_SPARE_SEGS, RAM_FREE_MIN, SEG_HDR, SEG_SIZE,
};
use crate::index::Probe;
use crate::ops::{is_expired, key_hash_of, lock_key, probe_of};
use crate::record::{
    decode, decode_unchecked_crc, encoded_len, next_record_offset, verify_record_crc, RecordRef,
    RecordSpec,
};
use crate::segtab::{Fifo, RamRank, SegImage, SegState};
use crate::shard::Shard;
use crate::types::{span_of, Addr, Class, KeyHash, Lsn, SegId, Stream, Time};

/// Divisor of a percentage.
const PERCENT: u64 = 100;
/// Read counter from which a record leaving the new area is copied to the hot
/// area (section 8.3).
pub(crate) const HOT_ENTRY_FREQ: u8 = 2;
/// Read counter of a record just copied from the new area to the hot area.
pub(crate) const HOT_ENTRY_NEW_FREQ: u8 = 1;
/// Read counter from which a record leaving the hot area is copied again
/// (section 8.4); the copy gets one less.
const HOT_KEEP_FREQ: u8 = 1;
/// Bounds the number of urgent victims and the queue prefix searched (D-43).
/// With no held locks, the 85% fit limit needs about seven queued walks to
/// reclaim one net segment, plus any in-progress walk or exhausted reserve.
const COMPACT_URGENT_MAX: usize = 16;

fn wants_hot_copy(from_hot: bool, freq: u8) -> bool {
    freq >= if from_hot {
        HOT_KEEP_FREQ
    } else {
        HOT_ENTRY_FREQ
    }
}

/// Size of the new area in segments: `max(1, ram_segs * NEW_AREA_PCT / 100)`,
/// integer division (section 8.1). The hot area gets the rest.
pub fn new_area_quota(ram_segs: u32) -> u32 {
    let share = u64::from(ram_segs) * u64::from(NEW_AREA_PCT) / PERCENT;
    // share <= ram_segs, which is a u32.
    u32::try_from(share).unwrap_or(u32::MAX).max(1)
}

/// One of the two RAM areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    New,
    Hot,
}

/// The area eviction takes its next segment from (section 8.1): the new area
/// when it holds more than `quota` segments, otherwise the hot area; when the
/// chosen queue is empty, the other one. `None` when both are empty.
pub fn pick_area(new_len: usize, hot_len: usize, quota: u32) -> Option<Area> {
    let over_quota = u64::try_from(new_len).unwrap_or(u64::MAX) > u64::from(quota);
    let (first, second) = if over_quota {
        ((Area::New, new_len), (Area::Hot, hot_len))
    } else {
        ((Area::Hot, hot_len), (Area::New, new_len))
    };
    [first, second]
        .into_iter()
        .find(|&(_, len)| len > 0)
        .map(|(area, _)| area)
}

/// A segment whose records eviction is walking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub seg: SegId,
    /// Offset where the walk goes on: the next record not yet visited.
    pub next: u32,
    /// Records visited so far.
    pub visited: u32,
    /// Offsets of live records left in place because their lock is held.
    pub left: BTreeSet<u32>,
    /// The live data fitted in RAM when the walk began: live unexpired cache
    /// records are copied instead of dropped; durable records follow sections
    /// 8.3 and 8.4 (D-43, D-44).
    pub compact: bool,
}

impl Cursor {
    /// The start of a walk of `seg`.
    pub fn new(seg: SegId) -> Cursor {
        Cursor {
            seg,
            next: SEG_HDR,
            visited: 0,
            left: BTreeSet::new(),
            compact: false,
        }
    }
}

/// A walked segment that still holds live records whose lock was held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub seg: SegId,
    /// Offsets of the records still to handle.
    pub left: BTreeSet<u32>,
    /// The walk did not reach every record (section 7.4): `left` holds the
    /// offsets slots still point at, and each is cleared by address.
    pub swept: bool,
    /// The live data fitted when the walk began (D-43, D-44): remaining live
    /// unexpired cache records follow the same compaction rule while durable
    /// records follow sections 8.3 and 8.4.
    pub compact: bool,
}

/// The segment an emergency eviction frees (`Shard::urgent_victim`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgent {
    /// The segment of the cursor, walked on to its end.
    Cursor,
    /// The parked segment at this index of `Evictor::parked`.
    Parked(usize),
    /// A queued segment of this area.
    Queued(Area, SegId),
    /// The partial hot destination of a fit-mode walk, reclaimed under pressure.
    OpenHot(SegId),
}

#[derive(Clone, Copy)]
struct RamVictim {
    place: Urgent,
    seg: SegId,
    compact: bool,
}

/// A bounded, read-only admission plan for a write that requires a RAM segment.
pub(crate) struct RamEviction {
    victims: [Option<RamVictim>; COMPACT_URGENT_MAX],
    pub(crate) use_reserve: bool,
    #[cfg(debug_assertions)]
    after: RamRoom,
    #[cfg(debug_assertions)]
    after_reserve: bool,
}

#[derive(Clone, Copy)]
struct RamRoom {
    free: u32,
    live: u64,
    parked: usize,
    compact_walks: usize,
    ssd_images: u32,
    cache_ram_slots: u64,
    // Only the original open hot segment can be selected by this plan.
    hot_victim: Option<SegId>,
    hot_left: u32,
}

impl RamRoom {
    fn copy(&mut self, len: u32, can_alloc: bool) -> bool {
        if len > self.hot_left {
            if !can_alloc || self.free == 0 {
                return false;
            }
            self.free -= 1;
            self.hot_left = SEG_SIZE - SEG_HDR;
        }
        self.hot_left -= len;
        // Once changed, this image is no longer available for read-only preview.
        self.hot_victim = None;
        true
    }
}

/// Eviction state kept between ticks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Evictor {
    /// The segment being walked, if a walk stopped on the tick budget.
    pub cursor: Option<Cursor>,
    /// Walked segments waiting for key locks, oldest first.
    pub parked: Vec<Parked>,
    /// Records visited by segment walks since the shard opened.
    pub walked: u64,
    /// Segments walked with `Cursor::compact` since the shard opened.
    pub compacted: u64,
    /// The current open RAM_HOT segment received compaction copies.
    compact_hot: bool,
    /// True while replaying a planned urgent RAM eviction (`run_ram_eviction`).
    /// Prevents non-compaction copies and SSD cache spills from opening new RAM
    /// segments mid-eviction so execution matches `preview_ram_victim`.
    pub(crate) urgent_evicting: bool,
    /// Tests of the eviction rules of sections 8.3 and 8.4 on a few records,
    /// and the comparison with them, turn the rule of D-43 off.
    #[cfg(test)]
    pub(crate) keep_off: bool,
}

impl Evictor {
    /// No walk in progress and nothing parked.
    pub fn new() -> Evictor {
        Evictor::default()
    }
}

/// What eviction finds at an address.
enum Inspect {
    /// The segment has no image, or the bytes are not a valid record.
    Unreadable,
    /// No slot points at the record.
    Dead,
    /// The record is live and its key lock is held.
    Held,
    /// The record is live: its key hash, probe, read counter and expiry.
    Live {
        h: KeyHash,
        probe: Probe,
        freq: u8,
        expire_at: u32,
        home: Option<Addr>,
        total_len: u32,
    },
}

/// Record fields detached from the image or read buffer before appending to
/// the hot area. The reusable buffer stores the key immediately before value.
pub(crate) struct OwnedRec {
    pub lsn: Lsn,
    pub epoch: u32,
    pub expire_at: u32,
    pub class: Class,
    pub home: Option<Addr>,
    pub key_len: usize,
    pub data: Vec<u8>,
}

impl OwnedRec {
    pub(crate) fn copy(rec: &RecordRef<'_>, home: Option<Addr>, mut data: Vec<u8>) -> Self {
        data.clear();
        data.extend_from_slice(rec.key);
        data.extend_from_slice(rec.value);
        Self {
            lsn: rec.lsn,
            epoch: rec.epoch,
            expire_at: rec.expire_at,
            class: rec.class,
            home,
            key_len: rec.key.len(),
            data,
        }
    }
}

/// Next step of a segment walk, with liveness checked through the index before
/// verifying the CRC of RAM-only segments.
enum WalkStep {
    /// A dead record (tombstone or no index slot points at it); its CRC was
    /// not computed on RAM-only segments.
    Dead { next: u32 },
    /// A live record whose key lock is held.
    Held { addr: Addr, next: u32 },
    /// A live, CRC-verified record whose key lock is free.
    Live {
        addr: Addr,
        next: u32,
        h: KeyHash,
        probe: Probe,
        freq: u8,
        expire_at: u32,
        home: Option<Addr>,
        total_len: u32,
    },
    /// Padding or a torn record in D0. This jump also spends tick budget.
    Skip { next: u32 },
    /// No more records.
    End,
    /// A record with invalid framing, a live record with a bad CRC, or no image.
    Invalid,
}

/// The bytes of a segment image.
fn image_bytes(image: &SegImage) -> &[u8] {
    match image {
        SegImage::Mutable(buf) => buf.as_slice(),
        SegImage::Frozen(buf) => buf.as_slice(),
    }
}

/// Takes one unit from an optional budget. False when it is used up; no budget
/// means no limit.
fn spend(budget: &mut Option<&mut u32>) -> bool {
    match budget {
        Some(left) if **left == 0 => false,
        Some(left) => {
            **left -= 1;
            true
        }
        None => true,
    }
}

impl Shard {
    /// Step 2 of the tick (`docs/architecture.md` section 15): examines parked
    /// segments again, goes on with the segment a previous tick left half
    /// walked, then starts new segments while free RAM segments are below
    /// `RAM_FREE_MIN`; at most `budget` records in all. With no free RAM segment
    /// and nothing to free, closes one buffer of a cache stream early. Returns
    /// the segments freed.
    pub(crate) fn evict_tick(&mut self, mut budget: u32, now: Time, out: &mut Vec<Action>) -> u32 {
        let mut freed = self.recheck_parked(Some(&mut budget), now, out);
        freed += self.walk_cursor(Some(&mut budget), now, out);
        while self.evict.cursor.is_none() && budget > 0 && self.segs.ram_free() < RAM_FREE_MIN {
            if !self.start_next_segment() {
                break;
            }
            freed += self.walk_cursor(Some(&mut budget), now, out);
        }
        // RAM is full and eviction can free nothing: a buffer of a cache stream
        // is written early (section 8.1). One at a time: until its `WriteDone`
        // frees the image, closing more would not help. The search for a victim
        // walks segments, so it comes last.
        if self.ram_available() == 0
            && self.cstreams.writing.is_empty()
            && self.cstreams.any_open()
            && self.urgent_victim().is_none()
        {
            self.flush_fullest_open_cache(out);
        }
        freed
    }

    /// True while eviction has work left: a walk in progress, a parked
    /// segment, or free RAM segments below `RAM_FREE_MIN` with a segment queued.
    pub(crate) fn eviction_pending(&self) -> bool {
        self.evict.cursor.is_some()
            || !self.evict.parked.is_empty()
            || (self.segs.ram_free() < RAM_FREE_MIN
                && (self.next_area().is_some() || self.open_hot_victim().is_some()))
    }

    /// True when the records live in RAM leave enough room to compact the
    /// cache records (D-43, D-44). SSD images occupy whole RAM segments.
    pub(crate) fn live_data_fits(&self) -> bool {
        self.live_bytes_fit(
            self.segs.ram_live_bytes(),
            self.evict.parked.len(),
            self.segs.ssd_images_in_ram(),
            self.cache_ram_slots,
        )
    }

    fn live_bytes_fit(
        &self,
        live: u64,
        parked: usize,
        ssd_images: u32,
        cache_ram_slots: u64,
    ) -> bool {
        #[cfg(test)]
        if self.evict.keep_off {
            return false;
        }
        let parked = u32::try_from(parked).unwrap_or(u32::MAX);
        let spare = RAM_FIT_SPARE_SEGS
            .saturating_add(parked)
            .saturating_add(ssd_images);
        let room = u64::from(self.cfg.ram_segs.saturating_sub(spare)) * u64::from(SEG_SIZE);
        (self.cfg.ram_only || cache_ram_slots > 0)
            && u128::from(live) * u128::from(PERCENT) <= u128::from(room) * u128::from(RAM_FIT_PCT)
    }

    /// True while a free RAM segment is kept for the copies of a compaction.
    pub(crate) fn keeps_live(&self) -> bool {
        self.live_data_fits()
            || self.evict.cursor.as_ref().is_some_and(|c| c.compact)
            || self.evict.parked.iter().any(|p| p.compact)
    }

    /// Free RAM available to streams other than cache compaction.
    pub(crate) fn ram_available(&self) -> u32 {
        self.segs
            .ram_free()
            .saturating_sub(u32::from(self.keeps_live()))
    }

    /// An open compaction destination can occupy most of a segment's budget
    /// with little useful data after the shard leaves fit mode.
    fn open_hot_victim(&self) -> Option<SegId> {
        (self.evict.compact_hot && !self.live_data_fits())
            .then_some(self.open_hot)
            .flatten()
    }

    /// Prove that releasing the planned segments, after paying for their
    /// copies, leaves enough room for both the new segment and any reserve.
    /// The plan is replayed only after the write passes index admission (cache
    /// PUT or durable PUT/DELETE). In a file-backed shard, if fit-mode
    /// compaction cannot free enough room, falls back to the normal policy
    /// (spill or drop) so no write returns `ERR_FULL` while an evictable
    /// segment exists.
    pub(crate) fn plan_ram_eviction(&self, now: Time) -> Option<RamEviction> {
        if let Some(plan) = self.plan_ram_eviction_with(now, true, true) {
            return Some(plan);
        }
        if self.cfg.ram_only {
            return None;
        }
        self.plan_ram_eviction_with(now, false, true)
            .or_else(|| self.plan_ram_eviction_with(now, false, false))
    }

    fn plan_ram_eviction_with(
        &self,
        now: Time,
        allow_compact: bool,
        keep_reserve: bool,
    ) -> Option<RamEviction> {
        let mut room = RamRoom {
            free: self.segs.ram_free(),
            live: self.segs.ram_live_bytes(),
            parked: self.evict.parked.len(),
            compact_walks: self.evict.parked.iter().filter(|p| p.compact).count()
                + usize::from(self.evict.cursor.as_ref().is_some_and(|c| c.compact)),
            ssd_images: self.segs.ssd_images_in_ram(),
            cache_ram_slots: self.cache_ram_slots,
            hot_victim: self.evict.compact_hot.then_some(self.open_hot).flatten(),
            hot_left: self
                .open_hot
                .and_then(|seg| self.segs.meta(seg))
                .map_or(0, |m| SEG_SIZE - m.fill),
        };
        let mut victims = [None; COMPACT_URGENT_MAX];
        for i in 0..victims.len() {
            let compact = allow_compact
                && self.live_bytes_fit(
                    room.live,
                    room.parked,
                    room.ssd_images,
                    room.cache_ram_slots,
                );
            let victim = self.plan_ram_victim(&victims[..i], &room, compact, allow_compact)?;
            self.preview_ram_victim(victim, &mut room, now);
            victims[i] = Some(victim);
            let reserve = self.live_bytes_fit(
                room.live,
                room.parked,
                room.ssd_images,
                room.cache_ram_slots,
            ) || room.compact_walks > 0;
            let needed = if keep_reserve { u32::from(reserve) } else { 0 };
            if room.free > needed {
                return Some(RamEviction {
                    victims,
                    use_reserve: !keep_reserve,
                    #[cfg(debug_assertions)]
                    after: room,
                    #[cfg(debug_assertions)]
                    after_reserve: reserve,
                });
            }
        }
        None
    }

    fn plan_ram_victim(
        &self,
        planned: &[Option<RamVictim>],
        room: &RamRoom,
        compact: bool,
        allow_compact: bool,
    ) -> Option<RamVictim> {
        let unused = |seg| !planned.iter().flatten().any(|v| v.seg == seg);
        let unblocked = |seg| unused(seg) && !self.walk_blocked(seg, SEG_HDR, 0, &BTreeSet::new());
        if let Some(cur) = &self.evict.cursor {
            if unused(cur.seg) && !self.walk_blocked(cur.seg, cur.next, cur.visited, &cur.left) {
                return Some(RamVictim {
                    place: Urgent::Cursor,
                    seg: cur.seg,
                    compact: allow_compact && cur.compact,
                });
            }
        }
        for (i, p) in self.evict.parked.iter().enumerate() {
            if unused(p.seg) && !self.parked_blocked(p) {
                return Some(RamVictim {
                    place: Urgent::Parked(i),
                    seg: p.seg,
                    compact: allow_compact && p.compact,
                });
            }
        }
        if !compact {
            if let Some(seg) = room.hot_victim.filter(|&seg| unblocked(seg)) {
                return Some(RamVictim {
                    place: Urgent::OpenHot(seg),
                    seg,
                    compact: false,
                });
            }
        }
        if compact {
            if let Some((area, seg)) = self
                .ranked_ram::<COMPACT_URGENT_MAX>()
                .find(|&(_, seg)| unblocked(seg))
            {
                return Some(RamVictim {
                    place: Urgent::Queued(area, seg),
                    seg,
                    compact: seg.is_ram_only(),
                });
            }
            return self
                .new_area
                .iter()
                .filter(|&seg| self.is_d0(seg))
                .take(COMPACT_URGENT_MAX)
                .find(|&seg| unblocked(seg))
                .map(|seg| RamVictim {
                    place: Urgent::Queued(Area::New, seg),
                    seg,
                    compact: false,
                });
        }

        let remaining = |area| {
            self.area(area).len()
                - planned
                    .iter()
                    .flatten()
                    .filter(|v| matches!(v.place, Urgent::Queued(a, _) if a == area))
                    .count()
        };
        let first = pick_area(
            remaining(Area::New),
            remaining(Area::Hot),
            new_area_quota(self.cfg.ram_segs),
        )?;
        let other = if first == Area::New {
            Area::Hot
        } else {
            Area::New
        };
        [first, other].into_iter().find_map(|area| {
            self.area(area)
                .iter()
                .find(|&seg| unblocked(seg))
                .map(|seg| RamVictim {
                    place: Urgent::Queued(area, seg),
                    seg,
                    compact: false,
                })
        })
    }

    /// Account for copies in walk order so the tail that cannot fit a record
    /// is charged to this plan before any indices or slots are changed.
    fn preview_ram_victim(&self, victim: RamVictim, room: &mut RamRoom, now: Time) {
        let RamVictim {
            place,
            seg,
            compact,
        } = victim;
        let meta = self.segs.meta(seg).expect("RAM victim has metadata");
        if matches!(place, Urgent::OpenHot(_)) {
            room.hot_victim = None;
            room.hot_left = 0;
        }

        let mut copied = 0u64;
        let mut copied_cache = 0u64;
        let mut dropped_cache = 0u64;
        let from_hot = meta.stream == Stream::RamHot;
        let from_d0 = meta.stream == Stream::D0;
        let mut handle_live = |probe: Probe, total_len: u32, freq: u8, expire_at: u32| {
            let keep_cache = compact && probe.class == Class::Cache;
            let expired = !from_d0 && is_expired(expire_at, now.wall_s);
            let mut moved = false;
            if !expired {
                if keep_cache {
                    moved = room.copy(total_len, true);
                } else if wants_hot_copy(from_hot, freq) {
                    let len = total_len + if from_d0 { 8 } else { 0 };
                    moved = room.copy(len, false);
                }
            }
            if moved {
                let len = total_len + if from_d0 { 8 } else { 0 };
                copied += u64::from(len);
                if !from_d0 && probe.class == Class::Cache {
                    copied_cache += 1;
                }
            } else if !from_d0 && probe.class == Class::Cache {
                dropped_cache += 1;
            }
        };
        let walk = |mut offset, mut visited, handle_live: &mut dyn FnMut(Probe, u32, u8, u32)| loop {
            match self.next_walk_step(seg, offset) {
                WalkStep::Dead { next } | WalkStep::Held { next, .. } => {
                    offset = next;
                    visited += 1;
                }
                WalkStep::Live {
                    next,
                    probe,
                    freq,
                    expire_at,
                    total_len,
                    ..
                } => {
                    handle_live(probe, total_len, freq, expire_at);
                    offset = next;
                    visited += 1;
                }
                WalkStep::Skip { next } => offset = next,
                WalkStep::End => break from_d0 || visited == meta.rec_total,
                WalkStep::Invalid => break false,
            }
        };
        let record_at = |addr, handle_live: &mut dyn FnMut(Probe, u32, u8, u32)| {
            if let Inspect::Live {
                probe,
                total_len,
                freq,
                expire_at,
                ..
            } = self.inspect(addr)
            {
                handle_live(probe, total_len, freq, expire_at);
            }
        };
        let mut swept = false;
        match place {
            Urgent::Cursor => {
                let cur = self.evict.cursor.as_ref().expect("planned cursor");
                if walk(cur.next, cur.visited, &mut handle_live) {
                    for addr in cur.left.iter().filter_map(|&o| Addr::new(seg, o)) {
                        record_at(addr, &mut handle_live);
                    }
                } else {
                    swept = !from_d0;
                }
                room.compact_walks -= usize::from(cur.compact);
            }
            Urgent::Parked(i) => {
                let parked = &self.evict.parked[i];
                if parked.swept {
                    swept = !from_d0;
                } else {
                    for addr in parked.left.iter().filter_map(|&o| Addr::new(seg, o)) {
                        record_at(addr, &mut handle_live);
                    }
                }
                room.parked -= 1;
                room.compact_walks -= usize::from(parked.compact);
            }
            Urgent::Queued(..) | Urgent::OpenHot(_) => {
                if !walk(SEG_HDR, 0, &mut handle_live) {
                    swept = !from_d0;
                }
            }
        }
        if swept {
            let mut cache_in_seg = 0u64;
            self.index.for_each_slot(|_, s| {
                if s.addr().seg() == seg && s.class() == Class::Cache {
                    cache_in_seg += 1;
                }
            });
            dropped_cache = cache_in_seg.saturating_sub(copied_cache);
        }
        room.free += 1;
        room.ssd_images -= u32::from(from_d0);
        room.live = room.live.saturating_sub(u64::from(meta.live_bytes)) + copied;
        room.cache_ram_slots = room.cache_ram_slots.saturating_sub(dropped_cache);
    }

    pub(crate) fn run_ram_eviction(
        &mut self,
        mut plan: RamEviction,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        self.evict.urgent_evicting = true;
        for i in 0..plan.victims.len() {
            let Some(v) = plan.victims[i] else {
                break;
            };
            if let Urgent::Parked(done) = v.place {
                for later in plan.victims[i + 1..].iter_mut().flatten() {
                    if let Urgent::Parked(index) = &mut later.place {
                        *index -= usize::from(*index > done);
                    }
                }
            }
            self.run_urgent(v.place, v.compact, now, out);
        }
        self.evict.urgent_evicting = false;
        #[cfg(debug_assertions)]
        {
            debug_assert_eq!(self.segs.ram_free(), plan.after.free, "preview free");
            debug_assert_eq!(self.segs.ram_live_bytes(), plan.after.live, "preview live");
            debug_assert_eq!(self.evict.parked.len(), plan.after.parked, "preview parked");
            debug_assert_eq!(
                self.segs.ssd_images_in_ram(),
                plan.after.ssd_images,
                "preview ssd_images"
            );
            debug_assert_eq!(
                self.cache_ram_slots, plan.after.cache_ram_slots,
                "preview cache_ram_slots"
            );
            debug_assert_eq!(self.keeps_live(), plan.after_reserve, "preview reserve");
        }
    }

    /// The first N queued segments ordered by live bytes and then age.
    fn ranked_ram<const N: usize>(&self) -> impl Iterator<Item = (Area, SegId)> + '_ {
        let mut new = self.new_area.ranked::<N>().peekable();
        let mut hot = self.hot_area.ranked::<N>().peekable();
        std::iter::from_fn(move || {
            let area = match (new.peek(), hot.peek()) {
                (None, None) => return None,
                (Some(a), Some(b)) if a <= b => Area::New,
                (Some(_), None) => Area::New,
                _ => Area::Hot,
            };
            let (_, _, seg) = match area {
                Area::New => new.next(),
                Area::Hot => hot.next(),
            }?;
            Some((area, seg))
        })
        .take(N)
    }

    /// The oldest unblocked queued segment in the queue `pick_area` chooses,
    /// then in the other queue.
    fn next_unblocked_queued(&self) -> Option<(Area, SegId)> {
        let order = match self.next_area()? {
            Area::New => [Area::New, Area::Hot],
            Area::Hot => [Area::Hot, Area::New],
        };
        order.into_iter().find_map(|area| {
            self.area(area)
                .iter()
                .find(|&s| !self.walk_blocked(s, SEG_HDR, 0, &BTreeSet::new()))
                .map(|seg| (area, seg))
        })
    }

    /// The segment emergency eviction (section 8.1) would free for a PUT that
    /// found no free RAM segment, found without changing anything. Candidates,
    /// in this order: the segment a tick left half walked; parked segments;
    /// then the queued segments, oldest first, in the queue `pick_area`
    /// chooses and then in the other. A segment that still holds a live record
    /// whose lock is held is skipped and the next one is tried. `None` when no
    /// segment can be freed whole.
    pub(crate) fn urgent_victim(&self) -> Option<Urgent> {
        if let Some(cur) = self.evict.cursor.as_ref() {
            if !self.walk_blocked(cur.seg, cur.next, cur.visited, &cur.left) {
                return Some(Urgent::Cursor);
            }
        }
        if let Some(i) = self
            .evict
            .parked
            .iter()
            .position(|p| !self.parked_blocked(p))
        {
            return Some(Urgent::Parked(i));
        }
        if let Some(seg) = self.open_hot_victim() {
            if !self.walk_blocked(seg, SEG_HDR, 0, &BTreeSet::new()) {
                return Some(Urgent::OpenHot(seg));
            }
        }
        self.next_unblocked_queued()
            .map(|(area, seg)| Urgent::Queued(area, seg))
    }

    /// True when any candidate segment (cursor, parked, new area, or hot area)
    /// can be freed whole right now. Used only on the RAM-refusal path to check
    /// that `urgent_victim` did not falsely return `None`; does not call
    /// `urgent_victim` or `next_area`.
    pub(crate) fn has_evictable_segment(&self) -> bool {
        if let Some(cur) = self.evict.cursor.as_ref() {
            if !self.walk_blocked(cur.seg, cur.next, cur.visited, &cur.left) {
                return true;
            }
        }
        if self.evict.parked.iter().any(|p| !self.parked_blocked(p)) {
            return true;
        }
        self.new_area
            .iter()
            .chain(self.hot_area.iter())
            .any(|seg| !self.walk_blocked(seg, SEG_HDR, 0, &BTreeSet::new()))
    }

    /// Emergency eviction of `victim`, which `urgent_victim` returned with
    /// nothing changed since but slots of other addresses: frees that segment
    /// whole within `handle`. A segment the tick left half walked is finished
    /// first; a queued one leaves its queue and is walked to its end, while a
    /// half-walked segment keeps its place as the cursor. Records admitted to a
    /// cache stream may fill its buffer, whose `Write` goes to `out`.
    #[cfg(test)]
    pub(crate) fn evict_urgent(&mut self, victim: Urgent, now: Time, out: &mut Vec<Action>) {
        let compact = match victim {
            Urgent::Cursor => self.evict.cursor.as_ref().is_some_and(|c| c.compact),
            Urgent::Parked(i) => self.evict.parked.get(i).is_some_and(|p| p.compact),
            Urgent::Queued(..) | Urgent::OpenHot(_) => false,
        };
        self.run_urgent(victim, compact, now, out);
    }

    fn run_urgent(&mut self, victim: Urgent, compact: bool, now: Time, out: &mut Vec<Action>) {
        match victim {
            Urgent::Cursor => {
                if let Some(cur) = self.evict.cursor.as_mut() {
                    cur.compact = compact;
                }
                if self.walk_cursor(None, now, out) == 0 {
                    // Parked because of records left behind, whose locks are
                    // free by now: `urgent_victim` checked them.
                    if let Some(last) = self.evict.parked.len().checked_sub(1) {
                        self.recheck_one(last, None, now, out);
                    }
                }
            }
            Urgent::Parked(i) => {
                self.evict.parked[i].compact = compact;
                self.recheck_one(i, None, now, out);
            }
            Urgent::Queued(area, seg) => {
                self.unqueue(area, seg);
                self.walk_urgent_segment(seg, compact, now, out);
            }
            Urgent::OpenHot(seg) => {
                self.close_open_hot(seg);
                self.walk_urgent_segment(seg, compact, now, out);
            }
        }
    }

    fn walk_urgent_segment(&mut self, seg: SegId, compact: bool, now: Time, out: &mut Vec<Action>) {
        let mut cur = Cursor::new(seg);
        cur.compact = compact;
        let saved = self.evict.cursor.replace(cur);
        self.evict.compacted += u64::from(compact);
        self.walk_cursor(None, now, out);
        self.evict.cursor = saved;
    }

    fn close_open_hot(&mut self, seg: SegId) {
        debug_assert_eq!(self.open_hot, Some(seg));
        self.open_hot = None;
        self.evict.compact_hot = false;
        self.segs.seal(seg);
    }

    /// The queue of `area`, read only.
    fn area(&self, area: Area) -> &Fifo {
        match area {
            Area::New => &self.new_area,
            Area::Hot => &self.hot_area,
        }
    }

    /// The queue of `area`.
    fn area_mut(&mut self, area: Area) -> &mut Fifo {
        match area {
            Area::New => &mut self.new_area,
            Area::Hot => &mut self.hot_area,
        }
    }

    /// The area eviction takes its next segment from.
    fn next_area(&self) -> Option<Area> {
        let quota = new_area_quota(self.cfg.ram_segs);
        pick_area(self.new_area.len(), self.hot_area.len(), quota)
    }

    pub(crate) fn queue_ram(&mut self, area: Area, seg: SegId) {
        let meta = self.segs.meta(seg).expect("queued RAM segment");
        let rank: RamRank = (meta.live_bytes, meta.seg_seq, seg);
        self.area_mut(area).push_ranked(rank);
    }

    pub(crate) fn credit_ram_record(&mut self, addr: Addr, class: Class) {
        if addr.seg().is_ram_only() {
            self.segs.raise_live_bytes(addr);
            self.cache_ram_slots += u64::from(class == Class::Cache);
        }
    }

    pub(crate) fn credit_ram_record_len(&mut self, addr: Addr, len: u32, class: Class) {
        if addr.seg().is_ram_only() {
            self.segs.raise_live_bytes_len(addr.seg(), len);
            self.cache_ram_slots += u64::from(class == Class::Cache);
        }
    }

    pub(crate) fn debit_ram_record(&mut self, addr: Addr, class: Class) {
        if !addr.seg().is_ram_only() {
            return;
        }
        if class == Class::Cache {
            self.cache_ram_slots = self.cache_ram_slots.saturating_sub(1);
        }
        self.segs.lower_live_bytes(addr);
        let seg = addr.seg();
        let Some(meta) = self.segs.meta(seg) else {
            return;
        };
        let area = if meta.stream == Stream::RamHot {
            Area::Hot
        } else {
            Area::New
        };
        let live_bytes = meta.live_bytes;
        self.area_mut(area).update_rank(seg, live_bytes);
    }

    pub(crate) fn debit_ram_record_len(&mut self, addr: Addr, len: u32, class: Class) {
        if !addr.seg().is_ram_only() {
            return;
        }
        if class == Class::Cache {
            self.cache_ram_slots = self.cache_ram_slots.saturating_sub(1);
        }
        let seg = addr.seg();
        let Some((stream, live_bytes)) = self.segs.lower_live_bytes_len(seg, len) else {
            return;
        };
        let area = if stream == Stream::RamHot {
            Area::Hot
        } else {
            Area::New
        };
        self.area_mut(area).update_rank(seg, live_bytes);
    }

    /// Takes `seg` out of the queue of `area`, whose order is kept.
    fn unqueue(&mut self, area: Area, seg: SegId) {
        self.area_mut(area).remove(seg);
    }

    /// Takes a D0 segment the cleaner has emptied out of the new area, the
    /// eviction cursor and the parked ones. No slot points into it, so eviction
    /// has nothing left to do there.
    pub(crate) fn forget_evictable(&mut self, seg: SegId) {
        self.unqueue(Area::New, seg);
        self.evict.cursor.take_if(|c| c.seg == seg);
        self.evict.parked.retain(|p| p.seg != seg);
    }

    /// Queues in the new area, with their image frozen, the D0 segments that
    /// are sealed and whose bytes are all durable (section 10.3). Segments
    /// become durable in chain order, the order of `d0_closing`.
    pub(crate) fn queue_durable_d0(&mut self) {
        while let Some(&seg) = self.d0_closing.front() {
            let Some(meta) = self.segs.meta_mut(seg) else {
                return;
            };
            if meta.state != SegState::Sealed || meta.durable < meta.fill {
                return;
            }
            meta.image = meta.image.take().map(|image| match image {
                SegImage::Mutable(buf) => SegImage::Frozen(Rc::new(buf)),
                frozen => frozen,
            });
            self.d0_closing.pop_front();
            self.new_area.push_back(seg);
        }
    }

    /// Takes the next segment to evict off its queue and makes it the cursor:
    /// the head of a queue by `pick_area`, or, when the live data fits, the
    /// RAM segment with the fewest live bytes, falling back to an open hot
    /// compaction victim or FIFO (such as D0 images) when none is queued
    /// (D-43, D-44). False when there is none.
    fn start_next_segment(&mut self) -> bool {
        let fit = self.live_data_fits();
        let ranked = fit.then(|| self.ranked_ram::<1>().next()).flatten();
        let (seg, compact) = if let Some((area, seg)) = ranked {
            self.unqueue(area, seg);
            (seg, true)
        } else if let Some(seg) = self.open_hot_victim() {
            self.close_open_hot(seg);
            (seg, false)
        } else {
            let Some(area) = self.next_area() else {
                return false;
            };
            let Some(seg) = self.area_mut(area).pop_front() else {
                return false;
            };
            (seg, fit && seg.is_ram_only())
        };
        let mut cursor = Cursor::new(seg);
        cursor.compact = compact;
        self.evict.cursor = Some(cursor);
        self.evict.compacted += u64::from(compact);
        true
    }

    /// Walks the cursor segment, visiting at most `budget` records (no budget:
    /// to the end). At the end the segment is freed, or parked when some
    /// records were left. Returns the segments freed (0 or 1).
    fn walk_cursor(
        &mut self,
        mut budget: Option<&mut u32>,
        now: Time,
        out: &mut Vec<Action>,
    ) -> u32 {
        loop {
            let Some(cur) = self.evict.cursor.as_ref() else {
                return 0;
            };
            let (seg, next_off, compact) = (cur.seg, cur.next, cur.compact);
            match self.next_walk_step(seg, next_off) {
                WalkStep::Dead { next } => {
                    if !spend(&mut budget) {
                        return 0;
                    }
                    self.evict.walked += 1;
                    if let Some(cur) = self.evict.cursor.as_mut() {
                        cur.next = next;
                        cur.visited = cur.visited.saturating_add(1);
                    }
                }
                WalkStep::Held { addr, next } => {
                    if !spend(&mut budget) {
                        return 0;
                    }
                    self.evict.walked += 1;
                    if let Some(cur) = self.evict.cursor.as_mut() {
                        cur.next = next;
                        cur.visited = cur.visited.saturating_add(1);
                        cur.left.insert(addr.offset());
                    }
                }
                WalkStep::Live {
                    addr,
                    next,
                    h,
                    probe,
                    freq,
                    expire_at,
                    home,
                    total_len,
                } => {
                    if !spend(&mut budget) {
                        return 0;
                    }
                    self.evict_live_record(
                        addr, h, probe, freq, expire_at, home, total_len, compact, now, out,
                    );
                    self.evict.walked += 1;
                    if let Some(cur) = self.evict.cursor.as_mut() {
                        cur.next = next;
                        cur.visited = cur.visited.saturating_add(1);
                    }
                }
                WalkStep::Skip { next } => {
                    if !spend(&mut budget) {
                        return 0;
                    }
                    if let Some(cur) = self.evict.cursor.as_mut() {
                        cur.next = next;
                    }
                }
                WalkStep::End => return self.finish_cursor(false),
                WalkStep::Invalid => return self.finish_cursor(true),
            }
        }
    }

    /// Next step of a RAM walk (liveness checked through the index before
    /// verifying CRC) or a tolerant D0 walk, bounded by fill.
    fn next_walk_step(&self, seg: SegId, from: u32) -> WalkStep {
        let Some(meta) = self.segs.meta(seg) else {
            return WalkStep::Invalid;
        };
        let Some(image) = &meta.image else {
            return WalkStep::Invalid;
        };
        let crc = self.segs.record_crc();
        let bytes = image_bytes(image);
        if meta.stream == Stream::D0 {
            if from >= meta.fill {
                return WalkStep::End;
            }
            let rec = bytes
                .get(from as usize..meta.fill as usize)
                .and_then(|rest| decode(rest, meta.fill - from, crc).ok());
            let Some(rec) = rec else {
                return WalkStep::Skip {
                    next: from.saturating_add(BLOCK - from % BLOCK),
                };
            };
            let Some(addr) = Addr::new(seg, from) else {
                return WalkStep::Invalid;
            };
            let next = from.saturating_add(rec.total_len);
            if rec.tombstone {
                return WalkStep::Dead { next };
            }
            let h = key_hash_of(self.cfg.hash_seed, rec.class, rec.key);
            let probe = probe_of(h, rec.class);
            let Some(slot) = self.index.find_slot(probe, addr) else {
                return WalkStep::Dead { next };
            };
            if self.is_key_locked(h, rec.class) {
                return WalkStep::Held { addr, next };
            }
            return WalkStep::Live {
                addr,
                next,
                h,
                probe,
                freq: slot.freq(),
                expire_at: rec.expire_at,
                home: rec.home,
                total_len: rec.total_len,
            };
        }

        let end = u32::try_from(bytes.len()).unwrap_or(u32::MAX).min(SEG_SIZE);
        let Some(at) = next_record_offset(bytes, end, from) else {
            return WalkStep::End;
        };
        let rest = &bytes[at as usize..end as usize];
        let Ok(rec) = decode_unchecked_crc(rest, end - at) else {
            return WalkStep::Invalid;
        };
        let Some(addr) = Addr::new(seg, at) else {
            return WalkStep::Invalid;
        };
        let next = at.saturating_add(rec.total_len);
        if rec.tombstone {
            return WalkStep::Dead { next };
        }
        let h = key_hash_of(self.cfg.hash_seed, rec.class, rec.key);
        let probe = probe_of(h, rec.class);
        let Some(slot) = self.index.find_slot(probe, addr) else {
            return WalkStep::Dead { next };
        };
        // Live record: verify CRC once before trusting, copying, spilling, or
        // unlinking it.
        if !verify_record_crc(rest, rec.total_len, crc) {
            return WalkStep::Invalid;
        }
        if self.is_key_locked(h, rec.class) {
            return WalkStep::Held { addr, next };
        }
        WalkStep::Live {
            addr,
            next,
            h,
            probe,
            freq: slot.freq(),
            expire_at: rec.expire_at,
            home: rec.home,
            total_len: rec.total_len,
        }
    }

    /// Ends the walk of the cursor segment. A walk that stopped on an invalid
    /// record, visited fewer records than `rec_total`, or left unwalked live
    /// slots in a RAM segment did not see every record: every slot still
    /// pointing into the segment is removed (section 7.4), except slots whose
    /// lock is held, which are left.
    fn finish_cursor(&mut self, invalid: bool) -> u32 {
        let Some(mut cur) = self.evict.cursor.take() else {
            return 0;
        };
        let (rec_total, rec_live) = self
            .segs
            .meta(cur.seg)
            .map_or((0, 0), |m| (m.rec_total, m.rec_live));
        let swept = !self.is_d0(cur.seg)
            && (invalid || cur.visited != rec_total || rec_live > cur.left.len() as u32);
        if swept {
            cur.left = self.sweep_segment(cur.seg);
        }
        self.settle(cur.seg, cur.left, swept, cur.compact)
    }

    /// Frees `seg` when nothing is left in it, otherwise parks it.
    fn settle(&mut self, seg: SegId, left: BTreeSet<u32>, swept: bool, compact: bool) -> u32 {
        if left.is_empty() {
            self.release_image(seg);
            1
        } else {
            self.evict.parked.push(Parked {
                seg,
                left,
                swept,
                compact,
            });
            0
        }
    }

    /// Examines again the records left in parked segments, oldest segment
    /// first, at most `budget` records. Frees the segments with nothing left.
    /// Returns the segments freed.
    fn recheck_parked(
        &mut self,
        mut budget: Option<&mut u32>,
        now: Time,
        out: &mut Vec<Action>,
    ) -> u32 {
        let mut freed = 0;
        let mut i = 0;
        while i < self.evict.parked.len() {
            let (was_freed, out_of_budget) = self.recheck_one(i, budget.as_deref_mut(), now, out);
            if was_freed {
                freed += 1;
            } else {
                i += 1;
            }
            if out_of_budget {
                break;
            }
        }
        freed
    }

    /// Examines again the records left in parked segment `i`, at most
    /// `budget` of them, and frees it when nothing is left. Returns whether it
    /// was freed and whether the budget ran out.
    fn recheck_one(
        &mut self,
        i: usize,
        mut budget: Option<&mut u32>,
        now: Time,
        out: &mut Vec<Action>,
    ) -> (bool, bool) {
        let Some(parked) = self.evict.parked.get(i) else {
            return (false, false);
        };
        let (seg, swept, compact) = (parked.seg, parked.swept, parked.compact);
        // One extra offset lets `spend` detect exhaustion exactly as before.
        let limit = budget
            .as_deref()
            .map_or(usize::MAX, |&left| (left as usize).saturating_add(1));
        let offsets: Vec<u32> = parked.left.iter().take(limit).copied().collect();
        let mut out_of_budget = false;
        let mut handled = Vec::new();
        for offset in offsets {
            if !spend(&mut budget) {
                out_of_budget = true;
                break;
            }
            let done = match Addr::new(seg, offset) {
                Some(addr) if swept => self.clear_addr(addr),
                Some(addr) => self.evict_record(addr, compact, now, out),
                None => true,
            };
            if done {
                handled.push(offset);
            }
        }
        let Some(parked) = self.evict.parked.get_mut(i) else {
            return (false, out_of_budget);
        };
        for offset in handled {
            parked.left.remove(&offset);
        }
        if !parked.left.is_empty() {
            return (false, out_of_budget);
        }
        self.evict.parked.remove(i);
        self.release_image(seg);
        (true, out_of_budget)
    }

    fn is_d0(&self, seg: SegId) -> bool {
        self.segs
            .meta(seg)
            .is_some_and(|meta| meta.stream == Stream::D0)
    }

    /// Eviction owns the image of a sealed segment. D0 also has an SSD copy.
    fn release_image(&mut self, seg: SegId) {
        if seg.is_ram_only() {
            self.segs.free_ram(seg);
        } else {
            let dropped = self.segs.drop_image(seg);
            debug_assert!(
                dropped,
                "an eviction victim must have a fully durable image"
            );
        }
    }

    /// What eviction finds at `addr`. Read-only. Checks index liveness before
    /// verifying CRC on RAM-only segments.
    fn inspect(&self, addr: Addr) -> Inspect {
        let rec = if addr.seg().is_ram_only() {
            match self.segs.read_unchecked_crc(addr) {
                Some(Ok(rec)) => rec,
                _ => return Inspect::Unreadable,
            }
        } else {
            match self.segs.read(addr) {
                Some(Ok(rec)) => rec,
                _ => return Inspect::Unreadable,
            }
        };
        if rec.tombstone {
            return Inspect::Dead;
        }
        let h = key_hash_of(self.cfg.hash_seed, rec.class, rec.key);
        let probe = probe_of(h, rec.class);
        // Live: some slot points at exactly this address.
        let Some(slot) = self.index.find_slot(probe, addr) else {
            return Inspect::Dead;
        };
        if addr.seg().is_ram_only() && !self.segs.verify_crc(addr, rec.total_len) {
            return Inspect::Unreadable;
        }
        if self.is_key_locked(h, rec.class) {
            return Inspect::Held;
        }
        Inspect::Live {
            h,
            probe,
            freq: slot.freq(),
            expire_at: rec.expire_at,
            home: rec.home,
            total_len: rec.total_len,
        }
    }

    #[inline]
    fn is_key_locked(&self, h: KeyHash, class: Class) -> bool {
        !self.locks.queues.is_empty()
            && self
                .locks
                .is_held(lock_key(h.bucket(self.cfg.nbuckets), h.tag(), class))
    }

    /// True when eviction would have to leave the record at `addr` (a live
    /// record, or for an unreadable one a slot, whose lock is held). Read-only.
    fn record_blocked(&self, addr: Addr) -> bool {
        match self.inspect(addr) {
            Inspect::Held => true,
            Inspect::Unreadable => !self.is_d0(addr.seg()) && self.held_slot_where(|a| a == addr),
            Inspect::Dead | Inspect::Live { .. } => false,
        }
    }

    /// True when walking `seg` on from `from`, with `visited` records seen and
    /// `left` records left so far, would leave something, so the segment would
    /// not be freed. Read-only: emergency eviction checks with it before
    /// touching a segment.
    fn walk_blocked(&self, seg: SegId, from: u32, visited: u32, left: &BTreeSet<u32>) -> bool {
        if self.locks.queues.is_empty() {
            return false;
        }
        if left
            .iter()
            .any(|&o| Addr::new(seg, o).is_some_and(|a| self.record_blocked(a)))
        {
            return true;
        }
        let rec_total = self.segs.meta(seg).map_or(0, |m| m.rec_total);
        let (mut offset, mut seen) = (from, visited);
        loop {
            match self.next_walk_step(seg, offset) {
                WalkStep::Held { .. } => return true,
                WalkStep::Dead { next } | WalkStep::Live { next, .. } => {
                    offset = next;
                    seen = seen.saturating_add(1);
                }
                WalkStep::Skip { next } => offset = next,
                WalkStep::End if self.is_d0(seg) || seen == rec_total => return false,
                // The walk would sweep the segment (`finish_cursor`).
                WalkStep::End | WalkStep::Invalid => {
                    return self.held_slot_where(|a| a.seg() == seg)
                }
            }
        }
    }

    /// True when re-examining parked segment `p` would still leave something.
    /// Read-only.
    fn parked_blocked(&self, p: &Parked) -> bool {
        if self.locks.queues.is_empty() {
            return false;
        }
        p.left.iter().any(|&o| match Addr::new(p.seg, o) {
            Some(addr) if p.swept => self.held_slot_where(|a| a == addr),
            Some(addr) => self.record_blocked(addr),
            None => false,
        })
    }

    /// Apply sections 8.3 and 8.4, or with `compact` copy live unexpired cache
    /// records (D-43, D-44). Without destination space for a compaction copy,
    /// fall back to the normal policy (spill to SSD or drop) so walks always
    /// make progress. False only when a key lock pins a live slot.
    fn evict_record(
        &mut self,
        addr: Addr,
        compact: bool,
        now: Time,
        out: &mut Vec<Action>,
    ) -> bool {
        let from_d0 = self.is_d0(addr.seg());
        let (h, probe, freq, expire_at, home, total_len) = match self.inspect(addr) {
            Inspect::Live {
                h,
                probe,
                freq,
                expire_at,
                home,
                total_len,
            } => (h, probe, freq, expire_at, home, total_len),
            Inspect::Held => return false,
            Inspect::Unreadable if !from_d0 => return self.clear_addr(addr),
            Inspect::Unreadable | Inspect::Dead => return true,
        };
        self.evict_live_record(
            addr, h, probe, freq, expire_at, home, total_len, compact, now, out,
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn evict_live_record(
        &mut self,
        addr: Addr,
        h: KeyHash,
        probe: Probe,
        freq: u8,
        expire_at: u32,
        home: Option<Addr>,
        total_len: u32,
        compact: bool,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let from_d0 = self.is_d0(addr.seg());
        if from_d0 {
            if freq >= HOT_ENTRY_FREQ
                && self.copy_from_image(probe, addr, HOT_ENTRY_NEW_FREQ, now, false)
            {
                self.stats.ram_to_hot += 1;
            }
            return;
        }
        if is_expired(expire_at, now.wall_s) {
            self.unlink_record_len(probe, addr, total_len, home);
            self.stats.ram_drop_expired += 1;
            return;
        }

        let from_hot = self
            .segs
            .meta(addr.seg())
            .is_some_and(|meta| meta.stream == Stream::RamHot);
        // A fit-mode cache copy keeps its counter. Without destination space
        // (for example after re-entering `live_data_fits` with `ram_free == 0`),
        // fall back to sections 8.3 and 8.4 (spill to SSD or drop).
        let cache_compact = compact && probe.class == Class::Cache;
        if cache_compact
            && self.copy_ram_raw_to_hot(probe, addr, total_len, expire_at, freq, now, true)
        {
            self.evict.compact_hot = true;
            self.stats.ram_to_hot += u64::from(!from_hot);
            return;
        }
        if from_hot {
            if !cache_compact
                && wants_hot_copy(true, freq)
                && self.copy_ram_raw_to_hot(
                    probe,
                    addr,
                    total_len,
                    expire_at,
                    freq - HOT_KEEP_FREQ,
                    now,
                    false,
                )
            {
                return;
            }
            if let Some(home) = home {
                // A hot copy is durable: never in a RAM-only shard.
                let original_len = total_len - std::mem::size_of::<u64>() as u32;
                self.index.replace_with_freq(
                    probe,
                    addr,
                    home,
                    span_of(home.offset(), original_len),
                    0,
                );
                self.debit_ram_record_len(addr, total_len, Class::Durable);
                self.lower_live(addr.seg());
                return;
            }
            if !self.cfg.ram_only && self.admit_from_image(h, probe, addr, now, out) {
                return;
            }
        } else {
            if !cache_compact
                && wants_hot_copy(false, freq)
                && self.copy_ram_raw_to_hot(
                    probe,
                    addr,
                    total_len,
                    expire_at,
                    HOT_ENTRY_NEW_FREQ,
                    now,
                    false,
                )
            {
                self.stats.ram_to_hot += 1;
                return;
            }
            if freq >= 1 && !self.cfg.ram_only && self.admit_from_image(h, probe, addr, now, out) {
                return;
            }
        }

        self.unlink_record_len(probe, addr, total_len, home);
        self.ghost.insert(h);
        self.stats.ram_drop_cold += 1;
    }

    /// `false`, and nothing changed, when the image cannot be read; the caller
    /// then drops the record, so that no slot outlives its segment.
    /// The caller has already verified the source record's CRC.
    fn admit_from_image(
        &mut self,
        h: KeyHash,
        probe: Probe,
        addr: Addr,
        now: Time,
        out: &mut Vec<Action>,
    ) -> bool {
        let Some(Ok(rec)) = self.segs.read_unchecked_crc(addr) else {
            return false;
        };
        let owned = OwnedRec::copy(&rec, None, std::mem::take(&mut self.copy_buf));
        self.admit_cache(h, probe, addr, &owned, now, out);
        self.copy_buf = owned.data;
        true
    }

    /// Copy an already-CRC-verified RAM record directly into `RAM_HOT` without
    /// staging through `copy_buf` or recomputing its CRC32C.
    #[allow(clippy::too_many_arguments)]
    fn copy_ram_raw_to_hot(
        &mut self,
        probe: Probe,
        addr: Addr,
        total_len: u32,
        expire_at: u32,
        freq: u8,
        now: Time,
        compact: bool,
    ) -> bool {
        let Some(new) = self.append_hot_raw(addr, total_len, expire_at, now, compact) else {
            return false;
        };
        self.index
            .replace_with_freq(probe, addr, new, span_of(new.offset(), total_len), freq);
        self.debit_ram_record_len(addr, total_len, probe.class);
        self.credit_ram_record_len(new, total_len, probe.class);
        self.lower_live(addr.seg());
        self.raise_live(new.seg());
        true
    }

    fn append_hot_raw(
        &mut self,
        src: Addr,
        total_len: u32,
        expire_at: u32,
        now: Time,
        compact: bool,
    ) -> Option<Addr> {
        if let Some(seg) = self.open_hot {
            if let Some(addr) = self
                .segs
                .append_raw_from_ram(seg, src, total_len, expire_at)
            {
                return Some(addr);
            }
        }
        if !compact && (self.evict.urgent_evicting || self.ram_available() == 0) {
            return None;
        }
        let seg = self.segs.alloc_ram(Stream::RamHot, now)?;
        self.evict.compact_hot = false;
        if let Some(old) = self.open_hot.replace(seg) {
            self.segs.seal(old);
            self.queue_ram(Area::Hot, old);
        }
        self.segs
            .append_raw_from_ram(seg, src, total_len, expire_at)
    }

    fn copy_from_image(
        &mut self,
        probe: Probe,
        addr: Addr,
        freq: u8,
        now: Time,
        compact: bool,
    ) -> bool {
        let Some(Ok(rec)) = self.segs.read(addr) else {
            return false;
        };
        let home = if addr.seg().is_ram_only() {
            rec.home
        } else {
            Some(addr)
        };
        let owned = OwnedRec::copy(&rec, home, std::mem::take(&mut self.copy_buf));
        let copied = self.move_to_hot(probe, addr, &owned, freq, now, compact);
        self.copy_buf = owned.data;
        copied
    }

    /// Copies a live record to RAM_HOT and points its slot at the copy.
    /// A durable original (`rec.home`) remains live at its SSD address; a cache
    /// record promoted from a C segment leaves garbage behind.
    pub(crate) fn copy_to_hot(
        &mut self,
        probe: Probe,
        addr: Addr,
        rec: &OwnedRec,
        freq: u8,
        now: Time,
    ) -> bool {
        self.move_to_hot(probe, addr, rec, freq, now, false)
    }

    fn move_to_hot(
        &mut self,
        probe: Probe,
        addr: Addr,
        rec: &OwnedRec,
        freq: u8,
        now: Time,
        compact: bool,
    ) -> bool {
        let (key, value) = rec.data.split_at(rec.key_len);
        let spec = RecordSpec {
            lsn: rec.lsn,
            epoch: rec.epoch,
            expire_at: rec.expire_at,
            class: rec.class,
            tombstone: false,
            home: rec.home,
            key,
            value,
        };
        let Some(new) = self.append_hot(&spec, now, compact) else {
            return false;
        };
        let total_len = encoded_len(key.len(), value.len(), rec.home.is_some());
        self.index
            .replace(probe, addr, new, span_of(new.offset(), total_len));
        self.index.set_freq(probe, new, freq);
        self.debit_ram_record(addr, rec.class);
        self.credit_ram_record(new, rec.class);
        // Without a `home` the copy is the record from now on, and the one at
        // `addr` is garbage, in a C segment too.
        if addr.seg().is_ram_only() || rec.home.is_none() {
            self.lower_live(addr.seg());
        }
        self.raise_live(new.seg());
        true
    }

    /// Appends in the open hot segment or opens a replacement. With no room
    /// for the replacement, the existing segment and slot stay as they are.
    fn append_hot(&mut self, spec: &RecordSpec, now: Time, compact: bool) -> Option<Addr> {
        if let Some(seg) = self.open_hot {
            if let Some(addr) = self.segs.append(seg, spec) {
                return Some(addr);
            }
        }
        if !compact && (self.evict.urgent_evicting || self.ram_available() == 0) {
            return None;
        }
        let seg = self.segs.alloc_ram(Stream::RamHot, now)?;
        self.evict.compact_hot = false;
        if let Some(old) = self.open_hot.replace(seg) {
            self.segs.seal(old);
            self.queue_ram(Area::Hot, old);
        }
        self.segs.append(seg, spec)
    }

    /// Removes every slot of `seg` whose lock is not held. Returns the offsets
    /// the remaining slots (lock held) point at.
    pub(crate) fn sweep_segment(&mut self, seg: SegId) -> BTreeSet<u32> {
        self.unlink_where(|a| a.seg() == seg)
    }

    /// Removes every slot pointing at `addr` whose lock is not held. True
    /// when none is left.
    fn clear_addr(&mut self, addr: Addr) -> bool {
        self.unlink_where(|a| a == addr).is_empty()
    }

    /// True when some slot whose address satisfies `hit` has its lock held.
    /// Scans the whole index. Read-only.
    fn held_slot_where(&self, hit: impl Fn(Addr) -> bool) -> bool {
        let mut held = false;
        self.index.for_each_slot(|b, s| {
            held |= hit(s.addr()) && self.locks.is_held(lock_key(b, s.tag(), s.class()));
        });
        held
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use super::*;
    use crate::api::{Action, Op, Response};
    use crate::consts::{FREQ_MAX, RAM_SEGS_MIN, RAM_SEG_BASE, TICK_BUDGET, TICK_WAKE_NS, VAL_MAX};
    use crate::segtab::{Fifo, SegState};
    use crate::shard::testkit::*;
    use crate::types::{KeyHash, Slot};

    /// Values of this size fill a segment with 127 records.
    const BIG: usize = VAL_MAX;
    /// Records of `BIG` values in one segment.
    const BIG_PER_SEG: u32 = 127;
    /// Ten times the RAM of a `RAM_SEGS_MIN` shard in `BIG` PUTs: a bound for
    /// loops that wait for eviction.
    const OVERFLOW_PUTS: u32 = 10 * BIG_PER_SEG * RAM_SEGS_MIN;
    /// Values of this size fill a segment with about 1000 records, well
    /// over `TICK_BUDGET`.
    const SMALL: usize = 1000;

    fn hash(key: &[u8]) -> KeyHash {
        key_hash_of(SEED, Class::Cache, key)
    }

    fn key(i: u32) -> Vec<u8> {
        format!("key-{i}").into_bytes()
    }

    /// A value of `len` bytes that tells which key it belongs to.
    fn value_of(i: u32, len: usize) -> Vec<u8> {
        let tag = i.to_le_bytes();
        (0..len).map(|j| tag[j % tag.len()] ^ (j as u8)).collect()
    }

    /// The slot whose record holds `key`; panics if there are several (INV-8).
    fn slot_of(rig: &Rig, key: &[u8]) -> Option<Slot> {
        let probe = probe_of(hash(key), Class::Cache);
        let found: Vec<Slot> = rig
            .shard
            .index
            .candidates(probe)
            .iter()
            .filter(|s| matches!(rig.shard.segs.read(s.addr()), Some(Ok(r)) if r.key == key))
            .collect();
        assert!(found.len() <= 1, "INV-8: {} slots for {key:?}", found.len());
        found.first().copied()
    }

    fn seg_of(rig: &Rig, key: &[u8]) -> SegId {
        slot_of(rig, key).expect("key in the index").addr().seg()
    }

    fn queue(f: &Fifo) -> Vec<SegId> {
        let mut f = f.clone();
        std::iter::from_fn(move || f.pop_front()).collect()
    }

    /// RAM segment ids in use, smallest first.
    fn segs_in_use(shard: &Shard) -> Vec<SegId> {
        (0..shard.cfg.ram_segs)
            .map(|i| SegId(RAM_SEG_BASE + i))
            .filter(|&s| shard.segs.meta(s).is_some())
            .collect()
    }

    /// `seg_seq` of `seg`, which names one allocation of the id.
    fn seq(rig: &Rig, seg: SegId) -> Option<u64> {
        rig.shard.segs.meta(seg).map(|m| m.seg_seq)
    }

    fn stream(rig: &Rig, seg: SegId) -> Stream {
        rig.shard.segs.meta(seg).expect("segment in use").stream
    }

    /// Structural checks after any step: INV-15; every segment in use is in
    /// exactly one place (open, queued, walked or parked); every slot points
    /// at a valid record of its own hash (INV-7); `rec_live` is exact.
    fn assert_sound(shard: &Shard) {
        assert!(shard.segs.ram_used() <= shard.cfg.ram_segs, "INV-15");
        let mut places: Vec<SegId> = Vec::new();
        places.extend(shard.open_new);
        places.extend(shard.open_hot);
        places.extend(queue(&shard.new_area));
        places.extend(queue(&shard.hot_area));
        places.extend(shard.evict.cursor.as_ref().map(|c| c.seg));
        places.extend(shard.evict.parked.iter().map(|p| p.seg));
        let n = places.len();
        places.sort();
        places.dedup();
        assert_eq!(places.len(), n, "a segment is in two places");
        assert_eq!(
            places,
            segs_in_use(shard),
            "segments in use and places differ"
        );
        assert_eq!(n, shard.segs.ram_used() as usize);

        let mut live: BTreeMap<SegId, u32> = BTreeMap::new();
        shard.index.for_each_slot(|bucket, s| {
            let rec = shard
                .segs
                .read(s.addr())
                .expect("INV-7: slot into a segment with an image")
                .expect("INV-7: slot at a valid record");
            let h = key_hash_of(SEED, rec.class, rec.key);
            assert_eq!(
                (h.bucket(shard.cfg.nbuckets), h.tag(), rec.class),
                (bucket, s.tag(), s.class()),
                "INV-7"
            );
            *live.entry(s.addr().seg()).or_default() += 1;
        });
        for seg in segs_in_use(shard) {
            let meta = shard.segs.meta(seg).expect("in use");
            assert_eq!(
                meta.rec_live,
                live.get(&seg).copied().unwrap_or(0),
                "rec_live of {seg:?}"
            );
            let open = Some(seg) == shard.open_new || Some(seg) == shard.open_hot;
            let expected = if open {
                SegState::Open
            } else {
                SegState::Sealed
            };
            assert_eq!(meta.state, expected, "{seg:?}");
        }
    }

    /// Everything eviction or a PUT can change.
    fn state(shard: &Shard) -> impl PartialEq {
        let mut slots: Vec<(u32, Slot)> = Vec::new();
        shard.index.for_each_slot(|b, s| slots.push((b, s)));
        let metas: Vec<_> = (0..shard.cfg.ram_segs)
            .map(|i| shard.segs.meta(SegId(RAM_SEG_BASE + i)).cloned())
            .collect();
        (
            (slots, shard.stats.clone(), metas),
            (shard.open_new, shard.new_area.clone()),
            (shard.open_hot, shard.hot_area.clone()),
            (
                shard.evict.clone(),
                shard.ghost.clone(),
                shard.locks.clone(),
            ),
        )
    }

    /// PUTs `key(i)` for `i` from `*next` with `len`-byte values, without
    /// ticks, until `ram_free` is `free`.
    fn fill_until_free(rig: &mut Rig, next: &mut u32, len: usize, free: u32) {
        while rig.shard.segs.ram_free() > free {
            let i = *next;
            *next += 1;
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, len), 0), Response::Ok);
        }
    }

    /// Seals the segment holding `key` if it is open and makes it the cursor,
    /// out of its queue.
    fn aim_at(rig: &mut Rig, key: &[u8]) -> SegId {
        let seg = seg_of(rig, key);
        let s = &mut rig.shard;
        if s.open_new == Some(seg) {
            s.segs.seal(seg);
            s.open_new = None;
        } else if s.open_hot == Some(seg) {
            s.segs.seal(seg);
            s.open_hot = None;
        } else {
            s.unqueue(Area::New, seg);
            s.unqueue(Area::Hot, seg);
        }
        s.evict.cursor = Some(Cursor {
            seg,
            next: SEG_HDR,
            visited: 0,
            left: BTreeSet::new(),
            compact: false,
        });
        seg
    }

    /// Evicts the segment holding `key` whole, as one eviction pass.
    fn evict_segment_of(rig: &mut Rig, key: &[u8]) -> SegId {
        let seg = aim_at(rig, key);
        let now = rig.now;
        assert_eq!(
            rig.shard.walk_cursor(None, now, &mut Vec::new()),
            1,
            "segment freed"
        );
        seg
    }

    fn lock(rig: &mut Rig, key: &[u8]) -> u64 {
        let h = hash(key);
        let lk = lock_key(h.bucket(rig.shard.cfg.nbuckets), h.tag(), Class::Cache);
        rig.shard.locks.queues.insert(lk, VecDeque::new());
        lk
    }

    /// True when `out` is exactly one `WakeAt` at `now.mono_ns + TICK_WAKE_NS`.
    fn is_wake(out: &[Action], rig: &Rig) -> bool {
        matches!(out, [Action::WakeAt { mono_ns }] if *mono_ns == rig.now.mono_ns + TICK_WAKE_NS)
    }

    fn get_no_tick(rig: &mut Rig, key: &[u8]) -> Response {
        rig.req_no_tick(Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        })
    }

    /// `live_bytes` of every segment and of the shard are what the slots point at.
    fn assert_live_bytes(shard: &Shard) {
        let mut bytes: BTreeMap<SegId, u32> = BTreeMap::new();
        shard.index.for_each_slot(|_, s| {
            let rec = shard.segs.read(s.addr()).expect("image").expect("valid");
            *bytes.entry(s.addr().seg()).or_default() += rec.total_len;
        });
        for seg in segs_in_use(shard) {
            let meta = shard.segs.meta(seg).expect("in use");
            assert_eq!(
                meta.live_bytes,
                bytes.get(&seg).copied().unwrap_or(0),
                "live_bytes of {seg:?}"
            );
        }
        let total: u64 = bytes.values().map(|&b| u64::from(b)).sum();
        assert_eq!(shard.segs.ram_live_bytes(), total);
    }

    /// A fixed pseudo-random sequence.
    fn draw(state: &mut u64) -> u32 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (*state >> 33) as u32
    }

    /// Values of this size, as `ram_segs` 16 has room for 10 segments: 2000
    /// keys are a fifth of the room, 7000 are four fifths.
    const CHURN: usize = 1200;

    /// Writes `keys` keys once, then overwrites twenty times as many drawn with
    /// a skew, and returns the last value tag of each key.
    fn churn(rig: &mut Rig, keys: u32, ticks: bool) -> Vec<u32> {
        let mut last: Vec<u32> = (0..keys).collect();
        let mut state = 1;
        let put = |rig: &mut Rig, k: u32, tag: u32| {
            let (key, value) = (key(k), value_of(tag, CHURN));
            let reply = if ticks {
                rig.put(&key, &value, 0)
            } else {
                rig.put_no_tick(&key, &value, 0)
            };
            assert_eq!(reply, Response::Ok);
        };
        for k in 0..keys {
            put(rig, k, k);
        }
        for i in 0..20 * keys {
            // The smaller of two draws: low keys are written far more often.
            let k = (draw(&mut state) % keys).min(draw(&mut state) % keys);
            last[k as usize] = keys + i;
            put(rig, k, keys + i);
        }
        last
    }

    // D-43: while the live data fits, overwrites make garbage and no live
    // record is lost. Dies when the rule never applies (keys are dropped
    // cold), when no free segment is kept for the copies (without ticks the
    // copies find no room), and when a copy does not carry its live bytes.
    #[test]
    fn overwrites_of_data_that_fits_drop_no_live_record() {
        for (keys, ticks) in [(2000, true), (2000, false), (7000, true), (7000, false)] {
            let mut rig = Rig::new(cfg(16));
            let last = churn(&mut rig, keys, ticks);
            assert_sound(&rig.shard);
            assert_live_bytes(&rig.shard);
            assert_eq!(rig.shard.stats.ram_drop_cold, 0, "{keys} {ticks}");
            assert!(rig.shard.evict.compacted > 0);
            for (k, &tag) in last.iter().enumerate() {
                assert_eq!(
                    rig.get(&key(k as u32)),
                    Response::Value(value_of(tag, CHURN)),
                    "key {k} of {keys}, ticks {ticks}"
                );
            }
        }
    }

    // D-43: beyond the room the decisions are those of sections 8.3 and 8.4:
    // a shard of unique keys, some read, ends in the same state with the rule
    // and without it. Dies when the rule ignores the live bytes.
    #[test]
    fn data_larger_than_ram_is_evicted_as_before() {
        let run = |keep_off: bool| {
            let mut rig = Rig::new(cfg(16));
            rig.shard.evict.keep_off = keep_off;
            // Fill well past the room before any eviction: 15 segments.
            let n = 60_000;
            for i in 0..n {
                assert_eq!(rig.put(&key(i), &value_of(i, CHURN), 0), Response::Ok);
                if i % 7 == 0 {
                    rig.get(&key(i / 2));
                }
            }
            rig.shard.evict.keep_off = false;
            rig
        };
        let (with, without) = (run(false), run(true));
        assert!(with.shard.stats.ram_drop_cold > 0);
        assert_eq!(with.shard.evict.compacted, 0);
        assert!(state(&with.shard) == state(&without.shard));
    }

    #[test]
    fn a_cache_that_outgrows_ram_reclaims_the_partial_hot_destination() {
        let run = |keep_off, ticks| {
            let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
            rig.shard.evict.keep_off = keep_off;
            assert_eq!(rig.put_no_tick(b"initial", b"cold", 0), Response::Ok);
            let seg = rig.shard.open_new.take().unwrap();
            rig.shard.segs.seal(seg);
            rig.shard.queue_ram(Area::New, seg);
            assert!(rig.shard.start_next_segment());
            let now = rig.now;
            assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 1);
            assert_eq!(rig.shard.open_hot.is_some(), !keep_off);

            // Unique writes exceed the fit threshold. They reach pressure one
            // segment earlier with the hot copy, both on ticks and in a burst.
            let len = encoded_len(key(0).len(), BIG, false);
            let budget = RAM_SEGS_MIN - if ticks { RAM_FREE_MIN } else { 0 };
            let keys = budget * ((SEG_SIZE - SEG_HDR) / len);
            for i in 0..keys {
                let (k, v) = (key(i), value_of(i, BIG));
                let reply = if ticks {
                    rig.put(&k, &v, 0)
                } else {
                    rig.put_no_tick(&k, &v, 0)
                };
                assert_eq!(reply, Response::Ok);
            }
            assert!(!rig.shard.live_data_fits());
            let hits = (0..keys)
                .filter(|&i| get_no_tick(&mut rig, &key(i)) == Response::Value(value_of(i, BIG)))
                .count();
            (hits, rig.shard.open_hot)
        };
        for ticks in [true, false] {
            let (hits, hot) = run(false, ticks);
            let (old_hits, _) = run(true, ticks);
            assert!(
                hits >= old_hits,
                "after outgrowing RAM (ticks {ticks}): {hits} hits versus {old_hits}"
            );
            assert_eq!(hot, None);
        }
    }

    #[test]
    fn urgent_compaction_bounds_the_search_even_with_locked_candidates() {
        let mut rig = Rig::new(cfg(32));
        // The first 16 segments are the emptiest and every one is locked.
        // Unlocked segments after them would make room if the search ran on.
        let mut keys = Vec::new();
        for i in 0..30 {
            let k = key(i);
            let value = vec![0; if i < 16 { 12 } else { 64 }];
            assert_eq!(rig.put_no_tick(&k, &value, 0), Response::Ok);
            let seg = rig.shard.open_new.take().unwrap();
            rig.shard.segs.seal(seg);
            rig.shard.queue_ram(Area::New, seg);
            keys.push(k);
        }
        for k in &keys[..16] {
            lock(&mut rig, k);
        }
        assert_eq!(rig.shard.segs.ram_free(), 2);
        let mut next = 100;
        fill_until_free(&mut rig, &mut next, BIG, 1);
        let open = rig.shard.open_new.unwrap();
        while rig.shard.segs.meta(open).unwrap().fill + encoded_len(key(next).len(), BIG, false)
            <= SEG_SIZE
        {
            assert_eq!(
                rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
                Response::Ok
            );
            next += 1;
        }

        let before = state(&rig.shard);
        assert_eq!(
            rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
            Response::ErrFull
        );
        assert!(state(&rig.shard) == before);
        for k in &keys[..2] {
            let h = hash(k);
            let lk = lock_key(h.bucket(rig.shard.cfg.nbuckets), h.tag(), Class::Cache);
            rig.shard.locks.queues.remove(&lk);
        }
        assert_eq!(
            rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
            Response::Ok
        );
        assert_eq!(rig.shard.segs.ram_free(), 1);
        assert_sound(&rig.shard);
    }

    // D-43: a compaction takes the segment with the fewest live bytes, not the
    // head of a queue. Dies with the FIFO order, which copies the cold data at
    // the head again and again.
    #[test]
    fn compaction_takes_the_segment_with_the_fewest_live_bytes() {
        let mut rig = Rig::new(cfg(16));
        let mut next = 0;
        while rig.shard.new_area.len() < 4 {
            assert_eq!(
                rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
                Response::Ok
            );
            next += 1;
        }
        let queued = queue(&rig.shard.new_area);
        // Overwrite most of the third segment.
        let per = BIG_PER_SEG;
        for i in 2 * per..3 * per - 10 {
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, BIG), 0), Response::Ok);
        }
        assert!(rig.shard.start_next_segment());
        let cursor = rig.shard.evict.cursor.as_ref().expect("cursor");
        assert_eq!((cursor.seg, cursor.compact), (queued[2], true));
    }

    // D-43: a record whose time has run out is not copied.
    #[test]
    fn compaction_drops_expired_records() {
        let mut rig = Rig::new(cfg(16));
        assert_eq!(rig.put(b"short", b"v", 5), Response::Ok);
        assert_eq!(rig.put(b"long", b"v", 500), Response::Ok);
        rig.now = at(1010);
        let seg = seg_of(&rig, b"short");
        rig.shard.segs.seal(seg);
        rig.shard.open_new = None;
        rig.shard.queue_ram(Area::New, seg);
        assert!(rig.shard.start_next_segment());
        let now = rig.now;
        assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 1);
        assert_eq!(slot_of(&rig, b"short"), None);
        assert_eq!(rig.shard.stats.ram_drop_expired, 1);
        assert_eq!(rig.get(b"long"), Response::Value(b"v".to_vec()));
        assert_eq!(rig.shard.stats.ram_to_hot, 1);
        assert_live_bytes(&rig.shard);
    }

    // D-43: exact 85% boundary of `live_data_fits` on `RAM_SEGS_MIN`, and
    // parked segments reduce the available fitting room.
    #[test]
    fn live_data_fits_boundary_and_min_ram_segs() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let room = u64::from(RAM_SEGS_MIN - RAM_FIT_SPARE_SEGS) * u64::from(SEG_SIZE);
        let limit = room * u64::from(RAM_FIT_PCT) / 100;
        let mut i = 0u32;
        while rig.shard.segs.ram_live_bytes() + u64::from(encoded_len(10, BIG, false)) <= limit {
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, BIG), 0), Response::Ok);
            assert!(rig.shard.live_data_fits());
            i += 1;
        }
        while rig.shard.segs.ram_live_bytes() <= limit {
            assert!(rig.shard.live_data_fits());
            assert_eq!(rig.put_no_tick(&key(i), b"v", 0), Response::Ok);
            i += 1;
        }
        assert!(!rig.shard.live_data_fits());
        assert_live_bytes(&rig.shard);
        assert_eq!(rig.del(&key(i - 1)), Response::Ok);
        assert!(rig.shard.live_data_fits());
        for seg_i in 0..2 {
            rig.shard.evict.parked.push(Parked {
                seg: SegId(RAM_SEG_BASE + 100 + seg_i),
                left: BTreeSet::new(),
                swept: false,
                compact: false,
            });
        }
        assert!(!rig.shard.live_data_fits());
    }

    // D-43: a half-walked compaction keeps its reserved free segment even if
    // new PUTs push live data over the 85% limit before the walk ends.
    #[test]
    fn keeps_live_holds_reserve_until_compact_cursor_finishes() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut next = 0u32;
        while rig.shard.new_area.is_empty() {
            assert_eq!(
                rig.put_no_tick(&key(next), &value_of(next, SMALL), 0),
                Response::Ok
            );
            next += 1;
        }
        assert!(rig.shard.live_data_fits());
        assert!(rig.shard.start_next_segment());
        assert!(rig.shard.evict.cursor.as_ref().is_some_and(|c| c.compact));
        let mut budget = TICK_BUDGET;
        let now = rig.now;
        assert_eq!(
            rig.shard
                .walk_cursor(Some(&mut budget), now, &mut Vec::new()),
            0
        );
        assert!(rig.shard.evict.cursor.as_ref().is_some_and(|c| c.compact));
        fill_until_free(&mut rig, &mut next, BIG, 1);
        assert!(!rig.shard.live_data_fits());
        assert!(rig.shard.keeps_live());
        let open = rig.shard.open_new.expect("open_new");
        while SEG_SIZE - rig.shard.segs.meta(open).expect("meta").fill
            >= encoded_len(key(next).len(), BIG, false)
        {
            assert_eq!(
                rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
                Response::Ok
            );
            next += 1;
        }
        assert_eq!(rig.shard.segs.ram_free(), 1);
        assert!(!rig.shard.has_room(encoded_len(key(next).len(), BIG, false)));
        assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 1);
        assert!(!rig.shard.keeps_live());
        assert_sound(&rig.shard);
        assert_live_bytes(&rig.shard);
    }

    // D-43: compaction keeps each record's `freq` unchanged from both regions
    // and increments `ram_to_hot` only for copies leaving the new region.
    #[test]
    fn compaction_keeps_freq_and_counts_ram_to_hot_only_from_new() {
        let mut rig = Rig::new(cfg(16));
        for (k, reads) in [(&b"f0"[..], 0), (b"f1", 1), (b"f2", 2), (b"f3", 3)] {
            assert_eq!(rig.put(k, b"v", 0), Response::Ok);
            for _ in 0..reads {
                assert_eq!(rig.get(k), Response::Value(b"v".to_vec()));
            }
        }
        let new_seg = seg_of(&rig, b"f0");
        rig.shard.segs.seal(new_seg);
        rig.shard.open_new = None;
        rig.shard.queue_ram(Area::New, new_seg);
        assert!(rig.shard.start_next_segment());
        let now = rig.now;
        assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 1);
        assert_eq!(rig.shard.stats.ram_to_hot, 4);
        for (k, want) in [(&b"f0"[..], 0), (b"f1", 1), (b"f2", 2), (b"f3", 3)] {
            let slot = slot_of(&rig, k).expect("copied");
            assert_eq!(slot.freq(), want, "from new: {k:?}");
            assert_eq!(stream(&rig, slot.addr().seg()), Stream::RamHot);
        }
        let hot_seg = seg_of(&rig, b"f0");
        rig.shard.segs.seal(hot_seg);
        rig.shard.open_hot = None;
        rig.shard.queue_ram(Area::Hot, hot_seg);
        assert!(rig.shard.start_next_segment());
        assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 1);
        assert_eq!(rig.shard.stats.ram_to_hot, 4);
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        for (k, want) in [(&b"f0"[..], 0), (b"f1", 1), (b"f2", 2), (b"f3", 3)] {
            let slot = slot_of(&rig, k).expect("copied again");
            assert_eq!(slot.freq(), want, "from hot: {k:?}");
            assert_ne!(slot.addr().seg(), hot_seg);
        }
        assert_sound(&rig.shard);
        assert_live_bytes(&rig.shard);
    }

    // D-43: victim choice looks at both queues (new and hot) and breaks ties
    // by oldest `seg_seq`.
    #[test]
    fn compaction_picks_emptiest_across_both_areas_and_oldest_on_tie() {
        let mut rig = Rig::new(cfg(16));
        assert_eq!(rig.put_no_tick(b"n1a", &[1u8; 100], 0), Response::Ok);
        assert_eq!(rig.put_no_tick(b"n1b", &[1u8; 100], 0), Response::Ok);
        let n1 = seg_of(&rig, b"n1a");
        rig.shard.segs.seal(n1);
        rig.shard.open_new = None;
        rig.shard.queue_ram(Area::New, n1);

        assert_eq!(rig.put_no_tick(b"h1", &[2u8; 100], 0), Response::Ok);
        let tmp = seg_of(&rig, b"h1");
        rig.shard.segs.seal(tmp);
        rig.shard.open_new = None;
        rig.shard.queue_ram(Area::New, tmp);
        assert!(rig.shard.start_next_segment());
        assert_eq!(rig.shard.evict.cursor.as_ref().map(|c| c.seg), Some(tmp));
        let now = rig.now;
        assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 1);
        let h1 = seg_of(&rig, b"h1");
        assert_eq!(stream(&rig, h1), Stream::RamHot);
        rig.shard.segs.seal(h1);
        rig.shard.open_hot = None;
        rig.shard.queue_ram(Area::Hot, h1);

        assert_eq!(rig.put_no_tick(b"n2", &[3u8; 100], 0), Response::Ok);
        let n2 = seg_of(&rig, b"n2");
        rig.shard.segs.seal(n2);
        rig.shard.open_new = None;
        rig.shard.queue_ram(Area::New, n2);
        assert_eq!(
            rig.shard.segs.meta(h1).expect("h1").live_bytes,
            rig.shard.segs.meta(n2).expect("n2").live_bytes
        );
        assert!(
            rig.shard.segs.meta(h1).expect("h1").seg_seq
                < rig.shard.segs.meta(n2).expect("n2").seg_seq
        );

        assert!(rig.shard.start_next_segment());
        let cursor = rig.shard.evict.cursor.as_ref().expect("cursor");
        assert_eq!((cursor.seg, cursor.compact), (h1, true));
    }

    #[test]
    fn queued_rank_tracks_replacement_and_deletion() {
        let mut rig = Rig::new(cfg(16));
        let mut segments = Vec::new();
        for keys in [
            &[(b"a", 10)][..],
            &[(b"b", 100), (b"c", 100)][..],
            &[(b"d", 50)][..],
        ] {
            for &(k, len) in keys {
                assert_eq!(rig.put_no_tick(k, &vec![0; len], 0), Response::Ok);
            }
            let seg = rig.shard.open_new.take().unwrap();
            rig.shard.segs.seal(seg);
            rig.shard.queue_ram(Area::New, seg);
            segments.push(seg);
        }
        assert_eq!(
            rig.shard.ranked_ram::<1>().next(),
            Some((Area::New, segments[0]))
        );
        assert_eq!(rig.put_no_tick(b"b", b"moved", 0), Response::Ok);
        assert_eq!(rig.del(b"c"), Response::Ok);
        assert_eq!(
            rig.shard.ranked_ram::<1>().next(),
            Some((Area::New, segments[1]))
        );
        assert!(rig.shard.start_next_segment());
        assert_eq!(queue(&rig.shard.new_area), [segments[0], segments[2]]);
        assert_sound(&rig.shard);
        assert_live_bytes(&rig.shard);
    }

    // D-43 + D-22 + INV-23: urgent compaction skips locked segments and refuses
    // with ERR_FULL without modifying the shard when every segment is locked.
    #[test]
    fn urgent_compaction_skips_locked_segments_and_refuses_cleanly_when_all_locked() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut locked_keys = Vec::new();
        for i in 0..6u32 {
            let k = key(i);
            assert_eq!(rig.put_no_tick(&k, &[1u8; 64], 0), Response::Ok);
            let seg = seg_of(&rig, &k);
            rig.shard.segs.seal(seg);
            rig.shard.open_new = None;
            rig.shard.queue_ram(Area::New, seg);
            locked_keys.push((k, seg));
        }
        let mut next = 100u32;
        assert_eq!(
            rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
            Response::Ok
        );
        let open = rig.shard.open_new.expect("open_new");
        next += 1;
        while SEG_SIZE - rig.shard.segs.meta(open).expect("meta").fill
            >= encoded_len(key(next).len(), BIG, false)
        {
            assert_eq!(
                rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
                Response::Ok
            );
            next += 1;
        }
        assert_eq!(rig.shard.segs.ram_free(), 1);
        assert!(rig.shard.live_data_fits());
        for (k, _) in &locked_keys {
            lock(&mut rig, k);
        }

        let before = state(&rig.shard);
        assert_eq!(
            rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
            Response::ErrFull
        );
        assert!(state(&rig.shard) == before, "refused PUT changed the shard");
        assert_eq!(rig.shard.urgent_evict_failed, None);
        assert_sound(&rig.shard);

        let unlock = |rig: &mut Rig, k: &[u8]| {
            let h = hash(k);
            let lk = lock_key(h.bucket(rig.shard.cfg.nbuckets), h.tag(), Class::Cache);
            rig.shard.locks.queues.remove(&lk);
        };
        let (unlock_k, unlock_seg) = &locked_keys[3];
        let unlock_seq = seq(&rig, *unlock_seg);
        unlock(&mut rig, unlock_k);

        // The first victim needs a hot destination and only returns the
        // segment spent opening it. That leaves no room for a PUT plus reserve.
        let before = state(&rig.shard);
        assert_eq!(
            rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
            Response::ErrFull
        );
        assert!(state(&rig.shard) == before, "refused PUT spent the reserve");
        assert_eq!(rig.shard.segs.ram_free(), 1);
        assert_eq!(rig.shard.urgent_evict_failed, None);

        unlock(&mut rig, &locked_keys[4].0);
        assert_eq!(
            rig.put_no_tick(&key(next), &value_of(next, BIG), 0),
            Response::Ok
        );
        assert_ne!(
            seq(&rig, *unlock_seg),
            unlock_seq,
            "unlocked segment compacted"
        );
        assert_eq!(rig.shard.urgent_evict_failed, None);
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        assert!(rig.shard.evict.parked.is_empty(), "locked segments skipped");
        assert_eq!(
            rig.shard.segs.ram_free(),
            1,
            "successful PUT kept the reserve"
        );
        assert_eq!(
            get_no_tick(&mut rig, unlock_k),
            Response::Value(vec![1u8; 64])
        );
        assert_sound(&rig.shard);
        assert_live_bytes(&rig.shard);
    }

    // D-43: a parked segment keeps the `compact` decision made when its walk
    // began, even if live data grows past 85% before the lock is released.
    #[test]
    fn parked_segment_keeps_compact_rule_when_rechecked() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put_no_tick(b"pin", b"val", 0), Response::Ok);
        let seg = seg_of(&rig, b"pin");
        let lk = lock(&mut rig, b"pin");
        rig.shard.segs.seal(seg);
        rig.shard.open_new = None;
        rig.shard.queue_ram(Area::New, seg);
        assert!(rig.shard.live_data_fits());
        assert!(rig.shard.start_next_segment());
        let now = rig.now;
        assert_eq!(rig.shard.walk_cursor(None, now, &mut Vec::new()), 0);
        assert_eq!(rig.shard.evict.parked.len(), 1);
        assert!(rig.shard.evict.parked[0].compact);
        let mut next = 0u32;
        fill_until_free(&mut rig, &mut next, BIG, 1);
        assert!(!rig.shard.live_data_fits());
        assert!(rig.shard.keeps_live());
        rig.shard.locks.queues.remove(&lk);
        let mut out = Vec::new();
        assert_eq!(rig.shard.recheck_parked(None, now, &mut out), 1);
        assert!(rig.shard.evict.parked.is_empty());
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        assert_eq!(rig.shard.stats.ram_to_hot, 1);
        assert_eq!(
            get_no_tick(&mut rig, b"pin"),
            Response::Value(b"val".to_vec())
        );
        assert_eq!(stream(&rig, seg_of(&rig, b"pin")), Stream::RamHot);
        assert_sound(&rig.shard);
        assert_live_bytes(&rig.shard);
    }

    // Acceptance 1, with a tick after every request as the simulator runs it.
    #[test]
    fn writing_ten_times_ram_never_fails_with_ticks() {
        for ram_segs in [RAM_SEGS_MIN, 16] {
            let mut rig = Rig::new(cfg(ram_segs));
            let puts = 10 * BIG_PER_SEG * ram_segs;
            let sizes = [BIG, SMALL, 3000];
            for i in 0..puts {
                let len = sizes[(i % 3) as usize];
                assert_eq!(
                    rig.put(&key(i), &value_of(i, len), 0),
                    Response::Ok,
                    "PUT {i}"
                );
                assert!(rig.shard.segs.ram_used() <= ram_segs, "INV-15 at PUT {i}");
                if i % 997 == 0 {
                    assert_sound(&rig.shard);
                }
            }
            assert_sound(&rig.shard);
            assert!(rig.shard.stats.ram_drop_cold > 0);
            assert_eq!(rig.shard.stats.put_cache, u64::from(puts));
            let last = puts - 1;
            let last_len = sizes[(last % 3) as usize];
            assert_eq!(
                rig.get(&key(last)),
                Response::Value(value_of(last, last_len))
            );
            assert_eq!(rig.get(&key(0)), Response::NotFound);
        }
    }

    // Acceptance 1, with no tick at all: emergency eviction alone keeps PUTs going.
    #[test]
    fn writing_ten_times_ram_never_fails_without_ticks() {
        let ram_segs = RAM_SEGS_MIN;
        let mut rig = Rig::new(cfg(ram_segs));
        for i in 0..10 * BIG_PER_SEG * ram_segs {
            assert_eq!(
                rig.put_no_tick(&key(i), &value_of(i, BIG), 0),
                Response::Ok,
                "PUT {i}"
            );
            assert!(rig.shard.segs.ram_used() <= ram_segs, "INV-15 at PUT {i}");
        }
        assert_sound(&rig.shard);
        assert_eq!(rig.shard.segs.ram_free(), 0, "nothing evicts ahead of need");
    }

    // Acceptance 2 and 10 (`ram_to_hot`).
    #[test]
    fn a_key_read_regularly_survives_overflow() {
        let ram_segs = 16;
        let mut rig = Rig::new(cfg(ram_segs));
        let hot = b"hot-key".to_vec();
        let hot_value = value_of(u32::MAX, BIG);
        assert_eq!(rig.put(&hot, &hot_value, 0), Response::Ok);
        for i in 0..10 * BIG_PER_SEG * ram_segs {
            assert_eq!(
                rig.put(&key(i), &value_of(i, BIG), 0),
                Response::Ok,
                "PUT {i}"
            );
            if i % 16 == 0 {
                assert_eq!(
                    rig.get(&hot),
                    Response::Value(hot_value.clone()),
                    "GET after PUT {i}"
                );
            }
        }
        assert_eq!(rig.get(&hot), Response::Value(hot_value));
        assert_eq!(stream(&rig, seg_of(&rig, &hot)), Stream::RamHot);
        assert!(rig.shard.stats.ram_to_hot > 0);
        assert_sound(&rig.shard);
    }

    // Acceptance 3 and 10 (`ram_drop_cold`).
    #[test]
    fn a_key_never_read_is_gone_after_overflow() {
        let ram_segs = 16;
        let mut rig = Rig::new(cfg(ram_segs));
        assert_eq!(rig.put(b"cold", b"value", 0), Response::Ok);
        for i in 0..10 * BIG_PER_SEG * ram_segs {
            assert_eq!(rig.put(&key(i), &value_of(i, BIG), 0), Response::Ok);
        }
        assert_eq!(slot_of(&rig, b"cold"), None);
        assert_eq!(rig.get(b"cold"), Response::NotFound);
        assert!(rig.shard.stats.ram_drop_cold > 0);
        assert_eq!(rig.shard.stats.ram_to_hot, 0, "nothing was read");
        assert_eq!(rig.shard.open_hot, None);
        assert_sound(&rig.shard);
    }

    // Acceptance 4.
    #[test]
    fn a_key_put_again_right_after_eviction_gets_freq_one() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"back", b"v1", 0), Response::Ok);
        assert!(!rig.shard.ghost.contains(hash(b"back")));
        let mut i = 0;
        while slot_of(&rig, b"back").is_some() {
            assert_eq!(rig.put(&key(i), &value_of(i, BIG), 0), Response::Ok);
            i += 1;
            assert!(i < OVERFLOW_PUTS, "still in RAM after {i} PUTs");
        }
        assert!(
            rig.shard.ghost.contains(hash(b"back")),
            "eviction recorded the key"
        );
        assert_eq!(rig.put(b"back", b"v2", 0), Response::Ok);
        assert_eq!(slot_of(&rig, b"back").expect("slot").freq(), 1);
        assert_eq!(rig.get(b"back"), Response::Value(b"v2".to_vec()));
        // A key that was never evicted still starts at 0.
        assert_eq!(rig.put(b"fresh", b"v", 0), Response::Ok);
        assert_eq!(slot_of(&rig, b"fresh").expect("slot").freq(), 0);
    }

    // Acceptance 5 and 10 (`ram_drop_expired`): new area.
    #[test]
    fn an_expired_record_of_an_evicted_segment_is_dropped_not_copied() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"ttl", b"value", 10), Response::Ok);
        // Read twice: without the expiry it would move to the hot area.
        for _ in 0..2 {
            assert_eq!(rig.get(b"ttl"), Response::Value(b"value".to_vec()));
        }
        assert_eq!(slot_of(&rig, b"ttl").expect("slot").freq(), 2);
        rig.now = at(1010);
        let mut i = 0;
        while slot_of(&rig, b"ttl").is_some() {
            assert_eq!(rig.put(&key(i), &value_of(i, BIG), 0), Response::Ok);
            i += 1;
            assert!(i < OVERFLOW_PUTS, "still in RAM after {i} PUTs");
        }
        assert_eq!(rig.shard.stats.ram_drop_expired, 1);
        assert_eq!(rig.shard.stats.ram_to_hot, 0, "not copied");
        assert_eq!(rig.shard.open_hot, None, "no RAM_HOT segment was opened");
        assert!(rig.shard.stats.ram_drop_cold > 0);
        assert!(
            !rig.shard.ghost.contains(hash(b"ttl")),
            "expired keys are not recorded"
        );
        assert_eq!(rig.get(b"ttl"), Response::NotFound);
        assert_sound(&rig.shard);
    }

    // Acceptance 5, the other side: one second earlier the record is copied.
    #[test]
    fn a_record_one_second_before_expiry_is_copied() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"ttl", b"value", 10), Response::Ok);
        for _ in 0..2 {
            assert_eq!(rig.get(b"ttl"), Response::Value(b"value".to_vec()));
        }
        rig.now = at(1009);
        evict_segment_of(&mut rig, b"ttl");
        assert_eq!(rig.shard.stats.ram_drop_expired, 0);
        assert_eq!(rig.shard.stats.ram_to_hot, 1);
        assert_eq!(stream(&rig, seg_of(&rig, b"ttl")), Stream::RamHot);
        assert_eq!(rig.get(b"ttl"), Response::Value(b"value".to_vec()));
    }

    // Acceptance 5: hot area.
    #[test]
    fn an_expired_record_of_an_evicted_hot_segment_is_dropped_not_copied() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"ttl", b"value", 10), Response::Ok);
        for _ in 0..3 {
            assert_eq!(rig.get(b"ttl"), Response::Value(b"value".to_vec()));
        }
        evict_segment_of(&mut rig, b"ttl");
        let hot_seg = seg_of(&rig, b"ttl");
        assert_eq!(stream(&rig, hot_seg), Stream::RamHot);
        assert_eq!(rig.get(b"ttl"), Response::Value(b"value".to_vec()));
        rig.now = at(1010);
        evict_segment_of(&mut rig, b"ttl");
        assert_eq!(slot_of(&rig, b"ttl"), None);
        assert_eq!(rig.shard.stats.ram_drop_expired, 1);
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        assert_eq!(rig.shard.open_hot, None, "no second RAM_HOT segment");
        assert_eq!(seq(&rig, hot_seg), None, "the hot segment was freed");
        assert_sound(&rig.shard);
    }

    // Acceptance 6.
    #[test]
    fn a_hot_record_no_longer_read_is_copied_three_times_and_leaves_on_the_fourth_pass() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"k", b"value", 500), Response::Ok);
        let first = slot_of(&rig, b"k").expect("slot").addr();
        for _ in 0..2 {
            assert_eq!(rig.get(b"k"), Response::Value(b"value".to_vec()));
        }
        // Leaving the new area: copied to the hot area with freq 1.
        evict_segment_of(&mut rig, b"k");
        let slot = slot_of(&rig, b"k").expect("slot");
        assert_eq!(slot.freq(), 1);
        assert_ne!(slot.addr(), first);
        assert_eq!(stream(&rig, slot.addr().seg()), Stream::RamHot);
        assert_eq!(rig.shard.stats.ram_to_hot, 1);
        // Read up to FREQ_MAX, then never again.
        for _ in 0..FREQ_MAX {
            assert_eq!(rig.get(b"k"), Response::Value(b"value".to_vec()));
        }
        assert_eq!(slot_of(&rig, b"k").expect("slot").freq(), FREQ_MAX);

        let mut copies = 0;
        let mut passes = 0;
        while let Some(before) = slot_of(&rig, b"k") {
            evict_segment_of(&mut rig, b"k");
            passes += 1;
            assert!(passes <= 4, "still in the hot area after {passes} passes");
            if let Some(after) = slot_of(&rig, b"k") {
                copies += 1;
                assert_eq!(after.freq(), before.freq() - 1, "pass {passes}");
                assert_ne!(after.addr(), before.addr());
                assert_eq!(stream(&rig, after.addr().seg()), Stream::RamHot);
                let rec = rig
                    .shard
                    .segs
                    .read(after.addr())
                    .expect("image")
                    .expect("valid");
                assert_eq!((rec.key, rec.value), (&b"k"[..], &b"value"[..]));
                assert_eq!((rec.expire_at, rec.lsn, rec.epoch), (1500, 0, 0));
                assert_eq!(
                    (rec.class, rec.tombstone, rec.home),
                    (Class::Cache, false, None)
                );
            }
            assert_sound(&rig.shard);
        }
        assert_eq!(copies, 3);
        assert_eq!(passes, 4);
        assert_eq!(
            rig.shard.stats.ram_to_hot, 1,
            "copies inside the hot area are not counted"
        );
        assert_eq!(rig.shard.stats.ram_drop_cold, 1);
        assert!(rig.shard.ghost.contains(hash(b"k")));
        assert_eq!(rig.get(b"k"), Response::NotFound);
    }

    // Acceptance 7.
    #[test]
    fn new_area_quota_follows_section_8_1() {
        assert_eq!(new_area_quota(8), 1);
        assert_eq!(new_area_quota(16), 1);
        assert_eq!(new_area_quota(32), 3);
        assert_eq!(new_area_quota(9), 1);
        assert_eq!(new_area_quota(20), 2);
        assert_eq!(new_area_quota(39), 3);
        assert_eq!(new_area_quota(1000), 100);
        assert_eq!(new_area_quota(0), 1);
        assert_eq!(new_area_quota(u32::MAX), u32::MAX / 10);
    }

    // Acceptance 7: the quota decides which queue eviction takes from.
    #[test]
    fn pick_area_prefers_the_new_area_only_above_quota() {
        assert_eq!(pick_area(4, 2, 3), Some(Area::New));
        assert_eq!(pick_area(3, 2, 3), Some(Area::Hot));
        assert_eq!(pick_area(0, 2, 3), Some(Area::Hot));
        assert_eq!(
            pick_area(3, 0, 3),
            Some(Area::New),
            "hot empty: the other queue"
        );
        assert_eq!(pick_area(4, 0, 3), Some(Area::New));
        assert_eq!(pick_area(0, 0, 3), None);
        assert_eq!(pick_area(2, 1, 1), Some(Area::New));
        assert_eq!(pick_area(1, 1, 1), Some(Area::Hot));
    }

    // Acceptance 7, in a shard with ram_segs = 32: three sealed RAM_NEW
    // segments are within quota, so the hot area goes first; a fourth tips it.
    #[test]
    fn eviction_takes_the_new_area_head_only_above_quota() {
        let mut rig = Rig::new(cfg(32));
        rig.shard.evict.keep_off = true;
        let mut next = 0;
        // One hot segment, sealed and queued.
        assert_eq!(rig.put(b"h", b"v", 0), Response::Ok);
        for _ in 0..2 {
            assert_eq!(rig.get(b"h"), Response::Value(b"v".to_vec()));
        }
        evict_segment_of(&mut rig, b"h");
        let hot = seg_of(&rig, b"h");
        rig.shard.segs.seal(hot);
        rig.shard.open_hot = None;
        rig.shard.queue_ram(Area::Hot, hot);
        while rig.shard.new_area.len() < 3 {
            let i = next;
            next += 1;
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, BIG), 0), Response::Ok);
        }
        assert!(rig.shard.start_next_segment());
        assert_eq!(rig.shard.evict.cursor.as_ref().map(|c| c.seg), Some(hot));
        // Put it back and grow the new area past the quota.
        rig.shard.evict.cursor = None;
        rig.shard.queue_ram(Area::Hot, hot);
        while rig.shard.new_area.len() < 4 {
            let i = next;
            next += 1;
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, BIG), 0), Response::Ok);
        }
        let head = queue(&rig.shard.new_area)[0];
        assert!(rig.shard.start_next_segment());
        assert_eq!(rig.shard.evict.cursor.as_ref().map(|c| c.seg), Some(head));
    }

    // Acceptance 8.
    #[test]
    fn a_locked_record_is_left_and_its_segment_kept_until_the_lock_is_released() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put_no_tick(b"locked", b"value", 0), Response::Ok);
        let mut next = 0;
        fill_until_free(&mut rig, &mut next, BIG, RAM_FREE_MIN - 1);
        let s0 = seg_of(&rig, b"locked");
        assert_eq!(queue(&rig.shard.new_area)[0], s0);
        let s0_seq = seq(&rig, s0);
        let lk = lock(&mut rig, b"locked");
        let slot_before = slot_of(&rig, b"locked").expect("slot");

        // The tick walks S0, leaves the locked record, and parks S0.
        let out = rig.tick();
        assert!(
            is_wake(&out, &rig),
            "a parked segment is unfinished work: {out:?}"
        );
        assert_eq!(
            slot_of(&rig, b"locked"),
            Some(slot_before),
            "slot unchanged"
        );
        assert_eq!(seq(&rig, s0), s0_seq, "S0 not freed");
        assert_eq!(
            rig.shard.evict.parked,
            vec![Parked {
                seg: s0,
                left: BTreeSet::from([slot_before.addr().offset()]),
                swept: false,
                compact: false,
            }]
        );
        assert_eq!(rig.shard.segs.meta(s0).expect("in use").rec_live, 1);
        assert_sound(&rig.shard);
        // Ticks keep it parked while the lock is held.
        let out = rig.tick();
        assert!(is_wake(&out, &rig), "{out:?}");
        assert_eq!(seq(&rig, s0), s0_seq);

        // Emergency eviction while the lock is held: S0 is skipped and the next
        // segment of the queue is freed.
        loop {
            let free_before = rig.shard.segs.ram_free();
            let head = queue(&rig.shard.new_area)[0];
            assert_ne!(head, s0);
            let head_seq = seq(&rig, head);
            let i = next;
            next += 1;
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, BIG), 0), Response::Ok);
            if seq(&rig, head) != head_seq {
                assert_eq!(free_before, 0, "only emergency eviction frees here");
                break;
            }
            assert!(next < 10_000, "emergency eviction never ran");
        }
        assert_eq!(seq(&rig, s0), s0_seq, "S0 skipped");
        assert_eq!(slot_of(&rig, b"locked"), Some(slot_before));
        assert_eq!(rig.shard.evict.parked.len(), 1);
        assert_sound(&rig.shard);

        // Release the lock: the next tick handles the record and frees S0.
        rig.shard.locks.queues.remove(&lk);
        let drops = rig.shard.stats.ram_drop_cold;
        rig.tick();
        assert_eq!(slot_of(&rig, b"locked"), None);
        assert!(rig.shard.ghost.contains(hash(b"locked")));
        assert_ne!(seq(&rig, s0), s0_seq, "S0 freed");
        assert!(rig.shard.evict.parked.is_empty());
        assert!(rig.shard.stats.ram_drop_cold > drops);
        assert_sound(&rig.shard);
    }

    // Acceptance 8: a held lock on a key whose record in the segment is dead
    // does not hold the segment back.
    #[test]
    fn a_lock_on_a_dead_record_does_not_keep_the_segment() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"old", 0), Response::Ok);
        let old_seg = seg_of(&rig, b"k");
        rig.shard.segs.seal(old_seg);
        rig.shard.queue_ram(Area::New, old_seg);
        rig.shard.open_new = None;
        assert_eq!(rig.put(b"k", b"new", 0), Response::Ok);
        lock(&mut rig, b"k");
        let slot = slot_of(&rig, b"k").expect("slot");
        assert!(rig.shard.start_next_segment());
        let now = rig.now;
        assert_eq!(
            rig.shard.walk_cursor(None, now, &mut Vec::new()),
            1,
            "freed"
        );
        assert_eq!(slot_of(&rig, b"k"), Some(slot));
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
    }

    // Acceptance 8: when every queued segment holds a locked record, emergency
    // eviction frees nothing and the PUT gets ERR_FULL, changing nothing else.
    #[test]
    fn put_is_err_full_when_no_segment_can_be_freed() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut i = 0;
        let refused = loop {
            let k = key(i);
            let resp = rig.put_no_tick(&k, &value_of(i, BIG), 0);
            if resp == Response::ErrFull {
                break k;
            }
            assert_eq!(resp, Response::Ok);
            lock(&mut rig, &k);
            i += 1;
            assert!(i < OVERFLOW_PUTS, "no ERR_FULL after {i} PUTs");
        };
        assert_eq!(rig.shard.segs.ram_used(), RAM_SEGS_MIN);
        let before = state(&rig.shard);
        // A value too large for what the open segment has left.
        assert_eq!(
            rig.put_no_tick(&refused, &value_of(1, BIG), 0),
            Response::ErrFull
        );
        assert_eq!(
            rig.put_no_tick(&key(0), &value_of(0, BIG), 0),
            Response::ErrFull
        );
        assert!(state(&rig.shard) == before, "ERR_FULL changed the shard");
        assert_eq!(
            get_no_tick(&mut rig, &key(0)),
            Response::Value(value_of(0, BIG))
        );
        assert_eq!(get_no_tick(&mut rig, &refused), Response::NotFound);
        // Every sealed segment was checked and skipped untouched: still
        // queued, nothing parked, the open segment kept.
        assert!(rig.shard.open_new.is_some());
        assert_eq!(rig.shard.new_area.len(), RAM_SEGS_MIN as usize - 1);
        assert!(rig.shard.evict.parked.is_empty());
        assert_sound(&rig.shard);
        // GET and DELETE still work when RAM is full.
        assert_eq!(rig.del(&key(0)), Response::Ok);
        assert_eq!(rig.get(&key(0)), Response::NotFound);
    }

    // Acceptance 8: emergency eviction skips a segment holding a locked
    // record without touching it, even when its other records could go. When
    // every segment is like that, the refused PUT leaves the shard as it was.
    #[test]
    fn err_full_leaves_no_trace_when_each_segment_has_one_locked_record() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut i = 0;
        let mut last_open = None;
        let refused = loop {
            let k = key(i);
            let resp = rig.put_no_tick(&k, &value_of(i, BIG), 0);
            if resp == Response::ErrFull {
                break k;
            }
            assert_eq!(resp, Response::Ok);
            // The first record of each segment holds its lock.
            if rig.shard.open_new != last_open {
                last_open = rig.shard.open_new;
                lock(&mut rig, &k);
            }
            i += 1;
            assert!(i < OVERFLOW_PUTS, "no ERR_FULL after {i} PUTs");
        };
        let before = state(&rig.shard);
        assert_eq!(
            rig.put_no_tick(&refused, &value_of(0, BIG), 0),
            Response::ErrFull
        );
        assert!(state(&rig.shard) == before, "ERR_FULL changed the shard");
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        // Unlocked records of those segments are all still there.
        for j in 0..i {
            assert_eq!(
                get_no_tick(&mut rig, &key(j)),
                Response::Value(value_of(j, BIG)),
                "key {j}"
            );
        }
        assert_sound(&rig.shard);
    }

    /// Acceptance 8 and 9: a segment the tick left half walked that holds a
    /// locked record is skipped by emergency eviction and keeps its place;
    /// the next queued segment is freed. Once the lock is released the ticks
    /// finish it. The locked record is the last of S0 (`ahead`: past the
    /// cursor) or the first (already walked and left).
    fn emergency_skips_a_half_walked_segment_with_a_lock(ahead: bool) {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut next = 0;
        fill_until_free(&mut rig, &mut next, SMALL, RAM_FREE_MIN - 1);
        let new_area = queue(&rig.shard.new_area);
        let (s0, s1) = (new_area[0], new_area[1]);
        let (s0_seq, s1_seq) = (seq(&rig, s0), seq(&rig, s1));
        // The last key written into S0 sits past the first TICK_BUDGET records.
        let in_s0 = |j: &u32| seg_of(&rig, &key(*j)) == s0;
        let locked = if ahead {
            (0..next).rev().find(in_s0)
        } else {
            (0..next).find(in_s0)
        }
        .expect("a key of S0");
        let lk = lock(&mut rig, &key(locked));
        let out = rig.tick();
        assert!(is_wake(&out, &rig), "{out:?}");
        let cursor = rig.shard.evict.cursor.clone().expect("walk in progress");
        assert_eq!(cursor.seg, s0);
        let left = slot_of(&rig, &key(locked)).expect("slot").addr().offset();
        assert_eq!(cursor.left.contains(&left), !ahead);
        loop {
            let free_before = rig.shard.segs.ram_free();
            let i = next;
            next += 1;
            assert_eq!(
                rig.put_no_tick(&key(i), &value_of(i, SMALL), 0),
                Response::Ok
            );
            if seq(&rig, s1) != s1_seq {
                assert_eq!(free_before, 0);
                break;
            }
            assert!(next < 100_000, "emergency eviction never ran");
        }
        assert_eq!(rig.shard.evict.cursor, Some(cursor), "S0 untouched");
        assert_eq!(seq(&rig, s0), s0_seq);
        assert!(slot_of(&rig, &key(locked)).is_some());
        assert_sound(&rig.shard);

        rig.shard.locks.queues.remove(&lk);
        let mut ticks = 0;
        while seq(&rig, s0) == s0_seq {
            rig.tick();
            ticks += 1;
            assert!(ticks < 100, "S0 never freed");
        }
        assert_eq!(slot_of(&rig, &key(locked)), None);
        assert_sound(&rig.shard);
    }

    #[test]
    fn emergency_skips_a_half_walked_segment_with_a_lock_ahead() {
        emergency_skips_a_half_walked_segment_with_a_lock(true);
    }

    #[test]
    fn emergency_skips_a_half_walked_segment_with_a_record_left_behind() {
        emergency_skips_a_half_walked_segment_with_a_lock(false);
    }

    // Section 8.1: emergency eviction takes the queue `pick_area` chooses
    // first. With more than the quota in the new area, its head goes and the
    // queued hot segment stays.
    #[test]
    fn emergency_takes_the_chosen_queue_first() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put_no_tick(b"h", b"v", 0), Response::Ok);
        for _ in 0..2 {
            assert_eq!(get_no_tick(&mut rig, b"h"), Response::Value(b"v".to_vec()));
        }
        evict_segment_of(&mut rig, b"h");
        let hot = seg_of(&rig, b"h");
        rig.shard.segs.seal(hot);
        rig.shard.open_hot = None;
        rig.shard.queue_ram(Area::Hot, hot);
        let hot_seq = seq(&rig, hot);
        let mut next = 0;
        fill_until_free(&mut rig, &mut next, BIG, 0);
        assert!(rig.shard.new_area.len() > new_area_quota(RAM_SEGS_MIN) as usize);
        let head = queue(&rig.shard.new_area)[0];
        let head_seq = seq(&rig, head);
        loop {
            let i = next;
            next += 1;
            assert_eq!(rig.put_no_tick(&key(i), &value_of(i, BIG), 0), Response::Ok);
            if seq(&rig, head) != head_seq {
                break;
            }
            assert!(seq(&rig, hot) == hot_seq, "the hot segment went first");
            assert!(next < 10_000, "emergency eviction never ran");
        }
        assert_eq!(seq(&rig, hot), hot_seq);
        assert_eq!(get_no_tick(&mut rig, b"h"), Response::Value(b"v".to_vec()));
        assert_sound(&rig.shard);
    }

    // Acceptance 9.
    #[test]
    fn a_walk_stopped_by_the_budget_wakes_and_emergency_finishes_it() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        // A fresh shard has no eviction work.
        assert!(rig.tick().is_empty());
        let mut next = 0;
        fill_until_free(&mut rig, &mut next, SMALL, RAM_FREE_MIN);
        assert!(rig.tick().is_empty(), "free = RAM_FREE_MIN: no eviction");
        assert_eq!(rig.shard.stats.ram_drop_cold, 0);
        fill_until_free(&mut rig, &mut next, SMALL, RAM_FREE_MIN - 1);
        let new_area = queue(&rig.shard.new_area);
        let (s0, s1) = (new_area[0], new_area[1]);
        let s0_total = rig.shard.segs.meta(s0).expect("in use").rec_total;
        assert!(s0_total > TICK_BUDGET, "{s0_total} records");
        let (s0_seq, s1_seq) = (seq(&rig, s0), seq(&rig, s1));

        // The tick stops after TICK_BUDGET records of S0 and asks to be woken.
        let out = rig.tick();
        assert!(is_wake(&out, &rig), "{out:?}");
        let cur = rig.shard.evict.cursor.clone().expect("walk in progress");
        assert_eq!((cur.seg, cur.visited), (s0, TICK_BUDGET));
        assert_eq!(rig.shard.evict.walked, u64::from(TICK_BUDGET));
        assert_eq!(rig.shard.stats.ram_drop_cold, u64::from(TICK_BUDGET));
        assert_eq!(seq(&rig, s0), s0_seq);

        // PUTs without ticks until one finds no free segment: emergency
        // eviction finishes S0, visiting each of its other records once.
        loop {
            let free_before = rig.shard.segs.ram_free();
            let i = next;
            next += 1;
            assert_eq!(
                rig.put_no_tick(&key(i), &value_of(i, SMALL), 0),
                Response::Ok
            );
            if seq(&rig, s0) != s0_seq {
                assert_eq!(free_before, 0);
                break;
            }
            assert_eq!(
                rig.shard.evict.walked,
                u64::from(TICK_BUDGET),
                "no eviction yet"
            );
            assert!(next < 100_000, "emergency eviction never ran");
        }
        assert_eq!(rig.shard.evict.cursor, None);
        assert_eq!(
            rig.shard.evict.walked,
            u64::from(s0_total),
            "no record walked twice"
        );
        assert_eq!(rig.shard.stats.ram_drop_cold, u64::from(s0_total));
        assert_eq!(seq(&rig, s1), s1_seq, "S1, next in the queue, untouched");
        assert_sound(&rig.shard);

        // Ticks go on while free segments are short, then stop waking.
        let mut ticks = 0;
        loop {
            let out = rig.tick();
            if out.is_empty() {
                break;
            }
            assert!(is_wake(&out, &rig), "{out:?}");
            ticks += 1;
            assert!(ticks < 100, "eviction never ended");
        }
        assert!(ticks > 0);
        assert_eq!(rig.shard.evict.cursor, None);
        assert!(rig.shard.evict.parked.is_empty());
        assert!(rig.shard.segs.ram_free() >= RAM_FREE_MIN);
        assert!(rig.tick().is_empty());
        assert_sound(&rig.shard);
    }

    // The tick budget spans segments: a tick that finishes one segment goes on
    // with the next while free segments are short.
    #[test]
    fn one_tick_spends_its_budget_across_segments() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut next = 0;
        fill_until_free(&mut rig, &mut next, BIG, RAM_FREE_MIN - 2);
        let free = rig.shard.segs.ram_free();
        assert!(rig.tick().is_empty(), "both segments done in one tick");
        assert_eq!(rig.shard.segs.ram_free(), free + 2);
        assert_eq!(rig.shard.evict.walked, u64::from(2 * BIG_PER_SEG));
        const _: () = assert!(2 * BIG_PER_SEG <= TICK_BUDGET);
    }

    // Section 8.1: no RAM_HOT segment for the copy means freq 0.
    #[test]
    fn a_hot_candidate_without_a_hot_segment_is_dropped() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put_no_tick(b"k", b"v", 0), Response::Ok);
        for _ in 0..2 {
            assert_eq!(get_no_tick(&mut rig, b"k"), Response::Value(b"v".to_vec()));
        }
        let mut next = 0;
        fill_until_free(&mut rig, &mut next, BIG, 0);
        assert_eq!(rig.shard.open_hot, None);
        evict_segment_of(&mut rig, b"k");
        assert_eq!(slot_of(&rig, b"k"), None);
        assert_eq!(rig.shard.stats.ram_to_hot, 0);
        assert!(rig.shard.ghost.contains(hash(b"k")));
        assert_eq!(rig.shard.open_hot, None);
        assert_sound(&rig.shard);
    }

    // Section 8.3: freq 1 in the new area is dropped (no SSD); freq 2 and up
    // are copied with freq 1.
    #[test]
    fn new_area_freq_thresholds() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        for (k, reads) in [(&b"f0"[..], 0), (b"f1", 1), (b"f2", 2), (b"f3", 3)] {
            assert_eq!(rig.put(k, b"v", 0), Response::Ok);
            for _ in 0..reads {
                assert_eq!(rig.get(k), Response::Value(b"v".to_vec()));
            }
        }
        evict_segment_of(&mut rig, b"f0");
        assert_eq!(slot_of(&rig, b"f0"), None);
        assert_eq!(slot_of(&rig, b"f1"), None);
        assert_eq!(slot_of(&rig, b"f2").expect("copied").freq(), 1);
        assert_eq!(slot_of(&rig, b"f3").expect("copied").freq(), 1);
        assert_eq!(rig.shard.stats.ram_to_hot, 2);
        assert_eq!(rig.shard.stats.ram_drop_cold, 2);
        assert!(rig.shard.ghost.contains(hash(b"f0")));
        assert!(rig.shard.ghost.contains(hash(b"f1")));
        assert!(!rig.shard.ghost.contains(hash(b"f2")));
        assert_sound(&rig.shard);
    }

    // Sections 7.1 and 8.3: a copy moves one live record from the walked
    // segment to the RAM_HOT segment; checked while the walk is still going.
    #[test]
    fn a_copy_moves_rec_live_mid_walk() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"h", b"v", 0), Response::Ok);
        for _ in 0..2 {
            assert_eq!(rig.get(b"h"), Response::Value(b"v".to_vec()));
        }
        assert_eq!(rig.put(b"x", b"v", 0), Response::Ok);
        let seg = aim_at(&mut rig, b"h");
        assert_eq!(rig.shard.segs.meta(seg).expect("in use").rec_live, 2);
        let mut budget = 1;
        let now = rig.now;
        assert_eq!(
            rig.shard
                .walk_cursor(Some(&mut budget), now, &mut Vec::new()),
            0
        );
        assert_eq!(budget, 0);
        assert_eq!(rig.shard.evict.cursor.as_ref().map(|c| c.visited), Some(1));
        let hot = seg_of(&rig, b"h");
        assert_ne!(hot, seg);
        assert_eq!(rig.shard.segs.meta(seg).expect("in use").rec_live, 1);
        assert_eq!(rig.shard.segs.meta(hot).expect("in use").rec_live, 1);
        assert_sound(&rig.shard);
    }

    // Section 8.4: freq 0 in the hot area is dropped and recorded.
    #[test]
    fn hot_area_freq_zero_is_dropped() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        for _ in 0..2 {
            assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
        }
        evict_segment_of(&mut rig, b"k");
        evict_segment_of(&mut rig, b"k");
        assert_eq!(slot_of(&rig, b"k").expect("copied once more").freq(), 0);
        assert!(!rig.shard.ghost.contains(hash(b"k")));
        evict_segment_of(&mut rig, b"k");
        assert_eq!(slot_of(&rig, b"k"), None);
        assert!(rig.shard.ghost.contains(hash(b"k")));
        assert_eq!(rig.shard.stats.ram_drop_cold, 1);
    }

    /// Flips one bit of the record of `key` in its segment image.
    fn corrupt(rig: &mut Rig, key: &[u8]) {
        let addr = slot_of(rig, key).expect("slot").addr();
        match rig
            .shard
            .segs
            .meta_mut(addr.seg())
            .and_then(|m| m.image.as_mut())
        {
            Some(SegImage::Mutable(buf)) => buf.as_mut_slice()[addr.offset() as usize] ^= 1,
            other => panic!("{other:?}"),
        }
    }

    // Section 7.4: a walk that stops on an invalid record removes every slot
    // still pointing into the segment before freeing it.
    #[test]
    fn an_invalid_record_sweeps_the_segment_slots() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        for i in 0..4 {
            assert_eq!(rig.put(&key(i), &value_of(i, 100), 0), Response::Ok);
        }
        let seg = seg_of(&rig, &key(0));
        // A key in another segment is left alone.
        rig.shard.segs.seal(seg);
        rig.shard.queue_ram(Area::New, seg);
        rig.shard.open_new = None;
        assert_eq!(rig.put(b"elsewhere", b"v", 0), Response::Ok);
        assert_ne!(seg_of(&rig, b"elsewhere"), seg);
        corrupt(&mut rig, &key(1));

        aim_at(&mut rig, &key(0));
        let now = rig.now;
        assert_eq!(
            rig.shard.walk_cursor(None, now, &mut Vec::new()),
            1,
            "freed"
        );
        assert_eq!(rig.shard.evict.walked, 1, "only the first record decoded");
        assert_eq!(rig.shard.index.used_slots(), 1);
        for i in 0..4 {
            assert_eq!(
                get_no_tick(&mut rig, &key(i)),
                Response::NotFound,
                "key {i}"
            );
        }
        assert_eq!(
            get_no_tick(&mut rig, b"elsewhere"),
            Response::Value(b"v".to_vec())
        );
        assert_sound(&rig.shard);
    }

    // Section 7.4 with a lock: the swept segment waits for the lock.
    #[test]
    fn a_swept_segment_waits_for_a_held_lock() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        for i in 0..3 {
            assert_eq!(rig.put(&key(i), &value_of(i, 100), 0), Response::Ok);
        }
        let seg = seg_of(&rig, &key(0));
        let lk = lock(&mut rig, &key(2));
        let kept = slot_of(&rig, &key(2)).expect("slot");
        corrupt(&mut rig, &key(0));
        aim_at(&mut rig, &key(2));
        let now = rig.now;
        assert_eq!(
            rig.shard.walk_cursor(None, now, &mut Vec::new()),
            0,
            "parked"
        );
        assert_eq!(rig.shard.index.used_slots(), 1);
        assert_eq!(slot_of(&rig, &key(2)), Some(kept));
        assert!(rig.shard.evict.parked[0].swept);
        let out = rig.tick();
        assert!(is_wake(&out, &rig), "{out:?}");
        assert_eq!(slot_of(&rig, &key(2)), Some(kept));
        rig.shard.locks.queues.remove(&lk);
        assert!(rig.tick().is_empty());
        assert_eq!(rig.shard.index.used_slots(), 0);
        assert_eq!(rig.shard.segs.meta(seg), None);
    }

    #[test]
    fn spend_counts_down_and_no_budget_is_unlimited() {
        let mut n = 2;
        let mut b = Some(&mut n);
        assert!(spend(&mut b));
        assert!(spend(&mut b));
        assert!(!spend(&mut b));
        assert_eq!(n, 0);
        let mut none: Option<&mut u32> = None;
        assert!((0..1000).all(|_| spend(&mut none)));
    }

    // Reproduces BLOCKER 1: file-backed shard reaches ram_free == 0 while
    // !live_data_fits(), then DELETEs drop ram_live_bytes below the 85% fit
    // threshold while ram_free is still 0. Ticks must reclaim RAM without
    // livelocking, and writes needing a RAM segment must succeed.
    #[test]
    fn file_backed_fit_transition_at_zero_free_does_not_livelock_or_refuse_writes() {
        use crate::consts::RAM_SEGS_MIN_SSD;
        use crate::shard::testkit::{cfg as shard_cfg, dput, D0Rig};

        let setup = || {
            let mut c = shard_cfg(RAM_SEGS_MIN_SSD);
            c.nbuckets = 8192;
            let mut rig = D0Rig::with(c, 64);
            rig.unchecked = true;
            let val = vec![0x5Au8; 1024];
            let mut n = 0u32;
            while rig.shard.segs.ram_free() > 0 {
                let k = format!("b1-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: val.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            assert_eq!(rig.shard.segs.ram_free(), 0);
            assert!(!rig.shard.live_data_fits());
            assert!(rig.shard.open_hot.is_none());
            // Delete every 3rd key so live_data_fits() flips to true at ram_free == 0.
            for i in (0..n).step_by(3) {
                let k = format!("b1-{i:06}");
                let id = rig.send(Op::Delete {
                    class: Class::Cache,
                    key: k.into_bytes(),
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
            }
            assert_eq!(rig.shard.segs.ram_free(), 0);
            assert!(rig.shard.live_data_fits());
            (rig, n)
        };

        // Part A: ticks make progress and reclaim up to RAM_FREE_MIN without spinning.
        let (mut rig, _) = setup();
        let mut ticks = 0;
        while ticks < 200 && rig.shard.segs.ram_free() < RAM_FREE_MIN {
            rig.tick();
            ticks += 1;
        }
        assert!(
            rig.shard.segs.ram_free() >= RAM_FREE_MIN,
            "ticks livelocked at ram_free={}",
            rig.shard.segs.ram_free()
        );
        assert!(rig.shard.evict.parked.is_empty());
        rig.unchecked = false;
        rig.check();

        // Part B: durable PUT (needs D0 segment) succeeds immediately at ram_free == 0.
        let (mut rig, _) = setup();
        assert_eq!(rig.req(dput(b"dur-1", &[1u8; 64], 0)), Response::Ok);
        assert_eq!(rig.shard.urgent_evict_failed, None);
        rig.unchecked = false;
        rig.check();

        // Part C: filling open_new and sending a cache PUT needing a new RAM_NEW succeeds.
        let (mut rig, mut n) = setup();
        let val = vec![0x5Au8; 1024];
        for _ in 0..1200 {
            let k = format!("b1-{n:06}");
            let id = rig.send(Op::Put {
                class: Class::Cache,
                key: k.into_bytes(),
                value: val.clone(),
                ttl_s: 0,
            });
            assert_eq!(
                rig.take_replies(),
                vec![(id, Response::Ok)],
                "cache PUT {n} failed"
            );
            n += 1;
        }
        assert_eq!(rig.shard.urgent_evict_failed, None);
        rig.unchecked = false;
        rig.check();
    }

    // Reproduces BLOCKER 2: when live_data_fits() is false and keeps_live() is
    // true only because of an in-flight compact cursor, plan_ram_eviction must
    // not force compaction/reserve unconditionally and refuse writes with ERR_FULL.
    #[test]
    fn file_backed_plan_does_not_force_compaction_outside_fit_mode() {
        use crate::consts::RAM_SEGS_MIN_SSD;
        use crate::shard::testkit::{cfg as shard_cfg, dput, D0Rig};

        let setup = || {
            let mut c = shard_cfg(RAM_SEGS_MIN_SSD);
            c.nbuckets = 2048;
            let mut rig = D0Rig::with(c, 64);
            rig.unchecked = true;
            let big = vec![0x33u8; BIG];
            let mut n = 0u32;

            // Create a half-walked compact cursor with ~600 KiB live remaining.
            while rig.shard.new_area.is_empty() {
                let k = format!("b2-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: big.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            // Delete ~40% of the first segment so ~600 KiB remains live.
            for i in 0..(n * 2 / 5) {
                let k = format!("b2-{i:06}");
                let id = rig.send(Op::Delete {
                    class: Class::Cache,
                    key: k.into_bytes(),
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
            }
            assert!(rig.shard.live_data_fits());
            assert!(rig.shard.start_next_segment());
            assert!(rig.shard.evict.cursor.as_ref().is_some_and(|c| c.compact));

            // Create an open_hot with only ~100 KiB left by compacting one
            // near-full segment into it.
            while rig.shard.new_area.is_empty() {
                let k = format!("b2-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: big.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            let hot_seed = rig.shard.new_area.pop_front().expect("queued");
            // Delete ~12 records (~100 KiB) from hot_seed before compacting it into open_hot.
            let end_n = n;
            for i in (end_n - 12)..end_n {
                let k = format!("b2-{i:06}");
                let id = rig.send(Op::Delete {
                    class: Class::Cache,
                    key: k.into_bytes(),
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
            }
            let saved_cur = rig.shard.evict.cursor.take();
            let now = rig.now;
            rig.shard
                .walk_urgent_segment(hot_seed, true, now, &mut Vec::new());
            rig.shard.evict.cursor = saved_cur;
            let open_hot = rig.shard.open_hot.expect("open_hot");
            let hot_left = SEG_SIZE - rig.shard.segs.meta(open_hot).expect("meta").fill;
            assert!(hot_left < 200 * 1024, "hot_left={hot_left}");

            // Fill remaining RAM segments with near-full (100% live) cache segments
            // until ram_free == 1 and open_new is full.
            while rig.shard.segs.ram_free() > 1 {
                let k = format!("b2-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: big.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            let open_new = rig.shard.open_new.expect("open_new");
            while SEG_SIZE - rig.shard.segs.meta(open_new).expect("meta").fill
                >= encoded_len(9, BIG, false)
            {
                let k = format!("b2-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: big.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            assert_eq!(rig.shard.segs.ram_free(), 1);
            assert!(!rig.shard.live_data_fits());
            assert!(rig.shard.keeps_live());
            assert_eq!(rig.shard.ram_available(), 0);
            (rig, n)
        };

        // Durable PUT needing D0 must succeed.
        let (mut rig, _) = setup();
        assert_eq!(rig.req(dput(b"dur-b2", &[2u8; 64], 0)), Response::Ok);
        assert_eq!(rig.shard.urgent_evict_failed, None);
        rig.unchecked = false;
        rig.check();

        // Cache PUT needing a new RAM_NEW must succeed.
        let (mut rig, n) = setup();
        let k = format!("b2-{n:06}");
        let id = rig.send(Op::Put {
            class: Class::Cache,
            key: k.into_bytes(),
            value: vec![0x33u8; BIG],
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
        assert_eq!(rig.shard.urgent_evict_failed, None);
        rig.unchecked = false;
        rig.check();
    }

    // Reproduces the sim failure (INV-23: planned=false, free=1, reserve=true):
    // when ram_free == 0 and !keeps_live(), evicting a single segment can drop
    // live_bytes below 85% and turn keeps_live() on at ram_free == 1. Both cache
    // PUT and durable PUT must plan ahead and succeed without tripping INV-23.
    #[test]
    fn file_backed_urgent_eviction_crossing_into_fit_mode_succeeds() {
        use crate::consts::RAM_SEGS_MIN_SSD;
        use crate::shard::testkit::{cfg as shard_cfg, dput, D0Rig};

        let setup = || {
            let mut c = shard_cfg(RAM_SEGS_MIN_SSD);
            c.nbuckets = 2048;
            let mut rig = D0Rig::with(c, 64);
            rig.unchecked = true;
            let big = vec![0x44u8; BIG];
            let mut n = 0u32;
            while rig.shard.segs.ram_free() > 0 {
                let k = format!("sf-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: big.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            let open_new = rig.shard.open_new.expect("open_new");
            while SEG_SIZE - rig.shard.segs.meta(open_new).expect("meta").fill
                >= encoded_len(9, BIG, false)
            {
                let k = format!("sf-{n:06}");
                let id = rig.send(Op::Put {
                    class: Class::Cache,
                    key: k.into_bytes(),
                    value: big.clone(),
                    ttl_s: 0,
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                n += 1;
            }
            // Delete keys from newer segments (not the head of new_area) until
            // ram_live_bytes is just above the 85% fit threshold, so evicting the
            // head segment (~1 MiB live) crosses into fit mode.
            let mut del_i = n;
            while del_i > 200 {
                del_i -= 1;
                let k = format!("sf-{del_i:06}");
                let id = rig.send(Op::Delete {
                    class: Class::Cache,
                    key: k.into_bytes(),
                });
                assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
                let room = u64::from(RAM_SEGS_MIN_SSD - RAM_FIT_SPARE_SEGS) * u64::from(SEG_SIZE);
                let limit = room * u64::from(RAM_FIT_PCT) / 100;
                if rig.shard.segs.ram_live_bytes() <= limit + 256 * 1024 {
                    break;
                }
            }
            assert_eq!(rig.shard.segs.ram_free(), 0);
            assert!(!rig.shard.live_data_fits());
            assert!(!rig.shard.keeps_live());
            (rig, n)
        };

        // Cache PUT needing a new RAM_NEW segment.
        let (mut rig, n) = setup();
        let k = format!("sf-{n:06}");
        let id = rig.send(Op::Put {
            class: Class::Cache,
            key: k.into_bytes(),
            value: vec![0x44u8; BIG],
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
        assert_eq!(rig.shard.urgent_evict_failed, None);
        rig.unchecked = false;
        rig.check();

        // Durable PUT needing D0 segment.
        let (mut rig, _) = setup();
        assert_eq!(rig.req(dput(b"dur-sf", &[3u8; 64], 0)), Response::Ok);
        assert_eq!(rig.shard.urgent_evict_failed, None);
        rig.unchecked = false;
        rig.check();
    }

    // Covers SHOULD FIX #1 and #2: at ram_free == 1, hot_left == 0,
    // keeps_live() == true, preview_ram_victim must not charge the reserve
    // segment to durable hot copies (matching append_hot), and append_d0 must
    // refuse to spend the compaction reserve when use_reserve is false.
    #[test]
    fn file_backed_preview_matches_execution_for_durable_hot_copies_and_d0_reserve() {
        use crate::commit::D0Record;
        use crate::consts::RAM_SEGS_MIN_SSD;
        use crate::shard::testkit::{cfg as shard_cfg, dget, dput, D0Rig};

        let mut c = shard_cfg(RAM_SEGS_MIN_SSD);
        c.nbuckets = 2048;
        let mut rig = D0Rig::with(c, 64);
        rig.unchecked = true;

        // Write durable keys into D0 until one D0 segment seals and enters new_area.
        let dval = vec![0x77u8; BIG];
        let mut dn = 0u32;
        while rig.shard.new_area.is_empty() {
            let k = format!("dh-{dn:04}");
            assert_eq!(rig.req(dput(k.as_bytes(), &dval, 0)), Response::Ok);
            dn += 1;
        }
        // Promote ~90 durable keys (freq >= 2) into RAM_HOT via D0 eviction,
        // then bump their freq to >= 1 so they want a hot copy on RAM_HOT eviction.
        let d0_seg = rig.shard.new_area.ids()[0];
        for i in 0..90u32.min(dn) {
            let k = format!("dh-{i:04}");
            for _ in 0..2 {
                assert_eq!(rig.req(dget(k.as_bytes())), Response::Value(dval.clone()));
            }
        }
        let now = rig.now;
        rig.shard
            .evict_urgent(Urgent::Queued(Area::New, d0_seg), now, &mut Vec::new());
        let hot_seg = rig.shard.open_hot.expect("hot copies placed in open_hot");
        // Append a cache record after the durable hot copies into the same RAM_HOT
        // segment (by compacting a single-record RAM_NEW segment).
        let id = rig.send(Op::Put {
            class: Class::Cache,
            key: b"mix-cache".to_vec(),
            value: vec![0x22u8; BIG],
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
        let tmp_new = rig.shard.open_new.take().expect("open_new");
        rig.shard.segs.seal(tmp_new);
        rig.shard
            .walk_urgent_segment(tmp_new, true, now, &mut Vec::new());
        // Seal and queue hot_seg so it has durable hot copies (freq >= 1) + 1 cache record.
        assert_eq!(rig.shard.open_hot, Some(hot_seg));
        rig.shard.open_hot = None;
        rig.shard.evict.compact_hot = false;
        rig.shard.segs.seal(hot_seg);
        rig.shard.queue_ram(Area::Hot, hot_seg);

        // Fill open_d0 so the next BIG durable write requires a new D0 segment
        // (done before filling RAM so ticks inside `rig.req` do not evict RAM).
        let open_d0 = rig
            .shard
            .d0
            .as_ref()
            .and_then(|d| d.open_seg())
            .expect("d0");
        let mut pad = 0u32;
        while SEG_SIZE - rig.shard.segs.meta(open_d0).expect("meta").fill
            >= encoded_len(6, BIG, false)
        {
            let k = format!("p-{pad:04}");
            assert_eq!(rig.req(dput(k.as_bytes(), &dval, 0)), Response::Ok);
            pad += 1;
        }

        // Fill remaining RAM with empty/sparse cache segments until ram_free == 1
        // while keeping live_data_fits() == true and open_hot == None (hot_left == 0).
        let mut cn = 0u32;
        while rig.shard.segs.ram_free() > 1 {
            let k = format!("sp-{cn:05}");
            let id = rig.send(Op::Put {
                class: Class::Cache,
                key: k.into_bytes(),
                value: vec![0x11u8; 256],
                ttl_s: 0,
            });
            assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
            if rig.shard.segs.ram_free() > 1 {
                let s = rig.shard.open_new.take().expect("open_new");
                rig.shard.segs.seal(s);
                rig.shard.queue_ram(Area::New, s);
            }
            cn += 1;
        }
        // Fill open_new to full with tiny dead overwrites so live_data_fits() stays true.
        let open_new = rig.shard.open_new.expect("open_new");
        while SEG_SIZE - rig.shard.segs.meta(open_new).expect("meta").fill
            >= encoded_len(8, BIG, false)
        {
            let id = rig.send(Op::Put {
                class: Class::Cache,
                key: b"fill-key".to_vec(),
                value: vec![0x11u8; BIG],
                ttl_s: 0,
            });
            assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
        }
        assert_eq!(rig.shard.segs.ram_free(), 1);
        assert!(rig.shard.open_hot.is_none());
        assert!(rig.shard.live_data_fits());
        assert_eq!(rig.shard.ram_available(), 0);

        // Check SHOULD FIX #2: append_d0 refuses to consume the compaction reserve
        // when D0 needs a new segment and use_reserve is false.
        let d0_rec = D0Record {
            key: b"d0-res",
            value: &dval,
            expire_at: 0,
            tombstone: false,
        };
        assert!(rig.shard.d0_needs_segment(encoded_len(6, BIG, false)));
        assert_eq!(rig.shard.append_d0(&d0_rec, rig.now, false), None);
        assert_eq!(rig.shard.segs.ram_free(), 1);

        // Force hot_seg to be picked as a victim by making it the cursor (compact = true)
        // and verify preview_ram_victim matches run_ram_eviction (via debug_assert!).
        rig.shard.unqueue(Area::Hot, hot_seg);
        let mut cur = Cursor::new(hot_seg);
        cur.compact = true;
        rig.shard.evict.cursor = Some(cur);

        let id = rig.send(Op::Put {
            class: Class::Cache,
            key: b"trigger".to_vec(),
            value: vec![0x99u8; BIG],
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies(), vec![(id, Response::Ok)]);
        assert_eq!(rig.shard.urgent_evict_failed, None);
        assert!(rig.shard.segs.ram_free() >= 1);
        // The cache record in hot_seg was compacted and survives; durable hot copies
        // reverted to their SSD home without consuming the reserve segment.
        let id = rig.send(Op::Get {
            class: Class::Cache,
            key: b"mix-cache".to_vec(),
        });
        assert_eq!(
            rig.take_replies(),
            vec![(id, Response::Value(vec![0x22u8; BIG]))]
        );
        rig.unchecked = false;
        rig.check();
    }

    #[test]
    fn ram_walk_skips_corrupt_dead_record_crc_but_sweeps_corrupt_live_record() {
        use crate::api::DiskView;
        struct NoDisk;
        impl DiskView for NoDisk {
            fn read_at(&self, _: u64, len: usize) -> Vec<u8> {
                vec![0; len]
            }
            fn is_stable(&self, _: u64, _: usize) -> bool {
                true
            }
        }
        let addr_of = |rig: &Rig, key: &[u8]| -> Addr {
            let h = key_hash_of(rig.shard.cfg.hash_seed, Class::Cache, key);
            rig.shard
                .index
                .candidates(probe_of(h, Class::Cache))
                .iter()
                .next()
                .expect("slot")
                .addr()
        };

        // 1. A corrupted value/CRC on a dead RAM record is skipped without
        // sweeping the segment or losing live siblings.
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"dead-key", b"dead-val-1234567", 0), Response::Ok);
        let dead_addr = addr_of(&rig, b"dead-key");
        assert_eq!(rig.put(b"live-key", b"live-val-1234567", 0), Response::Ok);
        // Make live-key hot so eviction copies it rather than dropping it.
        assert_eq!(
            rig.get(b"live-key"),
            Response::Value(b"live-val-1234567".to_vec())
        );
        assert_eq!(
            rig.get(b"live-key"),
            Response::Value(b"live-val-1234567".to_vec())
        );
        // Overwrite dead-key so its first record becomes dead in the segment,
        // and read the new version twice so eviction promotes it to RAM_HOT too.
        assert_eq!(rig.put(b"dead-key", b"new-dead-val", 0), Response::Ok);
        assert_eq!(
            rig.get(b"dead-key"),
            Response::Value(b"new-dead-val".to_vec())
        );
        assert_eq!(
            rig.get(b"dead-key"),
            Response::Value(b"new-dead-val".to_vec())
        );
        let seg = dead_addr.seg();
        // Flip a byte in the dead record's value payload (breaking its CRC32C).
        let dead_off = dead_addr.offset() as usize;
        if let Some(SegImage::Mutable(buf)) = &mut rig.shard.segs.meta_mut(seg).expect("meta").image
        {
            buf.as_mut_slice()[dead_off + 36] ^= 0xFF;
        }
        // Seal and walk the segment directly.
        rig.shard.open_new = None;
        rig.shard.segs.seal(seg);
        rig.shard.evict.cursor = Some(Cursor::new(seg));
        let mut out = Vec::new();
        let freed = rig.shard.walk_cursor(None, rig.now, &mut out);
        assert_eq!(freed, 1, "segment freed normally without sweeping");
        assert_eq!(
            rig.get(b"live-key"),
            Response::Value(b"live-val-1234567".to_vec()),
            "live sibling survives eviction"
        );
        assert_eq!(
            rig.get(b"dead-key"),
            Response::Value(b"new-dead-val".to_vec())
        );
        assert_eq!(rig.shard.check_invariants(&NoDisk), Ok(()));

        // 2. A corrupted CRC on a live RAM record is still caught and swept.
        let mut rig2 = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig2.put(b"victim", b"payload-bytes-01", 0), Response::Ok);
        let live_addr = addr_of(&rig2, b"victim");
        let seg2 = live_addr.seg();
        let live_off = live_addr.offset() as usize;
        if let Some(SegImage::Mutable(buf)) =
            &mut rig2.shard.segs.meta_mut(seg2).expect("meta").image
        {
            // Flip a byte inside the value so key matches index, then CRC fails.
            buf.as_mut_slice()[live_off + 38] ^= 0xFF;
        }
        rig2.shard.open_new = None;
        rig2.shard.segs.seal(seg2);
        rig2.shard.evict.cursor = Some(Cursor::new(seg2));
        let mut out2 = Vec::new();
        let freed2 = rig2.shard.walk_cursor(None, rig2.now, &mut out2);
        assert_eq!(freed2, 1, "corrupt live segment is swept and freed");
        assert_eq!(rig2.get(b"victim"), Response::NotFound);
        assert_eq!(rig2.shard.check_invariants(&NoDisk), Ok(()));

        // 3. A corrupted key byte on a live RAM record makes index lookup miss
        // during the walk, and finish_cursor catches rec_live != left.len() and sweeps.
        let mut rig3 = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(
            rig3.put(b"key-corrupt", b"payload-bytes-02", 0),
            Response::Ok
        );
        let live_addr3 = addr_of(&rig3, b"key-corrupt");
        let seg3 = live_addr3.seg();
        let live_off3 = live_addr3.offset() as usize;
        if let Some(SegImage::Mutable(buf)) =
            &mut rig3.shard.segs.meta_mut(seg3).expect("meta").image
        {
            // Record header is 32 bytes; key starts at offset + 32.
            buf.as_mut_slice()[live_off3 + 32] ^= 0xFF;
        }
        rig3.shard.open_new = None;
        rig3.shard.segs.seal(seg3);
        rig3.shard.evict.cursor = Some(Cursor::new(seg3));
        let mut out3 = Vec::new();
        let freed3 = rig3.shard.walk_cursor(None, rig3.now, &mut out3);
        assert_eq!(freed3, 1, "key-corrupt live segment is swept and freed");
        assert_eq!(rig3.get(b"key-corrupt"), Response::NotFound);
        assert_eq!(rig3.shard.check_invariants(&NoDisk), Ok(()));
    }
}

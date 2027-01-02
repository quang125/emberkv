//! Cache streams on SSD (`docs/architecture.md` section 11).
//!
//! Cache records leaving RAM are appended to the open buffers of the streams
//! `C0..C7`. A full buffer is closed and becomes one `Write` of the whole
//! segment, without a sync; when RAM runs out, the fullest buffer is closed
//! early. The image stays in RAM until the `WriteDone`, and serves GETs until
//! then: before it, the disk does not hold the records.
//!
//! A written segment whose records have all expired is reclaimed (section
//! 11.2): read whole, walked record by record until no slot points into it,
//! then freed and trimmed. When free segments run short, the oldest written
//! segment goes the same way (section 11.3), but records that were read since
//! they were written are copied to an open buffer first, up to a limit.
//!
//! A C segment in use is in exactly one place: `open`, `writing`, `closed` or
//! `reclaim`.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoBuf, IoError};
use crate::consts::{
    BLOCK, KEY_MIN, LOW_WATER_SLACK, REC_ALIGN, REC_HDR, REINSERT_MAX_PCT, SEG_HDR, SEG_SIZE,
};
use crate::index::Probe;
use crate::io::IoPurpose;
use crate::ops::{key_hash_of, lock_key, probe_of};
use crate::ram::OwnedRec;
use crate::record::{
    decode, encoded_len, walk_segment, RecordCrc, RecordRef, RecordSpec, WalkStop,
};
use crate::segtab::{ssd_offset, SegImage, SegState};
use crate::shard::Shard;
use crate::types::{span_of, ttl_class, Addr, Class, KeyHash, SegId, Slot, Stream, Time};

/// Number of SSD cache streams (`C0`..`C7`).
pub const C_STREAMS: usize = 8;
/// Stream index used for records without expiry, and for all admitted records
/// when `ShardConfig::no_ttl_classes` is set.
pub(crate) const C_NO_EXPIRY: u8 = 7;
/// Length of the shortest record: a segment with less room than this is full.
pub(crate) const REC_MIN: u32 = (REC_HDR + KEY_MIN as u32).next_multiple_of(REC_ALIGN);
/// Most bytes of records copied out of one evicted segment.
pub(crate) const REINSERT_MAX_BYTES: u32 = SEG_SIZE * REINSERT_MAX_PCT / 100;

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
    /// The segment being reclaimed. At most one at a time: its read buffer is
    /// outside `ram_segs`.
    pub(crate) reclaim: Option<CacheReclaim>,
    /// Eviction is on: set with no more than `LOW_WATER` free segments, cleared
    /// above `LOW_WATER + LOW_WATER_SLACK` and when no closed segment is left.
    pub(crate) evicting: bool,
    /// Segments whose slots were removed by a sweep of the index instead of a walk.
    #[cfg(test)]
    pub(crate) sweeps: u64,
}

/// Why a cache segment is reclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimKind {
    /// Every record in it has expired.
    Expired,
    /// SSD segments run short.
    Evict,
}

/// How far the reclaim of a segment is.
#[derive(Debug)]
pub(crate) enum ReclaimPhase {
    /// Waiting for the `ReadDone` of the whole segment.
    Reading,
    /// Walking the records. `next`: offset of the next one; `visited`: records
    /// seen so far; `left`: offsets of the live records whose lock was held.
    Walking {
        buf: AlignedBuf,
        next: u32,
        visited: u32,
        left: BTreeSet<u32>,
    },
    /// The walk is complete; only the records of `left` remain.
    Draining {
        buf: AlignedBuf,
        left: BTreeSet<u32>,
    },
    /// The index was swept instead of the walk, and the lock of some slots was held.
    Sweeping,
}

/// The reclaim of one closed cache segment.
#[derive(Debug)]
pub(crate) struct CacheReclaim {
    pub seg: SegId,
    pub seg_seq: u64,
    pub kind: ReclaimKind,
    /// The segment has been read a second time, or is about to be.
    pub reread: bool,
    /// Bytes reinserted from this segment, both walks together.
    pub reinserted: u32,
    pub phase: ReclaimPhase,
}

/// The part of a `CacheReclaim` that handling one record needs, next to the
/// buffer the record lies in.
struct Handling<'a> {
    seg: SegId,
    kind: ReclaimKind,
    reinserted: &'a mut u32,
    now: Time,
    out: &'a mut Vec<Action>,
}

/// What a step of a reclaim came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// Every record was handled.
    Done,
    /// A `ReadDone`, more budget or the release of a lock is needed.
    Wait,
    /// The walk did not see every record.
    Incomplete,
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
        self.debit_ram_record(addr, Class::Cache);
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
        self.note_index_size();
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
                if self.evict.urgent_evicting || self.ram_available() == 0 {
                    return None;
                }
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
        if !self.segs.meta(seg).is_some_and(|m| m.seg_seq == seg_seq)
            || !self.cstreams.writing.remove(&seg)
        {
            return;
        }
        let dropped = self.segs.drop_image(seg);
        debug_assert!(dropped, "a written C segment must have a frozen image");
        self.close_cache_seg(seg);
    }

    /// Puts a `Sealed` C segment without image into `closed` and, for C0 to C6
    /// with an expiry, into `expiry`.
    pub(crate) fn close_cache_seg(&mut self, seg: SegId) {
        let Some(meta) = self.segs.meta(seg) else {
            return; // The caller has already found or restored the segment.
        };
        debug_assert_eq!(meta.state, SegState::Sealed);
        debug_assert!(matches!(meta.stream, Stream::C(_)) && meta.image.is_none());
        self.cstreams.closed.insert(meta.seg_seq, seg);
        if meta.stream != Stream::C(C_NO_EXPIRY) && meta.max_expire != 0 {
            self.cstreams
                .expiry
                .insert((meta.max_expire, meta.seg_seq, seg));
        }
    }

    /// Drops a running reclaim: its segment goes back with `close_cache_seg`.
    /// Records already handled stay handled.
    pub(crate) fn abandon_reclaim(&mut self) {
        if let Some(reclaim) = self.cstreams.reclaim.take() {
            self.close_cache_seg(reclaim.seg);
        }
    }

    /// Step 3 of `tick` (`docs/architecture.md` section 15): goes on with the
    /// current reclaim and starts the next ones, at most `budget` records in
    /// all. Ends when a segment is being read, the budget is used up, the
    /// records left wait for their locks, or there is nothing to reclaim; so
    /// `reclaim` is `None` afterwards only when nothing is left to do.
    pub(crate) fn cache_reclaim_tick(&mut self, mut budget: u32, now: Time, out: &mut Vec<Action>) {
        loop {
            let current = self.cstreams.reclaim.take();
            let Some(mut current) = current.or_else(|| self.next_reclaim(now, out)) else {
                return;
            };
            let goes_on = match self.reclaim_step(&mut current, &mut budget, now, out) {
                // A slot still points into the segment although every record the
                // walk found was handled: what was read is not what was written.
                Progress::Done if self.live_records(current.seg) == 0 => {
                    self.finish_reclaim(&current, out);
                    true
                }
                Progress::Done | Progress::Incomplete => self.reclaim_failed(current, false, out),
                Progress::Wait => {
                    self.cstreams.reclaim = Some(current);
                    false
                }
            };
            if !goes_on {
                return;
            }
        }
    }

    /// True when the next `tick` can go on with a reclaim: in `Walking`,
    /// `Draining` and `Sweeping`. False in `Reading`, whose `ReadDone` wakes the
    /// shard, and with no reclaim.
    pub(crate) fn cache_reclaim_pending(&self) -> bool {
        let current = self.cstreams.reclaim.as_ref();
        current.is_some_and(|r| !matches!(r.phase, ReclaimPhase::Reading))
    }

    /// A tick can reclaim a segment already under way or start another one.
    pub(crate) fn cache_reclaim_can_act(&self) -> bool {
        self.cache_reclaim_pending()
            || (self.cstreams.reclaim.is_none()
                && !self.cstreams.closed.is_empty()
                && self.segs.ssd_free_counted() <= self.segs.low_water())
    }

    /// The `Read` of `seg` in its use `seg_seq` is over. Ignored unless it is the
    /// one the current reclaim waits for. The walk itself runs in `tick`.
    pub(crate) fn cache_read_done(
        &mut self,
        seg: SegId,
        seg_seq: u64,
        reread: bool,
        result: Result<AlignedBuf, IoError>,
        out: &mut Vec<Action>,
    ) {
        let waiting = self.cstreams.reclaim.take_if(|r| {
            (r.seg, r.seg_seq, r.reread) == (seg, seg_seq, reread)
                && matches!(r.phase, ReclaimPhase::Reading)
        });
        let Some(mut current) = waiting else {
            return;
        };
        let failed = result.is_err();
        let whole = result.ok().filter(|buf| buf.len() == SEG_SIZE as usize);
        let Some(mut buf) = whole else {
            self.reclaim_failed(current, failed, out);
            return;
        };
        // What follows the records may be left of an earlier use (section 7.4).
        let fill = self.segs.meta(seg).map_or(0, |m| m.fill);
        if let Some(rest) = buf.as_mut_slice().get_mut(fill as usize..) {
            rest.fill(0);
        }
        current.phase = ReclaimPhase::Walking {
            buf,
            next: SEG_HDR,
            visited: 0,
            left: BTreeSet::new(),
        };
        self.cstreams.reclaim = Some(current);
    }

    /// Takes the next segment to reclaim out of its place and emits its `Read`:
    /// the closed segment that expires first, once it has expired; else, while
    /// free segments are short, the oldest closed segment.
    fn next_reclaim(&mut self, now: Time, out: &mut Vec<Action>) -> Option<CacheReclaim> {
        self.note_index_size();
        let free = self.segs.ssd_free_counted();
        let low_water = self.segs.low_water();
        if free <= low_water {
            self.cstreams.evicting = true;
        } else if free > low_water + LOW_WATER_SLACK {
            self.cstreams.evicting = false;
        }
        let expired = self.cstreams.expiry.first();
        let (kind, seg_seq, seg) = match expired.filter(|e| e.0 <= now.wall_s) {
            Some(&(_, seg_seq, seg)) => {
                self.cstreams.expiry.pop_first();
                self.cstreams.closed.remove(&seg_seq);
                (ReclaimKind::Expired, seg_seq, seg)
            }
            None if self.cstreams.evicting => {
                let Some((seg_seq, seg)) = self.cstreams.closed.pop_first() else {
                    self.cstreams.evicting = false;
                    return None;
                };
                let max_expire = self.segs.meta(seg).map_or(0, |m| m.max_expire);
                self.cstreams.expiry.remove(&(max_expire, seg_seq, seg));
                (ReclaimKind::Evict, seg_seq, seg)
            }
            None => return None,
        };
        self.read_for_reclaim(seg, seg_seq, false, out);
        Some(CacheReclaim {
            seg,
            seg_seq,
            kind,
            reread: false,
            reinserted: 0,
            phase: ReclaimPhase::Reading,
        })
    }

    /// Emits the `Read` of the whole segment `seg`.
    fn read_for_reclaim(&mut self, seg: SegId, seg_seq: u64, reread: bool, out: &mut Vec<Action>) {
        self.stats.ssd_reads_bg += 1;
        let io = self.io.alloc(IoPurpose::CacheRead {
            seg,
            seg_seq,
            reread,
        });
        out.push(Action::Read {
            io,
            offset: ssd_offset(seg, 0),
            len: SEG_SIZE,
        });
    }

    /// Goes on with `current`. Each record looked at costs one unit of `budget`.
    /// The buffer of `current` holds the record while `self` copies it, so
    /// `current` is not in `cstreams.reclaim` meanwhile.
    fn reclaim_step(
        &mut self,
        current: &mut CacheReclaim,
        budget: &mut u32,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Progress {
        let seg = current.seg;
        let mut handling = Handling {
            seg,
            kind: current.kind,
            reinserted: &mut current.reinserted,
            now,
            out,
        };
        // Four bytes: `self` is changed while a record is held.
        let crc = self.segs.record_crc().clone();
        match &mut current.phase {
            ReclaimPhase::Reading => Progress::Wait,
            ReclaimPhase::Walking {
                buf,
                next,
                visited,
                left,
            } => loop {
                let mut found = None;
                let stop = walk_segment(buf.as_slice(), *next, &crc, |at, rec| {
                    found = Some((at, rec));
                    false
                });
                let (WalkStop::Stopped { offset }, Some((at, rec))) = (stop, found) else {
                    // A `total_len` read as 0 ends the walk without an error, so
                    // the count is needed as well.
                    let rec_total = self.segs.meta(seg).map_or(0, |m| m.rec_total);
                    if stop != WalkStop::End || *visited != rec_total {
                        return Progress::Incomplete;
                    }
                    if left.is_empty() {
                        return Progress::Done;
                    }
                    let walked = std::mem::replace(&mut current.phase, ReclaimPhase::Reading);
                    if let ReclaimPhase::Walking { buf, left, .. } = walked {
                        current.phase = ReclaimPhase::Draining { buf, left };
                    }
                    return Progress::Wait;
                };
                if *budget == 0 {
                    return Progress::Wait;
                }
                *budget -= 1;
                *visited = visited.saturating_add(1);
                *next = offset;
                if !self.reclaim_record(&mut handling, at, &rec) {
                    left.insert(at);
                }
            },
            ReclaimPhase::Draining { buf, left } => {
                left.retain(|&at| {
                    if *budget == 0 {
                        return true;
                    }
                    *budget -= 1;
                    let rec = record_at(buf.as_slice(), at, &crc);
                    rec.is_some_and(|rec| !self.reclaim_record(&mut handling, at, &rec))
                });
                if left.is_empty() {
                    Progress::Done
                } else {
                    Progress::Wait
                }
            }
            ReclaimPhase::Sweeping => {
                if self.sweep_segment(seg).is_empty() {
                    Progress::Done
                } else {
                    Progress::Wait
                }
            }
        }
    }

    /// Handles the record `rec` found at offset `at` of the segment: one that no
    /// slot points at is garbage, any other loses its slot, unless eviction
    /// copies it. False, with nothing changed, when the lock of its slot is held
    /// (INV-24).
    fn reclaim_record(
        &mut self,
        handling: &mut Handling<'_>,
        at: u32,
        rec: &RecordRef<'_>,
    ) -> bool {
        let Some(addr) = Addr::new(handling.seg, at) else {
            return true; // Not reached: a record starts within the segment.
        };
        let h = key_hash_of(self.cfg.hash_seed, rec.class, rec.key);
        let probe = probe_of(h, rec.class);
        let slots = self.index.candidates(probe);
        let Some(slot) = slots.iter().find(|s| s.addr() == addr) else {
            return true;
        };
        let lock = lock_key(h.bucket(self.cfg.nbuckets), h.tag(), rec.class);
        if self.locks.is_held(lock) {
            return false;
        }
        let evicting = handling.kind == ReclaimKind::Evict;
        if !evicting || !self.reinsert(handling, probe, slot, rec) {
            self.unlink(probe, addr);
        }
        true
    }

    /// Copies the live record `rec` of an evicted segment, at which `slot`
    /// points, to the stream of the time it has left, and its slot with it. Its
    /// lock is free. False, with the slot unchanged, when the record is not worth
    /// it, `REINSERT_MAX_BYTES` would be exceeded or no segment can be had. Such a
    /// record did not leave RAM: the filter and the `ram_drop_*` counters are not
    /// for it.
    fn reinsert(
        &mut self,
        handling: &mut Handling<'_>,
        probe: Probe,
        slot: Slot,
        rec: &RecordRef<'_>,
    ) -> bool {
        let now = handling.now;
        if rec.tombstone {
            return false;
        }
        // One lower with every copy, so a record nobody reads is not copied for ever.
        let Some(freq) = slot.freq().checked_sub(1) else {
            return false;
        };
        // `None` for an expired record as well.
        let Some(target) = self.cache_ttl_class(rec.expire_at, now.wall_s) else {
            return false;
        };
        let total_len = encoded_len(rec.key.len(), rec.value.len(), false);
        let reinserted = handling.reinserted.saturating_add(total_len);
        if reinserted > REINSERT_MAX_BYTES {
            return false;
        }
        let spec = RecordSpec {
            lsn: 0,
            epoch: self.epoch,
            expire_at: rec.expire_at,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: rec.key,
            value: rec.value,
        };
        let Some(new) = self.append_cache(target, &spec, now, handling.out) else {
            return false;
        };
        let old = slot.addr();
        self.index
            .replace(probe, old, new, span_of(new.offset(), total_len));
        self.index.set_freq(probe, new, freq);
        self.lower_live(old.seg());
        self.raise_live(new.seg());
        *handling.reinserted = reinserted;
        self.stats.cseg_reinsert_bytes += u64::from(total_len);
        true
    }

    /// A `Read` or the walk of what it brought did not give every record of
    /// `current` (section 7.4); `io_error` when the `ReadDone` carried an error.
    /// The first time the segment is read again. The second time its slots are
    /// removed by a sweep of the index. True when the segment was freed.
    fn reclaim_failed(
        &mut self,
        mut current: CacheReclaim,
        io_error: bool,
        out: &mut Vec<Action>,
    ) -> bool {
        let seg = current.seg;
        if !current.reread {
            self.stats.read_retries += 1;
            self.read_for_reclaim(seg, current.seg_seq, true, out);
            current.reread = true;
            current.phase = ReclaimPhase::Reading;
            self.cstreams.reclaim = Some(current);
            return false;
        }
        if io_error {
            self.stats.err_read += 1;
        } else {
            self.stats.err_corrupt += 1;
        }
        #[cfg(test)]
        {
            self.cstreams.sweeps += 1;
        }
        if self.sweep_segment(seg).is_empty() {
            self.finish_reclaim(&current, out);
            return true;
        }
        current.phase = ReclaimPhase::Sweeping;
        self.cstreams.reclaim = Some(current);
        false
    }

    /// No slot points into the segment any more: frees it and emits its `Trim`.
    fn finish_reclaim(&mut self, done: &CacheReclaim, out: &mut Vec<Action>) {
        let freed = self.segs.free_ssd(done.seg);
        debug_assert!(freed, "a reclaimed C segment is Sealed without an image");
        if !freed {
            return; // Not reached.
        }
        self.stats.segs_freed += 1;
        match done.kind {
            ReclaimKind::Expired => self.stats.cseg_freed_expired += 1,
            ReclaimKind::Evict => self.stats.cseg_freed_evicted += 1,
        }
        out.push(Action::Trim {
            offset: ssd_offset(done.seg, 0),
            len: u64::from(SEG_SIZE),
        });
    }

    /// `rec_live` of `seg`: exact for a cache segment, which no hot copy names.
    fn live_records(&self, seg: SegId) -> u32 {
        self.segs.meta(seg).map_or(0, |m| m.rec_live)
    }
}

/// The record at offset `at` of the segment `bytes`; `None` when it is not valid.
fn record_at<'a>(bytes: &'a [u8], at: u32, crc: &RecordCrc) -> Option<RecordRef<'a>> {
    let rest = bytes.get(at as usize..)?;
    decode(rest, SEG_SIZE.saturating_sub(at), crc).ok()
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

    // INV-7 (T-5.5): `rec_live` of a cache segment is the number of slots that point into it,
    // in the full check and in the quick one.
    #[test]
    fn a_wrong_rec_live_of_a_cache_segment_is_inv_7() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(cput(b"k1", b"val1", 3_600)), Response::Ok);
        assert_eq!(rig.req(cget(b"k1")), Response::Value(b"val1".to_vec()));
        let seg = seal_open_new(&mut rig);
        evict_now(&mut rig, Area::New, seg);
        let c1 = rig.shard.cstreams().open_seg(1).expect("C1 open");
        rig.check();
        for wrong in [0, 2] {
            rig.shard.segs.meta_mut(c1).expect("C1").rec_live = wrong;
            for result in [
                rig.shard.check_invariants(&rig.disk),
                rig.shard.check_quick(&rig.disk),
            ] {
                let e = result.expect_err("a wrong rec_live is found");
                assert!(e.starts_with("INV-7: cache segment"), "{e}");
            }
        }
        rig.shard.segs.meta_mut(c1).expect("C1").rec_live = 1;
        rig.check();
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

    // Acceptance 5a: no free SSD segment above RESERVE_CACHE -> dropped with ram_drop_no_space.
    #[test]
    fn ac5_no_ssd_above_reserve_cache_drops_with_no_space() {
        // 19 SSD segments: D0 reserves 1, leaving exactly `reserve_cache()` (18) free.
        let mut rig = D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 19);
        let reserve = rig.shard.segs.reserve_cache();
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
    pub(super) const TTL_C1: u32 = 3_600;

    /// A record of a test: key, value, TTL.
    pub(super) type Rec<'a> = (&'a [u8], &'a [u8], u32);

    pub(super) fn cput(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
        Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s,
        }
    }

    pub(super) fn cget(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    pub(super) fn cdel(key: &[u8]) -> Op {
        Op::Delete {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    pub(super) fn value_of(v: &[u8]) -> Response {
        Response::Value(v.to_vec())
    }

    fn probe(key: &[u8]) -> Probe {
        probe_of(key_hash_of(SEED, Class::Cache, key), Class::Cache)
    }

    /// The slots of the probe of `key`, in traversal order.
    pub(super) fn slots(rig: &D0Rig, key: &[u8]) -> Vec<Slot> {
        rig.shard.index.candidates(probe(key)).iter().collect()
    }

    /// The one slot of the probe of `key`.
    pub(super) fn slot(rig: &D0Rig, key: &[u8]) -> Slot {
        let found = slots(rig, key);
        assert_eq!(found.len(), 1, "{found:?}");
        found[0]
    }

    pub(super) fn live(rig: &D0Rig, seg: SegId) -> u32 {
        rig.shard.segs.meta(seg).expect("in use").rec_live
    }

    pub(super) fn stats(rig: &D0Rig) -> Stats {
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
    pub(super) fn now(rig: &mut D0Rig, op: Op) -> Response {
        let id = rig.send(op);
        let mut replies = rig.take_replies();
        assert_eq!(replies.len(), 1, "{replies:?}");
        let (of, resp) = replies.remove(0);
        assert_eq!(of, id);
        resp
    }

    /// `n` cache keys with the same bucket and tag.
    pub(super) fn colliding(n: usize) -> Vec<Vec<u8>> {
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
    pub(super) fn fill_c(rig: &mut D0Rig, class: u8, leave: u32) -> SegId {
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
    pub(super) fn admit(rig: &mut D0Rig, recs: &[Rec]) {
        for &(key, value, ttl_s) in recs {
            assert_eq!(now(rig, cput(key, value, ttl_s)), Response::Ok);
            assert_eq!(now(rig, cget(key)), value_of(value));
        }
        evict_new(rig);
    }

    /// Closes every open C buffer early. The writes stay in flight.
    pub(super) fn flush_all(rig: &mut D0Rig) {
        let mut out = Vec::new();
        while rig.shard.flush_fullest_open_cache(&mut out) {}
        rig.take_actions(out);
    }

    /// A rig with the records on the SSD only.
    pub(super) fn cold_rig(recs: &[Rec]) -> D0Rig {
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
        // 20 SSD segments, one of them reserved by D0: one above the reserve.
        let mut rig = D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 20);
        let seg = fill_c(&mut rig, 1, 2_000);
        assert_eq!(rig.shard.segs.ssd_free(), rig.shard.segs.reserve_cache());
        admit(&mut rig, &[(b"k", &[3; 3_000], TTL_C1)]);
        assert_eq!(slots(&rig, b"k"), []);
        assert_eq!(stats(&rig).ram_drop_no_space, 1);
        assert_eq!(rig.shard.cstreams.open, [None; C_STREAMS]);
        assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([seg]));
        assert_eq!(writes(&rig).len(), 1);
        // Without a tick: so short of space, the next one evicts the segment.
        let io = rig.io.pop_front().expect("the write");
        let done = rig.complete(io);
        rig.event(done);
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
    // and its slot goes. A record that lives longer keeps the segment.
    #[test]
    fn a_cache_record_that_expires_during_the_read_is_a_miss() {
        let mut rig = cold_rig(&[(b"k", b"v", 700), (b"later", b"l", 900)]);
        let seg = slot(&rig, b"k").addr().seg();
        rig.send(cget(b"k"));
        rig.now = at(rig.now.wall_s + 700);
        rig.settle();
        assert_eq!(rig.take_replies()[0].1, Response::NotFound);
        assert_eq!((slots(&rig, b"k").len(), live(&rig, seg)), (0, 1));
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
    pub(super) fn trace(rig: &D0Rig) -> String {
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
        // Exercise the ordinary eviction path with a full RAM budget.
        rig.shard.evict.keep_off = true;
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
        // Exercise the ordinary eviction path with a full RAM budget.
        rig.shard.evict.keep_off = true;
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
        // Exercise the ordinary eviction path with a full RAM budget.
        rig.shard.evict.keep_off = true;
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

    #[test]
    fn shutdown_waits_for_the_cold_get_and_the_cache_write() {
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C1)]);
        admit(&mut rig, &[(b"w", b"w", TTL_C1)]);
        flush_all(&mut rig);
        let id = rig.send(cget(b"k"));
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(rig.step_at(1), "the read");
        assert_eq!(rig.take_replies(), [(id, value_of(b"v"))]);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert_eq!(rig.io.len(), 1, "the cache write is still out");
        assert!(rig.others.is_empty());
        rig.settle();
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

#[cfg(test)]
mod reclaim_tests {
    use super::write_tests::*;
    use super::*;
    use crate::api::{Event, Machine, Phase, Response};
    use crate::consts::{RAM_SEGS_MIN_SSD, TICK_BUDGET, TICK_WAKE_NS};
    use crate::record::encode;
    use crate::shard::testkit::*;
    use crate::types::Slot;

    /// A TTL of class C0.
    const TTL_C0: u32 = 700;

    /// One tick; returns whether it asked to be woken.
    fn tick_wakes(rig: &mut D0Rig) -> bool {
        let mut out = Vec::new();
        Machine::tick(&mut rig.shard, rig.now, &mut out);
        let mono_ns = rig.now.mono_ns + TICK_WAKE_NS;
        let mut wakes = false;
        for a in &out {
            if let Action::WakeAt { mono_ns: asked } = a {
                assert_eq!(*asked, mono_ns);
                wakes = true;
            }
        }
        rig.take_actions(out);
        wakes
    }

    /// Ends the I/O at position `at` of the queue without a tick.
    fn end_io(rig: &mut D0Rig, at: usize) {
        let io = rig.io.remove(at).expect("an I/O");
        let ev = rig.complete(io);
        rig.event(ev);
    }

    /// Ends the read at position `at` of the queue with `result`, without a tick.
    fn end_read(rig: &mut D0Rig, at: usize, result: Result<AlignedBuf, IoError>) {
        let Some(Io::Read { io, .. }) = rig.io.remove(at) else {
            panic!("no read at position {at}");
        };
        rig.event(Event::ReadDone { io, result });
    }

    /// What the disk holds of `seg`.
    fn whole(rig: &D0Rig, seg: SegId) -> AlignedBuf {
        rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE)
    }

    /// The `Trim` of the whole segment `seg`, as `others` shows it.
    fn trim_of(seg: SegId) -> String {
        let offset = ssd_offset(seg, 0);
        format!("Trim {{ offset: {offset}, len: {SEG_SIZE} }}")
    }

    /// What the shard emitted besides I/O with a completion, replies and wake-ups.
    fn others(rig: &D0Rig) -> Vec<String> {
        rig.others.iter().map(|a| format!("{a:?}")).collect()
    }

    /// The segment of the one slot of the probe of `key`.
    fn seg_of(rig: &D0Rig, key: &[u8]) -> SegId {
        slot(rig, key).addr().seg()
    }

    fn is_free(rig: &D0Rig, seg: SegId) -> bool {
        rig.shard.segs.meta(seg).is_none()
    }

    /// Every slot that points into `seg`.
    fn slots_into(rig: &D0Rig, seg: SegId) -> Vec<Slot> {
        let mut found = Vec::new();
        rig.shard.index.for_each_slot(|_, s| {
            if s.addr().seg() == seg {
                found.push(s);
            }
        });
        found
    }

    fn small_keys(n: u32) -> Vec<Vec<u8>> {
        (0..n).map(|i| i.to_le_bytes().to_vec()).collect()
    }

    /// `seg` was freed, the only one so far, by one `Trim`; nothing points into it.
    fn assert_freed(rig: &D0Rig, seg: SegId) {
        assert!(is_free(rig, seg));
        assert_eq!(slots_into(rig, seg), []);
        assert_eq!(others(rig), [trim_of(seg)]);
        assert_eq!(phase_of(rig), "none");
        let s = stats(rig);
        assert_eq!((s.cseg_freed_expired, s.segs_freed), (1, 1));
        rig.check();
    }

    fn phase_of(rig: &D0Rig) -> &'static str {
        match rig.shard.cstreams.reclaim.as_ref().map(|r| &r.phase) {
            None => "none",
            Some(ReclaimPhase::Reading) => "reading",
            Some(ReclaimPhase::Walking { .. }) => "walking",
            Some(ReclaimPhase::Draining { .. }) => "draining",
            Some(ReclaimPhase::Sweeping) => "sweeping",
        }
    }

    // Acceptance 1. The latest expiry counts, and there is plenty of free space.
    #[test]
    fn an_expired_segment_costs_one_read_and_one_trim() {
        let recs: [Rec; 3] = [(b"a", b"1", 650), (b"b", b"2", TTL_C0), (b"c", b"3", 610)];
        let mut rig = cold_rig(&recs);
        let seg = seg_of(&rig, b"a");
        let start = rig.now.wall_s;
        let free = rig.shard.segs.ssd_free();
        let before = stats(&rig);
        rig.now = at(start + TTL_C0 - 1);
        assert!(!tick_wakes(&mut rig), "nobody waits for a future expiry");
        assert!(rig.io.is_empty(), "one record is still alive");

        rig.now = at(start + TTL_C0);
        assert!(!tick_wakes(&mut rig), "the ReadDone wakes the shard");
        let reads = rig.reads();
        assert_eq!((reads.len(), rig.io.len()), (1, 1));
        assert_eq!((reads[0].1, reads[0].2), (ssd_offset(seg, 0), SEG_SIZE));
        assert_eq!(slots_into(&rig, seg).len(), 3);
        assert!(!is_free(&rig, seg));

        end_io(&mut rig, 0);
        assert_eq!(slots_into(&rig, seg).len(), 3, "the walk runs in tick");
        assert!(!tick_wakes(&mut rig));
        assert_freed(&rig, seg);
        assert!(rig.io.is_empty(), "no Write");
        assert_eq!(rig.shard.segs.ssd_free(), free + 1);
        let s = stats(&rig);
        assert_eq!(s.ssd_reads_bg, 1);
        assert_eq!(s.ssd_bytes_c, before.ssd_bytes_c);
        assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (0, 0, 0));
        assert_eq!(rig.shard.cstreams.sweeps, 0);
        for key in [b"a", b"b", b"c"] {
            assert_eq!(now(&mut rig, cget(key)), Response::NotFound);
        }

        // A segment without a live record goes the same way, and not before.
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C0)]);
        let seg = seg_of(&rig, b"k");
        assert_eq!(now(&mut rig, cdel(b"k")), Response::Ok);
        assert!(!tick_wakes(&mut rig));
        assert!(rig.io.is_empty() && !is_free(&rig, seg));
        rig.now = at(rig.now.wall_s + TTL_C0);
        rig.settle();
        assert_freed(&rig, seg);
    }

    // Acceptance 2, also with records that have an expiry.
    #[test]
    fn a_segment_of_c7_never_expires() {
        for no_ttl_classes in [false, true] {
            let mut c = cfg(RAM_SEGS_MIN_SSD);
            c.no_ttl_classes = no_ttl_classes;
            let mut rig = D0Rig::with(c, SSD_SEGS);
            let ttl_s = if no_ttl_classes { TTL_C0 } else { 0 };
            admit(&mut rig, &[(b"k", b"v", ttl_s)]);
            flush_all(&mut rig);
            rig.settle();
            let seg = seg_of(&rig, b"k");
            let meta = rig.shard.segs.meta(seg).expect("in use");
            assert_eq!(meta.stream, Stream::C(C_NO_EXPIRY));
            assert_eq!(meta.max_expire != 0, no_ttl_classes);
            rig.now = at(u32::MAX - 1);
            for _ in 0..3 {
                assert!(!tick_wakes(&mut rig));
            }
            assert!(rig.io.is_empty() && rig.others.is_empty());
            assert_eq!(slots_into(&rig, seg).len(), 1);
            assert_eq!(rig.shard.cstreams.closed.len(), 1);
        }
    }

    // Acceptance 3: not while it is open or its `Write` is out, and not freed
    // while its own `Read` is.
    #[test]
    fn a_segment_with_io_in_flight_is_not_reclaimed() {
        let mut rig = D0Rig::new();
        admit(&mut rig, &[(b"k", b"v", TTL_C0)]);
        let seg = seg_of(&rig, b"k");
        rig.now = at(rig.now.wall_s + 10 * TTL_C0);
        let idle = |rig: &mut D0Rig| {
            for _ in 0..3 {
                assert!(!tick_wakes(rig));
            }
            assert!(rig.reads().is_empty());
            assert!(!is_free(rig, seg));
        };
        idle(&mut rig);
        flush_all(&mut rig);
        assert_eq!(rig.io.len(), 1);
        idle(&mut rig);

        end_io(&mut rig, 0);
        for _ in 0..3 {
            assert!(!tick_wakes(&mut rig));
            let reads = rig.reads();
            assert_eq!((reads.len(), rig.io.len()), (1, 1));
            assert_eq!((reads[0].1, reads[0].2), (ssd_offset(seg, 0), SEG_SIZE));
            assert!(!is_free(&rig, seg) && rig.others.is_empty());
        }
        rig.settle();
        assert_freed(&rig, seg);
    }

    // Acceptance 4.
    #[test]
    fn a_long_segment_takes_several_ticks() {
        for n in [TICK_BUDGET + 1, 2 * TICK_BUDGET, 2 * TICK_BUDGET + 88] {
            let keys = small_keys(n);
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &b""[..], TTL_C0)).collect();
            let mut rig = cold_rig(&recs);
            let seg = seg_of(&rig, &keys[0]);
            rig.now = at(rig.now.wall_s + TTL_C0);
            rig.tick();
            end_io(&mut rig, 0);
            let mut left = n;
            while left > TICK_BUDGET {
                assert!(tick_wakes(&mut rig), "{left} records left");
                left -= TICK_BUDGET;
                assert_eq!(slots_into(&rig, seg).len(), left as usize);
                assert_eq!(phase_of(&rig), "walking");
                assert!(!is_free(&rig, seg));
            }
            assert!(!tick_wakes(&mut rig));
            assert_freed(&rig, seg);
            assert_eq!(stats(&rig).ssd_reads_bg, 1);
        }
    }

    // Acceptance 5: the same place, used again by a cache stream and then by D0.
    // `D0Rig` refuses a block written twice without a `Trim` between.
    #[test]
    fn a_freed_segment_is_used_again() {
        let mut rig = cold_rig(&[(b"old", b"1", TTL_C0), (b"both", b"2", TTL_C0)]);
        let seg = seg_of(&rig, b"old");
        let first_use = rig.shard.segs.meta(seg).expect("in use").seg_seq;
        rig.now = at(rig.now.wall_s + TTL_C0);
        rig.settle();
        assert_freed(&rig, seg);

        // The same offsets hold other records now.
        admit(&mut rig, &[(b"new", b"3", TTL_C0), (b"both", b"4", TTL_C0)]);
        flush_all(&mut rig);
        rig.settle();
        assert_eq!(seg_of(&rig, b"new"), seg);
        let second_use = rig.shard.segs.meta(seg).expect("in use").seg_seq;
        assert_ne!(second_use, first_use);
        assert_eq!(slots_into(&rig, seg).len(), 2);
        assert_eq!(rig.req(cget(b"old")), Response::NotFound);
        assert_eq!(rig.req(cget(b"new")), value_of(b"3"));
        assert_eq!(rig.req(cget(b"both")), value_of(b"4"));

        rig.now = at(rig.now.wall_s + TTL_C0);
        rig.settle();
        assert_eq!(others(&rig), [trim_of(seg), trim_of(seg)]);
        assert!(is_free(&rig, seg));
        let mut fills = 0;
        while rig.shard.segs.meta(seg).is_none_or(|m| m.fill == 0) {
            fills += 1;
            assert!(fills < 1_000, "D0 does not take the segment");
            let key = [b"d", &u32::to_le_bytes(fills)[..]].concat();
            assert_eq!(rig.req(dput(&key, &[9; 8_000], 0)), Response::Ok);
        }
        let meta = rig.shard.segs.meta(seg).expect("in use");
        assert_eq!(meta.stream, Stream::D0);
        assert_eq!(rig.others.len(), 2);
    }

    /// Makes the closed segment `seg` the one to reclaim, whatever its records say.
    fn expire_now(rig: &mut D0Rig, seg: SegId) {
        let seg_seq = rig.shard.segs.meta(seg).expect("in use").seg_seq;
        rig.shard.cstreams.expiry.retain(|e| e.2 != seg);
        rig.shard.cstreams.expiry.insert((1, seg_seq, seg));
        rig.tick();
        assert_eq!(phase_of(rig), "reading");
    }

    // Acceptance 6 (INV-24). The key of the GET and one that shares its lock stay;
    // the others go. The GET gets its value although the walk met its record.
    #[test]
    fn a_record_behind_a_held_lock_waits_for_the_reply() {
        let keys = colliding(2);
        let recs: [Rec; 4] = [
            (b"x", b"x", TTL_C0),
            (&keys[0], b"0", TTL_C0),
            (b"y", b"y", TTL_C0),
            (&keys[1], b"1", TTL_C0),
        ];
        let mut rig = cold_rig(&recs);
        let seg = seg_of(&rig, b"x");
        let id = rig.send(cget(&keys[1]));
        assert_eq!(rig.reads().len(), 1);
        expire_now(&mut rig, seg);
        assert_eq!(rig.reads().len(), 2);
        let held = slots(&rig, &keys[0]);
        assert_eq!(held.len(), 2);

        end_io(&mut rig, 1);
        for _ in 0..3 {
            assert!(tick_wakes(&mut rig), "the lock is looked at again");
            assert_eq!(phase_of(&rig), "draining");
            assert_eq!(slots(&rig, &keys[0]), held);
            assert_eq!(slots_into(&rig, seg).len(), 2);
            assert_eq!(live(&rig, seg), 2);
            assert!(!is_free(&rig, seg) && rig.others.is_empty());
        }
        // The value comes, maybe after a read of the other key.
        while rig.replies.is_empty() {
            assert_eq!(slots_into(&rig, seg).len(), 2);
            end_io(&mut rig, 0);
            assert_eq!(phase_of(&rig), "draining");
        }
        assert_eq!(rig.take_replies(), [(id, value_of(b"1"))]);
        assert_eq!(slots_into(&rig, seg).len(), 2, "only a tick reclaims");
        assert!(!tick_wakes(&mut rig));
        assert_freed(&rig, seg);
        assert_eq!(stats(&rig).ssd_reads_bg, 1);
    }

    // Acceptance 6: by the time the lock is free, the slot may be gone, or point
    // at a record elsewhere, which stays.
    #[test]
    fn a_drained_record_may_have_gone_or_moved() {
        // Expired while the GET waited: the GET drops the slot itself.
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C0)]);
        let seg = seg_of(&rig, b"k");
        rig.send(cget(b"k"));
        rig.now = at(rig.now.wall_s + TTL_C0);
        rig.tick();
        end_io(&mut rig, 1);
        assert!(tick_wakes(&mut rig));
        assert_eq!(phase_of(&rig), "draining");
        let put = rig.send(cput(b"k", b"new", 0));
        assert!(rig.replies.is_empty(), "the PUT waits for the GET");
        assert_eq!(slots_into(&rig, seg).len(), 1);
        end_io(&mut rig, 0);
        let replies = rig.take_replies();
        assert_eq!(replies[0].1, Response::NotFound);
        assert_eq!(replies[1], (put, Response::Ok));
        assert!(!tick_wakes(&mut rig));
        assert_freed(&rig, seg);
        assert_eq!(rig.req(cget(b"k")), value_of(b"new"));

        // Moved to the hot area by the GET.
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C0)]);
        let seg = seg_of(&rig, b"k");
        assert_eq!(rig.req(cget(b"k")), value_of(b"v"));
        rig.send(cget(b"k"));
        expire_now(&mut rig, seg);
        end_io(&mut rig, 1);
        assert!(tick_wakes(&mut rig));
        end_io(&mut rig, 0);
        assert_eq!(rig.take_replies()[0].1, value_of(b"v"));
        assert_eq!(live(&rig, seg), 0);
        assert!(!tick_wakes(&mut rig));
        assert_freed(&rig, seg);
        assert_eq!(rig.req(cget(b"k")), value_of(b"v"));
    }

    // Acceptance 4 and 6: draining costs budget too.
    #[test]
    fn draining_respects_the_budget() {
        let keys = small_keys(20);
        let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &b""[..], TTL_C0)).collect();
        let mut rig = cold_rig(&recs);
        let seg = seg_of(&rig, &keys[0]);
        let gets = keys.iter().map(|k| rig.send(cget(k))).count();
        assert_eq!(rig.reads().len(), gets, "no two share a lock");
        expire_now(&mut rig, seg);
        end_io(&mut rig, gets);
        assert!(tick_wakes(&mut rig));
        assert_eq!(phase_of(&rig), "draining");
        while !rig.io.is_empty() {
            end_io(&mut rig, 0);
        }
        assert_eq!(slots_into(&rig, seg).len(), 20);
        for left in [13, 6, 0] {
            let mut out = Vec::new();
            rig.shard.cache_reclaim_tick(7, rig.now, &mut out);
            assert_eq!(rig.shard.cache_reclaim_pending(), left > 0);
            assert_eq!(slots_into(&rig, seg).len(), left);
            rig.take_actions(out);
        }
        rig.tick();
        assert_freed(&rig, seg);
    }

    // Acceptance 7, first part: a segment written early, over whole blocks of
    // valid records of an earlier use that no `Trim` removed.
    #[test]
    fn records_of_an_earlier_use_behind_fill_are_not_walked() {
        let mut rig = D0Rig::new();
        let first = fill_c(&mut rig, 0, 0);
        rig.settle();
        let old = whole(&rig, first).as_slice().to_vec();
        admit(
            &mut rig,
            &[(b"a", &[1; 3_000], TTL_C0), (b"b", b"2", TTL_C0)],
        );
        let seg = seg_of(&rig, b"a");
        assert_ne!(seg, first);
        flush_all(&mut rig);
        rig.settle();
        let meta = rig.shard.segs.meta(seg).expect("in use");
        let (fill, flushed, max_expire) = (meta.fill, meta.flushed, meta.max_expire);
        assert!(fill < flushed && flushed < SEG_SIZE);
        // The first of the old records starts right behind what was written.
        let from = SEG_HDR as usize;
        let room = (SEG_SIZE - flushed) as usize;
        rig.disk
            .poke(ssd_offset(seg, flushed), &old[from..from + room]);
        let mut seen = 0;
        let crc = rig.shard.segs.record_crc();
        walk_segment(whole(&rig, seg).as_slice(), SEG_HDR, crc, |_, _| {
            seen += 1;
            true
        });
        assert!(seen > 2, "the walk would find the old records");

        rig.now = at(max_expire);
        rig.settle();
        assert_freed(&rig, seg);
        let s = stats(&rig);
        assert_eq!((s.ssd_reads_bg, s.read_retries), (1, 0));
        assert_eq!((s.err_corrupt, rig.shard.cstreams.sweeps), (0, 0));
    }

    /// Records of `reading_rig`, each 2 048 bytes long.
    const RECS: u32 = 12;
    const REC_LEN: u32 = 2_048;
    /// The value of each: zeros, where a walk that lost its way may land.
    const REC_VALUE: [u8; (REC_LEN - REC_HDR) as usize - 4] = [0; _];

    /// A rig whose one closed segment is being read to be reclaimed.
    fn reading_rig() -> (D0Rig, SegId, Vec<Vec<u8>>) {
        let keys = small_keys(RECS);
        let recs: Vec<Rec> = keys
            .iter()
            .map(|k| (&k[..], &REC_VALUE[..], TTL_C0))
            .collect();
        let mut rig = cold_rig(&recs);
        let seg = seg_of(&rig, &keys[0]);
        rig.now = at(rig.now.wall_s + TTL_C0);
        rig.tick();
        assert_eq!(phase_of(&rig), "reading");
        (rig, seg, keys)
    }

    /// What a read of the segment may bring that is no use.
    #[derive(Clone, Copy, Debug)]
    enum Bad {
        Error,
        /// A bit of the value of record 5.
        Flipped,
        /// The `total_len` of record 2 is 0.
        Missing,
        Short,
        Long,
        Noise,
        Zeros,
        /// As many valid records, of other keys.
        Other,
    }

    const EVERY_BAD: [Bad; 8] = [
        Bad::Error,
        Bad::Flipped,
        Bad::Missing,
        Bad::Short,
        Bad::Long,
        Bad::Noise,
        Bad::Zeros,
        Bad::Other,
    ];

    fn bad_read(rig: &D0Rig, seg: SegId, bad: Bad) -> Result<AlignedBuf, IoError> {
        let at = |rec: u32| (SEG_HDR + rec * REC_LEN) as usize;
        let mut buf = whole(rig, seg);
        let bytes = buf.as_mut_slice();
        match bad {
            Bad::Error => return Err(IoError::Os(5)),
            Bad::Flipped => bytes[at(5) + 100] ^= 1,
            Bad::Missing => bytes[at(2) + 4..at(2) + 8].fill(0),
            Bad::Short => return Ok(rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE - BLOCK)),
            Bad::Long => return Ok(rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE + BLOCK)),
            Bad::Noise => {
                let mut x = 0x9E37_79B9_7F4A_7C15u64;
                for b in bytes {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    *b = x as u8;
                }
            }
            Bad::Zeros => bytes.fill(0),
            Bad::Other => {
                for i in 0..RECS {
                    let spec = RecordSpec {
                        lsn: 0,
                        epoch: EPOCH,
                        expire_at: 1,
                        class: Class::Cache,
                        tombstone: false,
                        home: None,
                        key: &(1_000 + i).to_le_bytes(),
                        value: &REC_VALUE,
                    };
                    let crc = rig.shard.segs.record_crc();
                    encode(&spec, crc, &mut bytes[at(i)..at(i + 1)]);
                }
            }
        }
        Ok(buf)
    }

    // Acceptance 7, second part: a walk that ends without an error, but short.
    #[test]
    fn a_walk_that_misses_a_record_is_repeated_once() {
        let (mut rig, seg, _) = reading_rig();
        let bad = bad_read(&rig, seg, Bad::Missing).expect("a buffer");
        let mut seen = 0;
        let crc = rig.shard.segs.record_crc();
        let stop = walk_segment(bad.as_slice(), SEG_HDR, crc, |_, _| {
            seen += 1;
            true
        });
        assert_eq!((stop, seen), (WalkStop::End, 2), "no error to see");
        end_read(&mut rig, 0, Ok(bad));
        assert!(!tick_wakes(&mut rig));
        assert_eq!(phase_of(&rig), "reading");
        assert_eq!(slots_into(&rig, seg).len(), 10, "two were handled");
        assert_eq!(rig.reads().len(), 1);
        assert_eq!(rig.reads()[0].1, ssd_offset(seg, 0));
        rig.settle();
        assert_freed(&rig, seg);
        let s = stats(&rig);
        assert_eq!((s.read_retries, s.ssd_reads_bg), (1, 2));
        assert_eq!((s.err_read, s.err_corrupt), (0, 0));
        assert_eq!(rig.shard.cstreams.sweeps, 0);
    }

    // Acceptance 7: the count decides even when no slot is left, that is, when all the
    // records the walk missed were garbage.
    #[test]
    fn a_walk_that_misses_only_garbage_is_repeated_too() {
        let (mut rig, seg, keys) = reading_rig();
        for key in &keys[2..] {
            assert_eq!(now(&mut rig, cdel(key)), Response::Ok);
        }
        let result = bad_read(&rig, seg, Bad::Missing);
        end_read(&mut rig, 0, result);
        rig.tick();
        assert_eq!(
            (slots_into(&rig, seg).len(), phase_of(&rig)),
            (0, "reading")
        );
        assert!(!is_free(&rig, seg));
        rig.settle();
        assert_freed(&rig, seg);
        let s = stats(&rig);
        assert_eq!((s.read_retries, s.err_corrupt), (1, 0));
    }

    // Acceptance 7, one bad read of each kind: the second walk does the rest.
    #[test]
    fn one_bad_read_of_any_kind_needs_no_sweep() {
        for bad in EVERY_BAD {
            let (mut rig, seg, _) = reading_rig();
            let result = bad_read(&rig, seg, bad);
            end_read(&mut rig, 0, result);
            rig.settle();
            assert_freed(&rig, seg);
            let s = stats(&rig);
            assert_eq!((s.read_retries, s.ssd_reads_bg), (1, 2), "{bad:?}");
            assert_eq!((s.err_read, s.err_corrupt), (0, 0), "{bad:?}");
            assert_eq!(rig.shard.cstreams.sweeps, 0, "{bad:?}");
        }
    }

    // Acceptance 7, third part, and 8: two bad reads, in every combination. The
    // index is swept, one error is counted, and only then the segment is freed.
    #[test]
    fn a_segment_that_stays_bad_is_swept() {
        for first in EVERY_BAD {
            for second in EVERY_BAD {
                let what = format!("{first:?} then {second:?}");
                let (mut rig, seg, _) = reading_rig();
                admit(&mut rig, &[(b"elsewhere", b"e", 0)]);
                let result = bad_read(&rig, seg, first);
                end_read(&mut rig, 0, result);
                rig.tick();
                assert_eq!(phase_of(&rig), "reading", "{what}");
                assert!(!is_free(&rig, seg), "{what}");
                assert_eq!(rig.shard.cstreams.sweeps, 0, "{what}");
                let result = bad_read(&rig, seg, second);
                end_read(&mut rig, 0, result);
                rig.tick();
                assert_freed(&rig, seg);
                assert!(rig.io.is_empty(), "{what}");
                let s = stats(&rig);
                let err_read = u64::from(matches!(second, Bad::Error));
                assert_eq!((s.read_retries, s.ssd_reads_bg), (1, 2), "{what}");
                assert_eq!(
                    (s.err_read, s.err_corrupt),
                    (err_read, 1 - err_read),
                    "{what}"
                );
                assert_eq!(rig.shard.cstreams.sweeps, 1, "{what}");
                assert_eq!(now(&mut rig, cget(b"elsewhere")), value_of(b"e"));
            }
        }
    }

    // Acceptance 7 with 6: the sweep leaves a slot whose lock is held, and the
    // segment with it. The error is counted once however often it runs.
    #[test]
    fn a_sweep_waits_for_a_held_lock() {
        let mut rig = cold_rig(&[(b"k", b"v", TTL_C0), (b"other", b"o", TTL_C0)]);
        let seg = seg_of(&rig, b"k");
        rig.send(cget(b"k"));
        let kept = slot(&rig, b"k");
        expire_now(&mut rig, seg);
        end_read(&mut rig, 1, Err(IoError::Os(5)));
        rig.tick();
        assert_eq!(slots_into(&rig, seg).len(), 2);
        end_read(&mut rig, 1, Err(IoError::Os(5)));
        for _ in 0..3 {
            assert!(tick_wakes(&mut rig));
            assert_eq!(phase_of(&rig), "sweeping");
            assert_eq!(slots_into(&rig, seg), [kept]);
            assert!(rig.others.is_empty());
        }
        end_io(&mut rig, 0);
        assert_eq!(rig.take_replies()[0].1, value_of(b"v"));
        assert!(!is_free(&rig, seg));
        assert!(!tick_wakes(&mut rig));
        assert_freed(&rig, seg);
        let s = stats(&rig);
        assert_eq!((s.err_read, s.err_corrupt), (1, 0));
        assert_eq!(rig.shard.cstreams.sweeps, 1);
    }

    // Acceptance 7 with 6: a record left by a first walk that then fails is
    // found again by the second.
    #[test]
    fn a_record_left_by_a_failed_walk_is_left_again() {
        let (mut rig, seg, keys) = reading_rig();
        let id = rig.send(cget(&keys[0]));
        let kept = slot(&rig, &keys[0]);
        let result = bad_read(&rig, seg, Bad::Flipped);
        end_read(&mut rig, 0, result);
        assert!(!tick_wakes(&mut rig));
        assert_eq!(phase_of(&rig), "reading");
        assert_eq!(slots_into(&rig, seg).len(), 12 - 4);
        end_io(&mut rig, 1);
        assert!(tick_wakes(&mut rig));
        assert_eq!(phase_of(&rig), "draining");
        assert_eq!(slots_into(&rig, seg), [kept]);
        end_io(&mut rig, 0);
        assert_eq!(rig.take_replies(), [(id, Response::NotFound)]);
        rig.tick();
        assert_freed(&rig, seg);
    }

    // Acceptance 8.
    #[test]
    fn a_read_done_nobody_waits_for_changes_nothing() {
        let (mut rig, seg, _) = reading_rig();
        let seq = rig.shard.segs.meta(seg).expect("in use").seg_seq;
        let stale = |rig: &mut D0Rig, seg, seg_seq, reread| {
            let before = trace(rig);
            for result in [
                Err(IoError::Os(5)),
                Ok(rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE)),
                Ok(rig.disk_buf(ssd_offset(seg, 0), BLOCK)),
            ] {
                let io = rig.shard.io.alloc(IoPurpose::CacheRead {
                    seg,
                    seg_seq,
                    reread,
                });
                rig.event(Event::ReadDone { io, result });
                assert_eq!(trace(rig), before, "{seg:?} {seg_seq} {reread}");
            }
        };
        // While the first read is out.
        stale(&mut rig, seg, seq, true);
        stale(&mut rig, seg, seq - 1, false);
        stale(&mut rig, SegId(60), seq, false);
        let first = rig.reads()[0].0;
        end_read(&mut rig, 0, Err(IoError::Os(5)));
        // While the second is: the first again, by its id and by its purpose.
        let before = trace(&rig);
        let result = Ok(whole(&rig, seg));
        rig.event(Event::ReadDone { io: first, result });
        assert_eq!(trace(&rig), before);
        stale(&mut rig, seg, seq, false);
        // While the segment is walked, once it is free, and in its next use.
        end_io(&mut rig, 0);
        assert_eq!(phase_of(&rig), "walking");
        stale(&mut rig, seg, seq, true);
        rig.tick();
        assert_freed(&rig, seg);
        stale(&mut rig, seg, seq, true);
        admit(&mut rig, &[(b"k", b"v", TTL_C0)]);
        flush_all(&mut rig);
        rig.settle();
        assert_eq!(seg_of(&rig, b"k"), seg);
        stale(&mut rig, seg, seq, true);
        stale(&mut rig, seg, seq, false);
        assert_eq!(rig.req(cget(b"k")), value_of(b"v"));
    }

    // Acceptance 9: the one that expires first goes first, whatever its age.
    #[test]
    fn segments_that_expired_together_go_one_after_the_other() {
        let mut rig = D0Rig::new();
        let mut segs = Vec::new();
        for (key, ttl_s) in [(b"1", 900), (b"2", 800), (b"3", 800), (b"4", 700)] {
            admit(&mut rig, &[(key, b"v", ttl_s)]);
            flush_all(&mut rig);
            rig.settle();
            segs.push(seg_of(&rig, key));
        }
        rig.now = at(rig.now.wall_s + 5_000);
        rig.tick();
        let order = [segs[3], segs[1], segs[2], segs[0]];
        for (i, seg) in order.into_iter().enumerate() {
            assert_eq!(rig.reads().len(), 1);
            assert_eq!(rig.reads()[0].1, ssd_offset(seg, 0));
            assert_eq!(rig.others.len(), i);
            assert!(rig.step());
            assert_eq!(others(&rig)[i], trim_of(seg));
        }
        assert!(rig.io.is_empty());
        assert_eq!(stats(&rig).cseg_freed_expired, 4);
    }

    // A budget used up by the last record of a segment does not hide the next
    // one: with no reclaim after a tick, nothing is left to do.
    #[test]
    fn the_next_segment_starts_even_with_no_budget_left() {
        let keys = small_keys(TICK_BUDGET);
        let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &b""[..], TTL_C0)).collect();
        let mut rig = cold_rig(&recs);
        let first = seg_of(&rig, &keys[0]);
        admit(&mut rig, &[(b"next", b"v", TTL_C0 + 1)]);
        flush_all(&mut rig);
        rig.settle();
        let next = seg_of(&rig, b"next");
        rig.now = at(rig.now.wall_s + 2 * TTL_C0);
        rig.tick();
        assert!(rig.step());
        assert!(is_free(&rig, first));
        assert_eq!(rig.reads().len(), 1);
        assert_eq!(rig.reads()[0].1, ssd_offset(next, 0));
        rig.settle();
        assert!(is_free(&rig, next));
    }

    // Section 13.3: a clean shutdown does not wait for a reclaim, and what its
    // read brings afterwards is ignored.
    #[test]
    fn shutdown_does_not_wait_for_a_reclaim() {
        let (mut rig, seg, keys) = reading_rig();
        // `Draining` until the GET is answered: the reclaim goes on meanwhile.
        rig.send(cget(&keys[3]));
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        end_io(&mut rig, 0);
        assert!(tick_wakes(&mut rig));
        assert_eq!(slots_into(&rig, seg).len(), 1);
        end_io(&mut rig, 0);
        assert_eq!(rig.take_replies()[0].1, Response::NotFound);
        assert!(others(&rig).is_empty());
        rig.settle();
        assert_eq!(others(&rig), ["Stopped"]);

        let (mut rig, seg, _) = reading_rig();
        rig.event(Event::Shutdown);
        assert!(rig.shard.cstreams.reclaim.is_none());
        assert!(others(&rig).is_empty());
        rig.settle();
        assert_eq!(others(&rig), ["Stopped"]);
        assert!(!is_free(&rig, seg));
        assert_eq!(rig.others.len(), 1);
    }

    // A completion of the wrong kind is a bug of the driver.
    #[test]
    fn a_write_done_for_the_read_is_fatal() {
        let (mut rig, _, _) = reading_rig();
        let io = rig.reads()[0].0;
        rig.io.clear();
        rig.event(Event::WriteDone { io, result: Ok(()) });
        assert!(matches!(&rig.others[..], [Action::Fatal { .. }]));
    }

    /// T-5.4: eviction for lack of space. The rigs have 64 SSD segments:
    /// `LOW_WATER` is 30, and eviction stops above 38.
    mod evict {
        use super::*;
        use crate::consts::{RESERVE_CACHE_SEGS, VAL_MAX};

        const LOW: u32 = 30;

        fn probe(key: &[u8]) -> Probe {
            probe_of(key_hash_of(SEED, Class::Cache, key), Class::Cache)
        }

        fn set_freq(rig: &mut D0Rig, key: &[u8], freq: u8) {
            let addr = slot(rig, key).addr();
            rig.shard.index.set_freq(probe(key), addr, freq);
        }

        /// Takes free SSD segments away until `left` remain.
        fn leave_free(rig: &mut D0Rig, left: u32) {
            rig.leave_free(left);
            assert_eq!(rig.shard.segs.ssd_free(), left);
        }

        /// One written segment for each TTL, with one record: the key is the
        /// number of the segment.
        fn written(rig: &mut D0Rig, ttls: &[u32]) -> Vec<SegId> {
            let mut segs = Vec::new();
            for (i, &ttl_s) in (0u8..).zip(ttls) {
                admit(rig, &[(&[i], b"v", ttl_s)]);
                flush_all(rig);
                rig.settle();
                segs.push(seg_of(rig, &[i]));
            }
            assert_eq!(rig.shard.cstreams.closed.len(), ttls.len());
            segs
        }

        /// The one segment being read to be reclaimed.
        fn being_read(rig: &D0Rig) -> SegId {
            assert_eq!((rig.reads().len(), phase_of(rig)), (1, "reading"));
            let seg = rig.shard.cstreams.reclaim.as_ref().expect("a reclaim").seg;
            let (_, offset, len) = rig.reads()[0];
            assert_eq!((offset, len), (ssd_offset(seg, 0), SEG_SIZE));
            seg
        }

        /// Segments evicted, segments expired, bytes reinserted.
        fn freed(rig: &D0Rig) -> (u64, u64, u64) {
            let s = stats(rig);
            (
                s.cseg_freed_evicted,
                s.cseg_freed_expired,
                s.cseg_reinsert_bytes,
            )
        }

        fn len_of(key: &[u8], value: &[u8]) -> u32 {
            encoded_len(key.len(), value.len(), false)
        }

        /// `seg` was evicted, the only one so far; nothing points into it.
        fn assert_evicted(rig: &D0Rig, seg: SegId) {
            assert_eq!(slots_into(rig, seg), []);
            assert_eq!(others(rig), [trim_of(seg)]);
            let s = stats(rig);
            assert_eq!((s.cseg_freed_evicted, s.segs_freed), (1, 1));
            assert_eq!(s.cseg_freed_expired, 0);
            rig.check();
        }

        // Acceptance 1: expired segments first, then the oldest over all streams.
        #[test]
        fn expired_segments_go_first_then_the_oldest() {
            let mut rig = D0Rig::new();
            let segs = written(&mut rig, &[3_600, 0, 100_000, 800, 700, 3_600]);
            rig.now = at(rig.now.wall_s + 800);
            leave_free(&mut rig, LOW);
            rig.tick();
            assert!(rig.shard.cstreams.evicting);
            for (i, k) in [4, 3, 0, 1, 2, 5].into_iter().enumerate() {
                assert_eq!(being_read(&rig), segs[k]);
                let expired = i.min(2) as u64;
                assert_eq!(freed(&rig), (i as u64 - expired, expired, 0));
                assert!(rig.step());
                assert_eq!(others(&rig)[i], trim_of(segs[k]));
                assert_eq!(slots(&rig, &[k as u8]), []);
            }
            // Short of LOW + 8, but nothing is left to evict.
            assert_eq!(rig.shard.segs.ssd_free(), LOW + 6);
            assert!(rig.io.is_empty() && !rig.shard.cstreams.evicting);
        }

        // Acceptance 1: starts at LOW_WATER, goes on until more than
        // LOW_WATER + LOW_WATER_SLACK are free, and does not start again between.
        #[test]
        fn eviction_runs_from_low_water_until_the_slack_is_free() {
            assert_eq!(LOW_WATER_SLACK, 8);
            let mut rig = D0Rig::new();
            let segs = written(&mut rig, &[0; 14]);
            assert_eq!(rig.shard.segs.low_water(), LOW);
            leave_free(&mut rig, LOW + 1);
            assert!(!tick_wakes(&mut rig));
            assert!(rig.io.is_empty() && !rig.shard.cstreams.evicting);
            leave_free(&mut rig, LOW);
            assert!(!tick_wakes(&mut rig));
            assert_eq!(being_read(&rig), segs[0]);
            rig.settle();
            assert_eq!(rig.shard.segs.ssd_free(), LOW + 9);
            assert_eq!(freed(&rig), (9, 0, 0));
            let left: Vec<SegId> = rig.shard.cstreams.closed.values().copied().collect();
            assert_eq!(left, segs[9..]);
            // Off: any number of ticks, and any number above LOW_WATER.
            for free in [LOW + 9, LOW + 8, LOW + 1] {
                leave_free(&mut rig, free);
                assert!(!tick_wakes(&mut rig));
                assert!(rig.io.is_empty() && !rig.shard.cstreams.evicting);
            }
            leave_free(&mut rig, LOW);
            rig.settle();
            assert_eq!(freed(&rig), (14, 0, 0));
            assert_eq!(rig.shard.segs.ssd_free(), LOW + 5);
        }

        // Acceptance 2. The slot of each record with a `freq` moves, one lower; the
        // others go. The filter and the counters of records leaving RAM are not touched.
        #[test]
        fn a_record_that_was_read_is_copied_with_its_freq_lowered() {
            let recs: [Rec; 5] = [
                (b"f0", b"zero", TTL_C1),
                (b"f1", &[1; 5_000], TTL_C1),
                (b"f2", b"two", TTL_C1),
                (b"f3", b"", TTL_C1),
                (b"gone", b"deleted", TTL_C1),
            ];
            let mut rig = cold_rig(&recs);
            let seg = seg_of(&rig, b"f0");
            for (freq, (key, ..)) in (0..4).zip(recs) {
                set_freq(&mut rig, key, freq);
            }
            assert_eq!(now(&mut rig, cdel(b"gone")), Response::Ok);
            let before = stats(&rig);
            leave_free(&mut rig, LOW);
            rig.settle();
            assert_evicted(&rig, seg);
            assert_eq!(slots(&rig, b"f0"), []);
            let open = rig.shard.cstreams.open_seg(1).expect("an open buffer");
            assert_ne!(open, seg);
            let mut bytes = 0;
            for (freq, (key, value, ttl_s)) in (0..3).zip(&recs[1..4]) {
                let s = slot(&rig, key);
                assert_eq!((s.addr().seg(), s.freq()), (open, freq));
                let total_len = len_of(key, value);
                assert_eq!(s.span(), span_of(s.addr().offset(), total_len));
                bytes += u64::from(total_len);
                let rec = rig
                    .shard
                    .segs
                    .read(s.addr())
                    .expect("image")
                    .expect("valid");
                assert_eq!((rec.key, rec.value), (*key, *value));
                assert_eq!((rec.lsn, rec.epoch), (0, EPOCH));
                assert_eq!(rec.expire_at, rig.now.wall_s + ttl_s);
                assert_eq!(rec.class, Class::Cache);
            }
            assert_eq!(live(&rig, open), 3);
            assert_eq!(freed(&rig), (1, 0, bytes));
            let s = stats(&rig);
            assert_eq!((s.ssd_reads_bg, s.read_retries), (1, 0));
            assert_eq!(s.ram_to_ssd, before.ram_to_ssd);
            assert_eq!(s.ram_drop_no_space, 0);
            for (key, ..) in recs {
                let h = key_hash_of(SEED, Class::Cache, key);
                assert!(!rig.shard.ghost.contains(h));
            }
            assert_eq!(now(&mut rig, cget(b"f0")), Response::NotFound);
            for (key, value, _) in &recs[1..4] {
                assert_eq!(now(&mut rig, cget(key)), value_of(value));
            }
        }

        // Acceptance 2: `freq` falls with every copy, so nobody's record goes round
        // for ever, although the store stays short of space.
        #[test]
        fn a_record_nobody_reads_is_copied_at_most_three_times() {
            let mut rig = cold_rig(&[(b"k", b"v", 0)]);
            set_freq(&mut rig, b"k", 3);
            leave_free(&mut rig, LOW - 2);
            for round in 1..=4 {
                let seg = seg_of(&rig, b"k");
                flush_all(&mut rig);
                rig.settle();
                assert_eq!(slots_into(&rig, seg), []);
                assert!(is_free(&rig, seg));
                let copies = u64::from(len_of(b"k", b"v")) * round.min(3);
                assert_eq!(freed(&rig), (round, 0, copies));
                assert_eq!(slots(&rig, b"k").len(), usize::from(round < 4));
            }
            assert_eq!(rig.shard.cstreams.open, [None; C_STREAMS]);
            assert!(rig.shard.cstreams.closed.is_empty() && rig.io.is_empty());
        }

        /// 31 records of `BIG` bytes, one of `last` and one of 40, all with `freq` 1.
        const BIG: u32 = 8_232;
        fn quarter(last: u32) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
            let keys = small_keys(33);
            let totals = [vec![BIG; 31], vec![last, 40]].concat();
            let values = totals
                .iter()
                .map(|t| vec![7; VAL_MAX.min((t - REC_HDR) as usize - 4)]);
            (keys, values.collect())
        }

        // Acceptance 2: at most REINSERT_MAX_PCT percent, to the byte. A record that
        // does not fit does not keep a shorter one behind it from being copied.
        #[test]
        fn a_quarter_of_the_segment_is_copied_at_most() {
            assert_eq!(REINSERT_MAX_BYTES, 262_144);
            let rest = REINSERT_MAX_BYTES - 31 * BIG;
            let copied = [
                (rest, 32, REINSERT_MAX_BYTES),
                (rest + 8, 31, 31 * BIG + 40),
            ];
            for (last, gone, bytes) in copied {
                let (keys, values) = quarter(last);
                let recs = keys.iter().zip(&values);
                let recs: Vec<Rec> = recs.map(|(k, v)| (&k[..], &v[..], 0)).collect();
                let mut rig = cold_rig(&recs);
                let seg = seg_of(&rig, &keys[0]);
                for key in &keys {
                    assert_eq!(seg_of(&rig, key), seg);
                    set_freq(&mut rig, key, 1);
                }
                leave_free(&mut rig, LOW);
                rig.settle();
                assert_evicted(&rig, seg);
                for (i, key) in keys.iter().enumerate() {
                    assert_eq!(slots(&rig, key).is_empty(), i == gone, "{last} {i}");
                }
                assert_eq!(freed(&rig).2, u64::from(bytes));
            }
        }

        // Acceptance 2 and 8: the limit counts both walks together, and the budget
        // of a tick does not cut it.
        #[test]
        fn the_limit_holds_over_ticks_and_a_second_read() {
            // 600 records take three ticks.
            let keys = small_keys(600);
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &[3; 400][..], 0)).collect();
            let mut rig = cold_rig(&recs);
            let seg = seg_of(&rig, &keys[0]);
            for key in &keys {
                set_freq(&mut rig, key, 2);
            }
            leave_free(&mut rig, LOW);
            rig.tick();
            end_io(&mut rig, 0);
            assert!(tick_wakes(&mut rig));
            assert_eq!(slots_into(&rig, seg).len(), 600 - TICK_BUDGET as usize);
            assert!(tick_wakes(&mut rig));
            assert!(!tick_wakes(&mut rig));
            assert_evicted(&rig, seg);
            let one = len_of(&keys[0], &[3; 400]);
            let kept = REINSERT_MAX_BYTES / one;
            assert!((2 * TICK_BUDGET..600).contains(&kept));
            assert_eq!(freed(&rig).2, u64::from(kept * one));

            // The first walk copies 20 records and ends at a bad one.
            let keys = small_keys(40);
            let value = [7; VAL_MAX];
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &value[..], 0)).collect();
            let mut rig = cold_rig(&recs);
            let seg = seg_of(&rig, &keys[0]);
            for key in &keys {
                set_freq(&mut rig, key, 1);
            }
            leave_free(&mut rig, LOW);
            rig.tick();
            let mut bad = whole(&rig, seg);
            bad.as_mut_slice()[(SEG_HDR + 20 * BIG + 100) as usize] ^= 1;
            end_read(&mut rig, 0, Ok(bad));
            rig.tick();
            assert_eq!(being_read(&rig), seg);
            assert_eq!(freed(&rig), (0, 0, u64::from(20 * BIG)));
            rig.settle();
            assert_evicted(&rig, seg);
            assert_eq!(freed(&rig).2, u64::from(31 * BIG));
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(slots(&rig, key).len(), usize::from(i < 31));
            }
            assert_eq!(stats(&rig).read_retries, 1);
        }

        // Acceptance 3.
        #[test]
        fn a_record_goes_to_the_stream_of_the_time_it_has_left() {
            const PASSED: u32 = 2_000;
            // Time left, and the stream for it.
            let left = [
                (1_600, Some(0)),
                (600, Some(0)),
                (599, None),
                (1_799, Some(0)),
                (1_800, Some(1)),
                (5_000, Some(1)),
                (0, None),
            ];
            for no_ttl_classes in [false, true] {
                let mut c = cfg(RAM_SEGS_MIN_SSD);
                c.no_ttl_classes = no_ttl_classes;
                let mut rig = D0Rig::with(c, SSD_SEGS);
                let keys = small_keys(left.len() as u32);
                let recs = keys.iter().zip(left);
                let recs: Vec<Rec> = recs
                    .map(|(k, l)| (&k[..], &b"v"[..], PASSED + l.0))
                    .collect();
                admit(&mut rig, &recs);
                flush_all(&mut rig);
                rig.settle();
                let seg = seg_of(&rig, &keys[0]);
                for key in &keys {
                    assert_eq!(seg_of(&rig, key), seg);
                    set_freq(&mut rig, key, 3);
                }
                rig.now = at(rig.now.wall_s + PASSED);
                leave_free(&mut rig, LOW);
                rig.settle();
                assert_evicted(&rig, seg);
                for (key, (left_s, class)) in keys.iter().zip(left) {
                    let class = class.map(|c| if no_ttl_classes { C_NO_EXPIRY } else { c });
                    let segs: Vec<SegId> =
                        slots(&rig, key).iter().map(|s| s.addr().seg()).collect();
                    let want = class.map(|c| rig.shard.cstreams.open_seg(c).expect("open"));
                    assert_eq!(segs, Vec::from_iter(want), "{left_s} s left");
                }
            }
        }

        // A segment that expires while it is evicted is finished as evicted, and an
        // expired record is not copied.
        #[test]
        fn a_segment_that_expires_during_its_eviction_counts_as_evicted() {
            let mut rig = cold_rig(&[(b"k", b"v", TTL_C0)]);
            let seg = seg_of(&rig, b"k");
            set_freq(&mut rig, b"k", 3);
            leave_free(&mut rig, LOW);
            rig.tick();
            assert_eq!(being_read(&rig), seg);
            rig.now = at(rig.now.wall_s + TTL_C0);
            rig.settle();
            assert_evicted(&rig, seg);
            assert_eq!(freed(&rig), (1, 0, 0));
            assert_eq!(slots(&rig, b"k"), []);
        }

        // Acceptance 5: at RESERVE_CACHE the C streams stop; the D0 segments between it
        // and RESERVE_PUT are there without waiting for the eviction.
        #[test]
        fn durable_puts_have_segments_of_their_own_while_eviction_catches_up() {
            let mut rig = D0Rig::new();
            written(&mut rig, &[0; 30]);
            let level = rig.shard.segs.reserve_cache();
            assert_eq!(level, 18);
            leave_free(&mut rig, level);
            admit(&mut rig, &[(b"refused", b"v", 0)]);
            assert_eq!(slots(&rig, b"refused"), []);
            assert_eq!(stats(&rig).ram_drop_no_space, 1);
            assert_eq!(rig.shard.segs.ssd_free(), level);
            rig.tick();
            let evicted = being_read(&rig);

            // The eviction does not get its read. Everything else goes on.
            rig.unchecked = true;
            let value = [9; VAL_MAX];
            let put = |rig: &mut D0Rig, n: u32| {
                let id = rig.send(dput(&n.to_le_bytes(), &value, 0));
                rig.tick();
                while rig.io.len() > 1 {
                    assert!(rig.step_at(1));
                }
                let replies = rig.take_replies();
                assert_eq!((replies.len(), replies[0].0), (1, id));
                replies[0].1.clone()
            };
            let opened = stats(&rig).segs_opened;
            let mut n = 0;
            while rig.shard.segs.ssd_free() > rig.shard.segs.reserve_put() {
                assert_eq!(put(&mut rig, n), Response::Ok, "PUT {n}");
                n += 1;
                assert!(n < 1_000);
            }
            assert_eq!(
                stats(&rig).segs_opened - opened,
                u64::from(RESERVE_CACHE_SEGS)
            );
            assert_eq!(freed(&rig), (0, 0, 0));
            assert_eq!(stats(&rig).full_ssd, 0);
            rig.unchecked = false;
            rig.check();

            // At RESERVE_PUT with an eviction under way: the PUT waits (D-42),
            // with no record and no LSN.
            let lsn = rig.next_lsn();
            let late = rig.send(dput(b"late", b"v", 0));
            assert_eq!(rig.take_replies(), []);
            assert_eq!((stats(&rig).full_ssd, stats(&rig).space_waits), (0, 1));
            assert_eq!(rig.next_lsn(), lsn);

            // One segment reclaimed is enough.
            assert!(rig.step());
            assert!(is_free(&rig, evicted));
            assert_eq!(freed(&rig).0, 1);
            assert_eq!(rig.shard.segs.ssd_free(), rig.shard.segs.reserve_put() + 1);
            rig.settle();
            assert_eq!(rig.take_replies(), [(late, Response::Ok)]);
            assert_eq!(rig.req(dput(&n.to_le_bytes(), &value, 0)), Response::Ok);
            rig.settle();
            assert!(rig.shard.segs.ssd_free() > LOW + LOW_WATER_SLACK);
            assert_eq!(rig.req(dget(&0u32.to_le_bytes())), value_of(&value));
            assert_eq!(rig.req(dget(&n.to_le_bytes())), value_of(&value));
        }

        #[test]
        fn a_put_waits_for_a_closed_cache_segment_to_be_evicted() {
            let mut rig = cold_rig(&[(b"cached", b"value", 0)]);
            let reserve = rig.shard.segs.reserve_put();
            leave_free(&mut rig, reserve);
            let put = rig.send(dput(b"durable", b"value", 0));
            assert!(rig.take_replies().is_empty());
            rig.settle();
            assert_eq!(freed(&rig), (1, 0, 0));
            assert_eq!(rig.take_replies(), [(put, Response::Ok)]);
            assert_eq!(rig.req(cget(b"cached")), Response::NotFound);
        }

        // Acceptance 6.
        #[test]
        fn a_c_segment_taken_with_a_lower_reserve_is_inv_16() {
            let mut rig = cold_rig(&[(b"k", b"v", 0)]);
            let seg = seg_of(&rig, b"k");
            let level = rig.shard.segs.reserve_cache();
            let meta = rig.shard.segs.meta(seg).expect("in use");
            assert_eq!(meta.reserve_at_alloc, level);
            assert!(meta.free_at_alloc > level);
            let lower = [
                rig.shard.segs.reserve_put(),
                rig.shard.segs.reserve_clean(),
                level - 1,
                0,
            ];
            for (free, reserve) in lower.map(|l| (63, l)).into_iter().chain([(level, level)]) {
                let meta = rig.shard.segs.meta_mut(seg).expect("in use");
                (meta.free_at_alloc, meta.reserve_at_alloc) = (free, reserve);
                for got in [
                    rig.shard.check_invariants(&rig.disk),
                    rig.shard.check_quick(&rig.disk),
                ] {
                    let err = got.expect_err("a lower reserve");
                    assert!(err.starts_with("INV-16"), "{reserve}: {err}");
                }
            }
            let meta = rig.shard.segs.meta_mut(seg).expect("in use");
            (meta.free_at_alloc, meta.reserve_at_alloc) = (level + 1, level);
            rig.check();
        }

        // Acceptance 7 (INV-24). The record is copied with the `freq` it has when its
        // lock is free, not before.
        #[test]
        fn a_record_behind_a_held_lock_is_copied_after_the_reply() {
            let mut rig = cold_rig(&[(b"x", b"1", 0), (b"k", b"2", 0), (b"y", b"3", 0)]);
            let seg = seg_of(&rig, b"k");
            let id = rig.send(cget(b"k"));
            let held = slot(&rig, b"k");
            assert_eq!(held.freq(), 0);
            leave_free(&mut rig, LOW);
            rig.tick();
            end_io(&mut rig, 1);
            for _ in 0..3 {
                assert!(tick_wakes(&mut rig));
                assert_eq!(phase_of(&rig), "draining");
                assert_eq!(slots_into(&rig, seg), [held]);
                assert!(!is_free(&rig, seg) && rig.others.is_empty());
            }
            end_io(&mut rig, 0);
            assert_eq!(rig.take_replies(), [(id, value_of(b"2"))]);
            let read = slot(&rig, b"k");
            assert_eq!((read.addr(), read.freq()), (held.addr(), 1));
            assert!(!tick_wakes(&mut rig));
            assert_evicted(&rig, seg);
            assert_eq!(slot(&rig, b"k").freq(), 0);
            assert_eq!(freed(&rig).2, u64::from(len_of(b"k", b"2")));
            assert_eq!(now(&mut rig, cget(b"k")), value_of(b"2"));

            // With a `freq` before the GET, the GET takes the record to RAM.
            let mut rig = cold_rig(&[(b"k", b"2", 0)]);
            let seg = seg_of(&rig, b"k");
            set_freq(&mut rig, b"k", 1);
            rig.send(cget(b"k"));
            leave_free(&mut rig, LOW);
            rig.tick();
            end_io(&mut rig, 1);
            assert!(tick_wakes(&mut rig));
            assert_eq!(slots_into(&rig, seg).len(), 1);
            end_io(&mut rig, 0);
            assert_eq!(rig.take_replies()[0].1, value_of(b"2"));
            rig.tick();
            assert_evicted(&rig, seg);
            assert_eq!(freed(&rig).2, 0);
            assert!(seg_of(&rig, b"k").is_ram_only());
        }

        // Acceptance 8: what the first walk copied stays, the sweep copies nothing.
        #[test]
        fn a_segment_that_stays_bad_keeps_what_was_copied() {
            for second in EVERY_BAD {
                let keys = small_keys(RECS);
                let value = &REC_VALUE[..];
                let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], value, 0)).collect();
                let mut rig = cold_rig(&recs);
                let seg = seg_of(&rig, &keys[0]);
                for key in &keys {
                    set_freq(&mut rig, key, 2);
                }
                leave_free(&mut rig, LOW);
                rig.tick();
                let result = bad_read(&rig, seg, Bad::Missing);
                end_read(&mut rig, 0, result);
                rig.tick();
                assert_eq!(being_read(&rig), seg);
                assert_eq!(freed(&rig).2, u64::from(2 * REC_LEN));
                let result = bad_read(&rig, seg, second);
                end_read(&mut rig, 0, result);
                rig.tick();
                assert_evicted(&rig, seg);
                let s = stats(&rig);
                let err_read = u64::from(matches!(second, Bad::Error));
                assert_eq!((s.err_read, s.err_corrupt), (err_read, 1 - err_read));
                assert_eq!((s.read_retries, rig.shard.cstreams.sweeps), (1, 1));
                // The walk of a flipped segment gives records 2 to 4 as well.
                let kept = if matches!(second, Bad::Flipped) { 5 } else { 2 };
                assert_eq!(s.cseg_reinsert_bytes, kept * u64::from(REC_LEN));
                for (i, key) in (0..).zip(&keys) {
                    let want = if i < kept {
                        assert_eq!(slot(&rig, key).freq(), 1);
                        value_of(value)
                    } else {
                        Response::NotFound
                    };
                    assert_eq!(now(&mut rig, cget(key)), want, "{second:?} {i}");
                }
            }
        }

        // Acceptance 9.
        #[test]
        fn the_old_place_of_a_promoted_record_is_not_copied() {
            let mut rig = cold_rig(&[(b"k", b"v", 0)]);
            let seg = seg_of(&rig, b"k");
            for _ in 0..2 {
                assert_eq!(rig.req(cget(b"k")), value_of(b"v"));
            }
            let hot = slot(&rig, b"k");
            assert!(hot.addr().seg().is_ram_only());
            leave_free(&mut rig, LOW);
            rig.settle();
            assert_evicted(&rig, seg);
            assert_eq!(freed(&rig).2, 0);
            assert_eq!(slot(&rig, b"k"), hot);
            assert_eq!(now(&mut rig, cget(b"k")), value_of(b"v"));
            assert!(rig.io.is_empty());
        }

        // Acceptance 10: D0, open buffers and buffers being written cannot be evicted.
        #[test]
        fn with_nothing_to_evict_the_shard_sleeps() {
            let mut rig = D0Rig::new();
            admit(&mut rig, &[(b"a", b"v", 0), (b"b", b"v", TTL_C1)]);
            leave_free(&mut rig, 5);
            for _ in 0..5 {
                assert!(!tick_wakes(&mut rig));
                assert!(rig.io.is_empty() && !rig.shard.cstreams.evicting);
            }
            flush_all(&mut rig);
            for _ in 0..5 {
                assert!(!tick_wakes(&mut rig));
                assert!(rig.reads().is_empty());
            }
            // The first `WriteDone` starts the eviction again.
            assert!(rig.step());
            assert_eq!(rig.reads().len(), 1);
            rig.settle();
            assert_eq!(freed(&rig).0, 2);
            assert_eq!(rig.shard.segs.ssd_free(), 7);
        }

        // Every C stream is refused a segment: the records go, the eviction does not
        // stop. They do not count as records that left RAM.
        #[test]
        fn eviction_goes_on_when_no_stream_gets_a_segment() {
            let mut rig = D0Rig::new();
            let segs = written(&mut rig, &[0, TTL_C1, 0]);
            for i in 0..3 {
                set_freq(&mut rig, &[i], 3);
            }
            let level = rig.shard.segs.reserve_cache();
            leave_free(&mut rig, level - 2);
            rig.tick();
            for (i, seg) in segs.iter().enumerate() {
                assert_eq!(being_read(&rig), *seg);
                assert!(rig.step());
                assert!(is_free(&rig, *seg));
                // One free, two free: still not above the level. The third is evicted
                // with exactly `level` free, which is not above it either.
                assert_eq!(rig.shard.segs.ssd_free(), level - 1 + i as u32);
                assert_eq!(slots(&rig, &[i as u8]), []);
            }
            assert_eq!(freed(&rig), (3, 0, 0));
            assert_eq!(stats(&rig).ram_drop_no_space, 0);
            for i in 0..3u8 {
                let h = key_hash_of(SEED, Class::Cache, &[i]);
                assert!(!rig.shard.ghost.contains(h));
            }
            assert!(rig.io.is_empty() && rig.shard.cstreams.reclaim.is_none());
        }

        // A copy may fill the open buffer: it is written and the next one is opened in
        // the middle of the walk, neither of them in the segment being evicted.
        #[test]
        fn a_copy_may_close_a_full_buffer() {
            let keys = small_keys(4);
            let value = [5; 3_000];
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &value[..], TTL_C1)).collect();
            let mut rig = cold_rig(&recs);
            let seg = seg_of(&rig, &keys[0]);
            for key in &keys {
                set_freq(&mut rig, key, 1);
            }
            // Room for two of the four.
            let room = 2 * len_of(&keys[0], &value) + 100;
            let full = fill_c(&mut rig, 1, room.next_multiple_of(8));
            leave_free(&mut rig, LOW);
            rig.tick();
            end_io(&mut rig, 0);
            rig.tick();
            assert_evicted(&rig, seg);
            let open = rig.shard.cstreams.open_seg(1).expect("a new buffer");
            assert!(open != seg && open != full);
            assert_eq!(rig.shard.cstreams.writing, BTreeSet::from([full]));
            let at: Vec<SegId> = keys.iter().map(|k| seg_of(&rig, k)).collect();
            assert_eq!(at, [full, full, open, open]);
            for key in &keys {
                assert_eq!(now(&mut rig, cget(key)), value_of(&value));
            }
        }

        // RAM runs out during a copy (`ram_free() == 0`):
        // - if the target stream has no open buffer, the record is unlinked (no
        //   ghost entry, no `ram_drop_no_space`) and the segment is freed;
        // - if the target stream has an open buffer with room for only the first
        //   record, that record is copied, the next record flushes the buffer to
        //   `writing` (still leaving `ram_free() == 0`), fails to allocate a new
        //   buffer, and is unlinked; the evicted segment is still freed and the
        //   copied record stays readable from the frozen image while its write is
        //   in flight.
        #[test]
        fn ram_full_during_reinsert_unlinks_and_frees_segment() {
            // Case A: no open buffer for target stream C1.
            let mut rig = cold_rig(&[(b"a", b"va", TTL_C1), (b"b", b"vb", TTL_C1)]);
            let seg = seg_of(&rig, b"a");
            set_freq(&mut rig, b"a", 2);
            set_freq(&mut rig, b"b", 2);
            // Occupy all remaining RAM segments with sealed, un-evictable C writes.
            while rig.shard.segs.ram_free() > 0 {
                let s = fill_c(&mut rig, 0, 128);
                let mut out = Vec::new();
                rig.shard.flush_cache_seg(0, false, &mut out);
                rig.take_actions(out);
                assert!(rig.shard.cstreams.writing.contains(&s));
            }
            assert_eq!(rig.shard.segs.ram_free(), 0);
            assert_eq!(rig.shard.cstreams.open_seg(1), None);
            leave_free(&mut rig, LOW);
            assert!(rig.shard.segs.ssd_free() > rig.shard.segs.reserve_cache());
            rig.tick();
            let read_idx = rig
                .io
                .iter()
                .position(|io| matches!(io, Io::Read { .. }))
                .expect("reclaim read");
            end_io(&mut rig, read_idx);
            rig.tick();
            assert_eq!(rig.shard.segs.ram_free(), 0);
            assert_eq!(slots_into(&rig, seg), []);
            assert!(is_free(&rig, seg));
            assert_eq!(freed(&rig), (1, 0, 0));
            assert_eq!(stats(&rig).ram_drop_no_space, 0);
            for k in [b"a", b"b"] {
                let h = key_hash_of(SEED, Class::Cache, k);
                assert!(!rig.shard.ghost.contains(h));
                assert_eq!(slots(&rig, k), []);
            }
            rig.check();

            // Case B: target stream C1 has room for exactly the first record.
            let keys = small_keys(2);
            let value = [9u8; 3_000];
            let recs: Vec<Rec> = keys.iter().map(|k| (&k[..], &value[..], TTL_C1)).collect();
            let mut rig = cold_rig(&recs);
            let seg = seg_of(&rig, &keys[0]);
            for key in &keys {
                set_freq(&mut rig, key, 2);
            }
            let room = len_of(&keys[0], &value) + 100;
            let partial = fill_c(&mut rig, 1, room.next_multiple_of(8));
            while rig.shard.segs.ram_free() > 0 {
                fill_c(&mut rig, 0, 128);
                let mut out = Vec::new();
                rig.shard.flush_cache_seg(0, false, &mut out);
                rig.take_actions(out);
            }
            assert_eq!(rig.shard.segs.ram_free(), 0);
            leave_free(&mut rig, LOW);
            assert!(rig.shard.segs.ssd_free() > rig.shard.segs.reserve_cache());
            rig.tick();
            let read_idx = rig
                .io
                .iter()
                .position(|io| matches!(io, Io::Read { .. }))
                .expect("reclaim read");
            end_io(&mut rig, read_idx);
            rig.tick();
            assert_eq!(rig.shard.segs.ram_free(), 0);
            assert_eq!(slots_into(&rig, seg), []);
            assert!(is_free(&rig, seg));
            assert_eq!(rig.shard.cstreams.open_seg(1), None);
            assert!(rig.shard.cstreams.writing.contains(&partial));
            assert_eq!(freed(&rig), (1, 0, u64::from(len_of(&keys[0], &value))));
            assert_eq!(stats(&rig).ram_drop_no_space, 0);
            // First record was copied into `partial` with freq lowered by 1 and is
            // still readable from its frozen image; second was unlinked without ghost.
            assert_eq!(seg_of(&rig, &keys[0]), partial);
            assert_eq!(slot(&rig, &keys[0]).freq(), 1);
            assert_eq!(now(&mut rig, cget(&keys[0])), value_of(&value));
            assert_eq!(slots(&rig, &keys[1]), []);
            let h1 = key_hash_of(SEED, Class::Cache, &keys[1]);
            assert!(!rig.shard.ghost.contains(h1));
            rig.check();
        }
    }
}

//! Durable-class cleaner (`docs/architecture.md` sections 7.2, 7.4 and 14):
//! segment selection and the sweep of one segment.
//!
//! The selection rules are pure functions over a `SegTab`;
//! `Shard::cleaner_select` gathers their inputs from the shard. The sweep runs
//! in step 5 of `tick`.
//!
//! Score arithmetic uses exact integer cross-multiplication in `u128` (no
//! floating point): for `0 < rec_live < rec_total`,
//!
//!   `(1 - u) * age / u = ((rec_total - rec_live) * age) / rec_live`
//!
//! where `dead = rec_total - rec_live` (`u32`, at most `u32::MAX - 1`),
//! `live = rec_live` (`u32`, at most `u32::MAX - 1`), and `age` (`u64`, at most
//! `u64::MAX`). When comparing `a` and `b`,
//! `u64::from(a.dead) * u64::from(b.live) <= (2^32 - 2)^2 < 2^64`, and
//! multiplying that `u64` by `u128::from(a.age)` is strictly below `2^128`, so
//! comparison can never overflow.
//!
//! Age is logical sequence age `current_seg_seq.saturating_sub(meta.seg_seq)`
//! per `docs/architecture.md` section 14.2; wall-clock time is not used.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoError, Phase};
use crate::consts::{BLOCK, DURABLE_GARBAGE_PCT, LOW_WATER_SLACK, REC_HDR, SEG_HDR, SEG_SIZE};
use crate::index::Probe;
use crate::io::IoPurpose;
use crate::ops::{is_expired, key_hash_of, lock_key, probe_of};
use crate::record::{decode, encoded_len, RecordCrc, RecordRef, RecordSpec};
use crate::segtab::{effective_fill, ssd_offset, SegMeta, SegState, SegTab};
use crate::shard::Shard;
use crate::types::{span_of, Addr, Lsn, SegId, Stream, Time};

/// Exact integer score for durable segment selection (`docs/architecture.md`
/// section 14.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanScore {
    /// `u = 0` (`rec_live == 0` or `rec_total == 0`). Always beats every finite
    /// score, including when `age == 0`.
    Infinite,
    /// Exact rational `(dead * age) / live` with `dead >= 1` and `live >= 1`.
    /// For full segments `dead = rec_total - rec_live`, `live = rec_live`; for
    /// partially filled segments `dead` and `live` are scaled by `SEG_SIZE` and
    /// `fill` so unused tail bytes count as garbage.
    Finite { dead: u64, live: u64, age: u64 },
}

/// Exact 192-bit product `x * y` as `(hi_64, lo_128)`, guaranteed not to
/// overflow for any `x: u128` and `y: u64`.
fn mul_u128_u64(x: u128, y: u64) -> (u64, u128) {
    let lo = (x as u64 as u128) * u128::from(y);
    let hi = (x >> 64) * u128::from(y) + (lo >> 64);
    ((hi >> 64) as u64, (hi << 64) | (lo & u128::from(u64::MAX)))
}

impl CleanScore {
    /// Exact 192-bit product `dead * age * other_live`, guaranteed not to
    /// overflow for all `u64` `dead`, `other_live`, and `age`.
    fn cross(dead: u64, age: u64, other_live: u64) -> (u64, u128) {
        let dl = u128::from(dead) * u128::from(other_live);
        mul_u128_u64(dl, age)
    }
}

impl PartialOrd for CleanScore {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CleanScore {
    fn cmp(&self, other: &Self) -> Ordering {
        match (*self, *other) {
            (CleanScore::Infinite, CleanScore::Infinite) => Ordering::Equal,
            (CleanScore::Infinite, CleanScore::Finite { .. }) => Ordering::Greater,
            (CleanScore::Finite { .. }, CleanScore::Infinite) => Ordering::Less,
            (
                CleanScore::Finite {
                    dead: da,
                    live: la,
                    age: aa,
                },
                CleanScore::Finite {
                    dead: db,
                    live: lb,
                    age: ab,
                },
            ) => CleanScore::cross(da, aa, lb).cmp(&CleanScore::cross(db, ab, la)),
        }
    }
}

/// Unused bytes in the open segment of each cleaner destination stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DestOpenUnused {
    pub d1: u32,
    pub d2: u32,
}

impl DestOpenUnused {
    fn for_dest(self, dest: Stream) -> u32 {
        match dest {
            Stream::D1 => self.d1,
            Stream::D2 => self.d2,
            _ => 0,
        }
    }
}

/// Inputs to the cleaner start condition (`docs/architecture.md` section 14.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanTrigger {
    pub ckpt_running: bool,
    pub free_segs: u32,
    pub pending_free_segs: u32,
    pub low_water: u32,
    pub has_closed_cache: bool,
    pub durable_rec_total: u64,
    pub durable_rec_live: u64,
}

/// Inputs to full segment selection (`docs/architecture.md` sections 14.1 and 14.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectInput {
    pub ckpt_lsn: Lsn,
    pub current_seg_seq: u64,
    pub ckpt_running: bool,
    pub free_segs: u32,
    pub pending_free_segs: u32,
    pub has_closed_cache: bool,
    pub dest_open_unused: DestOpenUnused,
}

/// True when `meta` is eligible to be swept (`docs/architecture.md` section 14.2):
/// durable stream (`D0`, `D1`, `D2`), `Sealed`, not quarantined (`!bad`), and
/// `last_lsn <= ckpt_lsn`.
pub fn is_candidate(meta: &SegMeta, ckpt_lsn: Lsn) -> bool {
    matches!(meta.stream, Stream::D0 | Stream::D1 | Stream::D2)
        && meta.state == SegState::Sealed
        && !meta.bad
        && meta.last_lsn <= ckpt_lsn
}

/// Compute the cleaner score for `(rec_live, rec_total, age)`.
///
/// - If `rec_live == 0 || rec_total == 0` (`u = 0`), returns `Some(Infinite)`
///   even when `age == 0`.
/// - If `rec_live >= rec_total` (`u >= 1`), returns `None`: never chosen.
/// - Otherwise returns `Some(Finite { dead: rec_total - rec_live, live: rec_live, age })`.
pub fn score(rec_live: u32, rec_total: u32, age: u64) -> Option<CleanScore> {
    if rec_live == 0 || rec_total == 0 {
        return Some(CleanScore::Infinite);
    }
    if rec_live >= rec_total {
        return None;
    }
    Some(CleanScore::Finite {
        dead: u64::from(rec_total - rec_live),
        live: u64::from(rec_live),
        age,
    })
}

/// Compute the cleaner score for a sealed durable segment, counting the unused
/// tail past `fill` as garbage whenever `fill <= SEG_SIZE - FULL_TAIL_SLACK`.
///
/// Full segments (`fill > SEG_SIZE - FULL_TAIL_SLACK`) reduce identically to
/// `score(rec_live, rec_total, age)`, so full all-live segments return `None`
/// and are never copied for no gain.
pub fn score_segment(fill: u32, rec_live: u32, rec_total: u32, age: u64) -> Option<CleanScore> {
    if rec_live == 0 || rec_total == 0 {
        return Some(CleanScore::Infinite);
    }
    let eff_fill = effective_fill(fill);
    if eff_fill == 0 {
        return Some(CleanScore::Infinite);
    }
    if eff_fill == SEG_SIZE {
        return score(rec_live, rec_total, age);
    }
    let live_recs = rec_live.min(rec_total);
    let cap = u64::from(SEG_SIZE) * u64::from(rec_total);
    let live = u64::from(eff_fill) * u64::from(live_recs);
    let dead = cap.saturating_sub(live);
    if dead == 0 {
        return None;
    }
    Some(CleanScore::Finite { dead, live, age })
}

/// True iff durable garbage `(T - L) / T` strictly exceeds `pct` percent.
///
/// Computed in `u128` as `(T - L) * 100 > pct * T`, so it cannot overflow for
/// any `u64` totals and any `u32` percentage. Returns `false` when `T == 0` or
/// `L >= T`.
pub fn durable_garbage_exceeds(rec_total: u64, rec_live: u64, pct: u32) -> bool {
    if rec_total == 0 || rec_live >= rec_total {
        return false;
    }
    let garbage = u128::from(rec_total - rec_live);
    garbage * 100 > u128::from(pct) * u128::from(rec_total)
}

/// True iff the cleaner should start sweeping a segment under
/// `docs/architecture.md` section 14.1:
///
/// - No checkpoint is running.
/// - Condition 1: `free + pending_free <= low_water`.
/// - Condition 2: `free <= low_water + LOW_WATER_SLACK`, closed cache segments
///   exist, and durable garbage strictly exceeds `DURABLE_GARBAGE_PCT` percent.
pub fn should_start(trigger: &CleanTrigger) -> bool {
    if trigger.ckpt_running {
        return false;
    }
    let free = u64::from(trigger.free_segs);
    let pending = u64::from(trigger.pending_free_segs);
    let low_water = u64::from(trigger.low_water);

    if free + pending <= low_water {
        return true;
    }
    free <= low_water + u64::from(LOW_WATER_SLACK)
        && trigger.has_closed_cache
        && durable_garbage_exceeds(
            trigger.durable_rec_total,
            trigger.durable_rec_live,
            DURABLE_GARBAGE_PCT,
        )
}

/// Destination stream for records copied out of `stream`
/// (`docs/architecture.md` section 14.3 step 6): D0 -> D1, D1 -> D2, D2 -> D2.
pub fn dest_stream(stream: Stream) -> Option<Stream> {
    match stream {
        Stream::D0 => Some(Stream::D1),
        Stream::D1 => Some(Stream::D2),
        Stream::D2 => Some(Stream::D2),
        Stream::C(_) | Stream::Ckpt | Stream::RamNew | Stream::RamHot => None,
    }
}

/// Space remaining at a destination stream in bytes (`docs/architecture.md`
/// section 14.1): `open_unused + max(0, free - reserve_ckpt) * SEG_SIZE`.
pub fn dest_space_bytes(open_unused: u32, free: u32, reserve_ckpt: u32) -> u64 {
    let extra_segs = u64::from(free.saturating_sub(reserve_ckpt));
    u64::from(open_unused) + extra_segs * u64::from(SEG_SIZE)
}

/// Floor of the estimated live bytes `fill * rec_live / rec_total` (0 when
/// `rec_total == 0` or `rec_live == 0`).
pub fn estimated_live_bytes(fill: u32, rec_live: u32, rec_total: u32) -> u64 {
    if rec_total == 0 || rec_live == 0 {
        return 0;
    }
    (u64::from(fill) * u64::from(rec_live)) / u64::from(rec_total)
}

/// True iff `dest_space >= fill * rec_live / rec_total`, checked by exact
/// cross-multiplication in `u128` (`u64::MAX * u32::MAX < 2^96 < u128::MAX`).
/// Always `true` when `rec_total == 0` or `rec_live == 0` (0 live bytes).
pub fn fits_destination(fill: u32, rec_live: u32, rec_total: u32, dest_space: u64) -> bool {
    if rec_total == 0 || rec_live == 0 {
        return true;
    }
    u128::from(dest_space) * u128::from(rec_total) >= u128::from(fill) * u128::from(rec_live)
}

/// Choose the highest-scoring eligible segment in `segs` (ties broken by
/// smaller `seg_id`), ignoring start and destination-space checks.
pub fn pick_best(
    segs: &SegTab,
    ckpt_lsn: Lsn,
    current_seg_seq: u64,
) -> Option<(SegId, CleanScore)> {
    pick_best_where(
        segs,
        segs.ssd_ids_in_use(),
        ckpt_lsn,
        current_seg_seq,
        |_, _| true,
    )
}

/// `pick_best` among the segments that `allow` accepts: what rules a segment
/// out beyond its own entry in the table.
fn pick_best_where(
    segs: &SegTab,
    ids: impl IntoIterator<Item = SegId>,
    ckpt_lsn: Lsn,
    current_seg_seq: u64,
    allow: impl Fn(SegId, &SegMeta) -> bool,
) -> Option<(SegId, CleanScore)> {
    let mut best: Option<(SegId, CleanScore)> = None;
    for seg in ids {
        let Some(meta) = segs.meta(seg) else {
            continue;
        };
        if !is_candidate(meta, ckpt_lsn) || !allow(seg, meta) {
            continue;
        }
        let age = current_seg_seq.saturating_sub(meta.seg_seq);
        let Some(s) = score_segment(meta.fill, meta.rec_live, meta.rec_total, age) else {
            continue;
        };
        let better = match best {
            None => true,
            Some((best_id, best_score)) => match s.cmp(&best_score) {
                Ordering::Greater => true,
                Ordering::Equal => seg < best_id,
                Ordering::Less => false,
            },
        };
        if better {
            best = Some((seg, s));
        }
    }
    best
}

/// Full cleaner segment selection (`docs/architecture.md` sections 14.1 and
/// 14.2): checks the trigger and picks the highest-scoring candidate that fits.
pub fn select_segment(segs: &SegTab, input: &SelectInput) -> Option<SegId> {
    if !should_start_segs(segs, input) {
        return None;
    }
    let ids = || segs.ssd_ids_in_use().into_iter();
    select_started_segment(segs, input, ids(), ids, |_| true)
}

/// What section 14.1 looks at.
fn clean_trigger(segs: &SegTab, input: &SelectInput) -> CleanTrigger {
    let (durable_rec_total, durable_rec_live) = segs.durable_totals();
    CleanTrigger {
        ckpt_running: input.ckpt_running,
        free_segs: input.free_segs,
        pending_free_segs: input.pending_free_segs,
        low_water: segs.low_water(),
        has_closed_cache: input.has_closed_cache,
        durable_rec_total,
        durable_rec_live,
    }
}

/// True iff the cleaner should start sweeping under `docs/architecture.md`
/// section 14.1, counting unused tails of partially filled sealed durable
/// segments in condition 2 alongside record-count garbage.
fn should_start_segs(segs: &SegTab, input: &SelectInput) -> bool {
    let trigger = clean_trigger(segs, input);
    if should_start(&trigger) {
        return true;
    }
    if trigger.ckpt_running || !trigger.has_closed_cache {
        return false;
    }
    let free = u64::from(trigger.free_segs);
    let low_water = u64::from(trigger.low_water);
    if free > low_water + u64::from(LOW_WATER_SLACK) {
        return false;
    }
    let (cap_bytes, live_bytes) = segs.durable_byte_totals();
    durable_garbage_exceeds(cap_bytes, live_bytes, DURABLE_GARBAGE_PCT)
}

fn select_started_segment<I: Iterator<Item = SegId>>(
    segs: &SegTab,
    input: &SelectInput,
    candidates: impl Iterator<Item = SegId>,
    feeder_ids: impl Fn() -> I,
    allow: impl Fn(SegId) -> bool,
) -> Option<SegId> {
    // Count eligible candidates whose destination is D2 so a lone all-live
    // partially filled D2 segment is not copied back into D2 for no gain when
    // D2 has no open segment to merge with.
    let d2_can_merge = std::cell::OnceCell::new();
    let d2_has_feeders = || {
        feeder_ids()
            .filter(|&seg| {
                segs.meta(seg).is_some_and(|m| {
                    is_candidate(m, input.ckpt_lsn)
                        && allow(seg)
                        && dest_stream(m.stream) == Some(Stream::D2)
                        && score_segment(m.fill, m.rec_live, m.rec_total, 0).is_some()
                })
            })
            .nth(1)
            .is_some()
    };
    let reserve_ckpt = segs.reserve_ckpt();
    let (seg, _) = pick_best_where(
        segs,
        candidates,
        input.ckpt_lsn,
        input.current_seg_seq,
        |seg, meta| {
            if !allow(seg) {
                return false;
            }
            let Some(dest) = dest_stream(meta.stream) else {
                return false;
            };
            let dest_space = dest_space_bytes(
                input.dest_open_unused.for_dest(dest),
                input.free_segs,
                reserve_ckpt,
            );
            if !fits_destination(meta.fill, meta.rec_live, meta.rec_total, dest_space) {
                return false;
            }
            if meta.stream == Stream::D2
                && meta.rec_total > 0
                && meta.rec_live >= meta.rec_total
                && input.dest_open_unused.d2 == 0
                && !d2_can_merge.get_or_init(d2_has_feeders)
            {
                return false;
            }
            true
        },
    )?;
    Some(seg)
}

impl Shard {
    /// The segment the cleaner would start to sweep now (sections 14.1 and 14.2):
    /// `None` when it has no reason to start, when no segment is a candidate, when
    /// the destination has no room for the best one, and while the shard is not
    /// `Ready` or a checkpoint runs. Besides the size of the index the reserves
    /// are computed from, it records for section 12.1 whether an attempt found
    /// nothing.
    pub fn cleaner_select(&mut self) -> Option<SegId> {
        if self.phase != Phase::Ready {
            return None;
        }
        // For `N`, and with it `RESERVE_CKPT` and `LOW_WATER`.
        self.note_index_size();
        let (picked, attempt_failed) = self.cleaner_choice();
        // With a checkpoint running the cleaner rests: that is no attempt.
        if self.ckpt.run.is_none() {
            self.ckpt.cleaner_stuck = attempt_failed;
        }
        picked
    }

    /// `cleaner_select` without its records: the segment, and whether the cleaner
    /// had a reason to start and found none. The size of the index must have been
    /// noted.
    pub(crate) fn cleaner_choice(&self) -> (Option<SegId>, bool) {
        if self.phase != Phase::Ready || self.ckpt.run.is_some() {
            return (None, false);
        }
        let mut input = SelectInput {
            ckpt_lsn: self.ckpt_lsn,
            // The number of the segment opened last.
            current_seg_seq: self.segs.next_seg_seq().saturating_sub(1),
            ckpt_running: self.ckpt.run.is_some(),
            free_segs: self.segs.ssd_free(),
            pending_free_segs: self.segs.pending_free_count(),
            has_closed_cache: self.segs.has_sealed_cache(),
            dest_open_unused: DestOpenUnused::default(),
        };
        if !should_start_segs(&self.segs, &input) {
            return (None, false);
        }
        let ids = || self.segs.cleaner_ids(0..=self.ckpt_lsn);
        if ids().next().is_none() {
            return (None, true);
        }
        let unused = |open: Option<SegId>| {
            open.and_then(|seg| self.segs.meta(seg))
                .map_or(0, |meta| SEG_SIZE.saturating_sub(meta.fill))
        };
        let [d1, d2] = self.copies.open.map(unused);
        input.dest_open_unused = DestOpenUnused { d1, d2 };
        let allow = |seg| self.cleaner_allows(seg);
        let reserve = self.segs.reserve_ckpt();
        let picked = if input.free_segs <= reserve {
            let space = [u64::from(d1), u64::from(d2)];
            let fitting = self.segs.cleaner_ids_fitting(space, self.ckpt_lsn);
            select_started_segment(&self.segs, &input, fitting, ids, allow)
        } else {
            select_started_segment(&self.segs, &input, ids(), ids, allow)
        };
        (picked, picked.is_none())
    }

    /// Whether the next tick can start a sweep or retry a paused copy.
    pub(crate) fn cleaner_can_start_or_resume(&self) -> bool {
        if self.phase != Phase::Ready || self.ckpt.run.is_some() {
            return false;
        }
        match self.cleaner.sweep.as_ref() {
            None => self.cleaner_choice().0.is_some(),
            Some(s) if s.stalled => {
                !self.is_no_room_suppressed(s.seg)
                    || self.stalled_record_may_have_died(s.seg, self.wall_floor)
                    || self.cleaner_choice().0.is_some()
            }
            Some(_) => false,
        }
    }

    fn stalled_record_may_have_died(&self, seg: SegId, wall_s: u32) -> bool {
        self.cleaner
            .no_room
            .get(&seg)
            .is_some_and(|info| info.index_dropped != self.index.dropped() || wall_s > info.wall_s)
    }

    /// Eligibility rules that depend on the shard, in addition to `SegMeta`.
    pub(crate) fn cleaner_allows(&self, seg: SegId) -> bool {
        self.ckpt_replay != Some(seg) && self.cleaner_allows_except_replay(seg)
    }

    /// Eligibility rules that depend on the shard, excluding `ckpt_replay`.
    pub(crate) fn cleaner_allows_except_replay(&self, seg: SegId) -> bool {
        !self.d0_closing.contains(&seg)
            && !self.copy_in_flight(seg)
            && !self.cleaner.read_failed.contains(&seg)
            && !self.clean_read_in_flight(seg)
            && !self.is_no_room_suppressed(seg)
    }

    fn clean_read_in_flight(&self, seg: SegId) -> bool {
        self.segs
            .meta(seg)
            .is_some_and(|m| self.cleaner.reading.contains_key(&(seg, m.seg_seq)))
    }

    fn is_no_room_suppressed(&self, seg: SegId) -> bool {
        let Some(info) = self.cleaner.no_room.get(&seg) else {
            return false;
        };
        let Some(meta) = self.segs.meta(seg) else {
            return false;
        };
        let space_improved = self.segs.ssd_free() > info.ssd_free
            || self.ram_available() > info.ram_available
            || self.segs.reserve_ckpt() < info.reserve_ckpt
            || (self.segs.ssd_free() > self.segs.reserve_ckpt() && self.ram_available() > 0);
        let fewer_live = meta.rec_live < info.rec_live;
        !(space_improved || fewer_live)
    }
}

/// Space and live-count snapshot when a sweep stalled on `Handled::NoRoom`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StallInfo {
    ssd_free: u32,
    ram_available: u32,
    reserve_ckpt: u32,
    rec_live: u32,
    index_dropped: u64,
    wall_s: u32,
}

/// The cleaner of one shard: the segment being swept, if any.
#[derive(Debug, Default)]
pub(crate) struct Cleaner {
    pub(crate) sweep: Option<Sweep>,
    /// A sweep has just ended: the next `tick` may have another to start.
    pub(crate) again: bool,
    /// Sealed segments whose read failed twice since the last checkpoint took
    /// effect (section 14.2).
    pub(crate) read_failed: BTreeSet<SegId>,
    /// Segments that stalled on `Handled::NoRoom` until space improves, a
    /// record in them dies, or a checkpoint takes effect.
    pub(crate) no_room: BTreeMap<SegId, StallInfo>,
    /// In-flight `CleanRead` count per `(seg, seg_seq)` so a segment with a
    /// read in flight is never selected again or freed early.
    pub(crate) reading: BTreeMap<(SegId, u64), u32>,
}

/// One sweep in progress (`docs/architecture.md` sections 7.4 and 14.3). The
/// segment stays `Sealed` until the sweep is over.
#[derive(Debug)]
pub(crate) struct Sweep {
    pub(crate) seg: SegId,
    pub(crate) seg_seq: u64,
    /// The segment has been read a second time: there is no third.
    pub(crate) reread: bool,
    /// Paused on `Handled::NoRoom` with no other cleanable segment available.
    /// While true, `cleaner_pending` is false so `tick` does not busy-spin `WakeAt`.
    pub(crate) stalled: bool,
    /// The walk is over and every record left has its key lock held (section
    /// 6.3). The holder waits for I/O, and the `tick` after its completion looks
    /// again, so `cleaner_pending` is false and `tick` asks for no `WakeAt`.
    pub(crate) locked_out: bool,
    pub(crate) phase: SweepPhase,
}

#[derive(Debug)]
pub(crate) enum SweepPhase {
    /// The `Read` of the segment is in flight; then the sweep goes on with `walk`.
    Reading { walk: Walk },
    /// The bytes of the segment are here.
    Working { buf: AlignedBuf, walk: Walk },
}

/// How far a sweep has come.
#[derive(Debug, Clone, Default)]
pub(crate) struct Walk {
    /// Offset the walk goes on at; `SEG_SIZE` once it is over.
    pub(crate) next: u32,
    /// The walk met an invalid region (section 7.4).
    pub(crate) invalid: bool,
    /// Offsets of records left for later: their lock was held, or a slot or a
    /// `home` was found still pointing at them after the walk.
    pub(crate) left: BTreeSet<u32>,
}

/// What the sweep did with one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handled {
    /// Nothing points at it any more.
    Done,
    /// Its key lock is held (section 6.3): untouched.
    Locked,
    /// No segment for the copy: untouched.
    NoRoom,
}

/// What the walk finds at an offset.
enum At<'a> {
    Record(RecordRef<'a>),
    /// Zeros to the end of the block.
    Padding,
    Invalid,
}

/// Where `total_len` lies in a record (`docs/formats.md` section 6).
const TOTAL_LEN_AT: std::ops::Range<usize> = 4..8;

/// Judges offset `at` by the tolerant rule of section 7.4: `total_len = 0` counts
/// as padding only when the rest of its block is zero too.
fn look<'a>(bytes: &'a [u8], at: u32, crc: &RecordCrc) -> At<'a> {
    let rest = bytes.get(at as usize..).unwrap_or(&[]);
    if rest.get(TOTAL_LEN_AT) == Some(&[0; 4]) {
        let to_block_end = (BLOCK - at % BLOCK) as usize;
        let block = rest.get(..to_block_end).unwrap_or(rest);
        if block.iter().all(|&b| b == 0) {
            At::Padding
        } else {
            At::Invalid
        }
    } else {
        match decode(rest, SEG_SIZE.saturating_sub(at), crc) {
            Ok(rec) => At::Record(rec),
            Err(_) => At::Invalid,
        }
    }
}

impl Shard {
    /// Step 5 of `tick` (section 15): starts a sweep when section 14.1 says so,
    /// or goes on with the current one, at most `budget` records. Rests while a
    /// checkpoint runs, so that no slot moves to a copy that step 1 of that
    /// checkpoint has not synced, and no segment turns `PendingFree` under it.
    pub(crate) fn clean_tick(&mut self, budget: u32, now: Time, out: &mut Vec<Action>) {
        self.cleaner.again = false;
        if self.phase != Phase::Ready || self.ckpt.run.is_some() {
            return;
        }
        if !self.resume_or_yield_stalled_sweep(now) {
            return;
        }
        if self.cleaner.sweep.is_none() {
            let Some(seg) = self.cleaner_select() else {
                return;
            };
            self.start_sweep(seg, out);
        }
        let Some(mut sweep) = self.cleaner.sweep.take() else {
            return;
        };
        match std::mem::replace(
            &mut sweep.phase,
            SweepPhase::Reading {
                walk: Walk::default(),
            },
        ) {
            SweepPhase::Reading { walk } => {
                sweep.phase = SweepPhase::Reading { walk };
                self.cleaner.sweep = Some(sweep);
            }
            SweepPhase::Working { buf, walk } => {
                self.sweep_step(sweep, buf, walk, budget, now, out);
            }
        }
    }

    /// Checks a sweep paused on `Handled::NoRoom`. Returns `true` when
    /// `clean_tick` should continue (either resuming the paused sweep or
    /// selecting another segment after setting the paused one aside), and
    /// `false` when nothing can move so `clean_tick` rests without waking.
    fn resume_or_yield_stalled_sweep(&mut self, now: Time) -> bool {
        let Some(seg) = self
            .cleaner
            .sweep
            .as_ref()
            .filter(|s| s.stalled)
            .map(|s| s.seg)
        else {
            return true;
        };
        self.note_index_size();
        if !self.is_no_room_suppressed(seg) {
            self.cleaner.no_room.remove(&seg);
            if let Some(s) = self.cleaner.sweep.as_mut() {
                s.stalled = false;
            }
            return true;
        }
        // If another sealed segment can be cleaned with the space there is
        // (for example `rec_live == 0`), set the stuck sweep aside safely and
        // let `clean_tick` select and start that segment.
        if self.cleaner_select().is_some() {
            self.cleaner.sweep = None;
            return true;
        }
        self.ckpt.cleaner_stuck = true;
        // Re-check once when a slot was dropped or store time advanced: the
        // specific record we stalled on may now be dead or expired.
        if self.stalled_record_may_have_died(seg, now.wall_s) {
            if let Some(info) = self.cleaner.no_room.get_mut(&seg) {
                info.index_dropped = self.index.dropped();
                info.wall_s = now.wall_s;
            }
            if let Some(s) = self.cleaner.sweep.as_mut() {
                s.stalled = false;
            }
            return true;
        }
        false
    }

    /// True when the next `tick` has sweeping to do without waiting for I/O.
    pub(crate) fn cleaner_pending(&self) -> bool {
        self.phase == Phase::Ready
            // With a checkpoint running the cleaner rests; its end wakes the shard.
            && self.ckpt.run.is_none()
            && (self.cleaner.again
                || self
                    .cleaner
                    .sweep
                    .as_ref()
                    .is_some_and(|s| {
                    matches!(s.phase, SweepPhase::Working { .. }) && !s.stalled && !s.locked_out
                }))
    }

    /// For a simulator: whether a sweep is walking its segment, and whether the
    /// sweep under way has read it a second time.
    pub(crate) fn sweep_progress(&self) -> (bool, bool) {
        self.cleaner.sweep.as_ref().map_or((false, false), |s| {
            (matches!(s.phase, SweepPhase::Working { .. }), s.reread)
        })
    }

    fn start_sweep(&mut self, seg: SegId, out: &mut Vec<Action>) {
        // A D0 segment whose last commit is not over is not for the cleaner yet.
        // Not reached: its `last_lsn` is covered by a checkpoint.
        if self.d0_closing.contains(&seg) {
            return;
        }
        let Some(seg_seq) = self.segs.meta(seg).map(|m| m.seg_seq) else {
            return;
        };
        let walk = Walk {
            next: SEG_HDR,
            ..Walk::default()
        };
        self.load_sweep(seg, seg_seq, false, walk, out);
    }

    /// Gets the bytes of the segment: a copy of its image while it has one
    /// (eviction or a `WriteDone` may drop the image during the sweep), else one
    /// `Read` of the whole segment.
    fn load_sweep(
        &mut self,
        seg: SegId,
        seg_seq: u64,
        reread: bool,
        walk: Walk,
        out: &mut Vec<Action>,
    ) {
        // A second read is of the SSD: the image would give the same bytes.
        let image = self.segs.meta(seg).and_then(|m| m.image.as_ref());
        let phase = match image.filter(|_| !reread) {
            Some(image) => {
                let Some(mut buf) = AlignedBuf::zeroed(SEG_SIZE as usize) else {
                    return; // No memory: a later tick selects the segment again.
                };
                let bytes = image.bytes();
                let n = bytes.len().min(buf.len());
                buf.as_mut_slice()[..n].copy_from_slice(&bytes[..n]);
                self.zero_past_fill(seg, &mut buf);
                SweepPhase::Working { buf, walk }
            }
            None => {
                self.stats.ssd_reads_bg += 1;
                *self.cleaner.reading.entry((seg, seg_seq)).or_default() += 1;
                let io = self.io.alloc(IoPurpose::CleanRead { seg, seg_seq });
                out.push(Action::Read {
                    io,
                    offset: ssd_offset(seg, 0),
                    len: SEG_SIZE,
                });
                SweepPhase::Reading { walk }
            }
        };
        self.cleaner.sweep = Some(Sweep {
            seg,
            seg_seq,
            reread,
            stalled: false,
            locked_out: false,
            phase,
        });
    }

    /// What follows the records may be left of an earlier use (section 7.4).
    fn zero_past_fill(&self, seg: SegId, buf: &mut AlignedBuf) {
        let fill = self.segs.meta(seg).map_or(0, |m| m.fill);
        if let Some(rest) = buf.as_mut_slice().get_mut(fill as usize..) {
            rest.fill(0);
        }
    }

    /// The `Read` of the sweep of `seg` in its use `seg_seq` is over. The work
    /// itself runs in `tick`.
    pub(crate) fn clean_read_done(
        &mut self,
        seg: SegId,
        seg_seq: u64,
        result: Result<AlignedBuf, IoError>,
        out: &mut Vec<Action>,
    ) {
        if let Some(n) = self.cleaner.reading.get_mut(&(seg, seg_seq)) {
            *n -= 1;
            if *n == 0 {
                self.cleaner.reading.remove(&(seg, seg_seq));
            }
        }
        let waiting = self.cleaner.sweep.take_if(|s| {
            (s.seg, s.seg_seq) == (seg, seg_seq) && matches!(s.phase, SweepPhase::Reading { .. })
        });
        let Some(Sweep {
            reread,
            phase: SweepPhase::Reading { walk },
            ..
        }) = waiting
        else {
            return;
        };
        match result.ok().filter(|buf| buf.len() == SEG_SIZE as usize) {
            Some(mut buf) => {
                self.stats.clean_read_bytes += u64::from(SEG_SIZE);
                self.zero_past_fill(seg, &mut buf);
                self.cleaner.sweep = Some(Sweep {
                    seg,
                    seg_seq,
                    reread,
                    stalled: false,
                    locked_out: false,
                    phase: SweepPhase::Working { buf, walk },
                });
            }
            None if !reread => {
                self.stats.read_retries += 1;
                self.load_sweep(seg, seg_seq, true, walk, out);
            }
            None => {
                self.stats.err_read += 1;
                self.cleaner.read_failed.insert(seg);
                self.cleaner.again = true;
            }
        }
    }

    /// Walks on, then handles the records left, then ends the sweep or leaves it
    /// in place for the next `tick`.
    fn sweep_step(
        &mut self,
        mut sweep: Sweep,
        buf: AlignedBuf,
        mut walk: Walk,
        mut budget: u32,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let seg = sweep.seg;
        let Some(dest) = self
            .segs
            .meta(seg)
            .filter(|m| m.seg_seq == sweep.seg_seq)
            .and_then(|m| dest_stream(m.stream))
        else {
            return; // Not reached: only the sweep takes a durable segment away.
        };
        // Four bytes: `self` is changed while a record is held.
        let crc = self.segs.record_crc().clone();
        let bytes = buf.as_slice();
        let mut waits = false;
        let mut no_room = false;
        self.ckpt.cleaner_stuck = false;
        sweep.locked_out = false;

        // The records met for the first time.
        while !waits && walk.next < SEG_SIZE {
            let at = walk.next;
            if at + REC_HDR > SEG_SIZE {
                walk.next = SEG_SIZE;
                break;
            }
            let next_block = (at / BLOCK + 1) * BLOCK;
            match look(bytes, at, &crc) {
                At::Padding => walk.next = next_block,
                _ if budget == 0 => waits = true,
                At::Invalid => {
                    budget -= 1;
                    walk.invalid = true;
                    walk.next = next_block;
                }
                At::Record(rec) => {
                    budget -= 1;
                    let handled = self.sweep_record(seg, at, &rec, dest, now, out);
                    if handled == Handled::NoRoom {
                        self.ckpt.cleaner_stuck = true;
                        no_room = true;
                        waits = true;
                        continue;
                    }
                    if handled == Handled::Locked {
                        walk.left.insert(at);
                    }
                    walk.next = at + rec.total_len;
                }
            }
        }

        // The records left, and after an invalid region the references.
        while !waits {
            for at in walk.left.clone() {
                if budget == 0 {
                    waits = true;
                    break;
                }
                budget -= 1;
                let handled = match look(bytes, at, &crc) {
                    At::Record(rec) => self.sweep_record(seg, at, &rec, dest, now, out),
                    // Not reached: only offsets of valid records are kept.
                    At::Padding | At::Invalid => Handled::Done,
                };
                match handled {
                    Handled::Done => {
                        walk.left.remove(&at);
                    }
                    Handled::Locked => {}
                    Handled::NoRoom => {
                        self.ckpt.cleaner_stuck = true;
                        no_room = true;
                        waits = true;
                        break;
                    }
                }
            }
            if waits || !walk.left.is_empty() {
                // Without `waits`, each record of `left` was just found locked.
                sweep.locked_out = !waits;
                break;
            }
            // `rec_live` alone never frees a segment (INV-12). Above 0 after a
            // walk that looked clean, it says that the read did not bring every
            // record, so the references are looked for as well.
            let live = self.segs.meta(seg).map_or(0, |m| m.rec_live);
            if !walk.invalid && live == 0 {
                return self.finish_sweep(seg);
            }
            let refs = self.references(seg);
            if refs.is_empty() {
                return self.finish_sweep(seg);
            }
            // Rescue by address what can be read at the address.
            walk.left = refs
                .into_iter()
                .filter(|&at| self.is_rescuable(seg, at, bytes, &crc))
                .collect();
            if !walk.left.is_empty() {
                continue;
            }
            // Every reference left points at an invalid record.
            walk.invalid = true;
            if !sweep.reread {
                self.stats.read_retries += 1;
                return self.load_sweep(seg, sweep.seg_seq, true, walk, out);
            }
            self.segs.set_bad(seg, true);
            self.stats.clean_quarantined += 1;
            self.stats.err_corrupt += 1;
            return;
        }
        if no_room {
            self.note_index_size();
            let rec_live = self.segs.meta(seg).map_or(0, |m| m.rec_live);
            self.cleaner.no_room.insert(
                seg,
                StallInfo {
                    ssd_free: self.segs.ssd_free(),
                    ram_available: self.ram_available(),
                    reserve_ckpt: self.segs.reserve_ckpt(),
                    rec_live,
                    index_dropped: self.index.dropped(),
                    wall_s: now.wall_s,
                },
            );
            // If another sealed segment can be cleaned with the space there is,
            // set the stuck sweep aside safely and take that one.
            if let Some(other) = self.cleaner_select() {
                self.start_sweep(other, out);
                return;
            }
            self.ckpt.cleaner_stuck = true;
            sweep.stalled = true;
        }
        sweep.phase = SweepPhase::Working { buf, walk };
        self.cleaner.sweep = Some(sweep);
    }

    /// Handles the record `rec` at offset `at` of the segment being swept
    /// (section 14.3 steps 3 to 6). Whether it is live is asked of the index
    /// now, so a record replaced or deleted since the read is dropped.
    fn sweep_record(
        &mut self,
        seg: SegId,
        at: u32,
        rec: &RecordRef<'_>,
        dest: Stream,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Handled {
        // A delete record is in no slot. The segment is covered by the
        // checkpoint in effect, so no replay needs it either.
        if rec.tombstone {
            return Handled::Done;
        }
        let Some(addr) = Addr::new(seg, at) else {
            return Handled::Done; // Not reached: a record starts within the segment.
        };
        let h = key_hash_of(self.cfg.hash_seed, rec.class, rec.key);
        let probe = probe_of(h, rec.class);
        let found = self.index.candidates(probe).iter().find_map(|s| {
            if s.addr() == addr {
                Some((s.addr(), false))
            } else {
                let home = self.segs.hot_header(s.addr())?.0;
                (home == addr).then_some((s.addr(), true))
            }
        });
        let Some((slot_addr, hot)) = found else {
            return Handled::Done;
        };
        let lock = lock_key(h.bucket(self.cfg.nbuckets), h.tag(), rec.class);
        if self.locks.is_held(lock) {
            return Handled::Locked;
        }
        if is_expired(rec.expire_at, now.wall_s) {
            self.unlink(probe, slot_addr);
            return Handled::Done;
        }
        let spec = RecordSpec {
            lsn: rec.lsn,
            epoch: rec.epoch,
            expire_at: rec.expire_at,
            class: rec.class,
            tombstone: false,
            home: None,
            key: rec.key,
            value: rec.value,
        };
        let Some(new) = self.append_copy(dest, &spec, now, out) else {
            return Handled::NoRoom;
        };
        let total_len = encoded_len(rec.key.len(), rec.value.len(), false);
        if hot {
            // The slot stays on the hot copy, whose `home` moves.
            let moved = self.segs.set_home(slot_addr, new);
            debug_assert!(moved, "a hot copy is in a mutable image");
            self.lower_live(seg);
            self.raise_live(new.seg());
        } else {
            self.move_to_copy(probe, addr, new, total_len);
        }
        self.stats.clean_copy_bytes += u64::from(total_len);
        Handled::Done
    }

    /// Repoints the slot at `old` to the copy `new` of its record.
    pub(crate) fn move_to_copy(&mut self, probe: Probe, old: Addr, new: Addr, total_len: u32) {
        let span = span_of(new.offset(), total_len);
        if self.index.replace(probe, old, new, span) {
            self.lower_live(old.seg());
            self.raise_live(new.seg());
        }
    }

    /// Offsets of the records of `seg` that a slot or the `home` of a hot copy
    /// points at. Scans the whole index.
    fn references(&self, seg: SegId) -> BTreeSet<u32> {
        let mut refs = BTreeSet::new();
        self.index.for_each_slot(|_, slot| {
            let addr = slot.addr();
            let at = match self.segs.hot_header(addr) {
                Some((home, _)) => home,
                None => addr,
            };
            if at.seg() == seg {
                refs.insert(at.offset());
            }
        });
        refs
    }

    /// True when the bytes at `at` are a valid record that `sweep_record` finds a
    /// reference to, so that handling it takes the reference away.
    fn is_rescuable(&self, seg: SegId, at: u32, bytes: &[u8], crc: &RecordCrc) -> bool {
        let At::Record(rec) = look(bytes, at, crc) else {
            return false;
        };
        let Some(addr) = Addr::new(seg, at) else {
            return false;
        };
        let probe = probe_of(
            key_hash_of(self.cfg.hash_seed, rec.class, rec.key),
            rec.class,
        );
        let points = |s: Addr| {
            s == addr
                || self
                    .segs
                    .hot_header(s)
                    .is_some_and(|(home, _)| home == addr)
        };
        !rec.tombstone
            && self
                .index
                .candidates(probe)
                .iter()
                .any(|s| points(s.addr()))
    }

    /// No slot and no `home` points into `seg`: it leaves the queues of eviction
    /// and becomes `PendingFree`. A D1 or D2 image whose `Write` is in flight
    /// stays until the `WriteDone`.
    fn finish_sweep(&mut self, seg: SegId) {
        // Not reached: a candidate is older than the replay segment of any later
        // checkpoint. INV-11 is not left to that argument.
        if self.ckpt_replay == Some(seg) {
            return;
        }
        let meta = self.segs.meta(seg);
        if meta.is_some_and(|m| m.stream == Stream::D0 && m.image.is_some()) {
            self.forget_evictable(seg);
            let dropped = self.segs.drop_image(seg);
            debug_assert!(dropped, "a swept D0 segment is durable");
        }
        if self.segs.mark_pending_free(seg) {
            self.stats.clean_segs += 1;
            self.cleaner.again = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::LOW_WATER_MIN_SEGS;
    use crate::types::Time;

    const NOW: Time = Time {
        mono_ns: 0,
        wall_s: 100,
    };

    fn new_tab(ssd_segs: u32) -> SegTab {
        SegTab::new(ssd_segs, ssd_segs, 1)
    }

    #[test]
    fn indexed_choice_matches_full_choice() {
        use crate::ckpt_format::SegEntry;
        use crate::shard::testkit::D0Rig;

        let mut state = 0xa61b_2965_773c_0f4du64;
        let mut draw = |n| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 32) as u32) % n
        };
        let mut saw = [false; 3];
        let mut saw_wait = [false; 2];
        for trial in 0..512 {
            let mut rig = D0Rig::new();
            let shard = &mut rig.shard;
            shard.ckpt_lsn = u64::from(draw(4));
            let mut pending = 0;
            for id in 1..=16 {
                let stream = [
                    Stream::D0,
                    Stream::D1,
                    Stream::D2,
                    Stream::C(0),
                    Stream::Ckpt,
                ][draw(5) as usize];
                let seg = SegId(id);
                let lsn = u64::from(draw(4));
                let tail = SEG_SIZE - crate::segtab::FULL_TAIL_SLACK;
                let fill = [SEG_HDR, tail - 1, tail, tail + 1, SEG_SIZE][draw(5) as usize];
                let rec_total = draw(5);
                let entry = SegEntry {
                    seg,
                    state: SegState::Sealed,
                    stream,
                    fill,
                    rec_total,
                    rec_live: 0,
                    max_expire: 0,
                    seg_seq: u64::from(draw(10)),
                };
                match draw(10) {
                    0 => continue,
                    1 => assert!(shard.segs.restore_reserved(seg, stream)),
                    _ => {
                        assert!(shard.segs.restore_entry(&entry, lsn));
                        shard.segs.change(seg, |m| m.rec_live = draw(rec_total + 2));
                        if draw(5) == 0 {
                            shard.segs.set_bad(seg, true);
                        }
                        if draw(9) == 0 && shard.segs.mark_pending_free(seg) {
                            pending += 1;
                            if draw(2) == 0 {
                                assert!(shard.segs.free_pending(seg));
                                pending -= 1;
                            }
                        }
                        if draw(9) == 0 && matches!(stream, Stream::C(_)) {
                            assert!(shard.segs.free_ssd(seg));
                            assert!(shard.segs.restore_entry(
                                &SegEntry {
                                    stream: Stream::D2,
                                    ..entry
                                },
                                u64::from(draw(4)),
                            ));
                        }
                    }
                }
                if draw(5) == 0 {
                    shard.cleaner.read_failed.insert(seg);
                }
                if draw(7) == 0 {
                    shard.d0_closing.push_back(seg);
                }
            }
            for (i, stream) in [Stream::D1, Stream::D2].into_iter().enumerate() {
                if draw(2) == 0 {
                    let seg = SegId(17 + i as u32);
                    assert!(shard.segs.restore_reserved(seg, stream));
                    shard.segs.change(seg, |m| {
                        m.state = SegState::Open;
                        m.fill = [SEG_HDR, SEG_SIZE / 2, SEG_SIZE - 1, SEG_SIZE][draw(4) as usize];
                    });
                    shard.copies.open[i] = Some(seg);
                }
            }
            shard.ckpt_replay = Some(SegId(1 + draw(16)));
            shard.segs.set_next_seg_seq(10);
            shard.note_index_size();
            let low = shard.segs.low_water();
            let free = match trial % 9 {
                0 => low - pending - 1,
                1 => low - pending,
                2 => low - pending + 1,
                3 => low + LOW_WATER_SLACK,
                4 => low + LOW_WATER_SLACK + 1,
                5 => shard.segs.reserve_ckpt() - 1,
                6 => shard.segs.reserve_ckpt(),
                7 => shard.segs.reserve_ckpt() + 1,
                _ => low + 1,
            };
            rig.leave_free(free);
            rig.shard.install.reset(u64::from(draw(5)));
            let shard = &rig.shard;
            let ids = || shard.segs.ssd_ids_in_use().into_iter();
            shard
                .segs
                .check_cleaner_index()
                .expect("exact cleaner index");
            let waits = ids().any(|seg| {
                let m = shard.segs.meta(seg).expect("SSD segment");
                m.last_lsn > shard.ckpt_lsn
                    && is_candidate(m, shard.install.mark())
                    && score_segment(m.fill, m.rec_live, m.rec_total, 0).is_some()
                    && shard.cleaner_allows(seg)
            });
            assert_eq!(shard.waits_for_a_checkpoint(), waits, "trial {trial}");
            saw_wait[usize::from(waits)] = true;
            let has_closed_cache = ids().any(|seg| {
                shard.segs.meta(seg).is_some_and(|m| {
                    m.state == SegState::Sealed && matches!(m.stream, Stream::C(_))
                })
            });
            assert_eq!(shard.segs.has_sealed_cache(), has_closed_cache);
            let [d1, d2] = shard.copies.open.map(|open| {
                open.map_or(0, |seg| {
                    SEG_SIZE - shard.segs.meta(seg).expect("open copy").fill
                })
            });
            let input = SelectInput {
                ckpt_lsn: shard.ckpt_lsn,
                current_seg_seq: 9,
                ckpt_running: false,
                free_segs: shard.segs.ssd_free(),
                pending_free_segs: pending,
                has_closed_cache,
                dest_open_unused: DestOpenUnused { d1, d2 },
            };
            assert_eq!(input.free_segs, free);
            assert_eq!(shard.segs.pending_free_count(), pending);
            let trigger = should_start_segs(&shard.segs, &input);
            let full = if trigger {
                select_started_segment(&shard.segs, &input, ids(), ids, |seg| {
                    shard.cleaner_allows(seg)
                })
            } else {
                None
            };
            let failed = trigger && full.is_none();
            saw[if full.is_some() {
                0
            } else if failed {
                1
            } else {
                2
            }] = true;
            assert_eq!(
                shard.cleaner_choice(),
                (full, failed),
                "trial {trial}: {input:?}"
            );
        }
        assert_eq!(saw, [true; 3]);
        assert_eq!(saw_wait, [true; 2]);
    }

    #[test]
    fn idle_ticks_do_not_visit_segments() {
        use crate::api::Response;
        use crate::shard::testkit::{dput, D0Rig};

        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"one", b"value", 0)), Response::Ok);
        let now = rig.now;
        let tab = &mut rig.shard.segs;
        // Use a score-zero durable segment and a sealed cache segment to test
        // both the garbage guard and an attempted sweep with no victim.
        add_sealed(tab, Stream::D1, 10, 10, 1, 0, SEG_SIZE);
        add_sealed(tab, Stream::C(0), 10, 10, 2, 0, SEG_SIZE);
        for (offset, stuck) in [
            (LOW_WATER_SLACK + 1, false),
            (LOW_WATER_SLACK, false),
            (0, true),
        ] {
            let low = rig.shard.segs.low_water();
            rig.leave_free(low + offset);
            rig.shard.segs.take_segment_visits();
            for _ in 0..3 {
                let mut out = Vec::new();
                rig.shard.tick(now, &mut out);
                assert!(out.is_empty(), "offset {offset}: {out:?}");
                assert_eq!(rig.shard.ckpt.cleaner_stuck, stuck);
                assert_eq!(rig.shard.segs.take_segment_visits(), 0, "offset {offset}");
            }
        }
        add_sealed(&mut rig.shard.segs, Stream::D1, 10, 10, 3, 0, BLOCK);
        rig.leave_free(rig.shard.segs.reserve_ckpt());
        rig.shard.segs.take_segment_visits();
        for _ in 0..3 {
            let mut out = Vec::new();
            rig.shard.tick(now, &mut out);
            assert!(out.is_empty(), "no destination space: {out:?}");
            assert!(rig.shard.ckpt.cleaner_stuck);
            assert_eq!(rig.shard.segs.take_segment_visits(), 0);
        }
    }

    fn add_sealed(
        tab: &mut SegTab,
        stream: Stream,
        rec_total: u32,
        rec_live: u32,
        seg_seq: u64,
        last_lsn: Lsn,
        fill: u32,
    ) -> SegId {
        add_sealed_tracked(tab, stream, rec_total, rec_live, seg_seq, last_lsn, fill)
    }

    fn add_sealed_tracked(
        tab: &mut SegTab,
        stream: Stream,
        rec_total: u32,
        rec_live: u32,
        seg_seq: u64,
        last_lsn: Lsn,
        fill: u32,
    ) -> SegId {
        let seg = tab.alloc_ssd(stream, NOW).expect("free ssd seg");
        {
            let m = tab.meta_mut(seg).expect("meta");
            m.rec_total = rec_total;
            m.rec_live = rec_live;
            m.seg_seq = seg_seq;
            m.last_lsn = last_lsn;
            m.fill = fill;
        }
        tab.seal(seg);
        seg
    }

    // Acceptance 1: last_lsn > ckpt_lsn is never a candidate; last_lsn == ckpt_lsn is.
    #[test]
    fn acc1_lsn_boundary() {
        let mut tab = new_tab(32);
        let too_new = add_sealed(&mut tab, Stream::D0, 10, 2, 1, 101, 4096);
        let equal = add_sealed(&mut tab, Stream::D0, 10, 5, 2, 100, 4096);
        let older = add_sealed(&mut tab, Stream::D1, 10, 5, 3, 99, 4096);

        assert!(!is_candidate(tab.meta(too_new).expect("m"), 100));
        assert!(is_candidate(tab.meta(equal).expect("m"), 100));
        assert!(is_candidate(tab.meta(older).expect("m"), 100));

        // Even with u = 0, last_lsn > ckpt_lsn is excluded.
        tab.lower_live(too_new);
        tab.lower_live(too_new);
        assert_eq!(tab.meta(too_new).expect("m").rec_live, 0);
        let picked = pick_best(&tab, 100, 50).map(|(id, _)| id);
        assert_eq!(picked, Some(equal));

        // With only too_new having a better score, equal still wins (lsn == ckpt_lsn).
        let mut tab2 = new_tab(32);
        let _ = add_sealed(&mut tab2, Stream::D0, 10, 0, 1, 51, 4096);
        let eq = add_sealed(&mut tab2, Stream::D0, 10, 8, 2, 50, 4096);
        assert_eq!(pick_best(&tab2, 50, 100).map(|(id, _)| id), Some(eq));
    }

    // Acceptance 2: Open, Reserved, PendingFree, stream C, CKPT, and bad = true are excluded.
    #[test]
    fn acc2_state_stream_and_bad_exclusions() {
        let mut tab = new_tab(32);
        let open_d0 = tab.alloc_ssd(Stream::D0, NOW).expect("seg");
        tab.meta_mut(open_d0).expect("m").rec_total = 10;
        let reserved_d0 = tab.reserve_ssd(Stream::D0).expect("seg");
        let pending_d0 = add_sealed_tracked(&mut tab, Stream::D0, 10, 0, 1, 10, 4096);
        assert!(tab.mark_pending_free(pending_d0));
        let c_seg = add_sealed_tracked(&mut tab, Stream::C(0), 10, 0, 1, 10, 4096);
        let ckpt_seg = add_sealed_tracked(&mut tab, Stream::Ckpt, 10, 0, 1, 10, 4096);
        let bad_d0 = add_sealed_tracked(&mut tab, Stream::D0, 10, 0, 1, 10, 4096);
        assert!(tab.set_bad(bad_d0, true));

        for seg in [open_d0, reserved_d0, pending_d0, c_seg, ckpt_seg, bad_d0] {
            assert!(
                !is_candidate(tab.meta(seg).expect("m"), 100),
                "segment {seg:?} should be excluded"
            );
        }
        assert_eq!(pick_best(&tab, 100, 50), None);

        // D0, D1, D2 Sealed & !bad are all eligible.
        let d0 = add_sealed_tracked(&mut tab, Stream::D0, 10, 5, 2, 10, 4096);
        let d1 = add_sealed_tracked(&mut tab, Stream::D1, 10, 5, 2, 10, 4096);
        let d2 = add_sealed_tracked(&mut tab, Stream::D2, 10, 5, 2, 10, 4096);
        for seg in [d0, d1, d2] {
            assert!(is_candidate(tab.meta(seg).expect("m"), 100));
        }
        // Tie among equal scores picks smallest seg_id.
        assert_eq!(pick_best(&tab, 100, 50).map(|(id, _)| id), Some(d0));
    }

    // Acceptance 3: Score formula tuples, tie break by smaller seg_id, and u32/u64 extremes.
    #[test]
    fn acc3_score_formula_ties_and_extremes() {
        let mut tab = new_tab(32);
        // (live, total, age) -> score = (total - live) * age / live
        // s0: (5, 10, 10) -> 50/5 = 10
        // s1: (2, 10, 4)  -> 32/2 = 16
        // s2: (4, 20, 4)  -> 64/4 = 16 (tie with s1, s1 has smaller seg_id)
        // s3: (1, 10, 3)  -> 27/1 = 27 (winner)
        let _s0 = add_sealed_tracked(&mut tab, Stream::D0, 10, 5, 90, 10, 4096);
        let s1 = add_sealed_tracked(&mut tab, Stream::D1, 10, 2, 96, 10, 4096);
        let _s2 = add_sealed_tracked(&mut tab, Stream::D2, 20, 4, 96, 10, 4096);
        let s3 = add_sealed_tracked(&mut tab, Stream::D0, 10, 1, 97, 10, 4096);
        assert_eq!(pick_best(&tab, 100, 100).map(|(id, _)| id), Some(s3));

        // Remove s3 by marking bad: s1 and s2 tie at 16 -> smaller seg_id (s1) wins.
        assert!(tab.set_bad(s3, true));
        assert_eq!(pick_best(&tab, 100, 100).map(|(id, _)| id), Some(s1));

        // Verify exact cross-multiplication tie with different denominators.
        let a = score(1, 3, 10).expect("finite");
        let b = score(3, 9, 10).expect("finite");
        assert_eq!(a.cmp(&b), Ordering::Equal);

        // Verify extreme values cannot overflow and preserve ordering.
        let max_finite = score(1, u32::MAX, u64::MAX).expect("finite");
        let near_max = score(2, u32::MAX, u64::MAX).expect("finite");
        let tiny_diff_a = score(u32::MAX - 2, u32::MAX, u64::MAX).expect("finite");
        let tiny_diff_b = score(u32::MAX - 1, u32::MAX, u64::MAX).expect("finite");
        assert!(max_finite > near_max);
        assert!(near_max > tiny_diff_a);
        assert!(tiny_diff_a > tiny_diff_b);
        assert_eq!(max_finite.cmp(&max_finite), Ordering::Equal);
        assert_eq!(tiny_diff_b.cmp(&tiny_diff_b), Ordering::Equal);
    }

    // Acceptance 4: u = 0 always wins (even age = 0 and vs max finite); u = 1 never chosen.
    #[test]
    fn acc4_zero_live_always_wins_and_full_live_never() {
        let max_finite = score(1, u32::MAX, u64::MAX).expect("finite");
        let zero_live_age_0 = score(0, 10, 0).expect("infinite");
        let zero_total_age_0 = score(0, 0, 0).expect("infinite");
        assert!(zero_live_age_0 > max_finite);
        assert!(zero_total_age_0 > max_finite);
        assert_eq!(zero_live_age_0.cmp(&zero_total_age_0), Ordering::Equal);

        // u = 1 (and u > 1) return None even with huge age.
        assert_eq!(score(10, 10, u64::MAX), None);
        assert_eq!(score(1, 1, u64::MAX), None);
        assert_eq!(score(11, 10, u64::MAX), None);

        // In a segment table: only full u = 1 segments -> None.
        let mut tab = new_tab(32);
        let _full1 = add_sealed_tracked(&mut tab, Stream::D0, 10, 10, 1, 10, SEG_SIZE);
        let _full2 = add_sealed_tracked(&mut tab, Stream::D1, 5, 5, 1, 10, SEG_SIZE);
        assert_eq!(pick_best(&tab, 100, u64::MAX), None);

        // Add u = 0 with age = 0 and a max-finite segment: u = 0 wins.
        let _huge = add_sealed_tracked(&mut tab, Stream::D0, u32::MAX, 1, 1, 10, 4096);
        let empty = add_sealed_tracked(&mut tab, Stream::D0, 10, 0, u64::MAX, 10, 4096);
        assert_eq!(
            pick_best(&tab, 100, u64::MAX).map(|(id, _)| id),
            Some(empty)
        );
    }

    // Acceptance 5: Every start condition case from architecture.md section 14.1.
    #[test]
    fn acc5_start_conditions() {
        let lw = 26u32;
        let base = CleanTrigger {
            ckpt_running: false,
            free_segs: lw,
            pending_free_segs: 0,
            low_water: lw,
            has_closed_cache: false,
            durable_rec_total: 100,
            durable_rec_live: 100,
        };

        // Checkpoint running -> never starts even when free + pending <= low_water.
        assert!(!should_start(&CleanTrigger {
            ckpt_running: true,
            ..base
        }));

        // free <= LOW_WATER, free + pending > LOW_WATER, no cache -> does not start.
        assert!(!should_start(&CleanTrigger {
            free_segs: lw - 1,
            pending_free_segs: 2,
            has_closed_cache: false,
            ..base
        }));

        // free + pending == LOW_WATER -> starts.
        assert!(should_start(&CleanTrigger {
            free_segs: lw - 2,
            pending_free_segs: 2,
            ..base
        }));

        // free + pending < LOW_WATER -> starts.
        assert!(should_start(&CleanTrigger {
            free_segs: lw - 3,
            pending_free_segs: 1,
            ..base
        }));

        // free <= LOW_WATER + LOW_WATER_SLACK, closed cache, garbage > 33% -> starts.
        assert!(should_start(&CleanTrigger {
            free_segs: lw + LOW_WATER_SLACK,
            pending_free_segs: 0,
            has_closed_cache: true,
            durable_rec_total: 100,
            durable_rec_live: 66,
            ..base
        }));

        // 100/300 = 33.333...% strictly exceeds 33% -> starts.
        assert!(should_start(&CleanTrigger {
            free_segs: lw + LOW_WATER_SLACK,
            pending_free_segs: 0,
            has_closed_cache: true,
            durable_rec_total: 300,
            durable_rec_live: 200,
            ..base
        }));

        // Garbage == 33% does NOT exceed 33% -> does not start.
        assert!(!should_start(&CleanTrigger {
            free_segs: lw + LOW_WATER_SLACK,
            pending_free_segs: 0,
            has_closed_cache: true,
            durable_rec_total: 100,
            durable_rec_live: 67,
            ..base
        }));

        // Garbage > 33% without closed cache -> does not start.
        assert!(!should_start(&CleanTrigger {
            free_segs: lw + LOW_WATER_SLACK,
            pending_free_segs: 0,
            has_closed_cache: false,
            durable_rec_total: 100,
            durable_rec_live: 10,
            ..base
        }));

        // free == LOW_WATER + LOW_WATER_SLACK + 1 with closed cache and 90% garbage -> does not start.
        assert!(!should_start(&CleanTrigger {
            free_segs: lw + LOW_WATER_SLACK + 1,
            pending_free_segs: 0,
            has_closed_cache: true,
            durable_rec_total: 100,
            durable_rec_live: 10,
            ..base
        }));

        // T == 0 -> does not panic, does not start via condition 2.
        assert!(!durable_garbage_exceeds(0, 0, DURABLE_GARBAGE_PCT));
        assert!(!durable_garbage_exceeds(10, 12, DURABLE_GARBAGE_PCT));
    }

    // Acceptance 6 (core part): durable_totals matches full scan across a random op sequence.
    #[test]
    fn acc6_durable_totals_match_scan_over_random_ops() {
        let mut tab = new_tab(48);
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let streams = [
            Stream::D0,
            Stream::D1,
            Stream::D2,
            Stream::C(0),
            Stream::Ckpt,
        ];
        let mut active: Vec<SegId> = Vec::new();
        for _step in 0..2_000 {
            match next() % 10 {
                0..=2 => {
                    let s = streams[(next() as usize) % streams.len()];
                    if let Some(seg) = tab.alloc_ssd(s, NOW) {
                        active.push(seg);
                    }
                }
                3 if !active.is_empty() => {
                    let seg = active[(next() as usize) % active.len()];
                    tab.seal(seg);
                }
                4 if !active.is_empty() => {
                    let seg = active[(next() as usize) % active.len()];
                    tab.unseal(seg);
                }
                5 if !active.is_empty() => {
                    let seg = active[(next() as usize) % active.len()];
                    tab.raise_live(seg);
                }
                6 if !active.is_empty() => {
                    let seg = active[(next() as usize) % active.len()];
                    tab.lower_live(seg);
                }
                7 if !active.is_empty() => {
                    let seg = active[(next() as usize) % active.len()];
                    let bad = next() & 1 == 0;
                    tab.set_bad(seg, bad);
                }
                8 if !active.is_empty() => {
                    let seg = active[(next() as usize) % active.len()];
                    if tab.mark_pending_free(seg) {
                        let _ = tab.drop_image(seg);
                    }
                }
                9 if !active.is_empty() => {
                    let idx = (next() as usize) % active.len();
                    let seg = active[idx];
                    if tab.free_pending(seg) {
                        active.swap_remove(idx);
                    }
                }
                _ => {}
            }
            assert_eq!(tab.durable_totals(), tab.scan_durable_totals());
            assert_eq!(tab.durable_byte_totals(), tab.scan_durable_byte_totals());
        }

        // Also check replay + unseal directly on a restored D0 segment.
        let mut tab = new_tab(32);
        let seg = tab.alloc_ssd(Stream::D0, NOW).expect("seg");
        tab.seal(seg);
        tab.replayed(seg, 128, 1, 0);
        tab.replayed(seg, 256, 2, 0);
        tab.raise_live(seg);
        assert_eq!(tab.durable_totals(), (2, 1));
        assert_eq!(tab.durable_totals(), tab.scan_durable_totals());
        tab.unseal(seg);
        assert_eq!(tab.durable_totals(), (0, 0));
        assert_eq!(tab.durable_totals(), tab.scan_durable_totals());
        tab.seal(seg);
        assert_eq!(tab.durable_totals(), (2, 1));
        assert_eq!(tab.durable_totals(), tab.scan_durable_totals());
        // Verify low_water uses u64 formula.
        let mut big = SegTab::new(0, 1000, 1);
        assert_eq!(
            big.low_water(),
            big.reserve_put() + LOW_WATER_MIN_SEGS.max(60)
        );
        let _ = &mut big;
    }

    // Acceptance 7: Destination ladder and destination space check.
    #[test]
    fn acc7_destination_space_and_ladder() {
        assert_eq!(dest_stream(Stream::D0), Some(Stream::D1));
        assert_eq!(dest_stream(Stream::D1), Some(Stream::D2));
        assert_eq!(dest_stream(Stream::D2), Some(Stream::D2));
        assert_eq!(dest_stream(Stream::C(0)), None);
        assert_eq!(dest_stream(Stream::Ckpt), None);

        // Exact rounding: fill=1000, live=1, total=3 -> 333.333... bytes.
        assert_eq!(estimated_live_bytes(1000, 1, 3), 333);
        assert!(!fits_destination(1000, 1, 3, 333));
        assert!(fits_destination(1000, 1, 3, 334));
        // Zero live always fits even with 0 bytes left.
        assert!(fits_destination(SEG_SIZE, 0, 10, 0));

        let mut tab = new_tab(64);
        let reserve_ckpt = tab.reserve_ckpt();
        // D0 segment with 50% live of 1 MiB -> 512 KiB estimated live.
        let d0 = add_sealed_tracked(&mut tab, Stream::D0, 10, 5, 1, 10, SEG_SIZE);
        assert_eq!(
            dest_space_bytes(512 * 1024 - 1, reserve_ckpt, reserve_ckpt),
            512 * 1024 - 1
        );

        let too_small = SelectInput {
            ckpt_lsn: 100,
            current_seg_seq: 50,
            ckpt_running: false,
            free_segs: reserve_ckpt, // 0 extra segments beyond RESERVE_CKPT
            pending_free_segs: 0,
            has_closed_cache: false,
            dest_open_unused: DestOpenUnused {
                d1: SEG_SIZE / 2 - 1,
                d2: SEG_SIZE,
            },
        };
        assert_eq!(select_segment(&tab, &too_small), None);

        // Exactly enough space in D1 open segment -> starts.
        let exact_open = SelectInput {
            dest_open_unused: DestOpenUnused {
                d1: SEG_SIZE / 2,
                d2: 0,
            },
            ..too_small
        };
        assert_eq!(select_segment(&tab, &exact_open), Some(d0));

        // 0 open space, but 1 segment available above RESERVE_CKPT -> starts.
        let one_extra_seg = SelectInput {
            free_segs: reserve_ckpt + 1,
            dest_open_unused: DestOpenUnused::default(),
            ..too_small
        };
        assert_eq!(select_segment(&tab, &one_extra_seg), Some(d0));

        // A D1 segment checks D2's open space, not D1's.
        let mut tab2 = new_tab(64);
        let d1 = add_sealed_tracked(&mut tab2, Stream::D1, 10, 5, 1, 10, SEG_SIZE);
        let d1_blocked = SelectInput {
            dest_open_unused: DestOpenUnused {
                d1: SEG_SIZE,
                d2: SEG_SIZE / 2 - 1,
            },
            ..too_small
        };
        assert_eq!(select_segment(&tab2, &d1_blocked), None);
        let d1_fits = SelectInput {
            dest_open_unused: DestOpenUnused {
                d1: 0,
                d2: SEG_SIZE / 2,
            },
            ..too_small
        };
        assert_eq!(select_segment(&tab2, &d1_fits), Some(d1));
    }
}

#[cfg(test)]
mod shard_tests {
    use super::*;
    use crate::api::Response;
    use crate::consts::VAL_MAX;
    use crate::record::RecordSpec;
    use crate::shard::testkit::{dput, D0Rig, EPOCH};
    use crate::types::Class;

    fn append(rig: &mut D0Rig, stream: Stream) -> SegId {
        let value = [1u8; VAL_MAX];
        let spec = RecordSpec {
            lsn: 1,
            epoch: EPOCH,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: b"copy",
            value: &value,
        };
        let mut out = Vec::new();
        let addr = rig.shard.append_copy(stream, &spec, rig.now, &mut out);
        rig.take_actions(out);
        addr.expect("room").seg()
    }

    /// Fills a D1 segment with records nothing points at, until it is sealed.
    fn sealed_d1(rig: &mut D0Rig) -> SegId {
        let first = append(rig, Stream::D1);
        while append(rig, Stream::D1) == first {}
        rig.settle();
        first
    }

    fn start_ckpt(rig: &mut D0Rig) {
        let mut out = Vec::new();
        assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
        rig.take_actions(out);
    }

    fn finish_ckpt(rig: &mut D0Rig) {
        while rig.shard.ckpt.run.is_some() {
            if !rig.step() {
                rig.tick();
            }
        }
    }

    // Acceptance 1 and 5 on the shard: the LSN of the latest durable checkpoint and
    // the running one are the shard's own.
    #[test]
    fn a_copy_segment_is_selected_only_after_a_checkpoint_has_its_lsns() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
        let seg = sealed_d1(&mut rig);
        rig.shard.note_index_size();
        let low_water = rig.shard.segs.low_water();
        assert_eq!(rig.shard.cleaner_select(), None, "space is not short");
        rig.leave_free(low_water);
        assert_eq!(rig.shard.cleaner_select(), None, "no checkpoint has LSN 1");
        // The checkpoint gives back the segments `leave_free` took for the old one.
        start_ckpt(&mut rig);
        finish_ckpt(&mut rig);
        rig.unchecked = true;
        rig.leave_free(low_water);
        assert_eq!(rig.shard.cleaner_select(), Some(seg));
        start_ckpt(&mut rig);
        assert_eq!(rig.shard.cleaner_select(), None, "a checkpoint runs");
    }

    // Acceptance 7 on the shard: the room left in the open D2 segment counts.
    #[test]
    fn the_open_destination_segment_of_the_shard_counts_as_room() {
        for open_d2 in [false, true] {
            let mut rig = D0Rig::new();
            assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
            let seg = sealed_d1(&mut rig);
            // Half of it lives.
            let total = rig.shard.segs.meta(seg).expect("in use").rec_total;
            for _ in 0..total / 2 {
                rig.shard.raise_live(seg);
            }
            if open_d2 {
                append(&mut rig, Stream::D2);
            }
            start_ckpt(&mut rig);
            finish_ckpt(&mut rig);
            // No segment is left that D1 or D2 may be given.
            rig.unchecked = true;
            rig.shard.note_index_size();
            let reserve = rig.shard.segs.reserve_ckpt();
            rig.leave_free(reserve);
            assert_eq!(rig.shard.cleaner_select(), open_d2.then_some(seg));
        }
    }

    // Acceptance 6 with a checkpoint: a D0 segment before the replay point and a
    // D1 segment come back from its table, and their `rec_live` from the slots.
    #[test]
    fn the_durable_totals_match_a_scan_after_a_reopen_from_a_checkpoint() {
        let mut rig = D0Rig::new();
        let value = vec![2u8; VAL_MAX];
        for i in 0..200u32 {
            let key = format!("k{}", i % 90).into_bytes();
            assert_eq!(rig.req(dput(&key, &value, 0)), Response::Ok);
        }
        sealed_d1(&mut rig);
        start_ckpt(&mut rig);
        finish_ckpt(&mut rig);
        rig.crash_and_reopen();
        rig.check();
        let totals = rig.shard.segs.durable_totals();
        assert_eq!(totals, rig.shard.segs.scan_durable_totals());
        let (total, live) = totals;
        assert!(live > 0 && live < total, "{totals:?}");
    }

    mod sweep {
        use super::*;
        use crate::api::{Event, IoError, Op, Response};
        use crate::consts::{RAM_SEGS_MIN_SSD, REC_HDR, TICK_BUDGET, VAL_MAX};
        use crate::ram::{Area, OwnedRec, Urgent};
        use crate::segtab::cold_range;
        use crate::segtab::SegImage;
        use crate::shard::testkit::{at, cfg, ddel, dget, dput, D0Rig, Io, SEED};
        use crate::types::{Class, Slot};

        fn rig() -> D0Rig {
            D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 64)
        }

        fn ok(rig: &mut D0Rig, key: &str, value: &[u8]) {
            assert_eq!(rig.req(dput(key.as_bytes(), value, 0)), Response::Ok);
        }

        fn val(text: &str) -> Response {
            Response::Value(text.as_bytes().to_vec())
        }

        fn probe(key: &str) -> Probe {
            probe_of(
                key_hash_of(SEED, Class::Durable, key.as_bytes()),
                Class::Durable,
            )
        }

        fn slot(rig: &D0Rig, key: &str) -> Option<Slot> {
            let slots: Vec<Slot> = rig.shard.index.candidates(probe(key)).iter().collect();
            assert!(slots.len() <= 1, "{key}: {slots:?}");
            slots.first().copied()
        }

        fn seg_of(rig: &D0Rig, key: &str) -> SegId {
            slot(rig, key).expect("a slot").addr().seg()
        }

        fn state(rig: &D0Rig, seg: SegId) -> SegState {
            rig.shard.segs.meta(seg).expect("in use").state
        }

        fn stream(rig: &D0Rig, seg: SegId) -> Stream {
            rig.shard.segs.meta(seg).expect("in use").stream
        }

        fn checkpoint(rig: &mut D0Rig) {
            let count = rig.shard.stats.ckpt_count;
            let mut out = Vec::new();
            assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
            rig.take_actions(out);
            rig.settle();
            assert_eq!(rig.shard.stats.ckpt_count, count + 1);
        }

        /// The first D0 segment, sealed and covered by a checkpoint. What
        /// `before` wrote is at its start.
        fn prepared(before: impl FnOnce(&mut D0Rig)) -> (D0Rig, SegId) {
            let mut rig = rig();
            rig.unchecked = true;
            before(&mut rig);
            let seg = rig.shard.d0_first;
            rig.fill_first_segment();
            checkpoint(&mut rig);
            rig.unchecked = false;
            rig.check();
            (rig, seg)
        }

        fn abc() -> (D0Rig, SegId) {
            prepared(|rig| {
                ok(rig, "a", b"one");
                ok(rig, "b", b"two");
                ok(rig, "c", b"three");
            })
        }

        /// Starts a sweep whatever section 14.1 says: a `Read` when the segment
        /// has no image.
        fn start(rig: &mut D0Rig, seg: SegId) {
            let mut out = Vec::new();
            rig.shard.start_sweep(seg, &mut out);
            rig.take_actions(out);
        }

        fn step_of(rig: &mut D0Rig, budget: u32) {
            let mut out = Vec::new();
            rig.shard.clean_tick(budget, rig.now, &mut out);
            rig.take_actions(out);
        }

        fn sweep(rig: &mut D0Rig, seg: SegId) {
            start(rig, seg);
            rig.settle();
            assert_eq!(state(rig, seg), SegState::PendingFree);
            assert!(rig.shard.cleaner.sweep.is_none());
        }

        /// The position of the cleaner's `Read` of `seg` among the I/O in flight.
        fn clean_read(rig: &D0Rig, seg: SegId) -> Option<usize> {
            rig.io.iter().position(|io| {
                matches!(io, Io::Read { offset, len, .. }
                    if *offset == ssd_offset(seg, 0) && *len == SEG_SIZE)
            })
        }

        /// Completes every I/O except the cleaner's `Read` of `seg`.
        fn settle_around(rig: &mut D0Rig, seg: SegId) {
            rig.tick();
            loop {
                let read = clean_read(rig, seg);
                let other = (0..rig.io.len()).find(|&i| Some(i) != read);
                let Some(other) = other else { break };
                assert!(rig.step_at(other));
            }
        }

        fn gets(rig: &mut D0Rig, want: &[(&str, Response)]) {
            for (key, resp) in want {
                assert_eq!(rig.req(dget(key.as_bytes())), *resp, "{key}");
            }
        }

        fn abc_values() -> [(&'static str, Response); 3] {
            [("a", val("one")), ("b", val("two")), ("c", val("three"))]
        }

        // Acceptance 1 and 8 (D0 to D1).
        #[test]
        fn live_records_move_to_d1_and_the_segment_is_pending_free() {
            let (mut rig, seg) = abc();
            let total = rig.shard.segs.meta(seg).expect("in use").rec_total;
            sweep(&mut rig, seg);
            for key in ["a", "b", "c"] {
                assert_eq!(stream(&rig, seg_of(&rig, key)), Stream::D1);
            }
            let s = &rig.shard.stats;
            assert_eq!((s.clean_segs, s.segs_pending), (1, 1));
            assert!(s.clean_copy_bytes > 0);
            let d1 = rig.shard.copies.open[0].expect("open");
            assert_eq!(rig.shard.segs.meta(d1).map(|m| m.rec_total), Some(total));
            assert_eq!(rig.shard.segs.meta(seg).map(|m| m.rec_live), Some(0));
            gets(&mut rig, &abc_values());
            checkpoint(&mut rig);
            rig.crash_and_reopen();
            gets(&mut rig, &abc_values());
        }

        // Acceptance 2.
        #[test]
        fn the_home_of_a_hot_copy_moves_and_eviction_returns_to_it() {
            let (mut rig, seg) = abc();
            let old = slot(&rig, "a").expect("slot").addr();
            let rec = rig.shard.segs.read(old).expect("image").expect("valid");
            let owned = OwnedRec::copy(&rec, Some(old), Vec::new());
            assert!(rig.shard.copy_to_hot(probe("a"), old, &owned, 0, rig.now));
            let hot = slot(&rig, "a").expect("slot").addr();
            assert_eq!(stream(&rig, hot.seg()), Stream::RamHot);
            rig.check();

            sweep(&mut rig, seg);
            assert_eq!(slot(&rig, "a").expect("slot").addr(), hot);
            // `read` checks the CRC.
            let copy = rig.shard.segs.read(hot).expect("image").expect("valid");
            let (home, total_len) = (copy.home.expect("hot"), copy.total_len);
            assert_eq!(stream(&rig, home.seg()), Stream::D1);
            gets(&mut rig, &[("a", val("one"))]);

            // Evict the hot segment with a read counter of 0.
            let full = rig.shard.open_hot.take().expect("open");
            rig.shard.segs.seal(full);
            rig.shard.hot_area.push_back(full);
            rig.shard.index.set_freq(probe("a"), hot, 0);
            let mut out = Vec::new();
            rig.shard
                .evict_urgent(Urgent::Queued(Area::Hot, full), rig.now, &mut out);
            rig.take_actions(out);
            let back = slot(&rig, "a").expect("slot");
            assert_eq!(back.addr(), home);
            assert_eq!(back.span(), span_of(home.offset(), total_len - 8));
            gets(&mut rig, &abc_values());
        }

        // Acceptance 3.
        #[test]
        fn replaced_deleted_and_expired_records_are_not_copied() {
            let (mut rig, seg) = prepared(|rig| {
                ok(rig, "a", b"one");
                ok(rig, "b", b"two");
                assert_eq!(rig.req(dput(b"c", b"three", 50)), Response::Ok);
                ok(rig, "d", b"four");
                assert_eq!(rig.req(ddel(b"b")), Response::Ok);
            });
            ok(&mut rig, "a", b"new");
            let total = rig.shard.segs.meta(seg).expect("in use").rec_total;
            checkpoint(&mut rig);
            rig.now = at(2000);
            sweep(&mut rig, seg);
            // Gone: the old "a", "b", its delete record and "c".
            let d1 = rig.shard.copies.open[0].expect("open");
            let copied = rig.shard.segs.meta(d1).expect("in use").rec_total;
            assert_eq!(copied, total - 4);
            assert!(slot(&rig, "b").is_none() && slot(&rig, "c").is_none());
            let want = [
                ("a", val("new")),
                ("b", Response::NotFound),
                ("c", Response::NotFound),
                ("d", val("four")),
            ];
            gets(&mut rig, &want);
            checkpoint(&mut rig);
            rig.crash_and_reopen();
            gets(&mut rig, &want);
        }

        // Acceptance 3 and 4: replaced between the read and the step that moves
        // the slot.
        #[test]
        fn a_record_replaced_while_the_segment_is_read_is_left_alone() {
            let (mut rig, seg) = abc();
            rig.go_cold(seg);
            start(&mut rig, seg);
            rig.send(dput(b"a", b"new", 0));
            rig.send(ddel(b"b"));
            settle_around(&mut rig, seg);
            assert_eq!(rig.take_replies().len(), 2);
            let moved = slot(&rig, "a").expect("slot").addr();
            rig.settle();
            assert_eq!(state(&rig, seg), SegState::PendingFree);
            assert_eq!(slot(&rig, "a").expect("slot").addr(), moved);
            assert!(slot(&rig, "b").is_none());
            let want = [("a", val("new")), ("b", Response::NotFound)];
            gets(&mut rig, &want);
            checkpoint(&mut rig);
            rig.crash_and_reopen();
            gets(&mut rig, &want);
        }

        // Acceptance 4 and 5.
        #[test]
        fn records_under_a_lock_wait_and_the_commands_keep_their_order() {
            let (mut rig, seg) = abc();
            rig.go_cold(seg);
            start(&mut rig, seg);
            // All three wait for a read of their cold record; a second PUT queues.
            rig.send(dput(b"a", b"new", 0));
            rig.send(dput(b"a", b"newer", 0));
            rig.send(ddel(b"b"));
            rig.send(dget(b"c"));
            let before = ["a", "b", "c"].map(|k| slot(&rig, k));
            let read = clean_read(&rig, seg).expect("the read of the sweep");
            assert!(rig.step_at(read));
            assert_eq!(["a", "b", "c"].map(|k| slot(&rig, k)), before);
            let left = |rig: &D0Rig| match &rig.shard.cleaner.sweep {
                Some(Sweep {
                    phase: SweepPhase::Working { walk, .. },
                    ..
                }) => walk.left.len(),
                other => panic!("{other:?}"),
            };
            assert_eq!(left(&rig), 3);
            for _ in 0..3 {
                rig.tick();
                assert_eq!(state(&rig, seg), SegState::Sealed);
            }
            rig.settle();
            assert_eq!(state(&rig, seg), SegState::PendingFree);
            let replies: Vec<Response> = rig.take_replies().into_iter().map(|r| r.1).collect();
            assert_eq!(replies.len(), 4);
            assert!(replies.contains(&val("three")));
            let want = [
                ("a", val("newer")),
                ("b", Response::NotFound),
                ("c", val("three")),
            ];
            gets(&mut rig, &want);
            assert!(slot(&rig, "b").is_none());
            checkpoint(&mut rig);
            rig.crash_and_reopen();
            gets(&mut rig, &want);
        }

        // BUG-5: with every record left under a lock, only the completion that
        // frees the lock can move the sweep: a `tick` asks for no `WakeAt`.
        #[test]
        fn bug5_a_sweep_that_waits_only_for_locks_asks_for_no_wake() {
            let (mut rig, seg) = abc();
            rig.go_cold(seg);
            start(&mut rig, seg);
            rig.send(dget(b"c"));
            let read = clean_read(&rig, seg).expect("the read of the sweep");
            assert!(rig.step_at(read));
            assert_eq!(state(&rig, seg), SegState::Sealed);
            let mut out = Vec::new();
            crate::api::Machine::tick(&mut rig.shard, rig.now, &mut out);
            let woke = out.iter().any(|a| matches!(a, Action::WakeAt { .. }));
            rig.take_actions(out);
            assert!(!woke && !rig.shard.cleaner_pending());
            // The read of the GET frees the lock, and the sweep ends.
            rig.settle();
            assert_eq!(state(&rig, seg), SegState::PendingFree);
        }

        // Acceptance 6.
        #[test]
        fn a_step_handles_at_most_the_budget_and_goes_on_from_there() {
            let (mut rig, seg) = prepared(|rig| {
                for i in 0..600 {
                    ok(rig, &format!("k{i}"), b"v");
                }
            });
            let total = rig.shard.segs.meta(seg).expect("in use").rec_total;
            start(&mut rig, seg);
            let copied = |rig: &D0Rig| {
                let d1 = rig.shard.copies.open[0].expect("open");
                rig.shard.segs.meta(d1).expect("in use").rec_total
            };
            let mut ticks = 0;
            while state(&rig, seg) == SegState::Sealed {
                rig.tick();
                ticks += 1;
                if state(&rig, seg) == SegState::Sealed {
                    assert_eq!(copied(&rig), ticks * TICK_BUDGET);
                    assert!(rig.shard.cleaner_pending());
                }
            }
            assert_eq!((copied(&rig), ticks), (total, total.div_ceil(TICK_BUDGET)));
        }

        #[test]
        fn the_sweep_rests_while_a_checkpoint_runs_and_is_dropped_on_shutdown() {
            let (mut rig, seg) = abc();
            start(&mut rig, seg);
            let mut out = Vec::new();
            assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
            rig.take_actions(out);
            step_of(&mut rig, TICK_BUDGET);
            assert_eq!(rig.shard.stats.clean_copy_bytes, 0);
            assert_eq!(state(&rig, seg), SegState::Sealed);
            step_of(&mut rig, 0);
            rig.event(Event::Shutdown);
            assert!(rig.shard.cleaner.sweep.is_none());
            rig.settle();
            rig.crash_and_reopen();
            gets(&mut rig, &abc_values());
        }

        // Section 14.3, last paragraph but two.
        #[test]
        fn a_sweep_without_room_at_the_destination_waits() {
            let (mut rig, seg) = abc();
            assert_eq!(rig.req(ddel(b"a")), Response::Ok);
            rig.shard.note_index_size();
            let reserve = rig.shard.segs.reserve_ckpt();
            let held = rig.shard.ckpt.live.len();
            rig.leave_free(reserve);
            start(&mut rig, seg);
            rig.tick();
            assert_eq!(state(&rig, seg), SegState::Sealed);
            assert_eq!(rig.shard.stats.clean_copy_bytes, 0);
            let sweep = rig.shard.cleaner.sweep.as_ref().expect("paused sweep");
            assert!(matches!(&sweep.phase, SweepPhase::Working { walk, .. }
                if walk.next > SEG_HDR));
            assert!(rig.shard.ckpt.cleaner_stuck);
            let want = [
                ("a", Response::NotFound),
                ("b", val("two")),
                ("c", val("three")),
            ];
            gets(&mut rig, &want);
            for taken in rig.shard.ckpt.live.split_off(held) {
                rig.shard.segs.cancel_reserved(taken);
            }
            rig.settle();
            assert_eq!(state(&rig, seg), SegState::PendingFree);
            assert!(!rig.shard.ckpt.cleaner_stuck);
            gets(&mut rig, &want);
        }

        /// Seals and writes the open segment of stream `idx` of the copies.
        fn close(rig: &mut D0Rig, idx: usize) -> SegId {
            let seg = rig.shard.copies.open[idx].expect("open");
            let mut out = Vec::new();
            rig.shard.close_copy_seg(idx, &mut out);
            rig.take_actions(out);
            seg
        }

        // Acceptance 8, and copies of copies: D1 is swept written and not synced;
        // the D0 original stays the durable one.
        #[test]
        fn d1_goes_to_d2_and_d2_stays_in_d2() {
            let (mut rig, seg) = abc();
            sweep(&mut rig, seg);
            let d1 = close(&mut rig, 0);
            rig.settle();
            sweep(&mut rig, d1);
            assert_eq!(stream(&rig, seg_of(&rig, "a")), Stream::D2);
            checkpoint(&mut rig);

            let d2 = close(&mut rig, 1);
            rig.settle();
            sweep(&mut rig, d2);
            let at = seg_of(&rig, "a");
            assert_ne!(at, d2);
            assert_eq!(stream(&rig, at), Stream::D2);
            gets(&mut rig, &abc_values());
            checkpoint(&mut rig);
            rig.crash_and_reopen();
            gets(&mut rig, &abc_values());
        }

        /// A power loss after each of the first `n` steps of a sweep with a
        /// command in the middle and of the checkpoint after it.
        #[test]
        fn a_crash_at_every_step_of_a_sweep_loses_nothing() {
            let mut n = 0;
            loop {
                let (mut rig, seg) = abc();
                rig.go_cold(seg);
                let mut steps = 0;
                let mut put_done = false;
                let mut ckpts = 0;
                let initial_count = rig.shard.stats().ckpt_count;
                start(&mut rig, seg);
                // One step: an I/O completion, else a few records of the sweep,
                // else the checkpoint that makes the copies durable.
                while steps < n {
                    if steps == 2 {
                        rig.send(dput(b"a", b"new", 0));
                        rig.tick_commit();
                    }
                    if let Some(io) = rig.io.pop_front() {
                        let ev = rig.complete(io);
                        rig.event(ev);
                    } else if rig.shard.cleaner.sweep.is_some() {
                        step_of(&mut rig, 16);
                        rig.tick_commit();
                    } else if ckpts == 0 {
                        let mut out = Vec::new();
                        assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
                        rig.take_actions(out);
                        ckpts = 1;
                    } else if rig.shard.ckpt.run.is_some() {
                        rig.tick();
                    } else {
                        break;
                    }
                    put_done |= rig.take_replies().iter().any(|r| r.1 == Response::Ok);
                    let source = rig.shard.segs.meta(seg);
                    if rig.shard.stats().ckpt_count == initial_count {
                        assert!(source.is_some_and(|m| {
                            matches!(m.state, SegState::Sealed | SegState::PendingFree)
                        }));
                    } else {
                        assert!(
                            source.is_none(),
                            "the durable checkpoint returns the source"
                        );
                    }
                    steps += 1;
                }
                let done = steps < n;
                rig.crash_and_reopen();
                let a = rig.req(dget(b"a"));
                if put_done {
                    assert_eq!(a, val("new"), "step {n}");
                } else {
                    assert!(a == val("one") || a == val("new"), "step {n}: {a:?}");
                }
                gets(&mut rig, &[("b", val("two")), ("c", val("three"))]);
                if done {
                    assert!(put_done && ckpts == 1);
                    break;
                }
                n += 1;
            }
            assert!(n > 15, "{n} steps only");
        }

        // A delete record in a swept segment is dropped only once a checkpoint
        // covers it; one newer than that keeps its segment out of the cleaner.
        #[test]
        fn delete_records_do_not_go_too_early() {
            // Newer than the checkpoint, in a later segment than the value.
            let (mut rig, seg) = abc();
            assert_eq!(rig.req(ddel(b"a")), Response::Ok);
            sweep(&mut rig, seg);
            rig.crash_and_reopen();
            gets(&mut rig, &[("a", Response::NotFound), ("b", val("two"))]);

            // Newer than the checkpoint, in the segment itself.
            let mut rig = rig_with_open_first();
            checkpoint(&mut rig);
            assert_eq!(rig.req(ddel(b"a")), Response::Ok);
            let seg = rig.shard.d0_first;
            rig.fill_first_segment();
            let meta = rig.shard.segs.meta(seg).expect("in use");
            assert!(!is_candidate(meta, rig.shard.ckpt_lsn));
        }

        fn rig_with_open_first() -> D0Rig {
            let mut rig = rig();
            ok(&mut rig, "a", b"one");
            rig
        }

        /// A D0 segment sealed with no record after the checkpoint: its
        /// `last_lsn` equals `ckpt_lsn`, and it holds the replay point (INV-11).
        #[test]
        fn the_replay_segment_is_no_candidate() {
            let mut rig = rig();
            rig.unchecked = true;
            let seg = rig.shard.d0_first;
            while rig.shard.segs.meta(seg).expect("in use").fill < SEG_SIZE - BLOCK {
                ok(&mut rig, "k", b"v");
            }
            checkpoint(&mut rig);
            ok(&mut rig, "big", &vec![1; VAL_MAX]);
            rig.unchecked = false;
            let low_water = rig.shard.segs.low_water();
            rig.leave_free(low_water);
            for reopened in [false, true] {
                if reopened {
                    rig.crash_and_reopen();
                    rig.shard.note_index_size();
                    let low_water = rig.shard.segs.low_water();
                    rig.leave_free(low_water);
                }
                let meta = rig.shard.segs.meta(seg).expect("in use");
                // Everything but the replay point lets it through.
                assert!(is_candidate(meta, rig.shard.ckpt_lsn), "{reopened}");
                assert_eq!(rig.shard.cleaner_select(), None, "{reopened}");
                assert!(
                    !rig.shard.ckpt_space_short(),
                    "an old replay segment alone must not trigger row d or d2"
                );
                rig.check();
            }
            // Even a sealed replay segment with garbage occupies space. An
            // actual free segment is needed to cross the PUT admission level:
            // at `reserve_put`, a PUT is not admitted (no LSN); under D-42 it
            // parks instead of returning ERR_FULL because a checkpoint can move
            // `ckpt_replay` off `seg` so the cleaner can sweep it.
            assert_eq!(rig.req(ddel(b"k")), Response::Ok);
            assert_eq!(rig.shard.segs.meta(seg).unwrap().rec_live, 0);
            let put = rig.shard.segs.reserve_put();
            rig.leave_free(put);
            let next = rig.next_lsn();
            let req = rig.send(dput(b"more", b"v", 0));
            assert!(rig.take_replies().is_empty());
            assert!(!rig.shard.wait.is_empty());
            assert_eq!(rig.next_lsn(), next);
            assert_eq!(rig.shard.ckpt_replay, Some(seg));
            let free = rig
                .shard
                .ckpt
                .live
                .pop()
                .expect("a reserved fixture segment");
            rig.shard.segs.cancel_reserved(free);
            assert_eq!(rig.shard.segs.ssd_free(), put + 1);
            // Crossing `reserve_put` wakes the parked PUT on the next tick
            // without a checkpoint. A later checkpoint can move the replay
            // point, but the write no longer needs one.
            rig.tick();
            assert!(rig.shard.wait.is_empty());
            assert_eq!(rig.next_lsn(), next + 1);
            assert_eq!(rig.shard.ckpt_replay, Some(seg));
            assert!(rig.shard.ckpt.run.is_none());
            rig.settle();
            assert_eq!(rig.take_replies(), [(req, Response::Ok)]);
            assert_eq!(rig.shard.ckpt_replay, Some(seg));
            checkpoint(&mut rig);
            assert_ne!(rig.shard.ckpt_replay, Some(seg));
            let low_water = rig.shard.segs.low_water();
            rig.leave_free(low_water);
            assert_eq!(rig.shard.cleaner_select(), Some(seg));
        }

        #[test]
        fn a_segment_of_copies_with_a_write_in_flight_is_no_candidate() {
            let (mut rig, _) = abc();
            let mut out = Vec::new();
            while rig.shard.copies.writing.is_empty() {
                let spec = RecordSpec {
                    lsn: 1,
                    epoch: rig.shard.epoch,
                    expire_at: 0,
                    class: Class::Durable,
                    tombstone: false,
                    home: None,
                    key: b"copy",
                    value: &[1; VAL_MAX],
                };
                assert!(rig
                    .shard
                    .append_copy(Stream::D1, &spec, rig.now, &mut out)
                    .is_some());
            }
            rig.take_actions(out);
            let full = *rig.shard.copies.writing.keys().next().expect("one");
            let low_water = rig.shard.segs.low_water();
            rig.leave_free(low_water);
            let meta = rig.shard.segs.meta(full).expect("in use");
            assert!(is_candidate(meta, rig.shard.ckpt_lsn));
            assert_eq!(rig.shard.cleaner_select(), None);
            // Once the `WriteDone` is in, the segment is read and swept.
            rig.settle();
            assert_eq!(state(&rig, full), SegState::PendingFree);
        }

        // Acceptance 7: one read brings a `total_len` of 0 for a live record.
        #[test]
        fn a_total_len_flipped_to_zero_is_read_again_and_the_record_is_copied() {
            let value = vec![b'x'; 2048 - REC_HDR as usize - 1];
            let (mut rig, seg) = prepared(|rig| {
                ok(rig, "a", &value);
                ok(rig, "b", b"two");
            });
            let at = slot(&rig, "a").expect("slot").addr();
            assert_eq!(
                cold_range(at, slot(&rig, "a").expect("slot").span()).1,
                BLOCK
            );
            rig.go_cold(seg);
            start(&mut rig, seg);
            let mut bad = rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE);
            let off = at.offset() as usize + 4;
            assert_eq!(bad.as_slice()[off..off + 4], 2048u32.to_le_bytes());
            bad.as_mut_slice()[off..off + 4].fill(0);
            rig.read_done_at(0, Ok(bad));
            // The others are moved, and the segment is read again.
            assert_eq!(state(&rig, seg), SegState::Sealed);
            assert_eq!(rig.shard.stats.read_retries, 1);
            assert_eq!(stream(&rig, seg_of(&rig, "b")), Stream::D1);
            assert_eq!(seg_of(&rig, "a"), seg);
            rig.settle();
            assert_eq!(state(&rig, seg), SegState::PendingFree);
            assert_eq!(rig.shard.stats.clean_quarantined, 0);
            gets(
                &mut rig,
                &[("a", Response::Value(value.clone())), ("b", val("two"))],
            );
        }

        // Acceptance 7: a whole block read as zeros leaves no invalid region;
        // `rec_live` sends the sweep to the references.
        #[test]
        fn a_block_read_as_zeros_does_not_hide_a_live_record() {
            let (mut rig, seg) = abc();
            let off = slot(&rig, "b").expect("slot").addr().offset();
            rig.go_cold(seg);
            start(&mut rig, seg);
            let mut bad = rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE);
            let block = (off / BLOCK * BLOCK) as usize;
            bad.as_mut_slice()[block..block + BLOCK as usize].fill(0);
            rig.read_done_at(0, Ok(bad));
            assert_eq!(state(&rig, seg), SegState::Sealed);
            rig.settle();
            assert_eq!(state(&rig, seg), SegState::PendingFree);
            gets(&mut rig, &abc_values());
        }

        // Acceptance 7: the tear of a lost batch.
        #[test]
        fn a_torn_region_without_references_is_swept_over() {
            let (mut rig, seg) = abc();
            let off = slot(&rig, "b").expect("slot").addr().offset();
            ok(&mut rig, "b", b"new");
            rig.go_cold(seg);
            let torn = ssd_offset(seg, off / BLOCK * BLOCK);
            rig.disk.poke(torn, &[0xAB; BLOCK as usize]);
            sweep(&mut rig, seg);
            let s = &rig.shard.stats;
            assert_eq!(
                (s.read_retries, s.clean_quarantined, s.err_corrupt),
                (0, 0, 0)
            );
            assert!(!rig.shard.segs.meta(seg).expect("in use").bad);
            assert_eq!(rig.shard.segs.meta(seg).map(|m| m.rec_live), Some(0));
            gets(
                &mut rig,
                &[("a", val("one")), ("b", val("new")), ("c", val("three"))],
            );
        }

        // Acceptance 7: the record a slot points at is bad on the disk.
        #[test]
        fn a_referenced_bad_record_quarantines_the_segment() {
            let (mut rig, seg) = abc();
            let before = slot(&rig, "b").expect("slot");
            rig.go_cold(seg);
            rig.disk
                .flip(ssd_offset(seg, before.addr().offset() + REC_HDR));
            // The checks would blame the slot, which is left as it is.
            rig.unchecked = true;
            start(&mut rig, seg);
            rig.settle();
            let meta = rig.shard.segs.meta(seg).expect("in use");
            assert_eq!((meta.state, meta.bad), (SegState::Sealed, true));
            assert!(!is_candidate(meta, rig.shard.ckpt_lsn));
            let s = &rig.shard.stats;
            assert_eq!(
                (
                    s.read_retries,
                    s.clean_quarantined,
                    s.err_corrupt,
                    s.clean_segs
                ),
                (1, 1, 1, 0)
            );
            assert!(rig.shard.cleaner.sweep.is_none());
            assert_eq!(slot(&rig, "b"), Some(before));
            assert_eq!(stream(&rig, seg_of(&rig, "a")), Stream::D1);
            assert_eq!(stream(&rig, seg_of(&rig, "c")), Stream::D1);
            gets(&mut rig, &[("a", val("one")), ("c", val("three"))]);
        }

        // Acceptance 7: errors of the read.
        #[test]
        fn a_read_that_fails_twice_leaves_the_segment_for_later() {
            for failures in [1, 2] {
                let (mut rig, seg) = abc();
                rig.go_cold(seg);
                start(&mut rig, seg);
                for _ in 0..failures {
                    rig.read_done_at(0, Err(IoError::Os(5)));
                }
                rig.settle();
                let s = &rig.shard.stats;
                assert_eq!((s.read_retries, s.err_read), (1, failures - 1));
                let want = if failures == 1 {
                    SegState::PendingFree
                } else {
                    SegState::Sealed
                };
                assert_eq!(state(&rig, seg), want);
                assert!(!rig.shard.segs.meta(seg).expect("in use").bad);
                gets(&mut rig, &abc_values());
            }
        }

        #[test]
        fn a_segment_with_repeat_read_errors_does_not_starve_other_candidates() {
            let (mut rig, first) = abc();
            assert_eq!(rig.req(ddel(b"a")), Response::Ok);
            let failed = rig.shard.d0.as_ref().unwrap().open_seg().unwrap();
            ok(&mut rig, "unmoved", b"safe");
            let before = slot(&rig, "unmoved");
            rig.unchecked = true;
            let value = vec![7; VAL_MAX];
            for _ in 0..256 {
                if state(&rig, failed) == SegState::Sealed {
                    break;
                }
                ok(&mut rig, "repeated", &value);
            }
            assert_eq!(state(&rig, failed), SegState::Sealed);
            checkpoint(&mut rig);
            rig.go_cold(failed);
            rig.unchecked = false;

            // The second source has more garbage, and wins before the error.
            let low_water = rig.shard.segs.low_water();
            rig.leave_free(low_water);
            rig.tick();
            for _ in 0..2 {
                let read = clean_read(&rig, failed).expect("read of the best candidate");
                rig.read_done_at(read, Err(IoError::Os(5)));
            }
            rig.settle();
            assert_eq!(state(&rig, failed), SegState::Sealed);
            assert_eq!(state(&rig, first), SegState::PendingFree);
            assert_eq!(slot(&rig, "unmoved"), before);
            assert_eq!(rig.shard.stats.err_read, 1);
            assert_eq!(rig.shard.stats.clean_quarantined, 0);
            gets(&mut rig, &[("unmoved", val("safe")), ("b", val("two"))]);
            assert!(clean_read(&rig, failed).is_none());
            assert_eq!(rig.shard.cleaner_select(), None);

            // The next checkpoint that takes effect gives it one more try.
            checkpoint(&mut rig);
            let low_water = rig.shard.segs.low_water();
            rig.leave_free(low_water);
            rig.tick();
            assert!(clean_read(&rig, failed).is_some());
        }

        // The image in RAM is bad, the SSD is not: the second read is of the SSD.
        #[test]
        fn a_bad_image_is_read_again_from_the_ssd() {
            let (mut rig, seg) = abc();
            let at = slot(&rig, "b").expect("a slot").addr();
            let meta = rig.shard.segs.meta_mut(seg).expect("in use");
            let image = meta.image.take().expect("the segment has its image");
            let mut buf = AlignedBuf::zeroed(SEG_SIZE as usize).expect("memory");
            let bytes = image.bytes();
            buf.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
            buf.as_mut_slice()[at.offset() as usize + REC_HDR as usize] ^= 1;
            meta.image = Some(SegImage::Mutable(buf));
            // The checks walk the image too, and would blame it.
            rig.unchecked = true;
            sweep(&mut rig, seg);
            assert_eq!(rig.shard.stats.read_retries, 1);
            assert_eq!(rig.shard.stats.ssd_reads_bg, 1);
            assert_eq!(rig.shard.stats.clean_quarantined, 0);
            gets(&mut rig, &abc_values());
        }

        // Section 14.1: a sweep rests while a checkpoint runs, without a timer.
        #[test]
        fn a_resting_sweep_asks_for_no_wake_up() {
            let (mut rig, seg) = abc();
            start(&mut rig, seg);
            assert!(rig.shard.cleaner_pending());
            let mut out = Vec::new();
            assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
            assert!(!rig.shard.cleaner_pending());
        }

        // Acceptance 9: one `tick` with work for steps 1 to 3 and 5, then the
        // same with a checkpoint due in place of the sweep.
        #[test]
        fn a_tick_does_its_jobs_in_the_order_of_section_15() {
            for ckpt_due in [false, true] {
                let (mut rig, seg) = abc();
                // Garbage in the segment, or it is no candidate.
                ok(&mut rig, "a", b"new");
                rig.go_cold(seg);
                rig.unchecked = true;
                // A closed C segment that has expired, for step 3.
                let cached = |rig: &mut D0Rig, class: u8, expire_at: u32, value: &[u8]| {
                    let spec = RecordSpec {
                        lsn: 0,
                        epoch: rig.shard.epoch,
                        expire_at,
                        class: Class::Cache,
                        tombstone: false,
                        home: None,
                        key: b"cache",
                        value,
                    };
                    let mut out = Vec::new();
                    let at = rig
                        .shard
                        .append_cache(class, &spec, rig.now, &mut out)
                        .expect("room");
                    rig.take_actions(out);
                    at.seg()
                };
                let expiring = cached(&mut rig, 0, 1001, b"v");
                let mut out = Vec::new();
                rig.shard.flush_cache_seg(0, false, &mut out);
                rig.take_actions(out);
                rig.settle();
                rig.now = at(1001);
                // Records read once, so that eviction admits them to C.
                let value = vec![7u8; VAL_MAX];
                let mut i = 0;
                while !rig.shard.eviction_pending() {
                    let key = format!("warm{i}").into_bytes();
                    let put = Op::Put {
                        class: Class::Cache,
                        key: key.clone(),
                        value: value.clone(),
                        ttl_s: 0,
                    };
                    rig.send(put);
                    rig.send(Op::Get {
                        class: Class::Cache,
                        key,
                    });
                    rig.take_replies();
                    i += 1;
                }
                // A D0 record not submitted yet, for step 1.
                rig.send(dput(b"z", b"last", 0));
                assert!(rig.io.is_empty());
                if ckpt_due {
                    rig.shard.cfg.ckpt_d0_bytes = 1;
                }
                // Condition 1 of section 14.1, for step 5.
                rig.shard.note_index_size();
                let low_water = rig.shard.segs.low_water();
                rig.leave_free(low_water);
                rig.tick();
                let of: Vec<&str> = rig
                    .io
                    .iter()
                    .map(|io| {
                        let (Io::Write { io, .. } | Io::Sync { io, .. } | Io::Read { io, .. }) = io;
                        match rig.shard.io.purpose(*io).expect("in flight") {
                            IoPurpose::CommitWrite | IoPurpose::CommitSync => "commit",
                            IoPurpose::CacheWrite { .. } => "evict",
                            IoPurpose::CacheRead { seg, .. } if seg == expiring => "reclaim",
                            IoPurpose::CkptWrite { .. } => "checkpoint",
                            IoPurpose::CleanRead { .. } => "sweep",
                            other => panic!("{other:?}"),
                        }
                    })
                    .collect();
                let mut order = of.clone();
                order.dedup();
                if ckpt_due {
                    // The sweep rests; the checkpoint may still be copying pages.
                    assert!(!order.contains(&"sweep"), "{of:?}");
                    assert!(rig.shard.ckpt.run.is_some());
                    assert_eq!(order[..3], ["commit", "evict", "reclaim"], "{of:?}");
                } else {
                    assert_eq!(order, ["commit", "evict", "reclaim", "sweep"], "{of:?}");
                }
            }
        }

        // Stage 7 review F3: a sweep stalled on Handled::NoRoom must not pin
        // the cleaner when another sealed segment can be cleaned with the space
        // available (rec_live == 0 needs none), and must not busy-spin WakeAt
        // while nothing can move.
        #[test]
        fn f3_stuck_sweep_yields_to_zero_live_segment_and_stops_busy_waking() {
            let mut rig = rig();
            rig.unchecked = true;

            // S1: 70 large live records (~580 KiB) plus 200 tiny deleted keys
            // batched into a couple of blocks so S1 holds all of them.
            // Estimated live bytes (~270 KiB) is well below actual live bytes (~580 KiB).
            let s1 = rig.shard.d0_first;
            let big = vec![0x5Au8; VAL_MAX];
            let mut s1_live: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            for i in 0..70u32 {
                let k = format!("s1big{i:03}").into_bytes();
                rig.send(dput(&k, &big, 0));
                s1_live.push((k, big.clone()));
            }
            rig.settle();
            assert_eq!(rig.take_replies().len(), 70);
            for i in 0..200u32 {
                let k = format!("s1tiny{i:03}").into_bytes();
                rig.send(dput(&k, b"x", 0));
            }
            rig.settle();
            assert_eq!(rig.take_replies().len(), 200);
            // Finish filling S1 with large records that we will also delete.
            let mut s1_dead_big = 0u32;
            while state(&rig, s1) == SegState::Open {
                let k = format!("s1pad{s1_dead_big:03}").into_bytes();
                assert_eq!(rig.req(dput(&k, &big, 0)), Response::Ok);
                s1_dead_big += 1;
            }

            // S2: a second sealed D0 segment with live records.
            let s2 = rig
                .shard
                .d0
                .as_ref()
                .and_then(|d| d.open_seg())
                .expect("s2 open");
            let mut s2_keys: Vec<Vec<u8>> = Vec::new();
            while state(&rig, s2) == SegState::Open {
                let k = format!("s2k{:03}", s2_keys.len()).into_bytes();
                assert_eq!(rig.req(dput(&k, &big, 0)), Response::Ok);
                s2_keys.push(k);
            }

            // Delete the tiny and pad keys in S1 so S1 has low estimated live
            // bytes (< 450 KiB) while actual live bytes (~580 KiB) exceed 450 KiB.
            for i in 0..200u32 {
                let k = format!("s1tiny{i:03}").into_bytes();
                assert_eq!(rig.req(ddel(&k)), Response::Ok);
            }
            for i in 0..s1_dead_big {
                let k = format!("s1pad{i:03}").into_bytes();
                assert_eq!(rig.req(ddel(&k)), Response::Ok);
            }

            // Seal current D0 segment or checkpoint so both S1 and S2 have
            // last_lsn <= ckpt_lsn and neither is ckpt_replay.
            checkpoint(&mut rig);
            assert!(rig.shard.ckpt_replay != Some(s1));
            assert!(rig.shard.ckpt_replay != Some(s2));

            let s1_meta = rig.shard.segs.meta(s1).expect("s1").clone();
            let est = estimated_live_bytes(s1_meta.fill, s1_meta.rec_live, s1_meta.rec_total);
            assert!(est < 450 * 1024, "est_live {est} should be < 450 KiB");

            // Open D1 and fill it so ~450 KiB remain unused (> est_live, < actual live).
            let mut out = Vec::new();
            let spec = RecordSpec {
                lsn: 1,
                epoch: rig.shard.epoch,
                expire_at: 0,
                class: Class::Durable,
                tombstone: false,
                home: None,
                key: b"d1fill",
                value: &big,
            };
            while rig.shard.copies.open[0]
                .and_then(|s| rig.shard.segs.meta(s).map(|m| SEG_SIZE - m.fill))
                .is_none_or(|unused| unused > 450 * 1024)
            {
                assert!(rig
                    .shard
                    .append_copy(Stream::D1, &spec, rig.now, &mut out)
                    .is_some());
            }
            rig.take_actions(out);

            // Drop free segments down to RESERVE_CKPT so D1 cannot open another segment.
            rig.shard.note_index_size();
            let reserve = rig.shard.segs.reserve_ckpt();
            let held = rig.shard.ckpt.live.len();
            rig.leave_free(reserve);
            assert_eq!(rig.shard.segs.pending_free_count(), 0);
            assert_eq!(rig.shard.cleaner_select(), Some(s1));

            // Run until S1 fills open D1 and stalls at NoRoom.
            for _ in 0..32 {
                if !rig.step() {
                    rig.tick();
                }
                if rig.shard.ckpt.cleaner_stuck {
                    break;
                }
            }
            assert!(rig.shard.ckpt.cleaner_stuck, "S1 should stall on NoRoom");
            assert_eq!(state(&rig, s1), SegState::Sealed);
            assert_eq!(rig.shard.segs.pending_free_count(), 0);
            // Settle any in-flight D1 write from closing the filled open D1.
            while rig.step() {}

            // While nothing can move, ticking must NOT busy-spin WakeAt.
            let mut wake_out = Vec::new();
            crate::api::Machine::tick(&mut rig.shard, rig.now, &mut wake_out);
            let woke = wake_out.iter().any(|a| matches!(a, Action::WakeAt { .. }));
            rig.take_actions(wake_out);
            assert!(!woke, "stalled cleaner must not busy-spin WakeAt");

            // Now remove all live slots in S2 directly (e.g. deleted keys) so S2
            // has rec_live == 0 and needs 0 destination bytes.
            for k in &s2_keys {
                let h = key_hash_of(SEED, Class::Durable, k);
                let p = probe_of(h, Class::Durable);
                let addrs: Vec<Addr> = rig
                    .shard
                    .index
                    .candidates(p)
                    .iter()
                    .map(|s| s.addr())
                    .collect();
                for addr in addrs {
                    if addr.seg() == s2 {
                        rig.shard.unlink(p, addr);
                    }
                }
            }
            assert_eq!(rig.shard.segs.meta(s2).expect("s2").rec_live, 0);

            // Subsequent ticks must set stuck S1 aside and sweep S2 to PendingFree.
            for _ in 0..32 {
                if !rig.step() {
                    rig.tick();
                }
                if state(&rig, s2) == SegState::PendingFree {
                    break;
                }
            }
            assert_eq!(
                state(&rig, s2),
                SegState::PendingFree,
                "S2 (rec_live == 0) must be swept even while S1 was stuck"
            );
            assert_eq!(state(&rig, s1), SegState::Sealed);

            // Verify every live record of S1 (copied or still in S1) is readable.
            for (k, v) in &s1_live {
                assert_eq!(rig.req(dget(k)), Response::Value(v.clone()));
            }

            // Leave space above RESERVE_CKPT and at or below LOW_WATER (as after
            // a checkpoint returns S2 on a tight store) and confirm S1 is chosen
            // again and completes cleanly.
            let _ = held;
            rig.shard.note_index_size();
            let target_free = (rig.shard.segs.reserve_ckpt() + 2).min(rig.shard.segs.low_water());
            rig.leave_free(target_free);
            for _ in 0..64 {
                if !rig.step() {
                    rig.tick();
                }
                if state(&rig, s1) == SegState::PendingFree {
                    break;
                }
            }
            assert_eq!(state(&rig, s1), SegState::PendingFree);
            for (k, v) in &s1_live {
                assert_eq!(rig.req(dget(k)), Response::Value(v.clone()));
            }
            rig.check();
        }

        // Stage 7 review F4: repeated shutdowns in the middle of a sweep on a
        // full store must not wedge the store by piling up partially filled
        // u = 1 sealed D1/D2 segments.
        #[test]
        fn f4_repeated_mid_sweep_shutdowns_on_full_store_keep_progress() {
            let mut c = cfg(RAM_SEGS_MIN_SSD);
            c.nbuckets = 256;
            let mut rig = D0Rig::with(c, 40);
            rig.unchecked = true;

            // Fill the store with durable keys until PUT gets ERR_FULL, then
            // delete half of them so sealed D0 segments hold megabytes of
            // reclaimable garbage while ssd_free stays at or below RESERVE_PUT.
            let big = vec![0x33u8; VAL_MAX];
            let mut live_keys: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            let mut idx = 0u32;
            loop {
                let k = format!("f4k{idx:05}").into_bytes();
                match rig.req(dput(&k, &big, 0)) {
                    Response::Ok => {
                        live_keys.push((k, big.clone()));
                        idx += 1;
                    }
                    Response::ErrFull => break,
                    other => panic!("unexpected: {other:?}"),
                }
            }
            assert!(live_keys.len() >= 200, "need several sealed D0 segments");

            // Delete every even key in a batch (while ssd_free > RESERVE_DELETE)
            // without running cleaner sweeps yet.
            let mut kept: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            for (i, (k, v)) in live_keys.into_iter().enumerate() {
                if i % 2 == 0 {
                    rig.send(ddel(&k));
                } else {
                    kept.push((k, v));
                }
            }
            // Commit the deletes without letting the cleaner sweep yet.
            rig.tick_commit();
            while rig.step() {}
            let replies = rig.take_replies();
            assert!(!replies.is_empty());
            assert!(replies.iter().all(|(_, r)| *r == Response::Ok));
            checkpoint(&mut rig);

            // Pin free segments down to RESERVE_CLEAN (still above RESERVE_CKPT)
            // so the store starts in the exact full-store state of F4.
            rig.shard.note_index_size();
            let clean_reserve = rig.shard.segs.reserve_clean();
            if rig.shard.segs.ssd_free() > clean_reserve {
                rig.leave_free(clean_reserve);
            }
            rig.shard.note_index_size();
            assert!(rig.shard.segs.ssd_free_counted() <= rig.shard.segs.reserve_put());

            // Repeat 12 consecutive clean shutdowns right in the middle of a sweep
            // (more than RESERVE_CLEAN_SEGS + RESERVE_DELETE_SEGS + RESERVE_PUT_SEGS).
            for round in 0..12 {
                // Start a sweep if none is active, read its segment, copy a few
                // records (not enough to finish), then shut down immediately.
                let mut copied_some = false;
                for _ in 0..64 {
                    if let Some(Sweep {
                        phase: SweepPhase::Working { .. },
                        ..
                    }) = rig.shard.cleaner.sweep
                    {
                        step_of(&mut rig, 4);
                        if rig.shard.stats.clean_copy_bytes > 0 {
                            copied_some = true;
                            break;
                        }
                    } else if let Some(io) = rig.io.pop_front() {
                        let ev = rig.complete(io);
                        rig.event(ev);
                    } else {
                        let mut out = Vec::new();
                        rig.shard.clean_tick(4, rig.now, &mut out);
                        rig.take_actions(out);
                        if rig.shard.cleaner.sweep.is_none() && rig.io.is_empty() {
                            break;
                        }
                    }
                }
                assert!(
                    copied_some || rig.shard.segs.ssd_free() > rig.shard.segs.reserve_ckpt(),
                    "round {round}: store wedged before shutdown (free={}, reserve_ckpt={})",
                    rig.shard.segs.ssd_free(),
                    rig.shard.segs.reserve_ckpt()
                );

                // Clean shutdown in the middle of the sweep, then reopen.
                rig.event(Event::Shutdown);
                rig.settle();
                assert_eq!(rig.shard.phase(), Phase::Stopped);
                rig.others.clear();
                rig.crash_and_reopen();
            }

            // Now let the reopened store run freely to reclaim space.
            rig.shard.note_index_size();
            let put_reserve = rig.shard.segs.reserve_put();
            for _ in 0..512 {
                if !rig.step() {
                    rig.tick();
                }
                if rig.shard.segs.ssd_free() > put_reserve {
                    break;
                }
            }
            assert!(
                rig.shard.segs.ssd_free() > put_reserve,
                "store must reclaim space after repeated mid-sweep shutdowns (free={}, reserve_put={}, reserve_ckpt={}, pending={})",
                rig.shard.segs.ssd_free(),
                put_reserve,
                rig.shard.segs.reserve_ckpt(),
                rig.shard.segs.pending_free_count()
            );
            assert_eq!(rig.req(dput(b"after_recovery", &big, 0)), Response::Ok);
            for (k, v) in kept.iter().take(40) {
                assert_eq!(rig.req(dget(k)), Response::Value(v.clone()));
            }
            rig.unchecked = false;
            rig.check();
        }

        // Stage 7 review F4: full all-live segments and a lone all-live partial
        // D2 segment are never copied for no gain, while multiple partial
        // all-live D1/D2 segments merge and trigger condition 2 with cache.
        #[test]
        fn f4_unused_tail_merges_partial_segments_without_looping() {
            let mut tab = SegTab::new(32, 64, 1);
            let reserve_ckpt = tab.reserve_ckpt();
            let low_water = tab.low_water();
            let now = at(1000);

            let add = |tab: &mut SegTab, stream: Stream, total: u32, live: u32, fill: u32| {
                let seg = tab.alloc_ssd(stream, now).expect("seg");
                {
                    let m = tab.meta_mut(seg).expect("meta");
                    m.rec_total = total;
                    m.rec_live = live;
                    m.last_lsn = 10;
                    m.fill = fill;
                }
                tab.seal(seg);
                seg
            };

            // Full all-live segments (within FULL_TAIL_SLACK of SEG_SIZE) have
            // score None and are never picked.
            let _full_d0 = add(&mut tab, Stream::D0, 120, 120, SEG_SIZE - 8_480);
            let _full_d1 = add(&mut tab, Stream::D1, 120, 120, SEG_SIZE - 4_096);
            let _full_d2 = add(&mut tab, Stream::D2, 120, 120, SEG_SIZE);
            assert_eq!(pick_best(&tab, 100, 100), None);

            // A lone partially filled all-live D2 segment with no open D2 and no
            // other D1/D2 candidate is not selected (no self-copy loop).
            let partial_d2_a = add(&mut tab, Stream::D2, 10, 10, 64 * 1024);
            let input_short = SelectInput {
                ckpt_lsn: 100,
                current_seg_seq: 100,
                ckpt_running: false,
                free_segs: low_water,
                pending_free_segs: 0,
                has_closed_cache: false,
                dest_open_unused: DestOpenUnused::default(),
            };
            assert_eq!(select_segment(&tab, &input_short), None);

            // With an open D2 segment, that partial D2 segment CAN be merged into it.
            let input_open_d2 = SelectInput {
                dest_open_unused: DestOpenUnused {
                    d1: 0,
                    d2: 512 * 1024,
                },
                ..input_short
            };
            assert_eq!(select_segment(&tab, &input_open_d2), Some(partial_d2_a));

            // With a second partial all-live D2 segment and no open D2, they can
            // merge together.
            let partial_d2_b = add(&mut tab, Stream::D2, 10, 10, 64 * 1024);
            assert_eq!(select_segment(&tab, &input_short), Some(partial_d2_a));
            assert_ne!(partial_d2_a, partial_d2_b);

            // Condition 2 (closed cache present, free in (low_water, low_water + slack]):
            // unused tail of sealed durable segments triggers the cleaner even
            // when every record is live (rec_live == rec_total).
            let mut tab_cache = SegTab::new(32, 64, 1);
            let p1 = add(&mut tab_cache, Stream::D1, 10, 10, 64 * 1024);
            let _p2 = add(&mut tab_cache, Stream::D1, 10, 10, 64 * 1024);
            assert_eq!(
                tab_cache.durable_byte_totals(),
                tab_cache.scan_durable_byte_totals()
            );
            let input_cache = SelectInput {
                ckpt_lsn: 100,
                current_seg_seq: 100,
                ckpt_running: false,
                free_segs: low_water + LOW_WATER_SLACK,
                pending_free_segs: 0,
                has_closed_cache: true,
                dest_open_unused: DestOpenUnused::default(),
            };
            assert_eq!(select_segment(&tab_cache, &input_cache), Some(p1));
            assert!(reserve_ckpt < low_water);
        }

        // Stage 7 review F3: when the highest-scoring segment does not fit in
        // its destination stream, selection picks another eligible segment that
        // fits its destination instead of returning None.
        #[test]
        fn f3_select_falls_back_to_fitting_segment_when_top_scorer_does_not_fit() {
            let mut tab = SegTab::new(32, 64, 1);
            let reserve_ckpt = tab.reserve_ckpt();
            let now = at(1000);
            let add = |tab: &mut SegTab, stream: Stream, total: u32, live: u32, fill: u32| {
                let seg = tab.alloc_ssd(stream, now).expect("seg");
                {
                    let m = tab.meta_mut(seg).expect("meta");
                    m.rec_total = total;
                    m.rec_live = live;
                    m.last_lsn = 10;
                    m.fill = fill;
                }
                tab.seal(seg);
                seg
            };
            // D0 segment has higher score (50% dead, older) but needs 512 KiB in D1
            // where 0 bytes are available.
            let _d0_too_big = add(&mut tab, Stream::D0, 10, 5, SEG_SIZE);
            // D1 segment has lower score (20% dead, newer) but fits in open D2
            // (900 KiB unused >= 819 KiB live).
            let d1_fits = add(&mut tab, Stream::D1, 10, 8, SEG_SIZE);
            let input = SelectInput {
                ckpt_lsn: 100,
                current_seg_seq: 50,
                ckpt_running: false,
                free_segs: reserve_ckpt,
                pending_free_segs: 0,
                has_closed_cache: false,
                dest_open_unused: DestOpenUnused {
                    d1: 0,
                    d2: 900 * 1024,
                },
            };
            assert_eq!(select_segment(&tab, &input), Some(d1_fits));
        }
    }
}

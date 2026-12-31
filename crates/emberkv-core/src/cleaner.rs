//! Durable-class cleaner segment selection (`docs/architecture.md` sections
//! 7.2, 7.4, 14.1, and 14.2).
//!
//! The rules are pure functions over a `SegTab`; `Shard::cleaner_select` gathers
//! their inputs from the shard. Nothing calls it from `tick` yet: the sweep comes
//! with T-7.3.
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

use crate::api::Phase;
use crate::consts::{DURABLE_GARBAGE_PCT, LOW_WATER_SLACK, SEG_SIZE};
use crate::segtab::{SegMeta, SegState, SegTab};
use crate::shard::Shard;
use crate::types::{Lsn, SegId, Stream};

/// Exact integer score for durable segment selection (`docs/architecture.md`
/// section 14.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanScore {
    /// `u = 0` (`rec_live == 0` or `rec_total == 0`). Always beats every finite
    /// score, including when `age == 0`.
    Infinite,
    /// Exact rational `(dead * age) / live` with `0 < live < rec_total` and
    /// `dead = rec_total - live >= 1`.
    Finite { dead: u32, live: u32, age: u64 },
}

impl CleanScore {
    /// Exact product `dead * age * other_live`, guaranteed not to overflow
    /// `u128` for all `u32` `dead`, `other_live` and all `u64` `age`.
    fn cross(dead: u32, age: u64, other_live: u32) -> u128 {
        let dl = u64::from(dead) * u64::from(other_live);
        u128::from(dl) * u128::from(age)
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
        dead: rec_total - rec_live,
        live: rec_live,
        age,
    })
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
    let mut best: Option<(SegId, CleanScore)> = None;
    for seg in segs.ssd_ids_in_use() {
        let Some(meta) = segs.meta(seg) else {
            continue;
        };
        if !is_candidate(meta, ckpt_lsn) {
            continue;
        }
        let age = current_seg_seq.saturating_sub(meta.seg_seq);
        let Some(s) = score(meta.rec_live, meta.rec_total, age) else {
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
/// 14.2): checks `should_start`, picks the best candidate with `pick_best`, and
/// checks `fits_destination` for that winning candidate.
pub fn select_segment(segs: &SegTab, input: &SelectInput) -> Option<SegId> {
    let (durable_rec_total, durable_rec_live) = segs.durable_totals();
    let trigger = CleanTrigger {
        ckpt_running: input.ckpt_running,
        free_segs: input.free_segs,
        pending_free_segs: input.pending_free_segs,
        low_water: segs.low_water(),
        has_closed_cache: input.has_closed_cache,
        durable_rec_total,
        durable_rec_live,
    };
    if !should_start(&trigger) {
        return None;
    }
    let (seg, _) = pick_best(segs, input.ckpt_lsn, input.current_seg_seq)?;
    let meta = segs.meta(seg)?;
    let dest = dest_stream(meta.stream)?;
    let dest_space = dest_space_bytes(
        input.dest_open_unused.for_dest(dest),
        input.free_segs,
        segs.reserve_ckpt(),
    );
    if !fits_destination(meta.fill, meta.rec_live, meta.rec_total, dest_space) {
        return None;
    }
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
        let unused = |open: Option<SegId>| {
            let fill = open.and_then(|seg| Some(self.segs.meta(seg)?.fill));
            fill.map_or(0, |fill| SEG_SIZE.saturating_sub(fill))
        };
        let [d1, d2] = self.copies.open.map(unused);
        let has_closed_cache = self.segs.ssd_ids_in_use().into_iter().any(|seg| {
            self.segs
                .meta(seg)
                .is_some_and(|m| matches!(m.stream, Stream::C(_)) && m.state == SegState::Sealed)
        });
        let input = SelectInput {
            ckpt_lsn: self.ckpt_lsn,
            // The number of the segment opened last.
            current_seg_seq: self.segs.next_seg_seq().saturating_sub(1),
            ckpt_running: self.ckpt.run.is_some(),
            free_segs: self.segs.ssd_free(),
            pending_free_segs: self.segs.pending_free_count(),
            has_closed_cache,
            dest_open_unused: DestOpenUnused { d1, d2 },
        };
        let picked = select_segment(&self.segs, &input);
        // With a checkpoint running the cleaner rests: that is no attempt.
        if !input.ckpt_running {
            self.ckpt.cleaner_stuck = picked.is_none();
        }
        picked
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

        // In a segment table: only u = 1 segments -> None.
        let mut tab = new_tab(32);
        let _full1 = add_sealed_tracked(&mut tab, Stream::D0, 10, 10, 1, 10, 4096);
        let _full2 = add_sealed_tracked(&mut tab, Stream::D1, 5, 5, 1, 10, 4096);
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
}

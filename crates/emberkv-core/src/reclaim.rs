//! Giving swept segments back, and the checkpoint that runs because space is
//! short (`docs/architecture.md` sections 12.1, 12.3 steps 3 and 8, 12.4 and
//! 13.5).
//!
//! A swept segment is `PendingFree`: the index of the checkpoint on disk may
//! still point into it, and a replay from that checkpoint reads those records.
//! So it is free only once a checkpoint that started after it entered that state
//! is durable, superblock included (INV-12).

use crate::api::{Action, Phase};
use crate::ckpt_format::SegEntry;
use crate::cleaner::{is_candidate, score_segment};
use crate::consts::{CKPT_FREE_DIV, CKPT_URGENT_DIV, CKPT_YIELD_DIV, SEG_SIZE};
use crate::segtab::{ssd_offset, SegState, SegTab};
use crate::shard::Shard;
use crate::types::{Lsn, SegId, Stream};

impl Shard {
    /// Condition 4 of section 12.1. The size of the index
    /// must have been noted (`note_index_size`).
    pub(crate) fn ckpt_space_short(&self) -> bool {
        let free = self.segs.ssd_free_counted();
        let pending = self.segs.pending_free_count();
        let put = self.segs.reserve_put();
        let margin = self.segs.low_water() - put;
        let tight = free <= put + margin / CKPT_FREE_DIV;
        // Rows a, b and c.
        pending >= margin
            || (tight && pending >= margin / CKPT_YIELD_DIV)
            || (free <= put && pending >= margin / CKPT_URGENT_DIV)
            // Row d.
            || (tight
                && self.ckpt.cleaner_stuck
                && (pending >= 1 || self.waits_for_a_checkpoint()))
            // Row d before space is tight (D-42): the cleaner wants to start and
            // every segment it could take waits for a checkpoint. After a fill
            // there has been none, and one started only once space is tight
            // leaves the cleaner too little room (BUG-7).
            || (free <= self.segs.low_water()
                && pending == 0
                && self.ckpt.cleaner_stuck
                && self.waits_for_a_checkpoint())
            // Row e (D-42): writes still wait below their reserve and neither
            // the cleaner nor cache reclamation is freeing space.
            || self.wait_needs_ckpt()
    }

    /// True when a checkpoint would give segments back, or let the cleaner go on.
    pub(crate) fn ckpt_could_help(&self) -> bool {
        self.segs.pending_free_count() >= 1
            || self.waits_for_a_checkpoint()
            || self.dead_replay_waits_for_a_checkpoint()
    }

    /// True when `tick` would start a checkpoint for lack of space: the cleaner
    /// runs after the checkpoint in a tick, and can make one due.
    pub(crate) fn ckpt_space_pending(&self) -> bool {
        self.phase == Phase::Ready
            && self.ckpt.run.is_none()
            && self.ckpt_space_short()
            && self.ckpt_may_retry()
    }

    /// Rows d and d2 look for a segment blocked by its LSN.
    fn waits_for_a_checkpoint(&self) -> bool {
        self.segs.ssd_ids_in_use().into_iter().any(|seg| {
            self.segs.meta(seg).is_some_and(|m| {
                m.last_lsn > self.ckpt_lsn
                    && is_candidate(m, self.install.mark())
                    && self.cleaner_allows(seg)
                    && score_segment(m.fill, m.rec_live, m.rec_total, 0).is_some()
            })
        })
    }

    /// Row e can move the replay point for a blocked writer if the old segment
    /// can then be swept without a destination allocation.
    fn dead_replay_waits_for_a_checkpoint(&self) -> bool {
        let Some(seg) = self.ckpt_replay else {
            return false;
        };
        self.segs
            .meta(seg)
            .is_some_and(|m| m.rec_live == 0 && is_candidate(m, self.install.mark()))
            && self.cleaner_allows_except_replay(seg)
            && self.replay_from().is_some_and(|(next, _, _)| next != seg)
    }

    /// Drops from the returned set of the running checkpoint what must not be
    /// given back: a segment that still has an image (it may still be written or
    /// read from it), one with a cleaner read in flight, and the replay segment
    /// (INV-11). They stay `PendingFree` for the next one.
    pub(crate) fn keep_returnable(&mut self) {
        let Some(run) = self.ckpt.run.as_mut() else {
            return;
        };
        let segs = &self.segs;
        let reading = &self.cleaner.reading;
        let replay = run.replay_seg();
        run.returned.retain(|&s| {
            s != replay
                && segs
                    .meta(s)
                    .is_some_and(|m| m.image.is_none() && !reading.contains_key(&(s, m.seg_seq)))
        });
    }

    /// Step 8 of section 12.3, once the superblock of the new checkpoint is
    /// durable: the CKPT segments of the previous one and the returned set are
    /// free, with one `Trim` per run of consecutive ids over both.
    pub(crate) fn release_at_effect(
        &mut self,
        old: &[SegId],
        returned: &[SegId],
        replay_seg: SegId,
        out: &mut Vec<Action>,
    ) {
        let mut freed = Vec::with_capacity(old.len() + returned.len());
        for &seg in old {
            let released = self.segs.release_ckpt(seg);
            debug_assert!(released, "segment {} is not a CKPT segment", seg.0);
            if released {
                freed.push(seg);
            }
        }
        let mut of_the_log = false;
        for &seg in returned {
            let d0 = self.segs.meta(seg).is_some_and(|m| m.stream == Stream::D0);
            let released = self.segs.free_pending(seg);
            debug_assert!(released, "segment {} is not PendingFree", seg.0);
            if released {
                freed.push(seg);
                of_the_log |= d0;
            }
        }
        // The log before the replay segment has holes now: `check.rs` follows it
        // from there.
        if of_the_log {
            self.d0_base = self.base_at(replay_seg);
        }
        self.stats.segs_freed += freed.len() as u64;
        trim(&freed, out);
    }

    /// `d0_base` for a log followed from `seg`, the replay segment of the
    /// checkpoint in effect: the segment and the LSN before its first record.
    fn base_at(&self, seg: SegId) -> (SegId, Lsn) {
        let first = self
            .segs
            .meta(seg)
            .filter(|m| m.state != SegState::Reserved)
            .map(|m| m.first_lsn);
        (
            seg,
            first.map_or(self.ckpt_lsn, |lsn| lsn.saturating_sub(1)),
        )
    }

    /// After the slots are counted again at the opening (section 13.5): the
    /// segments the loaded table holds as `PendingFree`, restored as `Sealed`,
    /// go back to that state when no slot points into them.
    ///
    /// One that a slot points into stays `Sealed`. It was swept while the
    /// checkpoint was being written, and a page copied before the sweep holds the
    /// old address: the record there is the only one the store knows now.
    /// Returning the segment would lose it, so it has to be swept again. A
    /// segment of the replayed chain is left alone too (INV-11).
    pub(crate) fn restore_pending(&mut self, table: &[SegEntry], chain: &[SegId]) {
        for e in table.iter().filter(|e| e.state == SegState::PendingFree) {
            let unused = self
                .segs
                .meta(e.seg)
                .is_some_and(|m| m.seg_seq == e.seg_seq && m.stream == e.stream && m.rec_live == 0);
            if unused && !chain.contains(&e.seg) {
                self.segs.mark_pending_free(e.seg);
            }
        }
    }
}

/// One `Trim` for each run of consecutive ids.
fn trim(segs: &[SegId], out: &mut Vec<Action>) {
    for (first, count) in SegTab::ranges_of(segs) {
        out.push(Action::Trim {
            offset: ssd_offset(first, 0),
            len: u64::from(count) * u64::from(SEG_SIZE),
        });
    }
}

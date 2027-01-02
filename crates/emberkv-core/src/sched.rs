//! Background work in `tick` (`docs/architecture.md` section 15).
//!
//! Each tick runs the jobs in a fixed order, each with its own budget:
//!
//! 1. the D0 commit: start one if none is in flight and records are waiting;
//! 2. eviction from RAM while free RAM segments are below `RAM_FREE_MIN`, at
//!    most `TICK_BUDGET` records. It emits the `Write`s of the cache stream
//!    buffers it fills or closes early;
//! 3. expiry of whole cache segments, at most `TICK_BUDGET` records;
//! 4. one step of the checkpoint: it copies at most `ckpt_pages_per_tick` main
//!    index pages (`ckpt`);
//! 5. one sweeping step of the cleaner, at most `TICK_BUDGET` records
//!    (`cleaner`);
//! 6. `WakeAt` after `TICK_WAKE_NS` while background work is unfinished.
//!
//! The order and the budgets are part of the deterministic behaviour.

use crate::api::{Action, IoBuf, Phase};
use crate::consts::{TICK_BUDGET, TICK_WAKE_NS};
use crate::shard::Shard;
use crate::types::Time;

impl Shard {
    /// Runs the background jobs of one tick of a `Ready` or `Draining` shard.
    /// `now` carries store time in `wall_s`.
    pub(crate) fn run_background(&mut self, now: Time, out: &mut Vec<Action>) {
        if !self.cache_is_quiet() {
            // Step 1: the D0 commit (section 10.2).
            self.pump_commit(out);
            // Step 2: eviction from RAM (section 8.1).
            self.evict_tick(TICK_BUDGET, now, out);
            // Step 3: expired and evicted cache segments (sections 11.2, 11.3).
            self.cache_reclaim_tick(TICK_BUDGET, now, out);
        }
        // Step 4: the checkpoint (section 12).
        self.ckpt_tick(now, out);
        // Step 5: one sweeping step of the cleaner (section 14).
        self.clean_tick(TICK_BUDGET, now, out);
    }

    /// Step 6 runs after the drain transition, which can start a fresh
    /// checkpoint without submitting I/O.
    pub(crate) fn wake_background(&self, now: Time, out: &mut Vec<Action>) {
        let pending = self.ckpt_pending()
            || self.cleaner_pending()
            || self.ckpt_space_pending()
            || self.space_wait_pending()
            || (!self.cache_is_quiet()
                && (self.eviction_pending() || self.cache_reclaim_pending()));
        if self.phase != Phase::Stopped && pending {
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns.saturating_add(TICK_WAKE_NS),
            });
        }
    }

    /// Starts a D0 commit when none is in flight and some record is not
    /// submitted yet, and counts it.
    pub(crate) fn pump_commit(&mut self, out: &mut Vec<Action>) {
        if !self.d0.as_ref().is_some_and(|d0| d0.commit_ready()) {
            return;
        }
        // Before the pump, because it rounds `fill` up to a block.
        let used = self.d0_unsubmitted_bytes();
        let Some(d0) = self.d0.as_mut() else {
            return;
        };
        let first = out.len();
        if !d0.pump(&mut self.segs, &mut self.io, out) {
            return;
        }
        let written: u64 = out[first..].iter().map(write_len).sum();
        self.stats.ssd_bytes_d0 += written;
        self.ckpt.d0_bytes += written;
        self.stats.commits += 1;
        self.stats.commit_records += std::mem::take(&mut self.d0_unsubmitted);
        self.stats.commit_pad_bytes += written.saturating_sub(used);
    }

    /// Bytes appended to D0 segments, headers included, and not submitted yet.
    fn d0_unsubmitted_bytes(&self) -> u64 {
        let open = self.d0.as_ref().and_then(|d0| d0.open_seg());
        self.d0_closing
            .iter()
            .copied()
            .chain(open)
            .filter_map(|seg| self.segs.meta(seg))
            .map(|m| u64::from(m.fill.saturating_sub(m.flushed)))
            .sum()
    }
}

/// Bytes a `Write` submits; 0 for any other action.
fn write_len(action: &Action) -> u64 {
    match action {
        Action::Write {
            buf: IoBuf::Owned(buf),
            ..
        } => buf.len() as u64,
        Action::Write {
            buf: IoBuf::Shared { len, .. },
            ..
        } => u64::from(*len),
        _ => 0,
    }
}

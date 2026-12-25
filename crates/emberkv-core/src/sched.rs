//! Background work in `tick` (`docs/architecture.md` section 15).
//!
//! Each tick runs the jobs in a fixed order, each with its own budget. Stage 2
//! has steps 2 and 6:
//!
//! 2. eviction from RAM while free RAM segments are below `RAM_FREE_MIN`, at
//!    most `TICK_BUDGET` records;
//! 6. `WakeAt` after `TICK_WAKE_NS` while background work is unfinished.
//!
//! The order and the budgets are part of the deterministic behaviour.

use crate::api::Action;
use crate::consts::{TICK_BUDGET, TICK_WAKE_NS};
use crate::shard::Shard;
use crate::types::Time;

impl Shard {
    /// Runs the background jobs of one tick of a `Ready` shard. `now` carries
    /// store time in `wall_s`.
    pub(crate) fn run_background(&mut self, now: Time, out: &mut Vec<Action>) {
        // Step 2: eviction from RAM (section 8.1).
        self.evict_tick(TICK_BUDGET, now);
        // Step 6.
        if self.eviction_pending() {
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns.saturating_add(TICK_WAKE_NS),
            });
        }
    }
}

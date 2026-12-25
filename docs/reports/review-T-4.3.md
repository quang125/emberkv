# Review T-4.3

- Commit: 991369f "T-4.3: D0 image eviction, hot copies and promotion", read at 6ea5ea7.
- Gates rerun: not by this review (the coordinator reruns them).
- Verdict: **BLOCK** (finding 1). No loss of acknowledged data and no return of deleted data was found.

Reproductions, the proposed fix for finding 1 and the proposed test for finding 2 are in
`/home/a/code/reports-en/review-T-4.3.patch` (applies to 6ea5ea7; tests `rv_*` in `ops.rs`).

## Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `crates/emberkv-core/src/ram.rs:287-291` (`evict_urgent`, `Urgent::Cursor`) | Emergency eviction can pick a segment it then does not free, and the write is refused although RAM could be freed. See "Finding 1". | `rv_urgent_cursor_with_released_left`: `ERR_FULL` with 30 evictable segments queued. `rv_refused_put_loses_the_old_value`: a cache PUT gets `ERR_FULL`, and the old value of its key is gone. Both pass with the fix. |
| 2 | SHOULD FIX | `crates/emberkv-core/src/ops.rs:1001` (`begin_verify` after `evict_urgent`) | The code is right, but no existing test holds the order. With `begin_verify` moved before the eviction, the write keeps the old address of a hot copy that the eviction has just sent home (INV-24). That bug passes all 387 core unit tests, `stage4_evict`, `stage4_get`, `stage4_verify`, and 300 seeds of `durable-basic`. | Mutant B below. Proposed test: `rv_urgent_eviction_that_moves_the_old_record_of_the_write`; it passes on the real code and fails on the mutant with INV-24. |
| 3 | SHOULD FIX (may go to T-4.4) | `crates/emberkv-sim/src/scenario.rs`, `durable_basic` | In the simulator, `durable-basic` does not reach most of this task. In seeds 0..12 it made 1878 copies from D0 or a cold read, but no return to `home`, no hot copy moved to another hot segment, no parked segment and no emergency eviction. | Count the branches in `evict_record`, `settle` and `evict_urgent`. Proposed: a scenario with `HotMode` on the durable group, small values mixed in (over 256 records per segment), short gaps, and few RAM segments. |
| 4 | NOTE | `crates/emberkv-core/src/ram.rs:763` (`sweep_segment`) | If a record in a `RAM_HOT` image does not decode, the sweep removes the slots of durable hot copies whose originals are intact. Those keys answer `NOT_FOUND` until the next recovery. This follows `formats.md` 7.4 and needs damaged RAM, so it is not a defect of this task. | By reading. If wanted: state the behaviour in `architecture.md` 8.4. |
| 5 | NOTE | `crates/emberkv-core/src/ops.rs:977-985` | The index capacity probe is skipped when the old record is in RAM, and the emergency eviction may then remove that slot (expired hot copy). Another write can take the free slot before the install, which ends in the existing `Fatal` "no index slot left for a committed record". The same end was already possible with two concurrent new keys. | By reading; not reproduced. |
| 6 | NOTE | `ops.rs` `unlink_where`; `ram.rs` `copy_to_hot`, `evict_record` | Three planted bugs with little or no effect survive: A, E and H below. | Proposed asserts: `rec_live` of the home segment after a sweep; `epoch` of a copy whose source has an older epoch than the shard; `ram_drop_expired` after evicting an expired hot copy. |

### Finding 1

`walk_blocked` accepts the cursor segment when no record in `cur.left` is blocked any more. `evict_urgent`
then only calls `walk_cursor`, which walks the rest. It never looks at `cur.left` again, so `settle` finds
it non-empty and parks the segment. Nothing is freed, no other segment is tried, and the append fails.

Sequence: a tick stops on `TICK_BUDGET` after passing a locked record; the lock is released by `SyncDone`;
a write needs a RAM segment while none is free, before the cursor segment has been finished and rechecked.

The lines are older than this task, but real locks on evictable records exist only since T-4.3. It breaks:

- the T-4.3 contract and acceptance 8: `ERR_FULL` only when no segment can be freed;
- D-22: a refused write leaves no trace. The walk has already dropped cache records and moved slots.

The refused PUT was never acknowledged and the lost value is in the cache group, so no durable data is lost.

Fix that was tried (both tests pass, and no other unit test changed):

```rust
Urgent::Cursor => {
    if self.walk_cursor(None, now) == 0 {
        // Records left behind whose lock is free by now: `urgent_victim` checked them.
        if let Some(last) = self.evict.parked.len().checked_sub(1) {
            self.recheck_one(last, None, now);
        }
    }
}
```

## What was checked

- **Only copy.** A D0 image is dropped only for a segment in the new area. `queue_durable_d0` and
  `drop_image` both require `Sealed` and `durable >= fill`; `durable` moves only in `on_sync_done`. The open
  and reserved segments never enter the queue. A failed Write or Sync is `Fatal`, and no tick runs after it.
- **`home` accounting.** Read for overwrite, DELETE, expiry on GET and on eviction, sweep, install, replay,
  promotion, hot to hot and return to `home`. In my simulator builds, `rec_live` was recomputed from the
  index at every structural check and always matched.
- **Interleavings.** Every operation that remembers an address holds its key lock, and eviction leaves locked
  records alone. The cold GET copies before it releases the lock. Eviction keeps no lock. The tick loop is
  bounded by its budget and by queue length, also when every segment is pinned.
- **The "T-4.2 fix"** (victim search before the index probe) is right. The search is read-only, a RAM refusal
  no longer reserves an overflow bucket, and an index refusal happens before any eviction. Apart from
  finding 1, the refused paths have no side effects.
- **Fixtures.** `stage3_recover.rs` still writes a chain longer than the RAM budget and now checks each reply.
  `stage3_runner.rs` drops the "ERR_FULL from RAM" count of `durable-basic`, which eviction made obsolete, and
  replaces it with a directed test. Neither is weaker for its purpose.
- **Mutant patches.** T-2.6-a and -c plant the same bug as before. T-2.6-d is now planted in the two RAM
  eviction sites instead of `drop_slot`: same bug, without the GET-expiry site that `drop_slot` also covered.
- **Own crash loop.** Four scenarios (hot reads on the durable group, mixed small and large values, 1 to 5
  crashes) with `ram_segs` 6 to 8. This needed `RAM_SEGS_MIN_SSD` lowered to 6 in the throwaway copy. All passed:

| `TICK_BUDGET` / `RAM_FREE_MIN` | Seeds per scenario | Why |
|---|---|---|
| 256 / 4 (production) | 250 | normal ticks |
| 24 / 1 | 250 (80 for the fourth) | long walks, some emergency evictions of the cursor |
| 40 / 0 | 80 | every eviction is an emergency one |
| 9 / 3 | 80 | very short walks |

  The loop did not hit finding 1: every emergency eviction in the logged sample freed a segment.

- **Planted bugs.** Eight, each against the core unit tests, `stage4_evict`, `stage4_get`, `stage4_verify`
  and 300 seeds of `durable-basic`. The survivors A, B and E also ran 40 seeds each of two of my scenarios.

| Bug | Existing tests | Own scenarios |
|---|---|---|
| A: a sweep does not lower `rec_live` of the home segment | survives | survives (a sweep needs a damaged RAM image) |
| B: `begin_verify` runs before the emergency eviction | **survives** | caught |
| C: eviction ignores the key lock for D0 images | caught by one unit test, not by the simulator | not run |
| D: the cold GET releases the lock before it copies to the hot area | caught by `durable-basic` | not run |
| E: a hot copy gets the current epoch, not that of its source | survives | survives |
| F: an image counts as durable once its Write is submitted | caught only by the `segtab` unit tests | not run |
| G: `freq` is not reset on return to `home` | caught by one unit test | not run |
| H: an expired hot copy goes home instead of being removed | survives (GET still checks the expiry) | not run |

## Not checked

- The gates and `scripts/mutants.sh`; the refreshed patches were compared by reading only.
- The integration tests and the simulator gate with the proposed fix. With the patch applied, the core unit
  tests pass (390, 3 of them new).
- Injected read errors combined with eviction in the simulator (T-4.4).
- `ram_segs` below 32 with an unmodified build: `Shard::open` refuses it.
- Eviction speed, and the cost of `urgent_victim` when many segments are pinned.

## After the fixes

Checked by the coordinator at `6a301d6`. Verdict: PASS.

- Finding 1: fixed as proposed. Without the fix, `urgent_eviction_rechecks_the_records_left_behind` and
  `a_put_that_evicts_the_cursor_segment_keeps_its_key` fail; with it, they pass.
- Finding 2: `urgent_eviction_may_move_the_old_record_of_the_write` holds the order.
- Finding 3: goes to T-4.4, whose scenario must reach emergency evictions, parked segments and returns to `home`.
- Findings 4 to 6: accepted, no change.

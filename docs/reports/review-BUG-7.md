# Review: BUG-7 (D-42) durable writes wait for reclamation instead of ERR_FULL

- **Scope:** `git diff 1de7400 HEAD` (`270faaa`)
- **Verdict:** BLOCK (3 BLOCKER, 4 SHOULD FIX, 3 NOTE)

## Findings

### BLOCKER

1. **Unbounded parked memory on hot keys (`SPACE_WAIT_MAX` counts only distinct locks, not queued writes)**
   - **Location:** `crates/emberkv-core/src/space.rs:76`, `crates/emberkv-core/src/ops.rs:432-434`
   - **Details:** `must_wait_for_space` checks `self.wait.order.len() >= SPACE_WAIT_MAX`, which bounds only the number of distinct lock keys in `SpaceWait::order`. When a lock key is already parked (`self.wait.has(lock)`), `submit_request` unconditionally inserts every arriving request on that lock into `self.ops` and `self.wait.behind[lock]` without checking `SPACE_WAIT_MAX`. In addition, when `wait.order.len() == SPACE_WAIT_MAX` and space has just risen above `RESERVE_PUT` after step 3 (`cache_reclaim_tick`) before the next `WakeAt` tick, a newly arriving `PUT` on a new key sees `must_wait_for_space == false` and jumps ahead of the 4096 waiting writes.
   - **Concrete scenario:** At `free == RESERVE_PUT` while reclamation runs, client 1 sends `PUT(k1, 64 KiB)`, putting 1 lock in `wait.order`. Clients then pipeline 50,000 `PUT(k1, 64 KiB)` requests on `k1` (or across a few hot keys). `wait.order.len()` remains 1 (`< 4096`), while `self.ops` and `wait.behind` retain >3 GiB of 64 KiB values in heap memory, violating D-42 ("At most `SPACE_WAIT_MAX` commands wait; one more is not made to wait").
   - **Fix:** Track the total count of parked durable writes (`SpaceWait::writes`) across heads and followers in `behind`. Enforce `SPACE_WAIT_MAX` against `writes` in both `must_wait_for_space` and `submit_request` (when `wait.has(lock)` and `is_full()`, immediately refuse arriving durable `PUT`/`DELETE` with `ERR_FULL` and `full_ssd += 1`, preserving INV-6, INV-22 and INV-23; `GET` carries no value and still queues behind its lock). On `Event::Request`, if `wait.is_full()`, wake ready waiting heads before submitting the new request so a newcomer cannot jump a full queue.

2. **Clean shutdown unconditionally refuses the parked head with `ERR_FULL` even when space is already free, while admitting follower writes on the same key**
   - **Location:** `crates/emberkv-core/src/space.rs:173-185`, `crates/emberkv-core/src/shard.rs:411-415`
   - **Details:** In `Shard::tick`, `wake_waiting` runs before `run_background`. When step 3 (`cache_reclaim_tick`) frees a cache segment, `ssd_free_counted()` rises above `RESERVE_PUT`, leaving `self.wait` non-empty until the next `WakeAt` tick. If `Event::Shutdown` arrives before that `WakeAt`, `wake_waiting` hits the special-case `if self.phase == Phase::Draining` branch and unconditionally replies `ERR_FULL` (`full_ssd += 1`) to the parked head write. Immediately afterward, `run_behind` executes follower requests on the same key via `run_queued` -> `start_durable`, which checks `ssd_free_counted() <= reserve` (false) and succeeds with `Response::Ok`.
   - **Concrete scenario:** Store is at `free == RESERVE_PUT` with a cache segment in `ReclaimPhase::Walking`. Client sends `req1 = PUT(k, "v1")` (parks) and `req2 = PUT(k, "v2")` (queues behind `req1`). `tick` finishes reclaiming the cache segment (`free == RESERVE_PUT + 1`) and emits `WakeAt`. `Event::Shutdown` arrives before `WakeAt`. `req1` gets `ERR_FULL` despite free space above `RESERVE_PUT`, while `req2` behind it returns `OK`.
   - **Fix:** Remove the special-case `if self.phase == Phase::Draining` branch in `wake_waiting` and always run the popped head through `run_queued` with `admitting = true`. During `Draining`, `must_wait_for_space` is already `false`, so `start_durable` refuses with `ERR_FULL` and `full_ssd += 1` (no LSN) when `free <= reserve`, and admits the head consistently with `run_behind` when `free > reserve`.

3. **Checkpoint Row e triggers unnecessary full-index checkpoints after step 3 already freed space or while cache reclamation is actively freeing segments**
   - **Location:** `crates/emberkv-core/src/reclaim.rs:44`
   - **Details:** Row e checks `!self.wait.is_empty() && !self.cleaner_can_act() && self.ckpt_could_help()`. It does not check whether the head of `self.wait` still lacks space (`ssd_free_counted() <= head_reserve`), nor whether cache reclamation is already freeing a segment without a checkpoint (`cache_reclaim_can_act()` or `CacheRead`/`CacheWrite` in flight).
   - **Concrete scenario:** Mixed store at `free == RESERVE_PUT` with 1 `PendingFree` durable segment (or 1 sealed durable segment with `last_lsn > ckpt_lsn`), `cleaner_can_act() == false`, and a closed cache segment ready for eviction. A durable `PUT` parks. In the next `tick`, step 3 (`cache_reclaim_tick`) either starts a `CacheRead` or finishes freeing the cache segment (`free == RESERVE_PUT + 1`). Step 4 (`ckpt_tick`) runs in the same tick and Row e immediately starts a full-index checkpoint (rewriting the whole index) even though space was just freed or is already being reclaimed by cache eviction with zero write amplification.
   - **Fix:** Gate Row e on `Shard::wait_needs_ckpt`: the head write must still be at or below its reserve (`head_lacks_space()`), neither the cleaner nor cache reclamation (`cache_reclaim_can_act() || cache_io_in_flight()`) can free a segment, and `ckpt_could_help()`. Update `docs/architecture.md` section 12.1 Row e to match (R2).

### SHOULD FIX

4. **`waits_for_a_checkpoint()` ignores a dead sealed `ckpt_replay` segment, causing premature `ERR_FULL`**
   - **Location:** `crates/emberkv-core/src/reclaim.rs:62-74`, `crates/emberkv-core/src/cleaner.rs:480-488`
   - **Details:** `waits_for_a_checkpoint()` calls `self.cleaner_allows(seg)`, which rejects `self.ckpt_replay == Some(seg)`, and also requires `m.last_lsn > self.ckpt_lsn`. If the previous checkpoint's `replay_seg` is now `Sealed` and holds garbage while D0 has already moved on (`replay_from()` returns a different segment), a checkpoint taken now would move `ckpt_replay` off it and make it immediately sweepable, yet both `cleaner_choice()` and `waits_for_a_checkpoint()` skip it.
   - **Concrete scenario:** Checkpoint 1 sets `ckpt_replay = Some(S0)`. Later writes seal `S0`, open `S1`, and delete all keys in `S0` (`S0.rec_live == 0`), with no other garbage and `pending == 0` at `free == RESERVE_PUT`. A durable `PUT` arrives: `cleaner_allows(S0)` is false, `waits_for_a_checkpoint()` is false, `space_can_come()` is false, and the `PUT` gets `ERR_FULL` immediately even though a checkpoint would move `ckpt_replay` to `S1` and reclaim `S0` with zero copies.
   - **Fix:** Split `cleaner_allows` into `cleaner_allows_except_replay` and include a sealed durable segment with `self.ckpt_replay == Some(seg)` in `waits_for_a_checkpoint()` whenever `m.last_lsn <= self.install.mark()` and `self.replay_from()` already points to a different segment.

5. **`SpaceWait::stalls` is not reset when a real durable DELETE frees live data, causing premature `ERR_FULL`**
   - **Location:** `crates/emberkv-core/src/space.rs:51-67`, `crates/emberkv-core/src/space.rs:182-184`, `crates/emberkv-core/src/ops.rs:1508-1527`
   - **Details:** `wait.reset_progress()` is called only when a parked head takes an LSN in `wake_waiting` or when `wait` becomes empty. Durable `DELETE`s that bypass `wait` (when `RESERVE_DELETE < free <= RESERVE_PUT`) or run in `run_behind` after a refused head do not reset `wait.stalls` / `best_free`.
   - **Concrete scenario:** At `free == RESERVE_PUT`, `PUT1` is parked with `stalls == SPACE_WAIT_CKPTS_MAX - 1` (or `PUT1` + `DELETE1` + `PUT2` at `stalls == SPACE_WAIT_CKPTS_MAX`). Real `DELETE`s remove half the live keys in the store. When they commit (or after the checkpoint that advances `ckpt_lsn` over the deleted segments with `pending == 0`), `stalls` reaches `SPACE_WAIT_CKPTS_MAX` and `PUT` is refused with `ERR_FULL` right before the cleaner can sweep the newly dead segments.
   - **Fix:** Call `self.wait.reset_progress()` in `Shard::install` when `probe.class == Class::Durable && old.is_some()` (an existing live durable record was actually replaced or removed). Non-existent `DELETE`s (`old == None`) do not reset stalls, so finite `ERR_FULL` on a full live store is preserved.

6. **`D0Rig::settle()` ticks unconditionally while `!wait.is_empty()` without checking `WakeAt`, masking missing-wake bugs in core unit tests**
   - **Location:** `crates/emberkv-core/src/shard.rs:785`, `crates/emberkv-core/src/shard.rs:1015-1029`
   - **Details:** `D0Rig::take_actions` discards `Action::WakeAt`, and `D0Rig::settle()` calls `self.tick()` whenever `self.io` is empty and `!self.shard.wait.is_empty()`. If a bug ever left a parked write with no I/O in flight and no `WakeAt` emitted (a permanent hang in `Harness`, `Runner`, and `emberkv-uring`), `D0Rig::settle()` would still wake it and pass the unit tests.
   - **Concrete scenario:** Breaking `space_wait_pending()` to return `false` when `head_can_start()` is true leaves `a_put_waits_for_a_closed_cache_segment_to_be_evicted` permanently stuck in `Harness`, yet `D0Rig::settle()` ticks anyway and passes.
   - **Fix:** Track `wake_pending: bool` in `D0Rig` (set on `Action::WakeAt`, cleared at `tick` and `crash_and_reopen`) and assert `self.wake_pending` in `D0Rig::settle()` before issuing a wake tick while `!self.shard.wait.is_empty()`.

7. **`space_can_come()` prematurely refuses a durable write when the cleaner stalled only on `ram_free == 0` while RAM eviction is actively pending**
   - **Location:** `crates/emberkv-core/src/space.rs:117-143`, `crates/emberkv-core/src/cleaner.rs:465-510`
   - **Details:** When a sweep stalls on `Handled::NoRoom` only because `ram_free == 0` (with `ssd_free > reserve_ckpt` and evictable RAM segments queued so `eviction_pending() == true`), `is_no_room_suppressed` suppresses the sweep until `evict_tick` frees a RAM segment. `cleaner_can_act()` returns `false` in the meantime, so `space_can_come()` returns `false` and refuses an arriving durable `PUT` with `ERR_FULL` (`full_ssd += 1`) instead of waiting for the pending RAM eviction.
   - **Concrete scenario:** Store at `free == RESERVE_PUT` with two mostly-dead cleanable sealed D0 segments (`last_lsn <= ckpt_lsn`) and `ram_free == 0` with `RAM_NEW` segments queued in `new_area` (`eviction_pending() == true`). Cleaner attempts to open D1, stalls on `ram_free == 0`. A durable `PUT` arrives before `evict_tick` runs and immediately gets `ERR_FULL` instead of waiting for eviction + sweep + checkpoint.
   - **Fix:** Include `self.cleaner_waits_for_ram()` (`ram_free == 0 && eviction_pending() && cleaner.sweep.is_some_and(|s| s.stalled)`) in `space_can_come()`. Because `eviction_pending()` drives `WakeAt` in `wake_background`, the shard always wakes and terminates finitely.

### NOTE

8. **Row d2 triggers at `LOW_WATER` on a single sealed durable segment in mixed/cache-heavy workloads**
   - **Location:** `crates/emberkv-core/src/reclaim.rs:39-42`, `crates/emberkv-sim/tests/stage6_runner.rs:826-827`
   - **Details:** In workloads where cache segments keep `free` around `LOW_WATER` (such as `cache-ssd` seeds 1 and 2, or T-7.6's 24-hour mixed run), Row d2 starts a full-index checkpoint as soon as `pending == 0` and any single sealed durable segment has `last_lsn > ckpt_lsn` and a dead record or unused tail while older segments have no garbage. It does not loop continuously because `pending` becomes `>= 1` once that segment is swept, and it matches `docs/architecture.md` section 12.1 (D-42), so no code change is made without a new decision.

9. **`note_ckpt` allows `SPACE_WAIT_CKPTS_MAX + 1` unproductive checkpoints (baseline plus stalls)**
   - **Location:** `crates/emberkv-core/src/space.rs:51-67`, `crates/emberkv-core/src/reclaim_tests.rs:1229-1244`
   - **Details:** Because `best_free` starts at `0`, the first checkpoint after the queue forms sets `best_free = free` with `stalls = 0`, even if it freed zero segments, so `SPACE_WAIT_CKPTS_MAX` (4) additional unproductive checkpoints run before refusal (5 total). This matches D-42's wording ("no more free segments than the best checkpoint since the queue formed") and the unit test.

10. **Simulator checks and digests review; re-verification note**
    - **Location:** `crates/emberkv-sim/tests/stage3_runner.rs`, `stage4_runner.rs`, `stage6_runner.rs`, `stage7_space.rs`
    - **Details:** No simulator invariant or check was weakened: `stage3_runner.rs` preserves reserve-refusal coverage with an 18-segment test alongside `space_waits > 0` on 24-segment stores, and `stage4_runner.rs`/`stage6_runner.rs` retain exact digest and counter assertions. `stage7_space.rs` exercises concurrent overwrites with out-of-order I/O and `WakeAt`, though crash/shutdown with parked writes remain covered by core `D0Rig` tests and existing crash scenarios rather than `stage7_space.rs`. Note that the Row e and `waits_for_a_checkpoint` fixes above may alter the exact action digest of the 24-segment `durable-basic` seeds (1, 42) when tests and simulator gates are next run.

## Checklist Summary

- Parked write never woken: verified liveness of `space_can_come()` vs `wake_background()` / in-flight I/O; hardened `D0Rig::settle()` to assert `WakeAt` (Finding 6).
- Wake loop at one instant: verified `wake_waiting` removes at least one queued head per iteration with `admitting = true`, and `wake_background` does not spin without progress.
- Per-key write ordering: verified `wait.has(lock)` ahead of `locks.is_held(lock)` and `run_behind`; fixed shutdown head-refusal vs follower-admission mismatch (Finding 2) and queue jumping at `SPACE_WAIT_MAX` (Finding 1).
- Clean shutdown / crash / replies after crash: fixed `Draining` head refusal when space is already free (Finding 2); verified crash discards parked writes with no D0 record, no LSN, and no post-crash replies.
- `ERR_FULL` accuracy: fixed premature `ERR_FULL` for dead `ckpt_replay` segments (Finding 4), post-DELETE `stalls` (Finding 5), and RAM-stalled cleaner with `eviction_pending` (Finding 7); verified finite refusal on a full live store.
- Bounded parked memory: fixed unbounded `wait.behind` queueing on hot keys (Finding 1).
- Checkpoint triggers: fixed Row e firing after step 3 freed space or during active cache reclamation (Finding 3); noted Row d2 in mixed workloads (Finding 8).
- Cleaner reserve: verified `start_durable` (`RESERVE_PUT`/`RESERVE_DELETE`) and `D0Log::open_next` (`RESERVE_CLEAN`) keep `RESERVE_CLEAN_SEGS` + `RESERVE_CKPT` intact for D1/D2/CKPT.
- INV rules: checked INV-1, 6, 11, 12, 13, 14, 16, 17, 18, 22, 23, 24.

## Post-fix CI test updates

Both failures from CI after commit `2edb2b9` are test expectations moved by the corrected review-fix behaviour, not code faults:

1. `cleaner::shard_tests::sweep::the_replay_segment_is_no_candidate` (`crates/emberkv-core/src/cleaner.rs`):
   - **Cause:** Finding 4 added a sealed previous `ckpt_replay` segment (whose replay point has moved on) to `waits_for_a_checkpoint()`. At `reserve_put`, `rig.req` therefore parked the PUT and ran a checkpoint that moved `ckpt_replay` off `seg` and returned `Ok` instead of immediately returning `ErrFull`.
   - **Update:** Assert that `rig.send` at `reserve_put` parks the PUT without issuing an LSN (proving `seg` still does not count as free), that freeing one segment wakes it on `rig.tick()` while `ckpt_replay` is still `Some(seg)` and starts the Row d/d2 checkpoint, and that `rig.settle()` completes both so `seg` becomes a cleaner candidate. Updated `docs/architecture.md` section 12.1 Rows d and d2 to match `waits_for_a_checkpoint()`.

2. `reclaim_tests::row_e_defers_while_cache_reclaim_can_free_space_or_head_has_room` (`crates/emberkv-core/src/reclaim_tests.rs`):
   - **Cause:** Part 2 asserted `ckpt_count == 0` after `rig.settle()`. Row e did defer before and during `CacheRead`, but step 5 (`clean_tick`) of the first tick set `cleaner_stuck = true` at `free <= tight` with `pending == 1`, so Row d (section 12.1, pre-existing T-7.4 rule) legitimately ran one checkpoint during `settle()`.
   - **Update:** Step one `rig.tick()` first and assert that step 3 issued `CacheRead` while step 4 deferred Row e (`!running(&rig)` and `!wait_needs_ckpt()`), then assert `ckpt_count == 1` (from Row d) after `rig.settle()`.

## Correction

### Mechanism

In commit `2edb2b9`, Finding 4 widened `waits_for_a_checkpoint()` to include the previous checkpoint's `ckpt_replay` segment whenever `replay_from()` had moved on and `score_segment` returned `Some`. Because rows d and d2 both call `waits_for_a_checkpoint()` even with no parked writes, any sealed previous replay segment with dead records or an unused tail (counted as garbage since D-41) triggered a new full-index checkpoint as soon as the cleaner had no other work at `free <= LOW_WATER`. Each checkpoint advanced `ckpt_replay` to the next D0 segment, which soon sealed and triggered another checkpoint, pushing `durable-basic` seed 1 from 44 to 80 checkpoints.

Restoring `waits_for_a_checkpoint()` to LSN-blocked segments matches commit `270faaa` for rows d and d2 (bringing `durable-basic` seed 1 back to ~44 checkpoints, with no recorded digest or count changes needed in `stage4_runner.rs` or `stage6_runner.rs`), while handling a dead previous replay segment only under Row e (`ckpt_could_help`) when a write is actually parked.

### Verdicts on the seven changes

1. **Split `dead_replay_waits_for_a_checkpoint()` out of `waits_for_a_checkpoint()` (`crates/emberkv-core/src/reclaim.rs`):** **ACCEPT WITH FIX.**
   - Separating rows d/d2 (LSN-blocked only) from Row e (also allowing a dead sealed `ckpt_replay`) fixes the 44 -> 80 checkpoint regression, and requiring `m.rec_live == 0` avoids spending two checkpoints on a live replay segment that still requires a D1 destination allocation.
   - **Objection/fix:** The diff removed `Lsn` from `use crate::types::{Lsn, SegId, Stream}`, causing `E0425` at `crates/emberkv-core/src/reclaim.rs:147` (`base_at`). Restored `Lsn`.
2. **Move `wait.reset_progress()` from `install()` to `finish_durable()` for `write.is_delete && old.is_some()` (`crates/emberkv-core/src/ops.rs`):** **ACCEPT.**
   - Overwrites (`PUT` with `old.is_some()`) do not shrink live durable data and could wrongly restart the stall bound on a full store. Resetting only on a committed `DELETE` that removed a live record preserves finite `ERR_FULL`.
3. **Cap durable-write followers moved from a released key lock in `run_behind()` and tighten `SpaceWait::queue`/`pop_front` (`crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/space.rs`):** **ACCEPT.**
   - Closes a real bypass of Finding 1 where followers queued in `self.locks` could exceed `SPACE_WAIT_MAX` when transferred to `SpaceWait`. Exact `writes` accounting and the `debug_assert!` are sound.
4. **Guard `cleaner_waits_for_ram()` with `ssd_free() > reserve_ckpt()` (`crates/emberkv-core/src/space.rs`):** **ACCEPT.**
   - When `ssd_free <= reserve_ckpt`, freeing RAM cannot unblock a D1/D2 segment allocation, so waiting on RAM eviction or deferring Row e would be unproductive.
5. **Bound `wait_needs_ckpt()` by `wait.stalls < SPACE_WAIT_CKPTS_MAX` (`crates/emberkv-core/src/space.rs`):** **ACCEPT.**
   - Prevents Row e from starting an extra checkpoint past the give-up bound when an in-flight commit still keeps `space_can_come()` true.
6. **Defer `wait_needs_ckpt()` while `cleaner_waits_for_ram()` (`crates/emberkv-core/src/space.rs`):** **ACCEPT.**
   - Avoids starting a full-index checkpoint while RAM eviction is actively freeing a RAM segment to unblock the stalled cleaner; `eviction_pending()` drives `WakeAt`, preserving liveness.
7. **Tests and spec alignment (`crates/emberkv-core/src/cleaner.rs`, `crates/emberkv-core/src/reclaim_tests.rs`, `docs/architecture.md`):** **ACCEPT.**
   - Reserving `Stream::D1` fixture segments in `dead_replay_segment_triggers_checkpoint_and_unblocks_parked_put` fixes a real test bug where `leave_free` put segments in `ckpt.live` and let Checkpoint 1 free them without sweeping the replay segment. The `the_replay_segment_is_no_candidate` update, two new unit tests, and `docs/architecture.md` sections 7.2, 12.1, and 13.3 (including Finding 2's clean-shutdown rule) match the code.

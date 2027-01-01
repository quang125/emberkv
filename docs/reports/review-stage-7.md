# Stage 7 Review (Durable-Class Cleaner)

## Verdict

BLOCK

## Summary of the Five Questions

1. **Crash safety, lost writes, resurrection, premature reuse (sweep, checkpoint, recovery, double crashes):**
   No data loss, resurrection, or premature segment reuse bug was found in the core state machine (`cleaner.rs`, `dstream.rs`, `reclaim.rs`, `segtab.rs`, `commit.rs`, `ckpt.rs`, `ckpt_load.rs`, `recover.rs`). D-38 dual-superblock mirroring closes fallback-to-trimmed-checkpoint across single and double crashes: recovery always writes `sb_seq + 1` over the older/torn copy first, syncs, mirrors `sb_seq + 2`, syncs, and only then trims; checkpoints sync D1/D2 before fixing `ckpt_lsn`/`replay_seg`, capture `returned` before step 1, and release old CKPT and `returned` segments only after `MirrorSync`. Earlier review fixes from `review-T-7.3.md` and `review-T-7.4.md` were re-verified in the joined code and hold.
2. **Tombstones:**
   Safe. `cleaner.rs:759` drops tombstones only from `Sealed` durable segments with `last_lsn <= self.ckpt_lsn`, and `self.ckpt_lsn` advances only after both superblock copies name the checkpoint (`ckpt.rs:514-525`). Every delete with `lsn <= ckpt_lsn` was installed (including damaged-candidate cleanup under D-27 in `ops.rs:1164-1174`) before any page of that checkpoint was exported, so no checkpoint holds a pre-delete slot and no recovery can fall back to an earlier checkpoint or replay older segments.
3. **Damaged-file checks (`9cc9a28`, D-40) vs D1/D2, tombstone copies, PendingFree:**
   No healthy store is refused or misjudged. `recount_live` (`recover.rs:1221-1231`) was merged to accept `D0 | D1 | D2` with `offset + REC_MIN <= fill`; `restore_table` (`recover.rs:1174-1208`) and `ckpt_load.rs:648-680` accept `D1`/`D2` and `PendingFree` entries (`seg_seq >= 1`); `superblock.rs` (`decode_superblock_at`, `max_nbuckets`) matches D-38 and D-40; production code never points a slot at a tombstone and `cleaner.rs:759,791` never copies tombstones to D1/D2.
4. **Liveness, deadlocks, full store, reserves:**
   No circular lock/IO deadlock between commit, checkpoint, cleaner, and requests. However, two concrete full-store wedge conditions exist (Findings 3 and 4) plus a reserve-growth issue with RAM-only cache keys (Finding 5).
5. **Simulator checks for INV-12, INV-18, INV-19, INV-24:**
   Two BLOCKER holes in the simulator invariant checks: INV-24 misses locked cold slots moved during an in-flight `VerifyRead` (made worse by the `Index::dropped` gate in commit `b541c26`), and INV-12 / INV-19 fail to enforce two clauses of `docs/invariants.md` (`ckpt_running` when entering `PendingFree`, and D-38 dual-superblock durability at checkpoint effect). INV-18 (`check_cleaner.rs:73-138`, `check.rs:984-1064`) is sound aside from minor notes.

---

## Findings

### [BLOCKER] F1: INV-24 check misses locked cold slots moved during `VerifyRead`, and `Index::dropped` skips `check_pending_slots` when `VerifyReadDone` saves a stale `old` address

**Status: fixed (T-7.8).** The shard audits the slots that left their address in each `handle` and `tick` against what the holder of the key lock has saved, reads in flight included; a saved address is checked again when its read comes back; an install or unlink that finds no slot and a lock released under its holder are violations; the simulator asks after every step of every scenario. Tests in `check.rs`: `a_slot_moved_while_its_verify_read_is_in_flight_is_inv_24`, `a_stale_address_saved_by_a_verify_read_is_inv_24`, `a_stale_address_used_in_the_call_that_ends_the_write_is_inv_24`, `a_slot_that_an_install_or_unlink_does_not_find_is_inv_24`, `a_slot_moved_under_a_cold_get_is_inv_24`. Mutant `T-7.5-h`.

- **Where:** `crates/emberkv-core/src/check.rs:186-210`, `crates/emberkv-core/src/shard.rs:495-502`, `crates/emberkv-sim/src/runner.rs:2196-2211`
- **Problem:**
  1. `check_pending_slots` (`check.rs:186-210`) checks `cur` of `GetCold` and `found`, `damaged`, `old` of `Verify`, but does **not** check the candidate addresses of in-flight `IoPurpose::VerifyRead { op, addr, .. }` entries in `shard.io`. While `Verify::Pending { waiting > 0, found: None, damaged: [] }`, the checked address list is empty.
  2. `Shard::check_key_locks` (`shard.rs:495-502`) assumes every saved address was in the index when saved, so it skips `check_pending_slots` whenever `self.index.dropped()` did not change since the last step. That assumption is false: when `VerifyReadDone` writes `found = Some(addr)` or `Verify::Done { old: Some(addr) }` for a slot that was already moved on an earlier step, `index.dropped()` does not change on the `VerifyReadDone` step, so `check_key_locks` skips the check even though `check_pending_slots` would now return `Err("INV-24: ...")`.
  3. Similarly, if `CommitSync` completes before `VerifyReadDone`, `verify_read_done` sets `Verify::Done { old: Some(addr) }` and immediately calls `finish_durable` in the same `handle()` call (`ops.rs:1254-1265`), where `index.replace(probe, old, new, span)` silently returns `false`, drops the new durable write, removes the op, and releases the lock before `check_key_locks` runs.
  4. `check_key_locks` also skips checks if a lock is released early (`!locks.is_held(lock)`) without changing `Index`, or if a locked hot copy's `home` is modified via `set_home`, and `runner.rs:2206` only calls `check_key_locks` when `sc.sweep.is_some()`.
- **Concrete sequence of events:**
  1. Durable key `K` has cold slot `A0` in sealed `D0` segment `S0`.
  2. Durable PUT `(K, "new-val")` starts, holds key lock, appends to `D0`, emits `VerifyRead(A0)`. `Verify` is `Pending { waiting: 1, found: None, damaged: [] }`.
  3. A buggy cleaner (e.g. mutant `T-7.5-g`) ignores the lock, copies `K` to `D1` at `A1`, and calls `index.replace(probe, A0, A1, span)`. `index.dropped()` increments `D -> D + 1`.
  4. Step end: `check_key_locks` sees `dropped` changed, calls `check_pending_slots`, which sees `found = None, damaged = []`, returns `Ok(())`, and sets `seen = D + 1`.
  5. `VerifyReadDone(A0)` arrives before `CommitSync`: `verify_read_done` sets `Verify::Done { old: Some(A0) }` (now stale: `check_pending_slots` would fail INV-24). `index.dropped()` stays `D + 1`, so `check_key_locks` skips `check_pending_slots` and returns `Ok(())`.
  6. `CommitSync` arrives: `finish_durable` calls `replace_record(probe, A0, new_addr, span)` -> `index.replace` returns `false` -> PUT replies `Response::Ok`, lock is released, op is removed, and `"new-val"` is silently lost while old value at `A1` survives. INV-24 never fired on any step.
- **Confirmed reproduction:** Verified by a temporary unit test in `crates/emberkv-core/src/check.rs` (`cold_tests::review_confirm_inv24_missed_during_verify_read`, passed in 0.08s; restored afterward):
  - After step 3 (`move_to_copy` while `VerifyRead` in flight): `check_key_locks(&mut seen) == Ok(())`.
  - After step 5 (`VerifyReadDone`): `check_pending_slots(&rig.shard)` returns `Err("INV-24: ...")`, yet `check_key_locks(&mut seen)` returns `Ok(())`.
  - After step 6 (`CommitSync`): PUT returned `Response::Ok`, `check_key_locks(&mut seen) == Ok(())`, and `GET(K)` returned the old value instead of `"new-val"`.

---

### [BLOCKER] F2: Simulator INV-12 and INV-19 checks do not enforce "checkpoint began after `PendingFree`" or D-38 dual-superblock durability at checkpoint effect

**Status: fixed (T-7.8).** `Inv12Watch` does not count a checkpoint that was under way when the segment became `PendingFree`; whenever the checkpoint in effect changes, the runner wants both superblock copies durable and naming it; the simulator reads copies with `decode_superblock_at` only. Tests: `a_checkpoint_under_way_when_the_segment_became_pending_does_not_count`, `the_checkpoint_after_the_one_under_way_counts`, `a_checkpoint_given_up_does_not_raise_the_bar` (`inv12.rs`), `a_checkpoint_in_effect_wants_both_copies_to_name_it` (`runner.rs`). Mutants `T-7.7-a` (now also caught as INV-12) and `T-7.5-i`.

- **Where:** `crates/emberkv-sim/src/inv12.rs:19,53,69-76`, `crates/emberkv-sim/src/runner.rs:1545-1554,2196-2220,2945-2960,3120-3130`, `crates/emberkv-core/src/check_cleaner.rs:30-48`, `crates/emberkv-core/src/check.rs:155-177`
- **Problem:**
  1. **INV-12 clause 4 ("began after it entered `PendingFree`"):** `Inv12Watch::see` (`inv12.rs:53,70-71`) records `entered = view.checkpoints` when a segment becomes `PendingFree` and allows reuse as soon as `view.checkpoints > entered`. It never inspects `view.ckpt_running` (assuming the cleaner cannot run during a checkpoint). If a bug lets a segment enter `PendingFree` while checkpoint `k + 1` is already running and that same checkpoint returns it, `view.checkpoints` increments `k -> k + 1 > entered` and `Inv12Watch` accepts it.
  2. **INV-12 clause 4 and INV-19 clause 2 (D-38: "both superblock copies name it"):** `Inv12Watch` trusts `view.checkpoints` (`stats.ckpt_count`) from the machine without checking `SimDisk`. In `runner.rs`, `superblock_mirror_problem(&self.disk)` (`runner.rs:3361`) is called **only** at `Mode::Opening -> Ready` (`runner.rs:1550`), never when a checkpoint takes effect (when `ckpt_count` increments or `Action::Trim` frees old CKPT/`PendingFree` segments). `check_ready_superblock` (`check.rs:155-177`) checks only the single newest stable superblock copy. Thus a checkpoint taking effect after syncing only one superblock copy (e.g. `T-7.7-a`) is not directly rejected by INV-12 or INV-19; detection depends on `sb_fault` later corrupting the newer copy on a reopen.
  3. **INV-12 clause 2:** `check_pending_free` (`check_cleaner.rs:41`) compares `meta.last_lsn > shard.ckpt_lsn` against the in-memory field rather than the durable superblock on disk.
  4. **Slot parity in sim:** `durable_copy`, `superblock_problem`, and `superblock_ready_problem` (`runner.rs:3111,3126,3340`) still use `decode_superblock` instead of `decode_superblock_at`, missing the slot-parity check added in `9cc9a28`.
- **Concrete sequence of events & confirmed reproduction:**
  - Confirmed by temporary unit test `inv12::tests::review_confirm_inv12_watch_misses_pending_during_running_ckpt` in `crates/emberkv-sim/src/inv12.rs` (passed in 0.00s; restored afterward):
    1. `v1`: `checkpoints = 5, ckpt_running = true`, seg 0 `Sealed` -> `Ok((0, 0))`.
    2. `v2`: `checkpoints = 5, ckpt_running = true`, seg 0 `PendingFree` -> `Ok((1, 0))`.
    3. `v3`: `checkpoints = 6, ckpt_running = false`, seg 0 reused (`seq = 9, Open`) -> `Inv12Watch::see` returns `Ok((0, 1))` instead of `Err("INV-12: ...")`.

---

### [SHOULD FIX - FIXED] F3: Cleaner stuck mid-sweep on `Handled::NoRoom` blocks sweeping `u = 0` segments and busy-spins `WakeAt`

- **Fixed by tests:** `cleaner::shard_tests::sweep::f3_stuck_sweep_yields_to_zero_live_segment_and_stops_busy_waking`, `cleaner::shard_tests::sweep::f3_select_falls_back_to_fitting_segment_when_top_scorer_does_not_fit`

- **Where:** `crates/emberkv-core/src/cleaner.rs:475-514,664-667`
- **Problem:**
  `fits_destination` (`cleaner.rs:226-232`) estimates live bytes as `fill * rec_live / rec_total`. When dead records are smaller than live records (e.g. 40-byte deleted keys/tombstones alongside 8 KiB live records) or `rec_live` is skewed low, actual live bytes exceed the estimate. If `ssd_free == RESERVE_CKPT` with partially unused `open D1`/`D2`, the cleaner can select segment `S1`, fill the open destination segment, and hit `Handled::NoRoom` (`cleaner.rs:664-667`). `self.cleaner.sweep` remains `Some(Sweep { seg: S1, phase: Working { .. } })` indefinitely: `clean_tick` (`cleaner.rs:479`) never abandons `S1` to call `cleaner_select()` on another eligible segment `S2` with `rec_live == 0` (which requires 0 destination bytes and would yield a `PendingFree` segment to break the stall). Meanwhile `cleaner_pending()` (`cleaner.rs:504-514`) stays `true` for `SweepPhase::Working`, emitting `WakeAt` every 1 ms forever.
- **Concrete sequence of events & confirmed reproduction:**
  - Confirmed by temporary unit test `cleaner::shard_tests::review_confirm_stuck_mid_sweep_blocks_zero_live_segment` in `crates/emberkv-core/src/cleaner.rs` (passed in 0.08s; restored afterward):
    1. `S1` holds ~70 large live records (~560+ KiB) plus 200 tiny deleted keys (`est_live` ~ 333 KiB, actual live > 560 KiB); `S2` is sealed and live; checkpoint runs so both have `last_lsn <= ckpt_lsn`.
    2. Open `D1` has ~450 KiB unused (`> est_live`, `< actual live`), `ssd_free == RESERVE_CKPT`, `pending == 0`.
    3. `cleaner_select()` picks `S1`; sweep fills open `D1` and stalls at `Handled::NoRoom` with `cleaner_stuck = true`, `pending == 0`.
    4. All slots in `S2` are deleted (`S2.rec_live == 0`). Over 20 subsequent ticks, the cleaner stays pinned on `S1`, never sweeps `S2`, `pending` stays 0, and every tick emits `WakeAt`.

---

### [SHOULD FIX - FIXED] F4: Repeated interrupted sweeps (clean shutdown or checkpoint + crash) exhaust `RESERVE_CLEAN` into `u = 1` sealed D1/D2 segments and permanently wedge a full store

- **Fixed by tests:** `cleaner::shard_tests::sweep::f4_repeated_mid_sweep_shutdowns_on_full_store_keep_progress`, `cleaner::shard_tests::sweep::f4_unused_tail_merges_partial_segments_without_looping`

- **Where:** `crates/emberkv-core/src/drain.rs:20`, `crates/emberkv-core/src/recover.rs:1185`, `crates/emberkv-core/src/cleaner.rs:148-159,297-305`, `crates/emberkv-core/src/reclaim.rs:28-31`
- **Problem:**
  When a sweep is interrupted partway by `Shutdown` (`begin_draining` clears `self.cleaner.sweep = None` and the clean checkpoint syncs the open D1/D2 segment while the source segment stays `Sealed`) or by a periodic checkpoint followed by crash/reopen, recovery (`recover.rs:1185`, per `architecture.md` 13.5) restores the partially filled D1/D2 segment as `Sealed` with `rec_live == rec_total` (`u = 1`). Because `score()` (`cleaner.rs:152`) returns `None` whenever `rec_live >= rec_total`, that partially filled segment is never compacted even if almost empty, while the source segment never became `PendingFree`.
- **Concrete sequence of events:**
  1. Store is full at `ssd_free == RESERVE_DELETE` (or `RESERVE_CLEAN`), `pending == 0`, with reclaimable garbage in sealed segments `S1..S6`.
  2. Cleaner starts sweeping `S1`, allocates `D1_1` (`ssd_free -= 1`), copies part of `S1`.
  3. Clean shutdown (or periodic checkpoint + crash) occurs before `S1` finishes. Reopen seals `D1_1` (`u = 1`), resets `copies.open = [None, None]`, leaves `S1` `Sealed`, `pending == 0`, `ssd_free` reduced by 1.
  4. Repeating 4-6 times drives `ssd_free` down to `RESERVE_CKPT` with `pending == 0` and `copies.open == [None, None]`.
  5. Now `dest_space_bytes == 0`, so `fits_destination` rejects every segment with `rec_live > 0`; durable PUT and DELETE both return `ERR_FULL` (`ssd_free <= RESERVE_DELETE`); checkpoints return 0 segments (`pending == 0`). The store is permanently wedged despite megabytes of reclaimable garbage.

---

### [SHOULD FIX - FIXED] F5: RAM-only cache keys grow `index.overflow_slots()` without reserve checks and can push `RESERVE_CKPT` / `RESERVE_DELETE` above `ssd_free`

- **Fixed by tests:** `reclaim_tests::f5_ram_only_cache_keys_do_not_block_durable_delete_or_cleaner`, `reclaim_tests::f5_ram_only_cache_flood_on_empty_small_ssd_keeps_reserves_below_free`

- **Where:** `crates/emberkv-core/src/segtab.rs:644-671`, `crates/emberkv-core/src/ops.rs:880-1000,1024-1031`
- **Problem:**
  `ckpt_segs_needed()` (`segtab.rs:644`) counts `index.overflow_slots()`, which includes RAM-only cache slots (because `formats.md` 9.2 writes them as 0-words in kind-2 checkpoint entries). `put_cache` never checks SSD reserves. On a store with `ssd_free` near `RESERVE_PUT` and small `nbuckets` relative to `ram_segs` (e.g. `ssd_segs = 64`, `ram_segs = 32`, `nbuckets = 64`), inserting ~400k-700k small RAM-only cache keys grows `N` from 2 to 5-7, raising `RESERVE_CKPT = 2*N + 2` from 6 to 12-16 and `RESERVE_DELETE` to 18-22 -- exceeding `ssd_free = 14` so durable DELETE and even cleaner D1/D2 allocations fail with `ERR_FULL` until RAM cache keys are deleted or the store restarts.

---

### [NOTE] N1: Minor invariant-checker and stage-7 spec items

- `crates/emberkv-sim/src/scenario.rs:27`: `DEFAULT_SCENARIO` is still `"ckpt"`, not `"all"` (deferred from `review-T-7.5.md` P2-10; required by T-7.5 acceptance 2 before closing stage 7).
- `crates/emberkv-core/src/check_cleaner.rs:125-128`: `Originals::walk` does not check `!rec.tombstone`, and `Originals::wanted` keys by `Lsn` alone (`review-T-7.5.md` P2-4); `crates/emberkv-core/src/check.rs:1001-1011` (`check_durable_slot`) does not check `matches!(meta.stream, Stream::D0 | Stream::D1 | Stream::D2)` for `home.seg()`.
- `crates/emberkv-core/src/ckpt_load.rs:670`: checks `seg_seq == 0` only for `Stream::C(_)`; durable entries with `seg_seq == 0` are still caught later in `recover.rs:1192`.
- `crates/emberkv-core/src/cleaner.rs:152`: a `Sealed` durable segment with `u = 1` (`rec_live == rec_total`) whose records have all expired by TTL is never selected by the cleaner until GET/DELETE unlinks at least one slot (matches `architecture.md` 14.2).

---

## What Was Not Checked

- Did not run `scripts/check.sh`, `scripts/sim.sh`, `scripts/mutants.sh`, or long-running `cleaner`/`all` simulation seeds (per review constraint: build only to confirm suspicions).
- Did not review `emberkv-uring` io_uring runtime loop, `emberkv-server`, `emberkv-client`, `emberkv-bench`, or `crates/emberkv-sim/tests/hunt_damaged.rs` beyond `emberkv-uring/src/store.rs` from commit `9cc9a28`.
- Did not verify T-7.6 H4 measurements or the 24-hour soak run.

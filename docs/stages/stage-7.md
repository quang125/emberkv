# Stage 7: Durable-class cleaner

Spec status: DRAFT. When the stage opens, the agent adds "Files touched" and "Contract" for each task.

## Goal

The space of durable records that were overwritten or deleted is reclaimed. Live records are copied to a colder stream, and old segments are returned after the next checkpoint. The store runs indefinitely with the SSD 75% full.

## Scope

- In: the write path of D1 and D2, segment selection, the sweep procedure, quarantine of segments with corrupt records, returning segments after a checkpoint, the trigger condition for the fourth checkpoint, the `cleaner` and `all` scenarios, the H4 measurement, the 24-hour run.
- Out: multiple shards, a sweep running in parallel with a checkpoint.

The write counters marked "From stage 7" in the table in `architecture.md` section 19 are added in this stage, in the first task that uses them.

Tests that need a fake disk live in `crates/emberkv-sim/tests/` and use `Harness`. "Hand-built fake disk" means the same as in `stage-4.md`: the test writes bytes straight into the fake disk with `SimDisk::poke`, or feeds a `ReadDone` carrying an error into the machine itself.

## Tasks

### T-7.1 Streams D1 and D2

- **Goal:** Two new write streams for durable records copied by the cleaner.
- **Read first:** `architecture.md` sections 7, 12.3 (step 1), 13.5, 14.3 (last paragraph); `formats.md` section 7.
- **Acceptance:**
  1. Each stream has at most one open segment; each write starts at a new block; no block is written twice.
  2. A copied record keeps its original `lsn`, `expire_at`, `flags` and `epoch`; `walk_segment` reads it back correctly.
  3. Step 1 of the checkpoint waits until every byte appended to D1 and D2 has been written and fsynced. The `Sync` of this step is issued only when every `WriteDone` of D1 and D2 has arrived.
  4. A record just appended to D1 can be read from the image in RAM before its `WriteDone` arrives.
  5. D1 and D2 are given a segment only when the number of free segments is greater than `RESERVE_CKPT` (table in `architecture.md` section 7.2). At a level not greater than `RESERVE_CLEAN`, D1 and D2 are still given segments while D0 and stream C are not. D1 and D2 segments are allocated with `reserve_at_alloc = RESERVE_CKPT` (INV-16).
  6. After recovery, the D1 and D2 segments that are `Open` in the checkpoint's segment table become `Sealed` (`architecture.md` section 13.5); the next copy goes into a new segment.
- **Invariants:** INV-10, INV-16.
- **Review:** not needed.

### T-7.2 Segment selection

- **Goal:** Choose the most worthwhile segment to sweep, and never choose a segment that is not allowed.
- **Read first:** `architecture.md` sections 7.2, 7.4, 14.1, 14.2.
- **Acceptance:**
  1. A segment whose `last_lsn` is greater than the `ckpt_lsn` of the latest durable checkpoint is never a candidate.
  2. A segment that is `Open`, `Reserved` or `PendingFree`, or that belongs to stream C or CKPT, is never a candidate. Neither is a segment with `bad = true`.
  3. For the tuples (`rec_live`, `rec_total`, age) given in the test, the chosen segment matches the score formula; on equal scores the smaller `seg_id` wins.
  4. A segment with no live record (`u = 0`) has the highest score. A segment with `u = 1` (score 0) is never chosen.
  5. The cleaner starts a segment only when one of the two conditions in `architecture.md` section 14.1 holds and no checkpoint is running. Test each case: the free count is not greater than `LOW_WATER` but adding the `PendingFree` count makes it greater, and there is no cache segment: does not start; free plus `PendingFree` is not greater than `LOW_WATER`: starts; the free count is within `LOW_WATER + LOW_WATER_SLACK`, a closed cache segment exists, and durable garbage is above `DURABLE_GARBAGE_PCT`: starts; the same but garbage does not exceed that level: does not start.
  6. The two durable-class totals `rec_total` and `rec_live` that `SegTab` keeps always equal the totals recomputed by scanning the segment table (unit test over a random sequence of operations, and once more after reopening the store).
  7. The cleaner does not start sweeping a segment when the space left at the destination (the open segment of the destination stream plus the number of segments D1 and D2 may still be given under `architecture.md` section 7.2) is smaller than its estimated live amount.
- **Invariants:** INV-12.
- **Review:** not needed.
- **Depends on:** T-7.1.

### T-7.3 Sweeping one segment

- **Goal:** Copy live records away, fix the slots, move the segment to `PendingFree`.
- **Read first:** `architecture.md` sections 6.3, 7.4, 8.4, 14.3, 15, 18; `invariants.md` INV-9, INV-12, INV-18, INV-24.
- **Acceptance:**
  1. A record whose slot points at its own address is copied; the slot is repointed to the new address, with `span` computed for the new position; GET returns the correct value.
  2. A record with a hot copy: the original is copied, the `home` field of the hot copy in RAM is fixed and its `crc` stays correct; the slot still points at the hot copy. When that hot copy is later evicted, the slot points back to the new `home` with `span` recomputed for the copy: `span_of(offset of home, total_len of the hot copy - 8)`.
  3. A record that was overwritten, a delete record, an expired record: not copied.
  4. A durable PUT or DELETE arrives in the middle of a sweep, on a key that has a record in the segment being swept: the command holds the lock, so the cleaner skips that record and returns to it after the lock is released. The final result is correct in arrival order; the key has at most one slot; no slot points at a replaced record.
  5. A command is holding the per-key lock (a durable PUT or DELETE waiting for a verification read, a cold GET waiting for a `Read`) when the cleaner reaches a record of that key: the cleaner skips the record, does not copy it and does not change the slot; the command completes correctly; after the lock is released the cleaner returns and handles the record according to its state at that time. The segment moves to `PendingFree` only after every skipped record has been handled.
  6. The sweep respects `TICK_BUDGET` and remembers its position between `tick`s.
  7. The cleaner zeroes the part of the buffer from `fill` onward, then walks tolerantly (`architecture.md` section 7.4): on an invalid record it jumps to the start of the next block and keeps walking to the end of the segment. `total_len = 0` while the rest of the block is non-zero is also an invalid region; `walk_segment` does not report this, so the cleaner must check it itself. Test: the cleaner's read returns a segment in which the `total_len` of a live 2,048-byte record is flipped to 0, and the next block starts with a valid record (the test feeds the `ReadDone` itself); the segment is read again, that record is copied, and GET returns the correct value. Test: a D0 segment with the tear of a lost batch in the middle is swept completely, moves to `PendingFree`, is not quarantined, and all its live records are copied. When the walk has met an invalid region, the cleaner scans the index and the hot copies for slots and `home`s that still point into the segment; for each remaining reference it rescues the record at the exact address in the slot. Only when a reference points at an invalid record after the segment has been read again once (hand-built fake disk) is the segment quarantined: it stays `Sealed` with `bad = true`, is never chosen for sweeping again, the slots that still point into it are left unchanged, and `clean_quarantined` increases by 1. A `ReadDone` carrying an error after the re-read: the segment is not swept in this round, and `err_read` increases by 1.
  8. The destination of a copy follows the ladder D0 to D1, D1 to D2, D2 stays in D2.
  9. The order of background work in a `tick` matches `architecture.md` section 15. The test builds a `tick` with work for the commit pump, eviction from RAM, reclaiming cache segments and one sweep step, then compares the order of actions in `Harness::action_log` with the order in that section. A second test replaces the sweep step with a checkpoint step.
- **Invariants:** INV-7, INV-8, INV-9, INV-12, INV-18, INV-24.
- **Review:** required.
- **Depends on:** T-7.2.

Note for whoever writes the contract when the stage opens: the image of a `RAM_HOT` segment must be modifiable in place so that `home` can be updated. This needs a re-read of `architecture.md` section 7.1 on `SegImage`.

### T-7.4 Returning segments and checkpoint for lack of space

- **Goal:** A swept segment is reused only when that is safe, and is returned in time before a durable command is rejected.
- **Read first:** `architecture.md` sections 7.2, 7.3, 12.1, 12.3 (steps 3 and 8), 12.4, 14.1.
- **Acceptance:**
  1. A `PendingFree` segment is not handed out again before a checkpoint that starts after the segment entered that state becomes durable.
  2. A segment that enters `PendingFree` while a checkpoint is running is not in that checkpoint's set of segments to return. (The cleaner pauses during a checkpoint, so the test builds this situation by hand.)
  3. After the checkpoint takes effect, the set to return moves to `Free` and gets a `Trim`. Ranges adjacent in increasing `seg_id`, including the CKPT segment of the previous checkpoint, are merged into one `Trim`.
  4. The trigger condition for the fourth checkpoint (`architecture.md` section 12.1). The test builds rows a, b, c, d of the table in that section separately, each twice: at exactly the threshold, a checkpoint is triggered immediately, even though the D0 threshold has not been reached; one segment short of the threshold, with the other rows all false, it is not. Row d has two tests: one with `PendingFree`, one with a segment that is not yet eligible for sweeping only because its `last_lsn` is greater than `ckpt_lsn`.
  5. A durable PUT arrives when the number of free segments is not greater than `RESERVE_PUT`: it gets `ERR_FULL` at once, no record is appended and no LSN is issued; `full_ssd` increases by 1. After the cleaner and a checkpoint raise the free count above `RESERVE_PUT`, the next durable PUT succeeds.
  6. The store is full of durable data that is really live (nothing left to sweep): a durable PUT gets `ERR_FULL` repeatedly; GET still works; a durable DELETE is still accepted under the threshold in acceptance 7. DELETE half of the keys, run until idle so that the cleaner and a checkpoint run, then a durable PUT succeeds again.
  7. Durable DELETE when the store is full: a command that arrives when the free count is greater than `RESERVE_DELETE` writes the delete record and returns `OK`, even while durable PUT is getting `ERR_FULL`. A command that arrives when the free count is not greater than `RESERVE_DELETE` gets `ERR_FULL`.
  8. The reserve-level table in `architecture.md` section 7.2 holds at all five tiers. The test sets the free segment count at each level in turn: not greater than `RESERVE_CKPT`: only stream CKPT is given segments; not greater than `RESERVE_CLEAN`: D1 and D2 are added; not greater than `RESERVE_DELETE`: D0 is added, and durable DELETE is rejected; not greater than `RESERVE_PUT`: durable PUT is rejected; not greater than `RESERVE_CACHE`: stream C is not given segments (D-28); not greater than `LOW_WATER`: every stream is given segments and reclaiming runs.
- **D-42 (BUG-7)** updates acceptance 4, 5, 7 and 8. Checkpoint rows d2 and e apply in addition to a through d. At the PUT or DELETE reserve, a write parks while reclamation can make progress and uses no segment or LSN. It can succeed when its reserve is passed. With no reclamation progress available, it again returns `ERR_FULL` at that reserve, including acceptance 6's store full of live data.
- **Invariants:** INV-12, INV-16, INV-23.
- **Review:** required.
- **Depends on:** T-7.3.

### T-7.5 Simulation scenarios

- **Goal:** Continuous sweeping under crashes, and one scenario that turns everything on.
- **Read first:** `sim.md` sections 4, 6.4, 6.7, 8, 10; `invariants.md` INV-12, INV-18.
- **Acceptance:**
  1. Scenario `cleaner`: 64 SSD segments, `ram_segs = 32`, mostly overwrites of the durable class with values mostly 2 to 8 KiB, the SSD always nearly full, RAM smaller than the data and slow reads (to get commands holding a lock while the cleaner runs), bit flips on read and read errors, crashes aimed at each step of `architecture.md` section 14.3 and at the interval between the end of a sweep and the next checkpoint, and a crash forced right before a sweep so that `rec_live` is off.
  2. Scenario `all`: every fault and every feature at once, with parameters drawn at random by seed within the ranges of the earlier scenarios; `ram_segs` is not below `RAM_SEGS_MIN_SSD`. This changes `DEFAULT_SCENARIO` to `all` in the same commit (`sim.md` section 7).
  3. `emberkv-sim --seeds 0..5000 --scenario cleaner` and `emberkv-sim --seeds 0..5000 --scenario all` both print `PASS 5000`.
  4. Planted bugs (`sim.md` section 10): each bug below is a patch file `crates/emberkv-sim/mutants/T-7.5-<letter>.patch` with `# scenario: cleaner` and `# seeds: 2000`; the invariants in parentheses are its `# expect:` line. `scripts/mutants.sh T-7.5` prints `MUTANTS OK 7/7`. (a) reuse a `PendingFree` segment right after sweeping (INV-12, INV-7 or INV-1); (b) sweep a segment whose `last_lsn` is greater than `ckpt_lsn` (INV-11, INV-12, INV-1 or INV-6); (c) do not fix the `home` of a hot copy when copying the original (INV-9 or INV-12); (d) the cleaner treats a record that is live only through a hot copy as dead (INV-9, INV-12 or INV-1); (e) return a durable segment based on `rec_live = 0` without walking it (INV-7, INV-9, INV-12 or INV-1); (f) a checkpoint starts while D1 has not been fsynced (INV-18, INV-7 or INV-1); (g) the cleaner copies a record whose lock is being held (INV-24 or INV-8).
  5. `check_invariants` adds INV-12, and checks INV-18 exactly as the one-sentence statement in `invariants.md` says: the record that a slot points to, going through `home` if it is a hot copy, must have a copy that has been fsynced (`DiskView::is_stable`), with the same key and the same `lsn`, located in a segment that has not been reused.
- **Invariants:** INV-1, 6, 7, 8, 9, 12, 13, 16, 18, 23, 24.
- **Review:** required.
- **Depends on:** T-7.4.

### T-7.6 H4 measurement and the 24-hour run

- **Goal:** The write amplification factor of the durable class, and evidence that a long-running store does not leak.
- **Read first:** `design.md` section 6; `architecture.md` section 19.
- **Acceptance:**
  1. `scripts/bench.sh h4`: load the durable class to 75% of the SSD capacity, then overwrite an amount of data equal to 3 times the SSD capacity. Run two workloads: Zipf 0.99 and uniform distribution.
  2. Print two ratios, computed on the difference of the counters over the overwrite phase: `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2) / client_bytes_durable`; and H4 = `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable`.
  3. The H4 threshold applies to the second ratio with the Zipf 0.99 workload. The result of the uniform workload is reported alongside and is not used to reach a conclusion.
  4. A 24-hour run with a mixed workload of both classes, live durable data taking 40% of the SSD and the cache class filling the rest: no `Fatal`, no `ERR_CORRUPT`; RSS at hour 24 is no more than 1.05 times RSS at hour 2; in the last 12 hours `full_ssd` does not increase, and the cache class still has segments on the SSD at every sample. After that, run 2 more hours with the durable class only on a fresh store, live data taking 75% of the SSD: `full_ssd` does not increase. The process RSS, `segs_free` and `segs_pending` are sampled every minute and saved in the report.
  5. After 24 hours: `kill -9`, restart, and check a sample of 1 million durable keys against the client's records.
- **Invariants:** INV-1.
- **Review:** not needed.
- **Depends on:** T-7.5.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below.
- sim-full: 200000 all
- sim-full: 100000 cleaner
- `scripts/mutants.sh T-7.5` prints `MUTANTS OK 7/7`.
- The H4 measurement has been run and is in the stage close report (threshold: not greater than 2, with the Zipf 0.99 workload, counting checkpoint bytes).
- The 24-hour run meets T-7.6 acceptance 4 and 5.
- Review of T-7.3, T-7.4, T-7.5 passes.

## Risks and decisions for the human

- **The H4 workload.** Counting checkpoint bytes in H4 was settled in D-12. What is still open is the workload: this spec proposes Zipf 0.99. The human decides when the stage opens; if a different one is chosen, record a `D-n`. H4 `MISSED` or `INCONCLUSIVE` does not block closing the stage; the human writes the decision into the stage close report, and the threshold is not changed after the numbers have been seen.
- **H4 may well be `MISSED` at 75% full.** A simple model of allocation, sweeping and checkpointing (1 KB records, Zipf 0.99) gives about 2.3 without counting the checkpoint and 3.0 with it; at 60% full it is about 1.5 and 2.1. With larger values the checkpoint's share is smaller. To change the fill level or the threshold, a `D-n` must be opened when the stage opens, before measuring.
- **The reclaiming constants** (`LOW_WATER_PCT`, `CKPT_FREE_DIV`, `CKPT_YIELD_DIV`, `CKPT_URGENT_DIV`, `DURABLE_GARBAGE_PCT`) were chosen from the same model: a durable PUT is not rejected when live data reaches 75% of the SSD, with both Zipf 0.99 and the uniform workload; at 80% with the uniform workload it is. T-7.6 checks again on the real code.
- **Sweeping and per-key locks.** This is the most complex interaction in the whole project (acceptance 4 and 5 of T-7.3). The rule is settled in `architecture.md` section 6.3: the cleaner skips a record whose lock is held and returns later (INV-24). If, when the stage opens, section 14.3 turns out to be insufficient for writing the contract, stop and open a `D-n` instead of choosing alone.
- **INV-18 and a copy that is not yet fsynced.** The cleaner's copy is pointed to by the slot before it is fsynced. This is safe because the original stays intact until the next checkpoint. INV-18 in `invariants.md` is stated in one sentence that covers this case, including a copy of a copy (D1 to D2) and a hot copy whose `home` has just been fixed; the checker must implement exactly that sentence.
- **The full simulation gate of this stage runs for a long time.** Seeds of `cleaner` and `all` are longer than in every earlier scenario, because they must write several times the capacity of the simulated SSD. At 2.5 seconds per seed on 8 cores, 300,000 seeds take about 26 hours. Queue it to run in the background overnight, in the same pass as the 24-hour run if the machine has enough cores. To reduce the number of seeds, the human decides when the stage opens, not while the gate is running.
- **A 24-hour run on WSL2** is enough to find leaks, not enough to draw conclusions about performance.

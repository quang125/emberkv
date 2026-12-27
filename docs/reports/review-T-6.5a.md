# Review T-6.5 part A

Commit: `73041af` (the runner follows clean shutdowns and checkpoints)

- Reviewer: gpt-6.2-sol (the code was written by Sonnet)
- Verdict: BLOCK. Fixed in the commit `T-6.5: part A, fix review findings`, see Follow-up.

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `runner.rs:1533` | A clean stop used the ordinary crash profile of the scenario, so an unsynced write could survive it and a store that stopped before syncing passed the reopen check. | `clean_stop_discards_unsynced_writes_even_if_crashes_keep_them` |
| 2 | BLOCKER | `runner.rs:1871` | A crash due on the step that emits `Stopped` was taken as an interruption: it replaced the clean restart and applied the crash model (INV-4 could fail on a legitimate cache hit). | `a_crash_due_on_the_stopped_step_does_not_interrupt_shutdown` |
| 3 | BLOCKER | `runner.rs:2287` | A cancelled checkpoint (its segment trimmed) left a phantom `BetweenWrites` point and its segment was counted in the next checkpoint. | `cancelled_checkpoint_is_not_an_aim_point_or_part_of_the_next_checkpoint` |
| 4 | BLOCKER | `runner.rs:1034`, `1458` | A planned aimed crash vanished when the workload ended before its aim ran out; a clean restart reset the target and wait of an ordinary crash still due. | `aimed_crash_does_not_vanish_at_the_workload_boundary` |
| 5 | BLOCKER | `runner.rs:1573` | A warm-start crash became an ordinary due time and could be deferred by the aim or the I/O waits past its window. | `a_selected_warm_crash_strikes_inside_the_warm_window` |
| 6 | BLOCKER | `tests/stage6_runner.rs:550` | No test told the clean model from the crash model after an interrupted shutdown (mutation 12 survived). | `only_a_completed_shutdown_can_keep_the_latest_cache_value` |
| 7 | SHOULD FIX | `runner.rs:1132` | A machine that never stops was reported as INV-22 although no reply was missing. | `a_shutdown_that_never_ends_is_no_missing_reply`, `a_machine_that_never_stops_fails` |
| 8 | NOTE | `runner.rs:1507` | The shutdown crash was drawn over 48 steps only; aims that missed were not counted. | `the_shutdown_crash_comes_at_any_length_of_a_shutdown`, counters in `an_aimed_crash_strikes_when_its_point_never_comes` and `every_checkpoint_point_is_hit` |

The reviewer's seven tests (`target/proposed-tests.patch`) are in the commit. Five failed on `73041af` (findings 1 to 5), two passed and close gaps (finding 6 and `a_queued_request_is_not_delivered_after_shutdown`, which locks that queued work is not delivered while `Stopping`). Every finding was checked against the code before the change.

## Planted bugs

The reviewer ran 13 mutations on a copy of the test executable (list in the review: CKPT header as commit, no checkpoint Sync tracked, no aim fallback, no warm window, AfterEffect of 0 steps, no multi-segment count, queued work delivered in Stopping, `Stopped` ignored, tracking while opening, no AfterSync point, no unanswered check on `Stopped`, clean model on a crash, crash model on a clean stop). Two survived the 15 old tests: 7 (now caught by `a_queued_request_is_not_delivered_after_shutdown`) and 12 (now caught by `only_a_completed_shutdown_can_keep_the_latest_cache_value`). The mutations were not run again on the fix.

## Follow-up

- Finding 1: `finish_shutdown` crashes the disk with a profile that loses everything not covered by a completed `Sync` (`lose_pct = 100`), whatever the scenario's profile is.
- Finding 2: `after_step_faults` allows no crash once the machine emitted `Stopped` in `Stopping` (`stop_done`); the clean-restart rules apply, and a planned crash that is due strikes after the reopen.
- Finding 3: a `Trim` calls `CkptTrack::forget_segs`. A checkpoint left with no segment and no superblock I/O in flight is dropped entirely (no `active`, no CKPT write or `Sync` in flight, no `AfterSync`).
- Finding 4: `strike_open_crashes` runs when the workload ends, in scenarios with `ckpt` only: every planned crash still waiting strikes as an ordinary crash, one reopening after the other. An aim that was open counts as missed. `plan_aim` is no longer cleared by a clean restart; the crash that interrupts a shutdown has its own `stop_aim`, so the two do not share a target. Scenarios without `ckpt` do not change: a planned crash that waits for I/O at the end of the workload is still dropped there (pre-existing, and the digests of the older scenarios must stay).
- Finding 5: the warm-start crash is a step of its own (`warm_at`). It is checked before every wait, takes the place of the next planned crash, and strikes at the end of the step it was drawn for (inside `warm_crash_window`), unless a straddling crash comes first. Same two random draws as before.
- Finding 6: reviewer's test taken over as it is.
- Finding 7: new label `SHUTDOWN` (`runner::SHUTDOWN`), documented in `docs/sim.md` section 7. There was no existing name: INV-19 is for an opening that does not end, INV-22 for replies. If some request is missing its reply as well, the failure stays INV-22 (the detail says both). `a_machine_that_never_stops_fails` accepts both labels and checks that the label follows the detail.
- Finding 8: the length of the interrupted shutdown is drawn as `2^k` with `k` uniform in `1..=12`, then uniform below that, and never past the steps the workload has left. 48 could not be justified with numbers: the length of the real shard's shutdown is not known before part B. `RunStats::aimed_crashes` and `RunStats::aims_missed` count the aimed crashes and the ones that struck without being at their point (wait ran out, or the workload ended). In `every_checkpoint_point_is_hit` 84 of 84 aims hit; the test requires at most a quarter missed. Part B should require the same of the real checkpoint writer.

Digests: seeds 0 to 19 of the 12 older scenarios were run on `73041af` and on the fix (release build): the 220 lines other than `toy-NonDeterministic` (digest, durable PUT counts, or failure step, label and detail) are identical. The golden test did not change.

## Documentation to update (docs/ are being translated, not edited here)

- `docs/sim.md` section 4, row "Clean shutdown then reopen": add "everything no `Sync` covers is dropped at the stop, whatever the crash profile of the scenario".
- `docs/stages/stage-6.md`, T-6.5 part A: the shutdown crash is drawn over `2^k` steps (see finding 8); counters `aimed_crashes` and `aims_missed`.

## Not checked

- Mutations 1 to 13 were not run again on the fix.
- Part B (checkpoint writer, stage 6 planted-bug gate, INV-20).

## Second review

| Finding | Fix | Regression test |
|---|---|---|
| A busy machine could leave observation GETs unanswered indefinitely. | One post-workload loop uses a budget computed once. Unanswered observations fail with INV-22. Opening and shutdown retain their existing failure labels. | `a_busy_observer_without_replies_times_out` |
| Two crashes could strike on the same step and replace a queued reopen. | The runner delivers crashes through the step path, with a machine present. A pending ordinary crash can strike when the runner returns to Running after observation. | `coincident_planned_crashes_each_get_a_reopen` |
| A warm deadline after the workload was ignored. | The loop still honors the selected warm deadline. A warm crash replaces the next planned crash when one remains. | `a_warm_crash_due_after_the_workload_still_strikes` |
| Plans drained after the first one skipped their aim draws and miss counts. | Every consumed plan resolves its aim exactly once, including plans used by warm, straddling and double crashes. Forced strikes compare the target with the current checkpoint point. | `every_plan_in_the_drain_draws_and_accounts_for_its_aim` |

All four regressions failed before the fix. `short_workloads_finish_crashes_and_observations_across_300_seeds` varies the workload from 20 to 60 steps and checks crash totals, a distinct reopen step for each crash, and observation replies after every reopen. A warm crash in the one-step window can interrupt observation after its first GET. The other observations must complete.

The simulator unit tests and stage 4 and stage 6 runner suites passed with the existing golden digests. `the_real_shard_stops_and_reopens` passed with a temporary release run over seeds 0 through 99. The test keeps its original four-seed range in the commit.

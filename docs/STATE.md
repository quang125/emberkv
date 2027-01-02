# Project state

This file is the only place that records "where we are". The agent edits it on the human's command and at the end of every task.

## Stage

| Item | Value |
|---|---|
| Open stage | 7 |
| Closed stage | 6 |

The "Open stage" cell holds the number of the stage just closed until the next stage is opened. The "Closed stage" cell holds the number of the most recently closed stage. When the two cells are equal, no stage is open. The spec status of a stage is on the first line of `docs/stages/stage-N.md`.

## Tasks of the open stage

Status: `TODO`, `DOING`, `REVIEW`, `DONE`, and `SPLIT` for a task that has been split into other tasks. At any moment only one task is `DOING`; the exceptions are a task that a review has just sent back and, from stage 6, tasks whose parts the stage spec lets run in parallel.

The table records no hashes. Look up the commit of a task with `git log --oneline --grep='^T-N.x:'`.

| Task | Status | Notes |
|---|---|---|
| T-7.1 | DONE | review done |
| T-7.2 | DONE | review done |
| T-7.3 | DONE | PASS, findings fixed, see `reports/review-T-7.3.md` |
| T-7.4 | DONE | BLOCK at review 1, fixed, see `reports/review-T-7.4.md` |
| T-7.5 | DONE | BLOCK at review 1, fixed, see `reports/review-T-7.5.md` |
| T-7.6 | REVIEW | code and scripts on `stage/9`; H4 and the 24-hour run are not measured yet |
| T-7.7 | DONE | both superblock copies name a checkpoint before anything is released (D-38) |
| T-7.8 | DONE | review of the whole stage: BLOCK, fixed (D-41); second review: a build error and one finding, fixed, see `reports/review-stage-7-2.md` |
| T-8.1 to T-8.5 | DONE | written and reviewed ahead of their stage; H7 and D-39 are left |

## Task branches ahead of the open stage

| Task | Status | Notes |
|---|---|---|
| T-9.16 | REVIEW | In-memory request paths and fit-mode cache reclamation under D-44, on the requested stage/9 task branch |
| T-9.17 | REVIEW | Multi-shard H5 runner (`--shards N`), file-backed multi-shard embedded benchmark, and measured CPU-time (`ops_per_cpu_s`) reporting |
| T-9.18 | REVIEW | Liveness-first RAM walks, batch prefetch hints, single-pass index ops, send-buffer reuse, and T-9.17 runner review fixes |

## Open bugs

- BUG-7: durable writes get `ERR_FULL` while the cleaner can reclaim SSD space. See `docs/bugs/BUG-7.md`.

## Open questions

The agent writes here when the documents are missing something or contradict each other (rule R8), and when the human agrees to change a spec mid-stage. The human's answer is written right under the question.

- **Before opening stage 3:** the human must confirm that the documents for stage 3 onward have passed the final review (there may be an update for `docs/architecture.md`, `docs/formats.md` and `docs/stages/stage-3.md` to `stage-9.md`). Stages 0, 1 and 2 do not depend on this.
  Answer (the human, 2026-12-25): the update of 2026-12-25 has been merged; the documents for stage 3 onward have passed the final review.
- **Who runs the human's steps in stages 0 to 2?** (P0, 2026-12-25)
  Answer (the human): The agent is authorized to open stages 0, 1 and 2, approve their specs and close them itself. A task with "Review: required" is checked by a sub-agent with fresh context, exactly as in section 5 "review T-N.x". The agent stops to ask only when the documents are missing something or contradict each other (R8), when a new library is needed, an invariant must be relaxed or a format or protocol changed, or when a gate does not pass after three fixes. Do not open stage 3.
  Answer (the human, 2026-12-25, later): once stage 2 is done, continue with stages 3 to 9 under the same authorization.
- T-2.6: extend `locate_panic` in `crates/emberkv-sim/src/cli.rs` for the `Shard` machine when adding scenarios to `runner.rs`, otherwise a PANIC failure is reported without a step number (decision of the coordinator when closing stage 1)
  Answer (2026-12-25): done in T-2.6.
- T-2.8: `Driver::local_addr` is not in the original Contract; the test needs it to learn the port when binding port 0.
  Answer (the coordinator, under the authorization, 2026-12-25): agreed, added to the T-2.8 Contract in `docs/stages/stage-2.md`.
- T-2.6: move the multi-event tests of T-2.4 (Rig) to the Harness in crates/emberkv-sim/tests/ when opening stage 2 (decision of the coordinator at review T-2.4, re-review 2)
  Answer (2026-12-25): done in T-2.6.

- **T-9.5 H7 ratio:** Which server-limited series should set H7, batched or
  depth 1? The measurement notes in `docs/reports/h7.md` leave this open.
  The report tool keeps H7 INCONCLUSIVE until an approved selection is
  recorded in the campaign raw files.
- **Stage 7, known limit** (second review, N1): a store with no segment above `RESERVE_CKPT`, nothing pending, and a crash between a space-short checkpoint and the end of the sweep may keep a cleaner without room. Not reproduced. See `reports/review-stage-7-2.md`.

## ID counters

| Kind | Next number |
|---|---|
| BUG | 8 |
| D | 45 |

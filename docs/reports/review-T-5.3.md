# Review T-5.3

- Commit: `2032f8d` (diff `41164fe..2032f8d`)
- Verdict: PASS

No defect found in the behaviour of the core. The findings are one undocumented condition, one criterion no test guards, and one missing check in the simulator.

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | `crates/emberkv-core/src/cstream.rs:317` | The walk counts as complete only when `rec_live == 0`. The condition is right and should stay, but the documents say the opposite (`architecture.md` 7.1: "estimate", "never to release a segment"; `invariants.md`: "need not be exact"). Text below. | Plant `nolive`: `one_bad_read_of_any_kind_needs_no_sweep` and `a_segment_that_stays_bad_is_swept` fail (kind `Other`: as many valid records, of other keys) |
| 2 | SHOULD FIX | `crates/emberkv-core/src/cstream.rs:435` | No test guards `visited == rec_total` (acceptance 7) any more: condition 1 hides it. | Plant `visited` (`!=` to `>`): 455 of 455 pass. `target/visited-test.patch` adds a test that passes on the commit and fails with the bug |
| 3 | SHOULD FIX | `crates/emberkv-sim/src/runner.rs:1689` and the `Action::Write` arm | A `Trim` or `Write` over a `Read` in flight goes unnoticed. Not a file of this task: for T-5.5 or a commit of its own. | Plant `bgread`: 60 seeds of a scenario with reclaims pass without the check, seed 0 fails with it. `target/runner-check.patch` |
| 4 | NOTE | `crates/emberkv-sim/src/scenario.rs:480` | No scenario of today reaches the new code: every TTL is at most 60 s, below `MIN_SSD_TTL` (600 s). The green runs of `cold-read`, `burst`, `cache-ram` say nothing about T-5.3 until `cache-ssd` (T-5.5) exists. | Print in `finish_reclaim`: 0 reclaims in 40 seeds of `cold-read` and 40 of `burst` |
| 5 | NOTE | `architecture.md` 13.5 (stage 6) | A warm start loads `rec_live` of C segments from a table written after the index pages. If it is too low, condition 1 proves nothing. Recount it. Text below. | Code path of a later stage; not run |
| 6 | NOTE | `crates/emberkv-core/src/cstream.rs:492` | That garbage is skipped before the lock is looked at has no test. With the bug, garbage waits for the lock of its key; nothing is lost. | Plant `otheraddr`: 455 of 455 pass |

## Point 2: is `rec_live` exact?

Yes, for a cache segment, on every path:

- added: `admit_cache` (`raise_live(new)`), the only way a slot comes to point into a C segment;
- PUT, DELETE, expiry on GET, a slot dropped after two bad reads, reclaim: `unlink` or `replace_record`, both through `debit_record`, which lowers only when the index did change;
- sweep: `unlink_where`, one `debit_record` per slot removed;
- promotion: `copy_to_hot` lowers the source when `rec.home` is `None`;
- refused PUT: the refusal comes before any change; the placeholder slot is inserted and removed without touching a counter;
- eviction from RAM never removes a slot of a written C segment.

Evidence: `D0Rig::check` compares it with the index. I also added the comparison to `check_invariants` in a throwaway copy: 60 seeds of a scenario with 524 reclaims, 40 of `cold-read`, 40 of `burst`, no difference.

If it were too high, the cost is one more read and one sweep per reclaim, and the segment is still freed. If it were too low, what is left is the contract as written. So the condition never makes things less safe. Keep it.

Text, `architecture.md` 7.1, replace the last sentence of the `rec_live` item:

> It is used to decide when to sweep and which segment to choose. For a D0, D1 or D2 segment it is an estimate and never a reason to release the segment. For a cache segment it is exact: it equals the number of slots that point into the segment, because no hot copy names a cache record. There `rec_live = 0` is a condition for release (section 7.4), never a sufficient one.

`architecture.md` 7.4, "Cache segment", replace the first sentence:

> The walk is sufficient when it did not stop at an invalid record, the number of records visited equals the segment's `rec_total`, and, once every record found has been handled, `rec_live` of the segment is 0. The last condition catches a read that brought as many valid records as were written, but not the same ones.

`architecture.md` 11.2, last item: replace "The walk is sufficient when the number of records visited equals the segment's `rec_total`. If it falls short, follow section 7.4." by "When the walk is sufficient, and what follows when it is not, is in section 7.4."

`stage-5.md` T-5.3, "End of the walk", add:

> Before finishing, also after `Draining`, `rec_live` of the segment must be 0; otherwise it is a failed attempt.

`invariants.md`, "What is not an invariant": 

> - `rec_live` of a D0, D1 or D2 segment and the counters in `Stats` need not be exact. `rec_live` of a cache segment is exact.

`architecture.md` 13.5, add to the details (stage 6):

> - On warm startup, `rec_live` of every C segment is counted again from the slots of the loaded index; the value in the table is not used.

## Point 3: a segment freed under a `Read`

The core is correct: a cold GET holds the lock and its slot, so `rec_live >= 1` and `left` or `Sweeping` keep the segment; the background read keeps `reclaim` in `Reading`.

The check: `Runner` keeps the `Read`s submitted and not completed. A `Trim` (with or without effect) or a `Write` that shares a byte with one fails the run with the label `IO`. The list is emptied at a crash. Unit test: `a_trim_or_write_under_a_read_in_flight_is_io`. No random number is drawn, so no digest changes.

No scenario reclaims cache segments (finding 4), so I used a temporary one, `target/rv-expire.patch`: `cold-read` with TTL 2 400 to 4 800 s, a clock jump about every 400 steps, a third of the reads slow.

| Planted bug, 60 seeds of `rv-expire` | Without the check | With it |
|---|---|---|
| `bgread`: freed while its own `Read` is out | PASS 60, not caught | seed 0, `IO` |
| `lock`: the held lock of a cold GET is ignored | seed 13, `INV-24` | seed 4, `IO` |
| `left`: a record behind a lock is not waited for | seed 30, `INV-7` | seed 4, `IO` |

On the commit with the check: PASS 300 for `cold-read`, `burst` and `rv-expire`; all tests of `emberkv-sim` (release), clippy and fmt pass.

Text, `sim.md` section 3, "Checking the core's contract", add an item (and "three things" for "two things"):

> - A `Trim`, with or without effect, or a `Write` must not share a byte with a `Read` that has been submitted and has not completed (`architecture.md` sections 6.3 and 7.3). `Runner` checks this, because it knows which reads are in flight. A violation has the label `IO`.

`sim.md` section 7, the label `IO`: "(an I/O command that is misaligned, outside the file, or a `Trim` or `Write` over a `Read` in flight)".

## Point 4: the read-fault rule

Recommendation: change to "any", in T-5.5, together with the check of point 3.

It is sound. Every `Read` marks all its blocks at submission. The core repeats a read with the same range (`issue_get_read`, the verification read, `boot_read`, `read_for_reclaim`), so the second one finds no unread block. A block turns unread only by a `Trim` or a completed `Write`; the check of point 3 forbids both to start under a read. Two operations may each see a fault on a shared block, but each has its own clean second read.

Measured with 60 seeds of `rv-expire`: "all" gives 0 failed walks in 524 reclaims, "any" 32 in 517, every second read good. 60 seeds of `rv-expire` pass; for `cold-read` see "What was checked".

What changes: the six golden digests stay (those scenarios inject no read faults; the test passes under "any"). The digests of `cold-read` change; no test pins them and `regressions.txt` is empty. `a_block_that_has_been_read_never_fails_again` (`stage4_runner.rs`) encodes the old rule for its third read and must be rewritten. The planted bugs `T-4.4-a` to `-e` run on `cold-read` and must be run again.

Text, `sim.md` section 4, replace from "The simulator never corrupts" to "read that way before.":

> The simulator never corrupts the repetition of a read. Specifically: the simulator remembers which blocks have been read by a `Read` command of the machine, and a `Read` may be corrupted only if at least one of its blocks has not been read that way before. A `Read` marks all its blocks when it is submitted, so the same range read again is never corrupted. The core therefore always repeats a read with the same offset and length. A block may be hit twice in a row by reads of different ranges; each of them is then repeated on its own.

## Point 5: work per tick

Each record walked or drained costs 1 of `TICK_BUDGET`. At most one `Read` starts per tick, because `Reading` ends the loop, also when a clock jump expires many segments. `Reading` asks for no wake-up; `Walking`, `Draining` and `Sweeping` ask for one per tick, 1 ms later, and end with the GET they wait for. Commits and eviction run before step 3 with their own budget. `Sweeping` scans the whole index at every tick, as the contract accepts.

## Point 6: changed tests

- `a_cache_record_that_expires_during_the_read_is_a_miss`: right. The second record only keeps the segment in use, so `live` can still be read; every assertion on `k` is kept.
- Golden digests: right. With the line `cseg_freed_expired` left out of STATS, the test file of `41164fe` passes unchanged.
- `T-4.4-f`: the same bug (the fallback to `recheck_one` in `Urgent::Cursor` removed), refreshed for the parameter `out`. All 16 patches apply. Result of the run: see "What was checked".

## Planted bugs

One at a time, each in its own copy of the tree under `target/v/`; the worktree was never changed by them. All unit tests of the core were run for each.

| Bug | Noticed by |
|---|---|
| `nolive`: `rec_live == 0` not required | 2 tests, see finding 1 |
| `visited`: a short count accepted | none (finding 2) |
| `lock`: held lock ignored | 5, first `a_record_behind_a_held_lock_waits_for_the_reply` |
| `left`: records behind a lock forgotten | 7, the same first |
| `bgread`: freed while being read | 15, first `a_segment_with_io_in_flight_is_not_reclaimed` |
| `high`: a promotion does not lower `rec_live` | 4, first `the_second_cold_get_promotes_the_record` |
| `low`: `rec_live` lowered twice | 21 |
| `nozero`: bytes behind `fill` kept | `records_of_an_earlier_use_behind_fill_are_not_walked` |
| `seq`, `reread`, `phase`: a foreign, old or repeated `ReadDone` accepted | `a_read_done_nobody_waits_for_changes_nothing` |
| `short`: a buffer too long accepted | 2 |
| `early` (expiry one second early) | 1 |
| `late` (expiry one second late) | 12 |
| `budget`: draining is free | 1 |
| `wake`: no `WakeAt` for a reclaim | 7 |
| `closed`: the segment stays in `closed` | 18 |
| `notrim`: the first block is not trimmed | 15 |
| `otheraddr`: garbage of a live key treated as live | none (finding 6) |

## What was checked

- `cargo test -p emberkv-core` once on the commit: 455 unit tests and 1 more pass.
- Every binary was rebuilt and its time and checksum compared before use.
- Simulator: `runner-check` on the commit, 300 seeds each of `cold-read`, `burst`, `rv-expire`: PASS 300.
- Rule "any": 300 seeds of `cold-read`: PASS 300.
- `T-4.4-f`: caught at seed 15 of `burst`, `INV-23`, as its `expect` line says.

## Not checked

- `scripts/check.sh`, the 1 000-seed gates and `scripts/mutants.sh` were not run.
- The planted bugs `T-4.4-a` to `-e` under the rule "any".
- The real I/O driver: that it holds back a `Write` over an unfinished `Trim`.
- `ReclaimKind::Evict` (T-5.4), warm start and clean shutdown with a reopen (stage 6).
- A `Trim` over a `Write` in flight: `trim_allows_writing_a_block_again` allows it in the runner, so I left it out of the check.

## Follow-up

- Findings 1, 2, 3 and 5: fixed with the texts and patches above.
- Finding 4 and point 4 (inject a read fault when any block is unread, not only when all are): carried to T-5.5, where `cache-ssd` first reaches this code. The rule changes the digests of `cold-read`, so the planted bugs of T-4.4 are run again there.
- Finding 6: no change.

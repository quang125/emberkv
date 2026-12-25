# Review T-1.9

- **Commit:** `0c9151a172921582d985c3fe60e4ae6742464de5`
- **Gates rerun:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `scripts/lint-core.sh` all pass. Cargo records 268 passing tests and 1 `#[ignore]` test used to generate the duplicate-tag key table.
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [toy.rs:405](crates/emberkv-sim/src/toy.rs:405) | The second reopen can read the leftover part of a torn record as a separate record and lose confirmed data. A valid CRC can still appear in the leftover value part. This violates INV-1 and acceptance 2. | Durably write `keep`. Then write a two-block PUT whose value contains the bytes of a DELETE record for `keep` at the block boundary. Crash with a torn head at seed `3`. The first reopen still reads `keep`. Durably write a one-block PUT into the tail just recovered, crash, and reopen. GET `keep` returns `NotFound`. |
| 2 | BLOCKER | [runner.rs:458](crates/emberkv-sim/src/runner.rs:458) | The Runner puts every observed GET into `waiting` before sending it. A reply to a GET that has not reached the machine is judged as valid, so INV-22 is missed. | Use one key per group. When it receives observed GET `0`, the fake machine returns `NotFound` for both `0` and `1`, then stays silent when it actually receives GET `1`. `Runner::run` returns `Ok`. |
| 3 | BLOCKER | [runner.rs:421](crates/emberkv-sim/src/runner.rs:421) | Switching to `Ready`, checking the structure, and sending all observed GETs all happen before the next crash decision. The Runner can crash while it is still waiting on I/O or a late Reply, but it lacks the crash point right after the structure check and between the immediately returned GETs, as the Contract requires. | Set `crash = Chance::ALWAYS`, and use a fake machine that reopens through one `WakeAt` and returns GETs immediately. The log of each reopen is always `Ready` → structure check → both GETs → check before crash → open a new machine. |
| 4 | BLOCKER | [runner.rs:340](crates/emberkv-sim/src/runner.rs:340) | The budget for the final Reply of the run also cuts short the reopen process. The Runner reports INV-19 although the queue still has a `WakeAt` and the reopen is progressing normally. | Set `steps = 2`, `crash = Chance::ALWAYS`. The first machine is ready immediately, and the reopen machines need three `WakeAt`s to reach `Ready`. The Runner reports INV-19 at step 4, when the last reopen still has exactly one `WakeAt`. |
| 5 | SHOULD FIX | [tests/toy.rs:633](crates/emberkv-sim/tests/toy.rs:633) | The test counts GETs on a separate connection but does not check the (group, key) pair. | On a copy, replace each group's GET list with the same number of reads of the first key. `check_invariants_once_at_ready_after_each_reopen` still passes. |
| 6 | SHOULD FIX | [workload.rs:414](crates/emberkv-sim/src/workload.rs:414) | The new TTL assert fits `toy`, but `src/workload.rs` lies outside the T-1.9 scope. The 20% config ratio is already asserted in `scenario.rs`. | Compare `git show HEAD` with the "Files touched" section of T-1.9 and the "Always in scope" list. |

## What was checked

- Read `git log --oneline -5` and `git show HEAD`, and assessed only the last commit. Reviewed R4 by eye against D-21 from `5119b64`, including call paths through type inference and macros. The diff only touches `emberkv-sim`. The worktree is still clean.
- Checked against the six acceptance criteria. The original cases for PUT with `SyncDone`, unsynced PUT, torn-head writes, hole-torn writes, and `check_seed` of `toy` with seeds `0..49` all pass. Also checked reads across a batch boundary, wrong CRC, a record that goes past the end of the disk, and retrying a failed `ReadDone`. The torn-write case in finding 1 extends the scenario of acceptance 2.
- Forced all four fates of non-durable writes through the `Runner`, and compared each 512-byte piece across several reopens. Confirmed that `Fatal`, an empty queue while still `Booting`, and `Stopped` on reopen all report INV-19. A fake machine that misses an observed Reply when the queue is empty reports INV-22. A fake machine records exactly one call to `check_invariants` before the first GET when it moves to `Ready`. A crash while waiting for a late observed Reply drops the old queue and continues reopening.
- Compared the scoring path after a crash with `sim.md` §6.2, and the scoring path after a graceful shutdown with §6.3. Checked INV-13 by changing one action alone: from `open` on reopen, from `tick` on startup, and from an observed GET. All three report a difference right at that action.
- Scanned seeds `0..199` for all five planted bugs. In the scan, the first failing seed was `0` → INV-3, `0` → INV-2, `1` → INV-1, `0` → INV-5 and `0` → INV-13, respectively. Every error seen in the range carries the expected ID. Reran the failing seeds of the four deterministic bugs and got the same `Failure`, including step, message and trace.
- Tried seven variants on a copy. The tests catch removing the structure check at `Ready`, changing the `Fatal` label on reopen, dropping the CRC, turning off the default TTL, and swallowing a `Failure`. All 21 integration tests still pass when crashes are allowed only in `Running`. The key-repeat variant also gets through, as in finding 5. The fix to `check_seed_returns_the_failure` keeps the intent of the T-1.8 test. The test catches swallowing the error and still compares the whole `Failure` with `run_seed`.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh quick` are not on the branch yet.
- The end-to-end run `Shutdown` → `Stopped` → reopen under `sim.md` §6.3 belongs to Stage 6. This pass checked the scoring rules through the existing `Model` tests.
## Re-review 2

- **Commit:** `e4ff64632ac7133df9b903707d1bcc33381f9c7e` (`T-1.9: fix review round 1 (wipe past the log tail, observation one GET per step, own bound for opening) [INV-1, INV-2, INV-19, INV-22]`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes: 290 tests pass, 0 fail, and 1 `#[ignore]` (the key-table test for duplicate tags). `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** PASS

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [scenario.rs:114](crates/emberkv-sim/src/scenario.rs:114) | Each observed GET now costs one step, but `steps` for `toy` is still 3,000, so each seed checks noticeably less. On average a seed has 831 workload requests (previously 1,931), and 6.3 crashes land during the workload run (previously 14.8). Another 8.5 crashes land during observation, when `ToyStore` has no write in flight. The comment "About 15 crashes in a seed; a durable write is in flight at a good share of them" is no longer accurate. This is why toy-AckBeforeSync drops from 189 to 156. This does not violate the acceptance, but the `sim-full: 2000 toy` gate is weaker. Increase `steps` (to about 7,000) and fix the comment. | On copies of `be2e119` and `e4ff646`, print one line for each workload request and at the start of `Runner::crash` (with `mode`), then run `run_seed` of `toy` with seeds 0 to 199. |
| 2 | SHOULD FIX | [tests/toy.rs:839](crates/emberkv-sim/tests/toy.rs:839) | No test catches removing the crash during reopen (step 4 of the Contract: "Crash may also land on step 4, 5 or 6"). The new test only covers steps 5 and 6. The current code is correct, only the test is missing. | On a copy, change `may_crash` to `!matches!(self.mode, Mode::Opening { .. }) && self.feeding && ...`. All `emberkv-sim` tests still pass. |
| 3 | SHOULD FIX | [toy.rs:452](crates/emberkv-sim/src/toy.rs:452) | On opening, the store issues extra `Write`, `Sync`, `Trim` before `Ready`. The T-1.9 spec section "`ToyStore` reads the log again" only says to issue `Read`, then "the log tail is that block's offset, and the machine moves to `Ready`". The new behavior is needed to pass acceptance 2, but the spec has not been updated (R2). `OPEN_STEPS`, not counting reopen steps, and counting the GET-sending step against the run's final budget are also not in `sim.md` section 6.6. The human needs to approve adding a few sentences to the two documents. | Compare the T-1.9 spec and `sim.md` section 6.6 with `finish_boot`, `on_wipe_written`, `on_wipe_synced`, `Runner::run`. |
| 4 | NOTE | [runner.rs:476](crates/emberkv-sim/src/runner.rs:476) | The wait for the observed GET's Reply also counts toward the final run budget, so INV-22 can be reported while the queue still has a `WakeAt` and the machine is still replying. Step 6 of the Contract only says "empty queue", while section 6.6 of `sim.md` allows cutting by budget, so this is not counted as a bug. `toy` does not reach this path because it answers GET immediately. Keep this in mind when adding cold-read scenarios with many keys. | `keys_per_class = 4`, no forced tag collisions, `crash = Chance::ALWAYS`, and the fake machine returns each GET through its own `WakeAt`. `steps = 2` and `4` report INV-22, and `steps = 8` and above return `Ok`. |
| 5 | NOTE | [runner.rs:685](crates/emberkv-sim/src/runner.rs:685) | No test checks that `open_steps` is reset to 0 on a crash. Without this line, opening steps accumulate across crashes and can report INV-19 wrongly in a very long run. | On a copy, delete the line `self.open_steps = 0;` in `crash`. All tests still pass. |
| 6 | NOTE | [workload.rs:414](crates/emberkv-sim/src/workload.rs:414) | `src/workload.rs` is still edited outside "Files touched". The change is only in a unit test and is hard to avoid: `toy` now has a 20% TTL, so the old assert would certainly fail. The coordinator should record this exception. | `git diff 9410845 HEAD -- crates/emberkv-sim/src/workload.rs` |

### What was checked

**The six findings of round 1**

- **#1 (torn log):** fixed. The new test builds the exact case of a `DELETE keep` hidden in a value. Removing the erase step, or erasing only one block, makes the test fail.
- **#2 (Reply for an unsent GET):** fixed. A GET enters `waiting` only when it is sent. If every GET enters `waiting` from the start, `reply_to_an_unsent_observation_get_is_inv_22` fails.
- **#3 (crash point):** fixed. Crashes are possible right after the structure check and between GETs. Forbidding crashes during observation makes the test fail.
- **#4 (budget cuts across reopen):** fixed. Counting opening steps toward the budget makes `reopen_at_the_end_of_the_run_is_not_cut_short` fail.
- **#5 (group, key pair):** fixed. Repeating the first key makes `check_invariants_once_at_ready_after_each_reopen` fail.
- **#6 (`workload.rs`):** the original assert `ttl_s == 0` is kept and runs on `toy` with `ttl_pct = 0`. See finding 6.

**Points the coordinator asked to check closely**

- **(a) Step-by-step observation:** matches `sim.md` sections 2 and 6.2 and the Contract. `check_now` runs right at `Ready`, before the first GET. The workload generates no request until observation is done. A crash in the middle erases the queue and starts over. A periodic check may fall between `Ready` and the first GET; section 6.4 requires that check. Section 6.3 (graceful shutdown) has no run path in this task yet.
- **(b) Infinite runs or false reports:** reading the code shows no infinite run path. The main loop is bounded by `steps`, each open by `OPEN_STEPS`, the number of GET-sending steps by the number of keys, and the remaining wait by `steps`. After the workload stops there are no more crashes, so at most one reopen is left. Given the disk size and read batch, `toy` opens a full log in under 100 steps, far from the limit. The only early INV-22 path found is finding 4.
- **(c) Erasing past the log tail:** randomly tried 6,000 seeds, each with 8 reopens, disks of 3 to 16 blocks, and values hiding valid PUT and DELETE records at every block boundary. Crashes landed before `ReadDone` (5,882 times), while the `Write` erase was not complete (4,023), and while `Sync` was not complete (4,126). No confirmed data was lost, no strange state appeared, and INV-10 was not violated, even when the tail is right at the end of the disk. The same test fails when the erase step is removed or only one block is erased. Removing `Trim` makes many tests fail.
- **(d) Two tests that were changed:** the original intent is kept. `check_seed_returns_the_failure` still uses one PUT with no reply (3 open steps, 4 PUTs, 7 wait steps, INV-22 at step 14), and still compares the whole `Failure` with `run_seed`. Swallowing the error makes the test fail. `mix_follows_the_scenario` fails when the workload ignores `ttl_pct`.
- **(e) Detection margin:** acceptance 4 is not violated. The first failing seed for all five bugs is 0. The drop is caused by finding 1.

| Scenario | Failures in 200 seeds, `be2e119` | Failures in 200 seeds, `e4ff646` | Failures in 3,000 seeds, `e4ff646` | IDs reported |
|---|---|---|---|---|
| `toy` | 0 | 0 | 0 | none |
| `toy-StaleRead` | 198 | 185 | 2,756 | only INV-3 |
| `toy-WrongKey` | 200 | 200 | 3,000 | only INV-2 |
| `toy-AckBeforeSync` | 189 | 156 | 2,328 | only INV-1 |
| `toy-IgnoreTtl` | 200 | 200 | 3,000 | only INV-5 |
| `toy-NonDeterministic` | 200 | 200 | 3,000 | only INV-13 |

**Document update v6:** `toy-WrongKey` picks only values that are still within TTL, and `toy-StaleRead` does not rebuild an old value from the log. Reversing each condition makes a test fail.

**Test sensitivity:** tried 19 variants on a copy in `/tmp`. 17 variants were caught, and 2 variants got through, namely findings 2 and 5.

**Scope and R4:** the diff only touches `emberkv-sim` and the review report, not `emberkv-core`. The worktree is still clean after the review, and the copies have been deleted.

### Not checked

- `scripts/check.sh`, `scripts/sim.sh` and the `emberkv-sim` command line are not on the branch yet (T-1.10). The seed ranges above were run with temporary tests that call `check_seed`.
- The `Shutdown`, `Stopped`, then reopen path through `Runner` (`sim.md` section 6.3) belongs to Stage 6.
- The no-op `Trim` (`trim_noop`) is not injected by `Runner` at this stage. This is only inferred from the code: the region is already durable byte 0 before `Trim`, so the result does not change.

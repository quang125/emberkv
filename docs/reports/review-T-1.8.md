# Review T-1.8

- **Commit:** `cad378b971ab10689814b4f5a8c55aabfe70e7a9`
- **Gates rerun:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `scripts/lint-core.sh` all pass on HEAD `910f5a2`, which includes the dependency fixes. The workspace has 219 passing tests and 1 key-table generation test skipped by default.
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [harness.rs:104](crates/emberkv-sim/src/harness.rs:104) | `run_until_idle` can panic even when both the I/O queue and the `WakeAt` queue are empty. After round 1,000,000, the function panics before it rechecks the two queues. The contract requires it to return when there is no work left. | Open a fake machine that emits a `WakeAt` at 1 ns. Each `tick` schedules another wake-up 1 ns later, up to the 1,000,000 ns mark, then stops scheduling. Call `run_until_idle`. The function panics right after the last `tick`. |
| 2 | SHOULD FIX | [runner.rs:414](crates/emberkv-sim/src/runner.rs:414) | The Runner calls `Action::digest` before it checks the window of `IoBuf::Shared`. The same write with a window that exceeds the buffer panics in the debug build and returns a `Failure` labeled `IO` in the release build. | Let `open` emit a `Write` at `SEG_BASE` with a buffer of length `BLOCK`, `start = BLOCK` and `len = BLOCK`. Run the same test in both build modes. |
| 3 | SHOULD FIX | [runner.rs:1000](crates/emberkv-sim/src/runner.rs:1000) | The existing clock test does not catch dropping the whole seconds from `wall_s`. The test suite also does not catch dropping the merging of duplicate `WakeAt`s or skipping a valid `Trim`. | Apply each mutation on its own and run `cargo test -p emberkv-sim`. All three still pass. Extra tests on the original code confirm that two `WakeAt`s at the same time call `tick` only once, that `wall_s` adds the whole seconds and the jump, and that a `Write`, `Trim`, `Write` sequence on the same block is accepted. |
| 4 | SHOULD FIX | [runner.rs:559](crates/emberkv-sim/src/runner.rs:559) | The test of the `INV-13` report branch calls `check_pair` directly. The existing suite still passes if the public API `check_seed` runs the seed only once. | Replace the body of `check_seed` with `run_seed(sc, seed).map(\|_\| ())` and run `cargo test -p emberkv-sim`. On the original code, an extra test with two machines that differ only in `Reply` at step 7 reports `INV-13` at step 7. |

## What was checked

- **Acceptance 1, 2 and 8.** Checked the job sequence by seed, the little-endian PUT signature, `req_id`, closing and reopening connections, name lookup and the default scenario. Reran the key-table generation test. The generated table matches all 8 triples of each group.
- **Acceptance 3, 4 and 5.** The integration tests pass for seeds 0–19, the digest repeats correctly, and seed 0 differs from seed 1. Also ran `check_seed` for seeds 0–199. Checked the RNG split order, waiting for `Ready`, the wait limit at the end of a run, the `Failure` metadata, the last 50 events, and the labels `INV-10`, `INV-22`, `IO`, `FATAL`. A fake machine that sends a duplicate reply, or a reply for a `req_id` that was never sent, is reported as `INV-22`.
- **Acceptance 6 and 7.** Checked the I/O order of `Harness`, with `Write` then `Sync` before `OK`, the CRC32C and 0-byte padding of the log, the log tail, `ERR_FULL`, TTL, queues, `ConnClosed` and `Shutdown`. With `lose_pct = 100`, a write without `SyncDone` is lost on a crash, and a write with `SyncDone` stays on disk.
- **Sensitivity and R4.** The tests catch 5 of 9 independent mutations, including changing the trace limit to 51, swapping the two RNG streams, changing one colliding key, repeating `req_id`, and skipping `Sync` completion on disk. Read D-21 from commit `97fa663` and checked by eye the call paths of `emberkv-core`, including through type inference and macros. The T-1.8 diff only touches `emberkv-sim`. All experiments are in `/tmp`, and the worktree is still clean.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh` are not on the branch yet. The 200-seed range was run directly through the API.
- Catching a panic and printing the `PANIC` label through the CLI belongs to T-1.10.
## Re-review 2

- **Commit:** `b1aba590f5e23121369e134ab5f2e4b275a53d0f` (`T-1.8: fix review run_until_idle rechecks queues after the bound, window check before digest, tests for wall seconds, WakeAt merging, Trim and check_seed`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 229 tests, with 1 key-table generation test skipped by default. `scripts/lint-core.sh` passes with `LINT OK`.
- **Verdict:** BLOCK

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [harness.rs:104](crates/emberkv-sim/src/harness.rs:104) | The fix handles the idle case at round 1,000,000 correctly. However, the fixed bound still makes `run_until_idle` panic on a machine that becomes idle after a finite number of rounds. The contract requires running until both the I/O and `WakeAt` queues are empty. | Use the fake machine from the previous report, which emits the first `WakeAt` at 1 ns and schedules another 1 ns later on each `tick`, up to the 1,000,001 ns mark. `run_until_idle` panics before it handles the last round. The test `busy_after_the_bound_panics` currently confirms this behavior. |
| 2 | BLOCKER | [runner.rs:424](crates/emberkv-sim/src/runner.rs:424) | Checking the whole batch before running it means a window error at the end of the batch hides the error of an earlier action. According to `sim.md` section 2, `Runner` must perform actions in the order emitted and stop at the first error it meets. | Let `open` emit `Fatal` and then a `Write` whose window exceeds the buffer. Also try two valid `Write`s into the same `SEG_BASE` block, followed by one `Write` whose window exceeds the buffer. HEAD returns `IO` in both cases, in debug and release. The same test in release mode with `runner.rs` from `b9dd2d4` correctly returns `FATAL` and `INV-10`. |
| 3 | SHOULD FIX | [runner.rs:1204](crates/emberkv-sim/src/runner.rs:1204) | The public API test counts two runs, while the test through `check_with` checks `INV-13` at step 7. The suite still misses the case where `check_seed` runs two passes and skips the digest comparison. | Replace the body of `check_seed` with `run_seed(sc, seed)?; run_seed(sc, seed).map(drop)`. `cargo test -p emberkv-sim` still passes. |
| 4 | SHOULD FIX | [runner.rs:432](crates/emberkv-sim/src/runner.rs:432) | The test suite does not check the digest order of actions within one batch. | Reverse the loop order of the `Action::digest` calls with `out.iter().rev()`. The crate's tests still pass. An extra test for `open` that emits `Write` and then `Sync`, and computes CRC32C in that order, passes on HEAD and fails with the mutation. |
| 5 | SHOULD FIX | [runner.rs:206](crates/emberkv-sim/src/runner.rs:206) | The clock test catches the omission of whole seconds, but does not check the jump taken from the third RNG stream, as the contract requires. | Change `fault_rng` into a copy of `lat_rng`. The crate's tests still pass. An extra test uses a 750 ms gap between requests, enables a jump after every step, and compares `wall_s` with the third RNG stream. It passes on HEAD and fails with the mutation. |

### What was checked

- Read `git show` of both commits after `b9dd2d4`: the T-1.8 fix and the T-1.6 `SimDisk` fix. The `Trim`, `Sync` tests and the reference-model comparison for `SimDisk` all pass. Reviewed R4 against D-21 from `97fa663` and `5119b64`, because the review branch does not yet contain these two commits.
- Retried all four earlier findings. A machine that goes idle exactly at round 1,000,000 returns. A write whose window exceeds the buffer returns `IO` in both debug and release. Three mutations (dropping whole seconds, dropping the `WakeAt` merging, and skipping `Trim` execution) are each caught by the matching test.
- For `check_seed`, sharing `check_with` between the API and the fake machine is appropriate, since the API builds `ToyStore`. The test through the shared function catches `INV-13` at step 7 exactly. The counter exists only under `cfg(test)`, per thread, and catches the mutation that runs only one pass.
- Checked all eight acceptance items. Regenerated the collision table and matched all 48 keys. `run_seed` passes for seeds 0–19, the digest repeats correctly, and seed 0 differs from seed 1. Also ran `check_seed` for seeds 0–199, all passing in debug and release. Checked the error labels, metadata and the 50-event limit, the order `Write` → `Sync` → `OK`, TTL, closing connections, graceful shutdown, and loss of non-durable writes on a crash.
- All experiments ran on a copy in `/tmp`. The worktree is still clean.

### Not checked

- This branch does not have `scripts/check.sh` and `scripts/sim.sh`. The four gate commands were run separately, and the 200-seed range was run directly through the API.
- Catching a panic and printing the `PANIC` label through the CLI belongs to T-1.10.
## Re-review 3

- **Commit:** `4f8145cb87a59a6ba22d4e333a2b2d90279b5071` (`T-1.8: fix review run_until_idle without round bound, actions checked, digested and run one by one in emitted order, tests for check_seed comparison, digest order and fault stream jumps`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 236 tests, with 1 key-table generation test skipped by default. `scripts/lint-core.sh` passes and prints `LINT OK`.
- **Verdict:** PASS

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [runner.rs:1336](crates/emberkv-sim/src/runner.rs:1336) | The public API test counts two runs and one call to the comparison function, but does not check that `check_seed` returns the `INV-13` error to its caller. | In `check_seed`, discard the result of `check_with(...)` and return `Ok(())`. `cargo test -p emberkv-sim` still passes. When the toy machine emits an extra `WakeAt` at open in one of the two runs, HEAD returns `INV-13` at step 0, while the mutated version returns `Ok(())`. |
| 2 | SHOULD FIX | [runner.rs:446](crates/emberkv-sim/src/runner.rs:446) | The test suite checks the recorded digest marks, but does not catch dropping the comparison of marks after each action or at the end of a step. | Run two mutations in `mark` separately: one that compares only when `end` is `true`, and one that compares only when `end` is `false`. `cargo test -p emberkv-sim` passes both. With a fake machine whose first pass emits `WakeAt` and whose second pass emits a valid `Write` followed by `Fatal` right at open, HEAD reports `INV-13` at the `Write`, while the variant that compares only at the end of a step reports `FATAL`. If the second pass emits nothing at open, HEAD detects the missing action at the mark at the end of step 0, while the variant that compares only after an action detects it later, when counting the total number of marks. |

### What was checked

- Read `git show` of `a8d4048` and `4f8145c`. Reviewed R4 by eye against D-21 from `97fa663` and `5119b64`. The diff of the task and of the two fix commits under review does not touch `emberkv-core`.
- Reran the boundary cases from the two earlier reports. `run_until_idle` returns after both 1,000,000 and 1,000,001 `WakeAt` rounds. Removing the round bound matches the contract, because the return condition is that both the I/O and `WakeAt` queues are empty. A `Write` whose window exceeds the buffer returns `IO`. When a `Fatal`, or a write to a duplicate block, comes before that `Write`, it is reported first as `FATAL` or `INV-10`. These cases all pass in debug and release.
- Confirmed the order of checking, updating the digest, comparing marks, and executing each action. `check_seed` stores the mark history of the first pass and compares each mark in the second pass. `run_seed` returns the final CRC32C and does not store mark history. A fake machine that changes `Reply` at step 7 correctly reports `INV-13` at step 7.
- The current tests catch the earlier mutations: dropping whole seconds from `wall_s`, dropping the `WakeAt` merging, skipping `Trim` execution, letting `check_seed` run one pass, or running two passes with the comparison removed entirely, reversing the order in which actions enter the digest, and using the disk latency RNG stream to generate clock jumps.
- Checked all eight acceptance items. Regenerated the collision table and matched all 48 keys. `run_seed` passes for seeds 0–19, the digest repeats correctly, and seed 0 differs from seed 1. `check_seed` passes for seeds 0–199 in debug and release. Also checked `Ready`, metadata and the trace limit, the order `Write` → `Sync` → `OK`, TTL counted from when the request arrives, closing connections, graceful shutdown, and loss of non-durable writes on a crash. All experiments ran on a copy in `/tmp`. The worktree is still clean.

### Not checked

- HEAD does not have `scripts/check.sh` and `scripts/sim.sh`. The four gate commands were run separately, and the 200-seed range was run directly through the API.
- Catching a panic and printing the `PANIC` label through the CLI belongs to T-1.10.

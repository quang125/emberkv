# Review T-4.4

- Commit: `2825256` (`T-4.4: cold-read scenario with injected read faults and five planted bugs`) and `1fba9b4` (`T-4.4: faster checks, and the simulator documents`), HEAD of `task/T-4.4`.
- Verdict: **BLOCK**

Acceptance criterion 3 fails: `crates/emberkv-sim/mutants/T-4.4-e.patch` does not apply against `HEAD`, so `scripts/mutants.sh T-4.4` cannot print `MUTANTS OK 5/5`.

No defect was found in read-fault injection, transient-fault tracking, `ModelConfig::read_faults`, determinism of older scenarios, or `Crc32c` slicing-by-16 correctness.

## Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `crates/emberkv-sim/mutants/T-4.4-e.patch` (`crates/emberkv-core/src/ops.rs:1145`) | Patch `T-4.4-e.patch` fails to apply against `HEAD` because `2825256` was authored before merge `a8e10e6` brought in D-27 (`a26fd15`), which changed the context lines above `verify_read_done`. Acceptance 3 (`scripts/mutants.sh T-4.4` prints `MUTANTS OK 5/5`) fails. Refreshing the hunk catches the intended bug on seed 0 (`INV-19`). | `git apply --check crates/emberkv-sim/mutants/T-4.4-e.patch` prints `error: patch failed: crates/emberkv-core/src/ops.rs:1145` / `patch does not apply`. |
| 2 | SHOULD FIX | `crates/emberkv-sim/src/scenario.rs:605` (`cold_read`) | `cold-read` never triggers emergency evictions (`Urgent::Cursor`, `Urgent::Parked`, `Urgent::Queued` are all `0/36` seeds) or RAM-exhaustion `ERR_FULL` (`0/36` seeds), despite `docs/reports/review-T-4.3.md` ("After the fixes": finding 3 goes to T-4.4, whose scenario must reach emergency evictions). Reverting the T-4.3 `Urgent::Cursor` fix passes 300/300 seeds. Cause: `put_pct = 22`, `gap_max_ns = 40_000`, `TICK_BUDGET = 256`, `RAM_FREE_MIN = 4`, and `tick()` runs after every event, so `ram_free` stays `>= 4`. | Run coverage probe (below); revert `6a301d6` in `ram.rs` and run `cold-read` seeds `0..300` (`fails=0`). To reach emergency evictions: add a write-burst mode or scenario with higher `put_pct` (70–90%), small values (>256 records/segment so one tick cannot finish a segment), and smaller `gap_max_ns` (or skipped ticks). For RAM `ERR_FULL`: combine that burst with long I/O latency (`io_lat_min_ns` in ms) so all 32 RAM segments are locked or un-durable at once. |
| 3 | SHOULD FIX | `crates/emberkv-sim/src/runner.rs:2340` (`full_checks_run_every_check_full_every_steps`) | Despite its name, this test only asserts `scenario(name).check_full_every == every`. It does not verify that `Runner::new` wires `sc.check_full_every` into `Checker::full_every`. Removing `.full_every(sc.check_full_every)` at `runner.rs:611` passes all 266 unit tests and all 14 `stage4_runner` tests (`SimBug4_drop_full_every`). | Delete `.full_every(sc.check_full_every)` at `runner.rs:611`; run `cargo test --release -p emberkv-sim --lib --test stage4_runner` (`266 passed`, `14 passed`). Add a test using a `Scenario` with a custom `check_full_every` (e.g., `check_every: 1000, check_full_every: 7`) that counts `check_invariants` calls. |
| 4 | NOTE | `crates/emberkv-sim/mutants/T-4.4-a.patch`, `T-4.4-b.patch` (`ops.rs:684-686`) | Both patches alter `judge_read`, which is shared by `get_read_done` and `verify_read_done`, slightly broader than `get_read_done` alone in the spec table. Both still fail at seed 0 with `INV-2` on cold GET replies. | Inspect `T-4.4-a.patch` and `T-4.4-b.patch`; run on `cold-read` seed 0. |
| 5 | NOTE | `crates/emberkv-sim/src/scenario.rs:947-949`, `scripts/mutants.sh:41-42` | Stale comments: `cold_read_parameters` says "2 048 keys at most, a reading mode for half of the seeds" while code and assertions use `8192` and `seed_pct: 100`; `mutants.sh` comment still describes a 500-seed / 1-minute timeout while `TIMEOUT_DEFAULT_S` was raised from `600` to `3000`. | Read the cited lines. |
| 6 | NOTE | `crates/emberkv-hash/src/lib.rs`, `crates/emberkv-sim/src/checker.rs`, `scripts/mutants.sh`, `docs/sim.md`, `docs/stages/stage-1.md`, `docs/stages/stage-4.md` | Commit `1fba9b4` edits these files outside T-4.4's "Files touched" list in `docs/stages/stage-4.md` (to bring `cold-read` below the 2 s rule in `docs/sim.md` §7/§10). | `git show --stat 1fba9b4`. |
| 7 | NOTE | `crates/emberkv-hash/src/lib.rs:514` (`crc32c_incremental_every_split_and_bytewise`) | `SPLIT_INPUT_LEN = 300`, so two-piece splits cover `(a % 16, b % 16)` pairs summing to `12` (other residue pairs are sampled by `crc32c_incremental_random_chunks`). Implementation itself is exact and matches `::crc32c::crc32c` on all 14 tests. | Read `crc32c_incremental_every_split_and_bytewise`; `cargo test -p emberkv-hash --release` passes 14/14. |

## Coverage

Measured with temporary thread-local counters in an isolated copy of `HEAD` (`target/rv-work`, removed after measurement) over seeds `0..36` of `cold-read` (release, 6 threads, 25.0 s wall time):

| Counter | Seeds hit | Total | Max/seed | Notes / how to reach |
|---|---:|---:|---:|---|
| `urgent_cursor` | 0/36 | 0 | 0 | Needs write burst faster than `tick()` frees segments (`put_pct` 70–90%, small values, low `gap_max_ns` or skipped ticks) |
| `urgent_cursor_rechecked` | 0/36 | 0 | 0 | Same as above, with locked record freed before emergency eviction |
| `urgent_parked` | 0/36 | 0 | 0 | Same as above, after a segment was parked |
| `urgent_queued` | 0/36 | 0 | 0 | Same as above, with no cursor/parked victim |
| `parked_pushed` | 35/36 | 114 | 5 | Reached well |
| `hot_sent_home` | 36/36 | 6,244 | 448 | Reached well |
| `hot_to_hot` | 36/36 | 151,541 | 6,685 | Reached well |
| `err_full_ram_cache` | 0/36 | 0 | 0 | Needs all evictable RAM segments locked or un-durable during a write burst + high I/O latency |
| `err_full_ram_durable` | 0/36 | 0 | 0 | Same as above |
| `err_full_ram_append_cache` | 0/36 | 0 | 0 | Defensive fallback after `urgent_victim` |
| `err_full_ram_append_durable` | 0/36 | 0 | 0 | Defensive fallback after `urgent_victim` |
| `queued_durable_get` | 36/36 | 2,513 | 99 | Durable GETs queued behind a held lock |
| `queued_cold_get` | 36/36 | 671 | 45 | Queued durable GETs that issued a cold read when dequeued |
| `verify_match_cmd` | 36/36 | 83,733 | 2,676 | Verification reads matching the key (commands) |
| `verify_other_cmd` | 36/36 | 395 | 27 | Non-matching tag-collision reads (commands) |
| `verify_failed_retry_cmd` | 36/36 | 1,178 | 48 | `EIO` retried (commands) |
| `verify_invalid_retry_cmd` | 36/36 | 1,537 | 57 | Bit-flip/invalid retried (commands) |
| `verify_failed_final_cmd` | 0/36 | 0 | 0 | Impossible in sim by design (`sim.md` §4/§9: transient faults); covered by hand-built disk tests |
| `verify_invalid_final_cmd` | 0/36 | 0 | 0 | Same as above |
| `verify_match_replay` | 34/36 | 14,616 | 2,853 | Verification reads matching the key (replay) |
| `verify_other_replay` | 19/36 | 93 | 12 | Non-matching tag-collision reads (replay) |
| `verify_failed_retry_replay` | 0/36 | 0 | 0 | Replay reads whole D0 segments first, marking all blocks in `read_blocks`; subsequent `VerifyRead`s are never fresh |
| `verify_invalid_retry_replay` | 0/36 | 0 | 0 | Same as above |
| `verify_failed_final_replay` | 0/36 | 0 | 0 | Transient faults; covered by unit tests |
| `verify_invalid_final_replay` | 0/36 | 0 | 0 | Same as above |
| `begin_verify_damaged` | 0/36 | 0 | 0 | Requires unreadable D0 image or double-failed read (hand-built disk tests) |
| `end_verify_damaged_with_match` | 0/36 | 0 | 0 | Same as above |
| `end_verify_damaged_no_match` | 0/36 | 0 | 0 | Same as above |
| `check_quick` calls | 36/36 | 3,265 | 91 | ~90.7 calls/seed (`200_000 / 2048` minus Booting/full steps) |
| `check_invariants` calls | 36/36 | 391 | 13 | ~10.9 calls/seed (~6 periodic + pre-crash + post-reopen + end-of-run) |
| `crashes` | 36/36 | 73 | 3 | 1–3 crashes/seed |

### Point 4: Reverting fixes over 300 seeds of `cold-read`

Single-run per seed (`run_seed`, 6 threads, release):

- Revert T-4.3 `Urgent::Cursor` fix (`crates/emberkv-core/src/ram.rs:287-297`): `ran 300 seeds; fails=0` (164.5 s). Not caught because `urgent_cursor` is `0/36`. **Not acceptable** against `review-T-4.3.md`'s follow-up requirement (finding 2 above).
- Revert D-27 rule in `end_verify` (`crates/emberkv-core/src/ops.rs:1098-1102`, unlinking `damaged` even when `found.is_some()`): `ran 300 seeds; fails=0` (167.1 s). Not caught because read faults are transient, so `damaged` is always empty in simulation. **Acceptable** by design (`docs/sim.md` §4 and §9); covered by `stage4_damaged.rs` / `stage4_verify.rs`.

## Planted bugs

### Task patches `T-4.4-a` to `T-4.4-e`

Applied in isolated copy `target/rv-work` with `GIT_CEILING_DIRECTORIES=/home/a/code/wt/rv-T-4.4/target git apply` (release build, `--seeds 0..1000 --scenario cold-read --jobs 6`):

| Patch | Applies | Result | Expect |
|---|---|---|---|
| `T-4.4-a.patch` | OK | Caught: `FAIL seed=0 step=17929 inv=INV-2` (wrong key value returned) | `INV-2` |
| `T-4.4-b.patch` | OK | Caught: `FAIL seed=0 step=62794 inv=INV-2` (wrong key value returned without CRC check) | `INV-2, INV-3, INV-5` |
| `T-4.4-c.patch` | OK | Caught: `FAIL seed=0 step=153600 inv=INV-7` (slot points to freed segment) | `INV-7, INV-3, INV-6` |
| `T-4.4-d.patch` | OK | Caught: `FAIL seed=0 step=178321 inv=INV-3` (stale value returned) | `INV-24, INV-7, INV-8, INV-3, INV-6` |
| `T-4.4-e.patch` | **FAIL** (`ops.rs:1145`) | When hunk is manually refreshed against `HEAD`: caught `FAIL seed=0 step=5686 inv=INV-19` (`D0 segment 0 cannot be read: Os(5)`) | `INV-23, INV-3, INV-1, INV-6, INV-19` |

Older patches `T-2.6-a..d` and `T-3.5-a..f` all pass `git apply --check`.

### Own planted bugs in the simulator (`target/rv-work`)

Run against `cargo test --release -p emberkv-sim --lib --test stage4_runner -- --test-threads=6`:

| # | Bug planted | Result | Caught by |
|---|---|---|---|
| 1 | `runner.rs` `read_fate`: mark blocks in `read_blocks` only when `fault == ReadFault::None` | CAUGHT | `a_block_that_has_been_read_never_fails_again`, `a_flip_changes_one_bit_of_the_buffer`, `reads_through_the_disk_view_do_not_count`, `write_and_trim_make_a_block_fresh_again`, `a_crash_clears_the_blocks_read`, `a_seed_of_cold_read_runs_twice_with_the_same_digest`, `every_element_of_cold_read_happens` |
| 2 | `runner.rs` `Ev::WriteDone`: omit `forget_blocks` | CAUGHT | `write_and_trim_make_a_block_fresh_again` |
| 3 | `runner.rs` `Action::Trim`: skip `forget_blocks` on `trim_noop` | CAUGHT | `write_and_trim_make_a_block_fresh_again` |
| 4 | `runner.rs` `Runner::new`: drop `.full_every(sc.check_full_every)` | **SURVIVED** | None (266 lib + 14 `stage4_runner` passed) |
| 5 | `model.rs` `error_allowed`: return `self.cfg.read_faults` for `Response::ErrCorrupt` | CAUGHT | `model::tests::err_corrupt_is_always_inv23` |
| 6 | `runner.rs` `crash()`: omit `self.read_blocks.clear()` | CAUGHT | `a_crash_clears_the_blocks_read` |
| 7 | `runner.rs` `read_fate`: skip faults while `Phase::Booting` | CAUGHT | `every_element_of_cold_read_happens` |

## What was checked

1. **Read faults (`runner.rs`, `model.rs`):** Faults are chosen at submission (`Action::Read` -> `read_fate` / `read_done_at`), data is read from `SimDisk` at completion and then flipped (`Ev::ReadDone`), never injected if any block in the range is in `read_blocks`, and all blocks of the range are added whether faulted or not. `read_blocks` is cleared on completed `Write`, `Trim` (both real and `trim_noop`), and `crash()`. Faults apply during `Booting` (including synchronous `Shard::open` reads) and during `Observing`. `ModelConfig::read_faults` is only formatted into the `INV-23` error string (`model.rs:511`) and never relaxes any check.
2. **Determinism and golden digests:** `read_rng` is forked after `fault_rng` and drawn only when its chance is non-zero; `skew` in `workload.rs` draws only when `head_pct > 0`; all older scenarios keep `read_flip`/`read_err`/`read_slow` at `NEVER` and `head_pct = 0`. Built an isolated snapshot of pre-T-4.4 commit `ed6a564` and verified all 6 golden digests (`durable-basic` seeds 0/1/42, `cache-ram` seeds 0/1/42) plus `durable_puts_ok` and `durable_puts_ok_after_reopen` match exactly.
3. **Coverage:** 36 seeds of `cold-read` (table above).
4. **Reverted fixes:** 300 seeds each (above).
5. **Mutant patches:** `git apply --check` on all `T-*.patch`; ran `T-4.4-a..d` and manually refreshed `T-4.4-e` (above).
6. **Faster checks:** `emberkv-hash` slicing-by-16 tables and `update` verified by code reading and `cargo test -p emberkv-hash --release` (14/14). `check_full_every` is wired at `runner.rs:611` and checked in `checker.rs:185`; `check_now` still runs before crashes (`runner.rs:959`), after reopens at `Ready` (`runner.rs:854`), and at end of run (`runner.rs:777`). At `32,768`, `cold-read` runs ~10.9 full checks/seed (~6 periodic + pre-crash/post-reopen/end-of-run), which is reasonable for a 100k-seed gate (~1.1M full checks), though transient value-only/CRC bugs overwritten within 32k steps have a wider window than at `4,096`.
7. **`short_durable_sc` in `crates/emberkv-sim/src/cli.rs:1882`:** Setting `keys_min = 100`, `keys_per_class = 200`, `hot = None`, `check_every = 64` keeps the 100-seed CLI guard tests fast under `cold-read` (whose default key count would otherwise force up to 16,384 observation GETs per crash). It is not weaker for what those tests verify (non-zero durable PUT `OK` counts overall and after reopen, and failure when `ERR_FULL` suppresses them).
8. **Test suites executed:** `cargo test --release -p emberkv-hash` (14/14); `cargo test --release -p emberkv-sim --lib` (266/266, 1 ignored); `stage2_check` (12/12); `stage3_runner` (9/9, 1 ignored); `stage4_runner` (14/14, 1 ignored).

## Not checked

- Running `scripts/mutants.sh T-4.4` directly against `/tmp` (the script refuses a `TMPDIR` inside a git repo, and this review stayed strictly inside `/home/a/code/wt/rv-T-4.4`).
- The full `emberkv-sim --seeds 0..5000 --scenario cold-read` gate.
- `scripts/check.sh` and `emberkv-core` / `emberkv-uring` / `emberkv-server` test suites outside the T-4.4 diff.
- `SimBug4_drop_full_every` against `stage2_check` / `stage3_runner` (both use `CHECK_FULL_EVERY = 4096`, the default, so they cannot distinguish it).

## After the fixes

Checked by the coordinator. Verdict: PASS.

- Finding 1: the patch was already refreshed in `6cbf5f7`; `scripts/mutants.sh T-4.4` prints `MUTANTS OK 5/5`.
- Findings 2 and 3: a follow-up before stage 4 closes. The simulator calls `tick` after every event, the real
  driver after every batch, so eviction always keeps up in simulation. A new scenario with batches closes this gap.
- Finding 5: comments corrected. Findings 4, 6 and 7: accepted, no change.

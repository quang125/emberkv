# Review T-6.5, part B (re-review 2)

- Commit: `07c2668e49eb2c41fddf0eef142e5522e27d33ea` (`38be6e0..HEAD`)
- Verdict: PASS

## Findings

| # | Level | File:line | Problem | Reproduction |
|---|---|---|---|---|
| 1 | SHOULD FIX | `crates/emberkv-sim/src/runner.rs:1384-1388` | `Runner::crash` invokes `disk_permits_warm_start` and `on_warm_crash()` in all modes, including `Mode::Observing` and `Mode::Running` (after `Phase::Ready`), whereas D-36 (`docs/decisions.md:334-342`, `docs/architecture.md:796`) only applies to crashes during shutdown (`Stopping`) or startup before the dirty superblock is stable (`Opening`). This defeats the simulator's model-side check of `INV-20` (`warm_crash_window` + `INV-4`, `docs/invariants.md` line 37) and would also accept an illegal un-synced `clean = 1` superblock write in `Phase::Ready` that crashes in `SbWriteInFlight`/`SbSyncInFlight` (before `check_ready_superblock` sees it as stable). On `Shard`, `check_ready_superblock` (`check.rs:149`) still catches `T-6.5-c` at `Ready` as `INV-20`. Gate `on_warm_crash()` on `matches!(self.mode, Mode::Stopping \| Mode::Opening { .. })`. | Temporarily skip `write_superblock` on warm start in `recover.rs:1120` (keeping `sb_seq = r.sb.sb_seq`) and bypass `check_ready_superblock` in `check.rs:149` to isolate the simulator oracle. Run `./target/release/emberkv-sim --seed 14 --scenario ckpt`: unmodified HEAD passes under the old rule (`on_crash()` unconditionally); the planted bug fails under the old rule (`FAIL seed=14 step=85712 inv=INV-4 GET Cache key-3077 returned a value of 6125 bytes right after crash recovery`), but passes (`PASS 1`) under the new oracle because the `warm_crash_window` crash fires in `Mode::Observing` before any write. |
| 2 | SHOULD FIX | `crates/emberkv-sim/src/runner.rs:2720-2743`, `2682` | `disk_permits_warm_start` can return `false` (cold) while core recovery (`recover.rs`) opens warm, which would cause a false `INV-4`: (a) in `d0_has_replay_record` (`runner.rs:2734-2742`), when `tail.off == SEG_HDR` (64), `!tail.off.is_multiple_of(BLOCK)` is true, so the oracle probes offset `BLOCK` (4096) and `header.next_seg` offset 64; in `recover.rs:730,762-779`, `inside` (`off > 64`) is false and a non-accepted offset 64 immediately calls `leave_chain` and stays warm; (b) in `warm_checkpoint_tail` (`runner.rs:2682`), `next.is_none()` rejects an End segment whose header has `next_seg = Some(...)`, whereas `ckpt_load.rs:367` ignores `next_seg` once `Phase::Done`. Guard the `BLOCK`/`next_seg` probes on `tail.off > SEG_HDR`. | Temporary unit test in `runner.rs` built a clean-shutdown disk (`replay_off == 64`) with a cache key `warm_k` on SSD, then poked: (1) valid D0 header on `tail.seg` with `lsn = ckpt_lsn + 1` at offset `4096`; (2) valid D0 header on `tail.seg` linking `next_seg` (`chain_seq + 1`) with `lsn = ckpt_lsn + 1` at offset 64; (3) `next_seg = Some(...)` on the last CKPT segment. In all three cases `disk_permits_warm_start` returned `false` while `Shard::open` opened warm and returned `Value(warm_k)`. |
| 3 | NOTE | `crates/emberkv-core/src/ckpt.rs:321,446`, `crates/emberkv-sim/src/runner.rs:1384` | During `Mode::Stopping` (`Phase::Draining`), `check_ready_superblock` does not run. A bug upgrading an in-flight periodic checkpoint in `Drain::Ops` (while `cache_is_quiet()` is false and open C buffers are unflushed) to `has_cache = true, clean = true` passed 60 `ckpt` seeds (`0..60`, triggering 18 times in `0..45` and 74 times in `46..150`) under the new oracle because `Drain::Ops` either had D0 records past `replay_point` or no crashing C-segment loss. This is an inherent limitation of disk-only warm-crash inference in `Stopping`, not a flaw in D-36 for a correct core. | Temporarily set `run.state.has_cache = true` in `ckpt.rs:321` and `clean = run.clean \|\| self.phase == Phase::Draining` in `ckpt.rs:446` when `self.phase == Phase::Draining`; `./target/release/emberkv-sim --seeds 0..60 --scenario ckpt --jobs 3` reported `PASS 60`. |
| 4 | NOTE | `docs/STATE.md:54` | Commit `a3a9924` added `D-36` to `docs/decisions.md`, but the `D` ID counter in `docs/STATE.md:54` remains `36` instead of `37`. | Read `docs/STATE.md:54` and `docs/decisions.md:334`. |
| 5 | NOTE | `crates/emberkv-sim/tests/stage6_runner.rs:928-953` | `CkptProbe::note_start` increments `ready_for` on both `handle` and `tick` (~2 per step), so `WARM_EVENTS = 30` spans ~15 steps (tighter than `warm_crash_window = 30`). `Drop` also checks `!self.stopped && ready_for <= 30`, which is safe in `ckpt` because observation GETs run for thousands of events after `Ready`. | Inspect `CkptProbe` in `stage6_runner.rs:920-995`. |

## What was checked

1. **Soundness of D-36 (`docs/decisions.md`, `docs/architecture.md` sections 13.3-13.4, `drain.rs`, `ckpt.rs`, `recover.rs`, `sched.rs`, `cstream.rs`):**
   - **Crash in `Stopping`:** `Drain::Ops` drains all pending ops and any in-flight periodic checkpoint while `Phase::Draining` rejects new requests with `ERR_SHUTTING_DOWN`. Only after `ops.is_empty() && ckpt.run.is_none()` does `Drain::Ops` call `abandon_reclaim()`, flush all open C buffers, and enter `Drain::Cache` (`cache_is_quiet() == true`, disabling `pump_commit`, `evict_tick`, `cache_reclaim_tick`). `Drain::Cache` waits for `cstreams.writing.is_empty()` before `start_ckpt(true)`. `CkptSync` is issued only after the last CKPT `WriteDone` (and all C `WriteDone`s and D0 `CommitSync`s), and `SbWrite(clean = 1)` is issued only after `CkptSync`'s `SyncDone`. No `Trim` is emitted before `SbSync`'s `SyncDone`. Thus if a crash leaves `SbWrite(clean = 1)` applied in full, every referenced CKPT, C, and D0 segment is already durable, D-13 already removed overwritten/deleted cold cache slots, RAM-only cache slots were written as 0, and `wall_floor` + per-GET expiry checks prevent returning expired records. If `SbWrite(clean = 1)` is torn or lost, D-32 fails (one valid copy or dirty newest copy) and recovery is cold.
   - **Crash in `Booting` before dirty superblock is stable:** `Booting` refuses requests with `ERR_NOT_READY` and emits no `Write` or `Trim` before `end_replay` submits `SbWrite(clean = 0, epoch + 1)`. A crash before `SbWrite` or with `SbWrite` lost leaves the identical clean-shutdown disk; a torn `SbWrite` leaves only one valid copy (cold per D-32); an applied `SbWrite` makes the dirty copy newest (cold).
   - **Second crash after `SbSync(clean = 0)`:** Once `SbSync(clean = 0)` completes, the dirty copy `S+2` is durable at its alternating slot and strictly newer than `S+1` (`clean = 1`). Under `INV-19`, `S+2` cannot be overwritten until `S+3` overwrites `S+1` and is synced, so `S+1` can never win again.
   - Conclusion: D-36 is sound for a correct core.
2. **Oracle equivalence and bug hiding (`runner.rs`, `model.rs`, `checker.rs`, `recover.rs`, `ckpt_load.rs`, `check.rs`):**
   - Line-by-line comparison of `disk_permits_warm_start`, `warm_checkpoint_tail`, and `d0_has_replay_record` against `recover.rs` and `ckpt_load.rs` (Finding 2, verified by temporary unit test; restored).
   - Checked `Model::on_warm_crash` (`Scope::Candidates`, `cache_not_found_settles = true`, `crashes` not incremented) and `Runner::crash` mode handling (Findings 1 and 3, verified by temporary planted bugs; restored).
   - Checked `check_ready_superblock` (`check.rs:159-163`) tie-break fix (copy A wins on equal `sb_seq`, matching `pick_superblock`) and its new unit test.
3. **Repaired fixtures, changed counters, and older default-scenario tests:**
   - `ckpt.rs:1488-1505` (`the_replay_point_of_a_new_store_is_the_start_of_its_log`): now triggers `clean = true` via `Event::Shutdown` instead of calling `start_ckpt(true)` while `Ready`; all assertions and `D0Rig::check()` (INV-20) intact.
   - `recover.rs:1422-1545` (`recovery_with_no_accepted_records_sets_mark_to_ckpt_lsn`) and `1554-1600` (`recovery_with_accepted_records_advances_mark_to_last_lsn`): strengthened. `reopen_on` now commits `Write`s on `Sync` (previously discarded), `rig.unchecked = true` was removed, and `lifo = true` out-of-order replay was preserved.
   - Counters: `clean_reopens` (`runner.rs:1721`) now increments only on reaching `Ready` (verified by `fatal_on_a_clean_reopen_is_inv_19`); `CkptProbe` (`stage6_runner.rs`) checks real-shard `warm_starts > 0 && warm_crashes > 0`; `slow_lat_min_ns = 7_000_000` (`scenario.rs:991`) now exceeds `io_lat_max_ns = 6_000_000`.
   - Older tests (`stage2_check.rs`, `stage3_runner.rs`, `stage4_runner.rs`, `stage5_runner.rs`): only updated `DEFAULT_SCENARIO` assertions to `"ckpt"`. None weakened.
4. **Commands run (all passed on unmodified HEAD, `CARGO_BUILD_JOBS=3`):**
   - `cargo test --release -p emberkv-sim --test stage6_runner` - 26 passed, 0 failed, 1 ignored (`the_digests_of_the_older_scenarios_are_unchanged` passed).
   - `./target/release/emberkv-sim --seeds 20000..20300 --scenario ckpt --jobs 3` - `durable puts ok: 342223, after a reopen: 189914`, `PASS 300`.
   - `cargo test --release -p emberkv-core --lib` - 592 passed, 0 failed.
   - `cargo test --release -p emberkv-sim --lib` - 294 passed, 0 failed, 1 ignored.
   - `cargo test --release -p emberkv-sim --test stage2_check --test stage3_runner --test stage4_runner --test stage5_runner default_scenario` - 4 passed, 0 failed.

## What was not checked

- `scripts/mutants.sh` (writes outside the clone to `${TMPDIR:-/tmp}/emberkv-mutants`, disallowed by review sandbox scope).
- `scripts/check.sh` / `scripts/lint-core.sh` / full `stage2..5` integration suites beyond the `default_scenario` tests and `stage6_runner`.
- `emberkv-sim` beyond the 300 seeds `20000..20300` (e.g., the 5,000-seed T-6.5 gate or 100,000-seed stage gate).
- `emberkv-server` and `emberkv-uring` crates (untouched in `38be6e0..HEAD`).

## Resolution

Reviewer: gemini-4-neon-high. Author of the fixes: the coordinator.

1. Fixed: a warm start after a crash is allowed only while the store opens or stops. With the bug of the reproduction planted, seeds 14, 25, 26, 35 and 36 (of 0 to 40) now fail with INV-4; before, seed 14 passed.
2. Fixed: the replay check stops where recovery stops, and the end entry of a checkpoint ends the chain whatever `next_seg` says. No test of its own.
3. Accepted: a limit of judging by the disk.
4. The counter in `docs/STATE.md` changes with the merge.
5. No change.

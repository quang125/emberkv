# Review T-5.5

Commit: `b4e5302` (`b4e5302973f760b216bfa8ce421efd36d2e4ac80`)

- Reviewer: Gemini (the code was written by Sonnet)
- Verdict: BLOCK. Fixed by the coordinator, see Follow-up. The fix was then reviewed again, see Second review.

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `crates/emberkv-sim/tests/stage5_runner.rs:450-452` | `every_element_of_cache_ssd_happens` asserts only `t.c("err_corrupt") <= u64::from(stats.crashes)` summed across all phases, while its doc comment claims no seed has `ERR_CORRUPT` other than a torn superblock at reopening. Up to `stats.crashes` (1–3) real cache-segment corruptions per seed (e.g., from `cstream.rs:637` or `ops.rs:746`) can hide behind this allowance. | Inspect `stage5_runner.rs:67-76,450-452`; `Probe::observe` does not separate `Booting` superblock errors from `Ready` errors. Patch in `target/proposed.patch`. |
| 2 | SHOULD FIX | `docs/stages/stage-5.md:398` | The parameter table says a crash with a cache write in flight occurred in 6 of 100 seeds at 6 ms, contradicting `tests/stage5_runner.rs:416` and the actual measurement (3 of 100). | `MEASURE_SEEDS=100 MEASURE_THREADS=6 cargo test --release -p emberkv-sim --test stage5_runner -- --ignored --nocapture measure_cache_ssd_rates` prints `crash, cache write in flight 3 / 100 (total 3)`. |
| 3 | SHOULD FIX | `crates/emberkv-sim/tests/stage4_runner.rs:328-352` | `a_block_that_has_been_read_never_fails_again` uses `read_err: Chance::ALWAYS`, so after D-30 `read(3, A, 2)` faults instead of succeeding. It lost coverage that an **unfaulted** multi-block read still marks its unread block `B`, and does not test the reversed overlap order (`B` read first, then `[A, B]`). | Compare `git show b4e5302 -- crates/emberkv-sim/tests/stage4_runner.rs`. |
| 4 | NOTE | `crates/emberkv-sim/mutants/T-5.5-h.patch` | Removes both `stop != WalkStop::End \|\| *visited != rec_total` in `reclaim_step` (`cstream.rs:486`) and `if self.live_records(current.seg) == 0` in `cache_reclaim_tick` (`cstream.rs:334`). The second removal is needed for an incomplete walk with live records to actually finish instead of falling into `reclaim_failed`, but it also disables the independent `rec_live == 0` check after `Draining`/`Sweeping`. | Read `crates/emberkv-sim/mutants/T-5.5-h.patch` and `crates/emberkv-core/src/cstream.rs:334-340,486-490`. |
| 5 | NOTE | `crates/emberkv-sim/src/runner.rs:1076` | Pre-existing from T-5.2: `due_crash` computes `let busy = self.writes_in_flight + self.syncs_in_flight > 0;`, excluding `self.cache_writes_in_flight`. The `inflight_pct = 50, inflight_wait = 64` window therefore never waits for a cache write in flight. | Read `crates/emberkv-sim/src/runner.rs:1075-1084`. |
| 6 | NOTE | `crates/emberkv-core/src/check.rs:697` | `check_cache_rec_live` uses `live.get(seg.0 as usize).copied().unwrap_or(0)`. Safe today because `seg` comes from `ssd_ids_in_use()`, whose ids are `< ssd_segs() == live.len()`, but an out-of-range id would silently be treated as 0 slots rather than failing. | Read `crates/emberkv-core/src/check.rs:667-705`. |
| 7 | NOTE | `crates/emberkv-sim/tests/stage5_runner.rs:88` | `Probe::observe` updates `t.ssd_segs` and `t.d0_segs_last` only when `self.calls % 8 == 0`, not unconditionally at the end of a seed. | Read `crates/emberkv-sim/tests/stage5_runner.rs:88-103`. |

Note: `b4e5302` also deletes the stray untracked-style backup `crates/emberkv-sim/src/scenario.rs.orig`. No issues found.

## Answers

### 1. `read_fate` (D-30) and `a_block_that_has_been_read_never_fails_again`

In `crates/emberkv-sim/src/runner.rs:1180-1187`, `read_fate` marks all blocks of `offset..offset + len` at submission (`Action::Read` at line 1649) before checking `if fresh`:

- **Repeated `Read` of the same range (no `Write`/`Trim`/crash between):** all blocks are already in `self.read_blocks`, so `fresh == false`; it can never fail.
- **Second `Read` issued before the first completes:** if it has the same range or is a subset of the first read's blocks, `fresh == false` and it cannot fail. If it overlaps and includes an unread block, `fresh == true` and it can fault (marking its blocks at submission, so its own retry is clean).
- **`Read` overlapping a faulted one:** a subset/equal range has `fresh == false` (clean). A wider/shifted overlapping range with at least one unread block has `fresh == true` and can fault — this is intentional under D-30 ("A block may be hit twice in a row by reads of different ranges; each of them is then repeated on its own"). All four retry sites in `emberkv-core` repeat the exact same `(offset, len)`: `issue_get_read` (`ops.rs:673`, locked by INV-24), `issue_verify_read` (`ops.rs:1240`), `boot_read` (`recover.rs:251`), and `read_for_reclaim` (`cstream.rs:437`).
- **`Write` or `Trim` between the two reads:** `Ev::WriteDone` (`runner.rs:1539`) and `Action::Trim` (`runner.rs:1730`, including `trim_noop`) both call `forget_blocks(&mut self.read_blocks, offset, len)`. `runner.rs` forbids `Write`/`Trim` overlapping an *in-flight* `Read` (`read_under`), not between a faulted `ReadDone` and its retry `Read`. So in `Runner` itself, an intervening completed `Write` or `Trim` makes the retry `fresh == true` and able to fault again (matching `docs/sim.md` section 4). In `emberkv-core` stage 5 this does not happen: C segments are written once before becoming readable and trimmed only after reclaim completes; D0 segments advance `fill` to a block boundary on flush (`commit.rs:172`, INV-10) and are never trimmed in stage 5.
- **Changed test:** see Finding #3. It lost coverage that an unfaulted multi-block read marks its unread block `B`, and does not test reading `B` first then `[A, B]`.

### 2. `check_cache_rec_live`

Checked `crates/emberkv-core/src/check.rs:660-706`, `check_slot` (`783-805`), and `segtab.rs:394-401`:

- **Open, writing, closed, reclaimed:** all four are `Some(meta)` in `segs.ssd` with `Stream::C(_)` (`SegState::Open` for open, `SegState::Sealed` for writing/closed/reclaimed). All are yielded by `ssd_ids_in_use()`, so `check_cache_rec_live` compares `meta.rec_live` against the exact slot count pointing into `seg`.
- **`Free`:** `segs.ssd[seg.0]` is `None`, so it is not in `ssd_ids_in_use()`. Any slot still pointing into a `Free` (or unknown, or `Reserved`) segment is caught first by `check_slot` (`check.rs:790-795`) with `INV-7: ...: its segment is free or unknown` / `its segment is Free`.
- **`PendingFree`:** exists in `SegState` (`segtab.rs:78`) though unused for C segments in stage 5; if a C segment were `PendingFree`, it would still be `Some(meta)` in `ssd_ids_in_use()` and checked normally.
- **Out-of-range index:** in `check_slots` (`check.rs:670`), `live.get_mut(slot.addr().seg().0 as usize)` intentionally skips RAM-only ids (`>= RAM_SEG_BASE`), while any out-of-range SSD id is already rejected by `check_slot` (`meta` is `None`). In `check_cache_rec_live` (`check.rs:697`), `.get(seg.0 as usize).copied().unwrap_or(0)` is safe today because `seg` comes from `ssd_ids_in_use()`, where `seg.0 < ssd_segs() == live.len()` (see Finding #6).

### 3. `tests/stage5_runner.rs` and `err_corrupt`

Every item in the "Measuring test" list in `docs/stages/stage-5.md:402` is asserted with its required threshold (or stricter: RAM turned over >= 3x and `crashes >= 1` are asserted for all 100 seeds, not just > half):
- 100 seeds (`SEEDS = 100`).
- > half: `ram_to_ssd`, `ram_drop_short_ttl`, `ram_drop_cold`, `hit_ssd_cache`, `read_retries`, `cseg_freed_expired`, `cseg_freed_evicted`, `cseg_reinsert_bytes`, RAM turnover >= 3x (all 100), crash >= 1 (all 100).
- >= 1: `ram_drop_no_space > 0`, `crash_cache_write_in_flight > 0`.
- All 64-segment seeds: `d0_segs_last * 2 <= t.ssd_segs`. (The < 2 s/seed goal is not asserted; measured mean was 1.59 s/seed, max 1.94 s/seed on 6 threads; `stage5_runner` passed in 28.62 s.)

**`err_corrupt` seeds in `0..100`:** `[36, 38, 64, 92]` (total 5: 1 each in seeds 36, 38, 64; 2 in seed 92).
Tracing every `err_corrupt` increment on those 4 seeds via `Probe::observe`:
- Seed 36: `ERR_CORRUPT +1 phase=Booting calls=4 reads_get=0 reads_verify=0 reads_bg=0 recover_verify=0 retries=1`
- Seed 38: `ERR_CORRUPT +1 phase=Booting calls=4 reads_get=0 reads_verify=0 reads_bg=0 recover_verify=0 retries=1`
- Seed 64: `ERR_CORRUPT +1 phase=Booting calls=2 reads_get=0 reads_verify=0 reads_bg=0 recover_verify=0 retries=1`
- Seed 92: `ERR_CORRUPT +1 phase=Booting calls=4 reads_get=0 reads_verify=0 reads_bg=0 recover_verify=0 retries=1` (twice)

All 5 increments occurred in `Boot::Superblocks` (`recover.rs:292`) — i.e., **proved**: every single one in seeds `0..100` is a superblock torn by a crash.
However, **a real corruption in a cache segment CAN hide behind `t.c("err_corrupt") <= u64::from(stats.crashes)`**, because the test sums `err_corrupt` across all phases without distinguishing superblock recovery from `Ready` reads/reclaims (Finding #1).

### 4. `crash_cache_write_in_flight` (3 vs 6 in 100 seeds)

Measured with `measure_cache_ssd_rates` on seeds `0..100` (6 threads):

| Config | `crash_cache_write_in_flight` | `cseg_freed_expired` | `cseg_freed_evicted` | `cseg_reinsert_bytes` | `ssd_bytes_c` | `crash while opening` | mean s/seed |
|---|---|---|---|---|---|---|---|
| Final (`io_lat_max=6 ms`, `crashes_max=3`) | **3 / 100** | 81 | 89 | 86 | 4.28 GB | 39 | 1.59 |
| `IO_LAT_MAX=10 ms` | 4 / 100 | 82 | 71 | 67 | 3.37 GB | 34 | 1.45 |
| `IO_LAT_MAX=20 ms` | 7 / 100 | 54 | **25** | **21** | 1.21 GB | 38 | 1.20 |
| `CRASHES_MAX=4` | **2 / 100** | 76 | 78 | 72 | 3.85 GB | 58 | 1.56 |

- **Which is true for the final parameters:** **3 of 100** (the comment in `tests/stage5_runner.rs:416`). The `docs/stages/stage-5.md:398` claim of "6 at 6 ms" is stale (Finding #2).
- **Is there a cheap parameter change without losing another element?** No measured one: raising `io_lat_max_ns` slows all I/O and eats steps waiting for reads/durable commits, slashing eviction and reinsertion (`10 ms`: 71/67; `20 ms`: 25/21, failing > half); raising `crashes_max` to 4 actually lowered `crash_cache_write_in_flight` to 2/100. The direct lever is a runner code change (not a scenario parameter): `due_crash` at `runner.rs:1076` ignores `self.cache_writes_in_flight` (Finding #5).

### 5. Mutants `T-5.5-a` to `T-5.5-h`

`scripts/mutants.sh T-5.5` output: **`MUTANTS OK 8/8`** (`a`: INV-7, `b`: INV-8, `c`: INV-7, `d`: INV-16, `e`: INV-15, `f`: INV-8, `g`: IO, `h`: INV-7).

- `a`–`g` each plant exactly the bug in the contract table (`f`'s condition `rec.home.is_none() && !addr.seg().is_ram_only()` in `copy_to_hot` matches only cold cache promotions; callers are `ops.rs:768` and `ram.rs:788`).
- `h` removes both the `stop != WalkStop::End || *visited != rec_total` check and the `self.live_records(current.seg) == 0` guard (Finding #4).
- **Widened `# expect:` traces (with `check_cache_rec_live` intact):**
  - `T-5.5-e.patch` (added `INV-15`): `FAIL seed=0 scenario=cache-ssd step=55808 inv=INV-15 INV-15: the C segments being written holds segment 0x7, which has no image`. Direct consequence of dropping the image when `Write` is submitted while `seg` stays in `cstreams.writing`. Valid per `sim.md` section 10.
  - `T-5.5-g.patch` (added `IO`): `FAIL seed=0 scenario=cache-ssd step=86114 inv=IO IO: trim of 1048576 bytes at 5242880 while the read IoId(678604832867) of 12288 bytes at 6144000 is in flight`. Step 86114 delivers `ReadDone` for reclaim of `5242880..6291456`; reclaim ignores the held lock, frees the segment, and emits `Trim` overlapping the cold GET's in-flight `Read` at `6144000`. Direct consequence of ignoring held locks. Valid per `sim.md` section 10.

### 6. Mutants caught without `check_cache_rec_live` (seeds `0..200`)

With `check_cache_rec_live` temporarily replaced by `Ok(())`, **all 8/8** mutants were still caught within seeds `0..2`:

| Patch | Result (seeds `0..200`) | First failing invariant & message |
|---|---|---|
| `T-5.5-a` | CAUGHT (seed 0, step 66048) | `INV-7`: `its segment is free or unknown` |
| `T-5.5-b` | CAUGHT (seed 0, step 86016) | `INV-8`: `two slots point at records of Cache key "tag-0008341"` |
| `T-5.5-c` | CAUGHT (seed 0, step 86016) | `INV-7`: `its segment is free or unknown` |
| `T-5.5-d` | CAUGHT (seed 0, step 7168) | `INV-16`: `segment 2 of stream C(7) was allocated with a reserve of 6, below 14` |
| `T-5.5-e` | CAUGHT (seed 0, step 55808) | `INV-15`: `the C segments being written holds segment 0x7, which has no image` |
| `T-5.5-f` | CAUGHT (seed 0, step 53248) | `INV-8`: `two slots point at records of Cache key "key-2779"` |
| `T-5.5-g` | CAUGHT (seed 0, step 86114) | `IO`: `trim of 1048576 bytes at 5242880 while the read IoId(678604832867) of 12288 bytes at 6144000 is in flight` |
| `T-5.5-h` | CAUGHT (seed 1, step 89600) | `INV-7`: `its segment is free or unknown` |

## Not checked

- Full 5,000-seed gate (`emberkv-sim --seeds 0..5000 --scenario cache-ssd`) and `scripts/check.sh` / `scripts/sim.sh quick` (out of scope and > 300 seed cap).
- Digests of older scenarios (`cache-ram`, `durable-basic`, `cold-read`, `burst`, `burst-fast`) before/after D-30.
- `runner.rs` behavior if `due_crash` were changed to include `self.cache_writes_in_flight` in `busy` (not measured, as it is a runner change rather than a scenario parameter).
- `target/proposed.patch` was not compiled/run against the repo (working tree kept clean; `git apply --check` run).

## Follow-up

- Finding 1: fixed. The measuring test counts `err_corrupt` of the superblocks apart, and any other `err_corrupt` fails it.
- Finding 2: fixed, together with finding 5: a planned crash of `cache-ssd` can now wait for the write of a cache segment (`inflight_cache_pct`, `inflight_cache_wait`). A crash with such a write in flight comes in 16 seeds of 100 instead of 3. The test asks for 5 or more. The field is 0 in the other scenarios and draws no random number there.
- Finding 3: new test `a_read_without_a_fault_marks_every_block`, in both orders of the blocks.
- Finding 4: no change. The bug needs both hunks: `rec_live == 0` hides it otherwise.
- Finding 6: an id outside the file is an INV-7 failure now.
- Finding 7: no change. The look every eighth call is close enough for a bound of half the SSD.

## Second review

By Claude Sonnet, of the fix `b7eece0`. No defect found in the code. The reviewer still wrote BLOCK, because its own run of `scripts/check.sh` was cut short when the disk of the machine filled up. The coordinator ran `scripts/check.sh` again on `b7eece0` after the disk was repaired: `CHECK OK`. That was the only open point.

- Planted bugs in the cold `GET` path and in the reclaim path are caught by the measuring test, so `err_corrupt` is no longer hidden by the number of crashes.
- Digests of 20 seeds in each of 4 older scenarios are the same as at `ce51e9e`.
- 300 seeds of `cache-ssd` lose no planned crash to the new wait.
- NOTE, not changed: in theory several waits of 8,000 steps can add up past step 81,000 (`runner.rs`, the planned-crash code). Not seen in the seeds above.
- NOTE, not changed: the new INV-7 failure in `check.rs` for an id outside the file cannot be reached today, so it has no test.

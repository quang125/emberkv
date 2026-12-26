# Review T-4.4 follow-up (scenario burst)

- Commit: `7e79891` (`T-4.4: scenario burst, several events per tick like the real driver [INV-13, INV-24]`), compared with `629e75d`.
- Verdict: PASS

No defect of the core was found. `burst` passes on the committed code (seeds 0..100, each run twice) and on two stronger variants of it (seeds 1000..1300 each, each run twice). The batch loop, the `ERR_FULL` check, the planted bug and the `check_full_every` test do what the task asked. Findings 1 to 3 are places where `burst` tests less than its comment says; they should be fixed before `burst` is used as a gate.

## Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | `crates/emberkv-sim/src/scenario.rs`, `burst()` (`close_conn` inherited from `cache_ram`, 1/50) | Almost no durable write in `burst` is ever acknowledged. A connection lives about 400 commands, which is about 100 us at `gap_max_ns = 500`, while a commit takes a `Write` and a `Sync` of 100 to 400 us each. Seeds 0..24: 227,025 durable PUTs sent, 2,135 answered `OK` (0.9%; `cold-read`: 93%), and 338,470 of 1,185,917 requests lose their reply. By `docs/sim.md` 6.7 such a write has an unknown result, so the model accepts both outcomes and INV-1, INV-3 and INV-6 are judged on far fewer keys. | `emberkv-sim --seeds 0..20 --scenario burst` prints `durable puts ok: 1754`, against 314660 for `cold-read` and 84854 for `durable-basic`. Planted bug M14 below: caught in 22 of 40 seeds as committed, in 37 of 40 with the fix. **Fix:** in `burst()` add `close_conn: Chance { num: 1, den: 2_000 },`. Measured with it, seeds 0..24: 170,984 of 233,715 acknowledged (73%); emergency eviction of the cursor 24/24, parked 24/24, queued 24/24; hot copies sent home 16/24. Seeds 1000..1300 pass. Also assert a minimum acknowledged share in `burst_parameters` or `stage4_runner.rs`, so that it cannot fall again. |
| 2 | SHOULD FIX | `scenario.rs`, `burst()` and its comment | Emergency eviction of a **queued D0 segment** never happens. All 255 queued victims in seeds 0..24 are RAM-only segments (246 `RAM_NEW`, 9 `RAM_HOT`); D0 segments ahead of the victim were skipped 1,581 times because a record in them was locked. The skipping is correct: 500 to 800 durable writes are uncommitted at that moment, and the skipped D0 segments sampled (seeds 0..3, with fix 1) hold 7 to 84 locked live records each. A D0 segment is the cursor victim once in 208. The comment and the proposed `docs/sim.md` row read as if all segment kinds were covered. | Planted bug M1 below passes 60 seeds, as committed and with fix 1. **Fix:** a second parameter set (a scenario `burst-fast`, or half of the seeds chosen the way `small_ssd_pct` is) equal to `burst` with fix 1 and `io_lat_min_ns: 10_000, io_lat_max_ns: 90_000, keys_per_class: 8192 - COLLIDE_KEYS_PER_CLASS`, hot `keys_min: 6000`. Measured, seeds 0..24: queued D0 5/24 seeds, cursor on D0 13/24, recheck after `walk_cursor` 12/24 (now 2/24), cursor 24/24, parked 23/24, queued 23/24, 92% acknowledged. Seeds 1000..1300 pass, 1.4 s of CPU per run. Do not replace `burst` with it: hot copies sent home and queued hot segments drop to 0/24. M1 still passed 60 seeds of this set, so 5/24 is a start, not enough on its own; the core unit tests are what hold M1 today. At the least, correct the comment. |
| 3 | SHOULD FIX | `crates/emberkv-core/src/ram.rs:262-268` (`urgent_victim`) | Nothing notices an `urgent_victim` that finds no victim although one exists. The new check needs `Some(victim)`, and the model accepts `ERR_FULL` for any PUT. The code is older than this commit, but this is the path `burst` was made for. | M4 (never returns `Parked`) passes 60 seeds of `burst` and all 388 core unit tests. M5 (never returns `Queued`) also passes 60 seeds; there 12 or more core tests fail. **Fix:** a core unit test with a parked segment whose lock has been released, no `tick` in between and no free RAM segment, asserting `urgent_victim() == Some(Urgent::Parked(0))` while a queued segment is also free (the order in the function's comment). For the simulator, count RAM refusals: they are 0/24 seeds as committed and 1/24 with fix 1, so a bound on the number per run would catch M5. |
| 4 | NOTE | `crates/emberkv-core/src/ops.rs:888`, `ops.rs:1003`; `scripts/mutants.sh:143` | The label `INV-?` is also what `checker.rs` gives to any structural error without a known ID, so `# expect: INV-?` accepts any unlabelled failure. INV-23 ("returns an error code only in the circumstances where it is allowed") describes this violation, since `architecture.md` 8.1 allows `ERR_FULL` only "if no segment can be released". | By reading. Proposed: start both texts with `INV-23:`, set `# expect: INV-23`, restore the old expression in `mutants.sh`, and extend the `ERR_FULL` row of `sim.md` 6.7. |
| 5 | NOTE | `ops.rs:883`, `ops.rs:999` | The flag is set only when a victim was found. Both appends are preceded by checks that make them succeed without a victim too, so a refusal there is a bug in every case. | By reading `has_room`, `d0_needs_segment` and `D0Log::append`. Proposed: set the flag whenever `append_new` or `append_d0` returns `None` at these two places. |
| 6 | NOTE | `ops.rs:887`, `ops.rs:1003` | The violation is reported at the next check, up to 4,096 steps later. T-4.4-f on seed 2 is reported at step 24576, a check step, and the 50 traced events need not contain the refused write. | `--seed 2 --scenario burst` with T-4.4-f applied. Proposed: put `now.mono_ns` and the victim in the text. |
| 7 | NOTE | `runner.rs`, `step_batch` and its comment; proposed text for `docs/sim.md` section 2 | "Matching `emberkv-uring`" is not exact. The driver (`driver.rs:612-637`) passes one `now` to the whole batch and carries out the actions after `tick`. The simulator carries them out after each `handle`, and time moves on inside the batch, so an I/O submitted in a batch can complete in the same batch with no `tick` between, and `wall_s` can jump inside a batch. The driver cannot do either. A batch also takes events that are not ready yet. This adds states; I found none that it hides, and no false alarm. | By reading. Proposed sentence for `sim.md` section 2: "Unlike the driver, the simulator carries out the actions after each `handle` and lets virtual time advance inside a batch, so an I/O may complete in the batch that submitted it." |
| 8 | NOTE | `docs/stages/stage-4.md:451-453` | No `- sim-full:` line names `burst`, so `scripts/sim.sh full` does not run it. | Read the lines. Add `- sim-full: 20000 burst` once findings 1 and 2 are settled. |

## Planted bugs

Each was applied alone to a fresh copy of `HEAD` under `target/mut2`; the working tree was never changed. "Unit" means the release tests of the named crate.

| Bug | `burst` | Unit |
|---|---|---|
| T-4.4-f (undo the recheck in `Urgent::Cursor`) | caught, seed 2, `INV-?`, "durable PUT was refused" | not run |
| M1: `Queued` removes the slot of the first live record of a D0 victim | **missed**, 60 seeds (also with fix 1, and with the set of finding 2) | core: 3 fail |
| M2: `Queued` does not restore the saved cursor | caught, seed 0, INV-15 | core: 2 fail |
| M3: `Parked` does nothing | caught, seed 0, `INV-?` | core: none fail |
| M4: `urgent_victim` never returns `Parked` | **missed**, 60 seeds | core: none fail; sim: no failure in the first 12 test binaries (output cut there) |
| M5: `urgent_victim` never returns `Queued` | **missed**, 60 seeds | core: at least 12 fail |
| M6: no `after_step` in a batch | missed, 40 seeds | sim: `batch_checks_and_crashes_mid_batch` fails |
| M7: `after_step` only at the end of a batch | missed, 40 seeds | sim: same test fails |
| M8: crashes and jumps only at the end of a batch | missed, 40 seeds | sim: same test fails |
| M9: `tick` only after a `Wake` | caught, seed 0, INV-22 | sim: 1 fails |
| M10: a crash does not end the batch | caught, seed 0, INV-19 | sim: same test fails |
| M11: no crash just before a `SyncDone` in a batch | missed, 40 seeds | sim: none of the 271 unit tests fail; rest of the output not read |
| M12: the cursor recheck takes the first parked segment, not the last | caught, seed 32, `INV-?` | core: none fail |
| M13: `OK` before the `Sync` when over 100 writes wait | caught, seed 0, INV-1 | not run; `cold-read` (24 seeds) and `durable-basic` (60) miss it |
| M14: every emergency eviction removes one durable slot | 22 of 40 seeds fail; 37 of 40 with fix 1 | not run |

M3, M12 and M13 are caught by `burst` and by nothing else that was run, so the scenario is worth having. M6 to M8 and M11 are bugs of the simulator itself, which a run on a correct core is not expected to show.

## What was checked

1. **Batch handling**, by reading `step_batch`, `after_step_faults`, `handle_event`, `settle` and `crash`:
   - `now_ns` is `max(now_ns, at)`, so the clock cannot go backwards. The closing `tick` gets the time of the last event, as before.
   - A crash in a batch skips `tick` and the rest of the batch, clears the queue and reopens in single steps. 23 of 24 seeds have such a crash.
   - Checks run at their exact step. Opening, observation and the end of the run use single steps.
   - The `break` that would leave a batch without a `tick` cannot be reached with `ran > 0`: an empty queue already ended the batch.
2. **Older scenarios**: `batch_rng` is forked last and drawn only in `step_batch`, which needs `batch_max > 1`. Digests equal to `629e75d`: `cold-read` seeds 0..4, `durable-basic`, `cache-ram` and `toy` seeds 0..10.
3. **The new check**: both places where RAM can run out after a victim was found are covered. The other `ERR_FULL` after a victim (`ops.rs:933`) is about the index, not RAM. The flag is only read in `check.rs`, so it does not affect behaviour. It is a legitimate violation: `ram_free` is 0 when a victim is sought, so the walk cannot open a hot segment, and the release leaves one free segment that only this write can take. No false positive in 1,400 runs of the committed code and its two variants.
4. **T-4.4-f** is caught for the right reason. The new expression in `mutants.sh` gives the same result for every other patch, and still rejects `INV-`, `INV-x`, `INV-??` and `INV-2?`. The comparison with `inv=` is literal.
5. **Coverage claims** are exact for seeds 0..24: cursor 24 seeds (208), recheck 2 (2), parked 23 (97), queued 24 (255), sent home 15 (1,407). Every parked victim is a D0 segment. The recheck in 2 of 24 seeds is enough over 20,000 seeds: about 8% of seeds, and 4% (3 of 74) measured with fix 1, is hundreds of seeds or more.
6. **Run time**: 1.6 to 1.7 s of CPU per run with the machine overloaded (load 20 to 33 on 20 cores). Under the same load `cold-read` took 3.7 s and `durable-basic` 1.0 s, against 1.6 s and 0.6 s in the comment of `cold_read`, so an idle machine should give about 0.7 to 1.0 s. That is an estimate. The 2 s rule is met; keep the 65,000 steps. Fix 1 costs about 1.8 s under load.
7. `cargo fmt --all -- --check` passes and `scripts/lint-core.sh` prints `LINT OK`.

## Not checked

- `scripts/mutants.sh` itself was not run: it takes a whole task, not one patch, and shares a lock and a directory in `/tmp`. T-4.4-f was replicated with the same patch, scenario and build.
- `cargo clippy`, the debug test run, the author's 1,000-seed run, and 20,000 seeds of `burst`.
- Run time on an idle machine.
- The patches T-4.4-a to e and the older ones were not run again; only their headers were parsed.
- Finding 2's parameter set was measured on 24 seeds for coverage and 300 for failures; it was not tuned further.
- The tests proposed in finding 3 were not written.

## After the fixes

Checked by the coordinator. Findings 1 to 6 and 8 fixed, finding 7 by the text in `docs/sim.md`. The second
scenario is `burst-fast`. Digests of the older scenarios are unchanged (80 seeds compared). Planted bug M4 is now
caught by a core test and by `burst`; M14 by `burst`. M1 is still held only by the core tests: `burst-fast`
reaches a queued D0 segment in 3 of 24 seeds.

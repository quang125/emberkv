# BUG-5: a sweep that waits only for key locks asks for a wake without end

- **Found:** 2027-01-01, gate of stage 7 (200000 seeds of `all`), seeds 130645 and 151524, INV-22: GETs without a reply at the end of the run.
- **Cause:** the cleaner had walked its whole segment and every record left was under a key lock. `cleaner_pending` stayed true, so each `tick` asked for a `WakeAt` at the current time. The wakes used up the steps of the run before the reads that hold the locks completed.
- **In a real server:** not a wrong answer and not lost data. The shard spins on its cleaner until the I/O that holds the lock completes.
- **Fix:** `Sweep::locked_out`. A sweep that waits only for locks asks for no wake; the `tick` after the completion that frees the lock looks again.
- **Tests:** `bug5_a_sweep_that_waits_only_for_locks_asks_for_no_wake` in `cleaner.rs`; both seeds in `crates/emberkv-sim/regressions.txt`.
- **Side effect:** the recorded digests of `durable-basic`, seeds 1 and 42, changed.

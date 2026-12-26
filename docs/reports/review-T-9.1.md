# Review T-9.1

Two reviews, then the tests asked for by review 2.

- Review 1: commits `bf52874` (YCSB loads, mixed classes, open loop, embedded mode, result files) and `23bf237` (embedded mode on a store directory). Verdict: BLOCK.
- Review 2: commit `d7ef0df` (fix of `23bf237`, on top of the merge `c02fac7`). Verdict: PASS, with gaps in the tests, none in the code.
- Closing commit: `T-9.1: tests asked for by review 2`, on top of the merge of `stage/5` (`55d5ef6`).

## Review 1 (verdict BLOCK)

No durability or memory-safety defect was found. The block was for finding 1: the tool reported wrong results without any sign of it.

| # | Level | File | Problem | What happened |
|---|---|---|---|---|
| 1 | BLOCKER | `emberkv-bench/src/lib.rs` | The embedded prefill loaded `0..keys` only in the cache class unless `durable_pct == 100`, so with `--durable-pct 1..99` every durable GET missed, and a miss counted as success (exit code 0). | Fixed in `d7ef0df` (`prefill_classes`). Review 2 reran it: `miss_durable=0`, `hit_rate_durable=1.0000`. Test: `embedded_dir_mixed_prefill_hits_both_classes_and_fails_unexplained_misses`. |
| 2 | SHOULD FIX | `lib.rs` (open-loop test) | The test for "latency counted from the scheduled time" passed without the feature. | Fixed: stall of 150 ms, p50 checked. Test: `open_loop_paces_rate_and_measures_from_scheduled_send_time`. |
| 3 | SHOULD FIX | `emberkv-uring/src/driver.rs` | `run_embedded`, `arm_wake`, `drain_wake`, `wake_pair` had no test; the 100 ms idle wait hides a lost wakeup. | Fixed: four `run_embedded_*` tests in `driver.rs`. |
| 4 | SHOULD FIX | `emberkv-bench/src/embedded.rs` | With 2 or more RAM-only shards, a dead shard thread left the workers waiting forever (other shards kept the reply channel open). | Fixed: one reply channel per (worker, shard). Test: `embedded_dead_shard_returns_error_instead_of_hanging_worker`. |
| 5 | SHOULD FIX | `lib.rs` | The prefill sent one PUT at a time: 57 s for 5000 durable keys. | Fixed: `EmbeddedStore::call_batch`. Review 2 measured 2.1 s. The use of it by the prefill was not tested; closed below (review 2, finding 1). |
| 6 | NOTE | `lib.rs` | Open loop divided by the time of the last completion. | Fixed: `max(spec.seconds)`. Test: `open_loop_low_rate_divides_throughput_by_run_duration`. |
| 7 | NOTE | `lib.rs` | A very small `--rate` panicked in `Duration::from_secs_f64`. | Fixed: `--rate` must be in `1e-6..=1e9`; `try_from_secs_f64`. Test: `command_lines_are_checked`. |
| 8 | NOTE | `lib.rs` | No test for `requests` of workload F. | Fixed: `ycsb_f_performs_get_then_put_on_same_key_from_client`. |
| 9 | NOTE | `driver.rs` | A second `run_embedded` replaced `wake_rx` under a poll still in the ring. | Fixed: returns `AlreadyExists`. Test: `run_embedded_refuses_second_call`. |
| 10 | NOTE | `docs/architecture.md:48-49` | Section 3 still said the server opens the store. | Fixed. |

Review 1 also showed that the merge into `stage/4` was clean and that the code moved from `emberkv-server/src/store.rs` to `emberkv_uring::store` keeps its behaviour. Open doubt of review 1, not proven: open loop sleeps until the scheduled time, so its wake-up delay is part of the latency (p50 25.7 us closed against 141.8 us open at 1000/s, on a machine with load about 40).

## Review 2 (verdict PASS)

All 10 findings of review 1 are fixed in the code, and each fix has a test that fails when the hunk is reverted (finding 5 only half). The gaps are in the tests.

| # | Level | File | Problem | What happened |
|---|---|---|---|---|
| 1 | SHOULD FIX | `lib.rs` (`prefill_store`) | Nothing tests that the prefill uses `call_batch`; one `call` per key brings back the 57 s prefill. | Proposed test `run_prefill_of_durable_keys_commits_in_batches` applied (`embedded.rs`). It fails with one call per key. |
| 2 | SHOULD FIX | `lib.rs` (`do_get`, read-modify-write) | A miss counted as a hit, or the GET of a read-modify-write not counted, survives all tests. | Proposed test `hits_and_misses_add_up_to_the_gets_of_the_run` applied. It fails for both bugs. |
| 3 | SHOULD FIX | `lib.rs` (`execute_run`) | The call of `check_read_only_misses` is not tested, only the function. | New: `execute_run` is now a one-line call of `execute_run_with`, which takes a hook that runs after the prefill. The test erases every prefilled key through the hook, so every GET really misses with no eviction; the run must fail with "cache GET miss". A control run without the hook must pass. Test: `read_only_run_after_prefill_fails_on_a_cache_miss_without_eviction`. |
| 4 | NOTE | `lib.rs` (worker `Rng`) | `--seed` has no test. | Proposed test `seed_decides_the_keys_a_connection_asks_for` applied. |
| 5 | NOTE | `lib.rs` (`p99_us`) | `us(99.9)` in place of `us(99.0)` keeps all tests green. | New: the three percentiles come from `latency_percentiles_us`. Test `latency_percentiles_map_to_p50_p99_and_p999` uses 1000 samples whose p50, p99 and p99.9 differ by orders of magnitude. |
| 6 | NOTE | `workload.rs` (`choose_class`) | `<=` instead of `<` passes: the test accepted 28% to 32%. | New: the comparison is `class_for_draw(durable_pct, draw)`. Test `class_for_draw_gives_exactly_durable_pct_of_100_draws` checks, for every percentage 0..=100, that the durable draws are exactly `0..p`. Test `choose_class_uses_one_draw_and_handles_the_edges` checks that `choose_class` uses one `below(100)` draw and none for 0 and 100. |
| 7 | NOTE | `embedded.rs` (`EmbeddedSession::call`) | A wrong shard index for the reply channel is found only by a hang. | The multi-shard test now runs under `within_deadline` (30 s, on its own thread): it fails with "no result after 30 s" instead of hanging. |
| 8 | NOTE | `lib.rs` (workload D) | With `--durable-pct 1..99`, a new key is inserted in one class but the latest keys are read in a random class, so some reads of new keys miss. | Not a defect. See below. |

### Finding 8: workload D with mixed classes

The contract (`docs/stages/stage-9.md`) says each operation picks its class by `rng.below(100) < durable_pct`, with no tie between a key and a class, so reading a new key in the other class is a miss by design, and the hit rates report it. Run: `ycsb --workload d --embedded --dir D --keys 5000 --seconds 2 --conns 2 --durable-pct 50`: `hit_rate_cache=0.6915`, `hit_rate_durable=0.6796`, exit code 0. The code was not changed.

## Planted bugs

### Review 1

| # | Bug | Noticed |
|---|---|---|
| P1 | Open loop measures from the real send | No (finding 2) |
| P2 | `drain_wake` never clears the flag | No (finding 3) |
| P3 | The wake poll is never armed again | No (finding 3) |
| P4 | The loop sleeps although events are queued | No (finding 3) |
| P5 | Embedded mode answers a PUT before it is stable | No |
| P6 | Store lock not taken | Yes, 3 tests |
| P7 | File length not checked against the superblock | Yes, 2 tests |
| P8 | Workload F counts one request per read-modify-write | No (finding 8) |
| P9 | `run_embedded` returns when `Shutdown` is queued | No (finding 3) |
| P10 | `on_turn` not called after the reap | No; harmless |

### Review 2

Survivors: R5, B, M, C, D, F, I, N (the others were caught). All were planted again for this report, one at a time on the tree after the merge, and the file was restored after each.

| # | Bug | Test that fails now |
|---|---|---|
| R5 | Prefill with one `call` per key | `run_prefill_of_durable_keys_commits_in_batches` |
| B | Miss counted as hit | `hits_and_misses_add_up_to_the_gets_of_the_run` |
| M | GET of a read-modify-write not counted | `hits_and_misses_add_up_to_the_gets_of_the_run` |
| D | Seed ignored in the worker | `seed_decides_the_keys_a_connection_asks_for` |
| F | `p99_us` computed as p99.9 | `latency_percentiles_map_to_p50_p99_and_p999` |
| F2 | `p999_us` computed as p99 | `latency_percentiles_map_to_p50_p99_and_p999` |
| C | `<=` in `class_for_draw` | `class_for_draw_gives_exactly_durable_pct_of_100_draws` |
| C2 | Draw taken from `below(101)` | `choose_class_uses_one_draw_and_handles_the_edges` |
| I | `check_read_only_misses` not called (`false &&`) | `read_only_run_after_prefill_fails_on_a_cache_miss_without_eviction` |
| N | Session reads the reply channel of shard 0 only | `embedded_ram_only_runs_multi_shard_in_process_without_tcp`, after 30 s, with a message instead of a hang |

## Merge of stage/5

The merge conflicted in three files. `emberkv-server/src/store.rs`: the open code lives in `emberkv_uring::store`; the new `no_ttl_classes` option of stage/5 is passed through `open_store` / `open_store_until` / `check_store` / `opened`. `emberkv-uring/src/driver.rs`: the wall scale (`--wall-scale`) is applied inside `run_turn`, so both `run` and `run_embedded` have it. `emberkv-bench/src/lib.rs`: the imports of both sides. `docs/` merged without a conflict.

## Not checked

- Bare-metal Linux: all numbers come from WSL2.
- Power loss, I/O errors in embedded `--dir` mode, `kill -9` of an embedded run beyond review 1.
- The Zipf criterion was not rerun separately beyond the passing suite.

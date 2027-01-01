# Review of the measurement code: findings and resolution

Scope: `emberkv-bench`, `scripts/bench.sh`, `scripts/soak.sh`, reviewed at commit
`9135aa2`. The review's verdict was `BLOCK` (7 BLOCKER, 6 SHOULD FIX, 3 NOTE).
Every finding held when checked against the code, and every one is addressed below.

The rule applied: a measurement that cannot be trusted prints `INCONCLUSIVE` or
fails with a non-zero exit code and the reason.

Tests: `crates/emberkv-bench/src/` (unit tests) and
`crates/emberkv-bench/tests/scripts_review.rs` (the scripts against the stand-ins
in `tests/fakes/`). Each was seen to fail with its fix taken out, except the
positive controls. Not shown that way: the refusal of `--record` with an
embedded prefill (tested only with the fix in), and the locale settings and the
computation of `behind_s` (no test of their own).

## BLOCKER

| ID | Finding | Resolution |
|---|---|---|
| B1 | `soak.sh` ignored a failed slice and counted the slice asked for as elapsed time. | A failed slice, fill, warm-up or verification, or a dead server, ends the run: `#FAILED` line in the CSV, `check` fails on it, no resume. Elapsed time is what the generator measured. A slice under 90% of its length fails. In the durable-only phase any durable miss is a lost key. |
| B2 | Unscrambled Zipf ranks put the hot keys next to each other in the segments `fill` wrote. | `mix` and YCSB A, B, C, F map ranks to keys with a fixed bijection (`workload::Scramble`). Workload D is unchanged. The sampler is now rejection-inversion: exact, constant memory. |
| B3 | An H8 round without load or new writes entered the median. | Each round needs: load running at the kill and not failed before it, no `full_ssd`, `err_corrupt` or `err_read`, new D0 bytes, `recover_replayed` above 0. The run needs one completed checkpoint. Otherwise `H8=INCONCLUSIVE`, no median. |
| B4 | A killed or twice-signalled generator left a record that silently missed confirmed writes. | The record is marked open before the first write and unmarked only by the final save; a marked record is refused by `mix`, `fill` and `verify`. `soak.sh` runs the generator and servers in their own sessions, so a Ctrl-C gives the generator one TERM and it saves. |
| B5 | Resolving a write in flight overwrote a lost, old or wrong value. | The value is classified first (in `mix` and `fill`); a bad one fails the run and stays in the store and the record. |
| B6 | Rejected PUTs counted as operations. | Not in `ops`, throughput, per-shard figures or latencies. `err_full` is printed and is in `--out`. A run with no successful operation fails. |
| B7 | A missing `ssd_bytes_d1` or `d2` counted as 0 in H4. | `H4=INCONCLUSIVE reason=missing_counter`. |

## SHOULD FIX

| ID | Finding | Resolution |
|---|---|---|
| S1 | An interrupted recording run exited 0 with numbers. | It saves the record and fails. |
| S2 | H8 used the wall clock and `ssd_bytes_ckpt` for "a checkpoint happened". | `/proc/uptime` and `ckpt_count`. |
| S3 | H7 did not enforce "all in RAM"; 100% misses went unnoticed; YCSB D read keys before they were written. | H7 prints `INCONCLUSIVE` on any miss, SSD hit, spill, eviction or missing counter. A read-only run that misses every GET fails (`--allow-all-miss` for protocol checks); misses are reported on stderr. D publishes a new key after its write. |
| S4 | H4 read `STATS` while the server was still writing and ignored read errors. | It waits until the write counters stand still, and errors make H4 `INCONCLUSIVE`. |
| S5 | `soak.sh` looked for a wrong shard file, missed `full_ssd` across restarts and accepted one-row CSVs. | Right file name; a restart is marked `#RESTART` and counted from 0; `check` needs a baseline sample, two samples in the window, no gap over `--max-gap-s` (3600), and for a run directory a finished run and `verify.txt`. Missing counters are recorded as `absent`. |
| S6 | `cold` warmed up with the seed it measured with. | Another seed for the warm-up. |

## NOTE

| ID | Finding | Resolution |
|---|---|---|
| N1 | Latencies above 100 s were clamped silently. | Counted (`latency_over_100s`); a percentile among them prints `INCONCLUSIVE`. |
| N2 | `h2`/`h3` did not check how much of the trace was replayed. | `trace` prints `replayed_s` and `behind_s`; under 95% of `TRACE_SECONDS`, over 5% late, or any error gives `INCONCLUSIVE`. |
| N3 | Locale in `sort`/`awk`; embedded prefill ignored `--cache-keys` and `--record`. | `LC_ALL=C`; prefill uses `--cache-keys`; `--record` with an embedded prefill is refused. |

## Limits that remain

- H4 needs `ssd_bytes_d1` and `ssd_bytes_d2`, which only a server with the
  cleaner (stage 7) reports. Against an older server it is `INCONCLUSIVE`.
- A killed generator loses its record as a whole: the mark says so, nothing repairs it.
- After a warm restart the `cache_segs` estimate of `soak.sh` is too low, so
  `check` can fail a good run; it cannot pass a bad one for this reason.
- `full_ssd` counted between the last sample and a crash of the machine is lost.
- H4 waits for the counters to stand still for three looks `H4_SETTLE_S` apart; a
  write that starts after that is not counted.

## Changes merged after the fixes

The pipelined generator and the in-process warm-up (`--warmup-seconds`) follow
the same rules: scrambled keys, rejected PUTs apart from operations, and, for
the warm-up, writes recorded like any other and a failure that stops the run
before anything is measured. The `8 * keys` bytes the old Zipf sampler needed
are gone from the sizing formulas in `docs/bench/`.

## Results measured before this change

Zipf results from before used unscrambled ranks and are not comparable with new
ones. The measured numbers are left as they were written.

## Second review

Scope: `crates/emberkv-bench`, `scripts/bench.sh`, `scripts/soak.sh`, plus an
audit of all `scripts/*.sh` for `set -euo pipefail` aborts before failure
recording. The review's verdict was `BLOCK` (2 BLOCKER, 4 SHOULD FIX, 4 NOTE).
Every finding held when checked against the code, and every one is fixed below.

Every fix has a test in `crates/emberkv-bench/src/` or
`crates/emberkv-bench/tests/scripts_review.rs` that was observed to fail with
the fix removed and pass with it in place.

### BLOCKER

| ID | Finding | Resolution |
|---|---|---|
| B1 | `soak.sh` `run_slice` ran `grep -v 'GET misses' \| tail -n 1` in a command substitution under `set -euo pipefail`, aborting before `fail_run` when stderr was empty or had only `GET misses` lines. | Replaced with `awk` (which exits 0 on empty input), guarded `tail` in `fail_run` calls, `rss_kb_of_pid`, `format`, and `start_server_for_dir`, and moved `SLICE_FAILURE` handling ahead of sampling. Audited all `scripts/*.sh` for the same pattern and guarded `bench.sh` (`trace_run`, `h4_run_workload`, `bench_h8`) so command failures and missing counters print `INCONCLUSIVE` (exit 3) instead of aborting early with exit 1. |
| B2 | `soak.sh check` ignored `err_read`, skipped data validation on `segs_free`/`segs_pending`, missed RSS leaks across `#RESTART` and trailing `rss_kb=0`, omitted the initial gap check on `durable`, and coerced non-numeric `verify.txt` values to `0`. | Rewrote `soak.sh check` around one strict parser validating every required CSV column on every row (no `absent` allowed, canonical decimal integers in range, exact `u64` comparisons), strict `verify.txt` parsing (`ok == checked`, no duplicates or unknown keys, `verify_exit_code=0` required for run directories and strictly validated whenever present), per-stretch RSS growth checks across `#RESTART` (failing if the final post-restart stretch has no elapsed progression), initial-gap and ordering checks in both phases, consecutive/trailing `#RESTART` rejection, and `full_ssd` epoch checks including sample 1 of `durable`. |

### SHOULD FIX

| ID | Finding | Resolution |
|---|---|---|
| S1 | `execute_run_stoppable` truncated worker errors to the first 5 workers, hiding `wrong value` or `ErrCorrupt` on workers 5..63 behind connection-closed errors from `bench.sh h8`. | Deduplicated worker errors by normalized error signature (collapsing numbers) and kept the first occurrence of every distinct error kind so late integrity or status errors remain visible. |
| S2 | `execute_run_stoppable` queried `STATS` before saving the record on warm-up failure and before reporting worker errors, leaving records stale or masking worker errors with `STATS` errors. | Skipped `stats_before` when warm-up failed or was interrupted, captured `stats_before` errors without returning before `rec.close()`/`rec.save_atomic()`, and reported worker and pre-run `STATS` errors before querying `stats_after`. |
| S3 | `do_recorded_get` accepted an observed in-flight version without resolving `in_flight`, allowing a later rollback to the previous version to pass `verify`. | When `do_recorded_get` observes the `attempted` version of an in-flight key, it calls `resolve_in_flight(key_id, true)` so any subsequent rollback is caught. |
| S4 | `bench.sh h2`/`h3` refused valid runs with `TRACE_SECONDS <= 19` (`replayed_s` is at most `TRACE_SECONDS - 1`), and `trace.rs` truncated `behind_s` to whole seconds at end-of-replay only. | `trace.rs` now tracks the peak floating-point lag (`behind_s: f64`, printed to 3 decimal places) across every flushed batch; `bench.sh` accounts for 1-second timestamp buckets (`(RUN_SPAN + 1) * 100 < TRACE_SECONDS * 95` with `RUN_SENT > 0`) and checks `behind_s` in floating point via `awk`. |

### NOTE

| ID | Finding | Resolution |
|---|---|---|
| N1 | `RecordTable` stored the `OPEN_AT` mark outside `hdr_crc`. | `header_crc` now covers both `[0..40]` and `[44..64]` (including `OPEN_AT`), written before computing the CRC. |
| N2 | `h7_measure` used wall-clock `date +%s.%N` for server CPU saturation. | Switched `h7_measure` to `monotonic_ns` (`/proc/uptime`) and guarded zero elapsed time and empty server tick lists in `awk`. |
| N3 | `fsync_floor.rs` used `hist.percentile` instead of `known_percentile`. | Switched `fsync_floor.rs` to `hist.known_percentile` and `report::format_us`, printing `INCONCLUSIVE` when a percentile exceeds 100 s. |
| N4 | `h4_settle` failed at the exact deadline (`tries > limit` checked after `same == 3`), `h4_run_workload` did not check `err_read`/`err_corrupt` from phase 1 (fill), and `Zipf::sample` could return the last rank on a rounded singular endpoint at extreme `theta >= 10`. | `h4_settle` returns success as soon as `same >= 3` before checking `tries > limit` (and avoids float truncation in `limit`), `h4_run_workload` checks phase-1 `err_corrupt`/`err_read`, and `Zipf::sample` redraws when `h_integral_inverse` is non-finite or exceeds `n + 1`. |

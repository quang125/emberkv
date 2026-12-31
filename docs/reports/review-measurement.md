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

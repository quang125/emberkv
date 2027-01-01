# Cloud measurement campaign, January 2027

Log of every machine, command, test and measurement of the final campaign, including the
failed and the inconclusive ones. All numbers here come from cloud virtual machines, not
bare metal. Times are UTC. A run that is still going is marked "running".

## Machines

| Name | Type | Cores | RAM | Local SSD | Purpose | Created | Self-delete limit |
|---|---|---|---|---|---|---|---|
| bench-1 | Google Cloud `n2-standard-8`, `us-central1-a`, Ubuntu 24.04 | 4 physical (8 vCPU), Xeon 2.80 GHz | 31 GiB | 2 x 375 GB NVMe, one mounted (ext4, `noatime`) | everything that does not need many cores | 2027-01-01 13:35 | 60 h |
| bench-2 | Google Cloud `n2-standard-32` (planned) | 16 physical | 128 GB | 4 x 375 GB NVMe | H1, H7, Redis and Valkey comparison | not yet | 4 h |

Cost control: the cheap machine finds the problems first, the expensive one runs for one or
two hours only, every machine deletes itself. Estimated price: 0.47 USD/h for bench-1 and
1.7 USD/h for bench-2 (an estimate, not a quote from the price list). Spot machines were not
used: the quota for preemptible local SSD is 0, and a 24-hour run must not be interrupted.

Commits: `3c3bd42` for the smoke run and the pilots up to 14:13 (**invalid as measurements**, see BUG-6 below), `1de7400` from 14:16 on. Build on bench-1: 22 s.

## Deviations from the plan

- `cloud-run.sh check` fails on bench-1 (4 cores, 31 GiB; it asks for 8 and 32). The steps are
  therefore started one by one with the same scripts.
- H4 runs next to the 24-hour run on the same drive. H4 counts bytes, not time, so the load
  of a neighbour does not enter the ratio. Speeds printed by these runs are not results.
- Results from the two machines are reported separately.

## Log

### Smoke run of all steps (13:38, 3 min 27 s)

`scripts/cloud-run.sh run --smoke`: 8 steps passed, 2 failed.

| Step | Result |
|---|---|
| env, h1, cold, h7, h6, h8, h2-h3 (made-up trace), report | passed |
| h4 | FAILED: `ERR_FULL` in the uniform overwrite |
| soak | FAILED the check: `cache_segs_empty`, `durable_full_ssd_increased 0 -> 196`; 1000 of 1000 keys verified after `kill -9` |

Cause: the smoke store has 256 segments (256 MB). The free-space reserve is a fixed number of
segments on such a store, so on a fast drive the client overtakes the cleaner. The same steps
at the real size (below) show no `ERR_FULL`. The smoke sizes are too small for these two steps.

### Short soak at the real store size (14:00, 240 s mixed + 180 s durable)

4 GiB store, 0.5 GiB RAM, 1,602,599 durable and 4,006,499 cache keys. `SOAK CHECK PASS`:
`full_ssd` 0, no corrupt or failed read, cache on the SSD in every mixed sample,
1,000,000 of 1,000,000 keys correct after `kill -9` (0 lost, 0 old, 0 wrong).

### H4 pilot on a 2 GiB store, overwrite 1x capacity (13:50 to 14:12): found BUG-6

INVALID numbers, kept because they show how the bug was found. 1 KB values, no `ERR_FULL`.

| Connections | Fill | Zipf 0.99 data / total | Uniform data / total |
|---|---|---|---|
| 8 | 75% | 1.82 / 2.11 | 2.55 / 2.98 |
| 8 | 60% | 1.76 / 1.96 | 2.12 / 2.38 |
| 32 | 75% | 1.18 / 1.37 | 1.21 / 1.41 |

At 32 connections the cleaned segments were only 6% live under uniform overwrites at 75%
fill, which cannot be. The connections of `emberkv-bench` drew shifted copies of one random
sequence and wrote the same keys together: [BUG-6](../bugs/BUG-6.md). The store and the
simulator are not affected. Everything was stopped, fixed and started again.

### H4, three runs at the default size (8 GiB, overwrite 3x)

Queued on `1de7400`, after a repeat of the pilot with 8 and 32 connections.

### 24-hour run (T-7.6 acceptance 4 and 5)

First start 14:05 on `3c3bd42`, stopped at 14:14 after 420 s because of BUG-6 (no failure until then).
Second start 14:16 on `1de7400`, running.

### Public cache trace for H2 and H3

The download server of the Twitter traces (`ftp.pdl.cmu.edu`) did not answer from the VM
(14:00 to 14:10) nor from another network. To be tried again.

## Rehearsal (2027-01-02, T-9.11)

Every heavy script was run once at its smallest size on bench-1, to find script faults
before the expensive runs. **None of these numbers is a result.** Server binary: the branch
`task/BUG-7-backpressure` (`270faaa`) for `bench.sh h4` and the smoke run; `main` code for
the others. Another job ran on the machine at the same time.

| Script | Command (smallest form) | Result | Duration | Fault found | Fix commit | Estimated at full size |
|---|---|---|---|---|---|---|
| `cloud-run.sh plan` | `plan --cores 4 --ram-gb 31` (laptop, prints only) | OK | 1 s | none | - | - |
| `cloud-run.sh run` | `run --smoke --bin-dir <BUG-7 server>`: env, h1, cold, h7, h6, h4, h8, h2-h3 (made-up trace), h4-repeat, soak, report | OK, 11 steps done; soak check PASS | 4 min 11 s | none (with `main`'s server, h4 and soak fail on `ERR_FULL`, BUG-7) | - | h1 9 min, cold 6 min, h7 15 min, h6 30 min, h8 1.5 h |
| `bench.sh h4` | `H4_SHARD_GB=2 H4_RAM_GB=0.5 H4_OVERWRITE_MULT=1` | OK, `COMPLETE`, `full_ssd=0` | 7 min 11 s | none with the BUG-7 server | - | about 1 h a run, 3 h for three (scaled by bytes written; `plan` says 24 h for three) |
| `bench-h5.sh run` | `--mem-limit 1G --seconds 10` | table built, workload A `INCONCLUSIVE`: 2 of 3 RocksDB runs `warm-up did not stabilize within 100 s`; 16 of 18 runs OK | 36 min 30 s | no script fault; the 100 s warm-up limit is too short here (see below) | - | about 4 h with `--mem-limit 8G` (80 GB of data per load) |
| `bench-compare-ram.sh` | `run --rehearsal`, 1 value size, 100% GET, pipeline 16, 1 run, then `table --rehearsal` | OK, 12 of 12 | 41 s | no way to try it below 8 physical cores | `2f63e12` | 79 min (252 runs) on the 16-core machine |
| `report.sh` | `build` and `check` on the smoke raw files (marks removed in a scratch copy) and on the `bench-h5.sh` output | OK, every producer's files are read; all rows `INCONCLUSIVE` for size | 1 s | refused nothing it should accept; a rehearsal directory is now refused | `2f63e12` | - |
| `soak.sh` | inside the smoke run (60 s mixed, `kill -9`, verify, 20 s durable) | `SOAK CHECK PASS` | 88 s | a run was only judged at its end | `81ff2fb` | 26.5 h |
| `soak.sh` early stop | smoke sizes with `main`'s server | stopped after 20 s: `early stop: ERR_FULL in the mixed phase: err_full=352` | 31 s | - | `81ff2fb` | - |
| `cloud-run.sh pack` | `pack` of the smoke directory | OK, 78 files, no host, project, user name, e-mail or non-loopback address | 1 s | the login `bench` was also replaced inside `bench.sh` and `emberkv-bench` | `f84fdc4` | - |

Notes for the full runs:

- `soak.sh` stops early on `ERR_FULL` (at once in the durable phase and in the last 12 h
  of the mixed phase, or after 3 consecutive slices earlier in mixed so a single transient
  does not abort a healthy run), a server `err_corrupt`, `err_read`, or missing counter,
  empty mixed `cache_segs`, server memory more than 15% over its baseline for 30 samples in
  a row (`check` still enforces 5%), less than 1 GiB free disk, or a hung load slice,
  beside lost or wrong keys and a dead server. The reason is in the `#FAILED` line of
  `soak.csv`. With `SOAK_ABORT_FULL_SSD=0`, the check still rejects durable-only
  and mixed steady-state refusals. An early mixed refusal produces a
  `WARNING: ERR_FULL` with its elapsed time and count.
- `bench-h5.sh`: RocksDB's throughput still swung after the load when the 100 s limit ran
  out. The H5 campaign default in `scripts/bench-h5.sh` and `docs/bench/rocksdb.md` is now
  1200 s for both stores alike (not yet measured at full size here).
- Do not change the checkout while a campaign runs. This rehearsal updated it in the middle
  of `bench-h5.sh`, and `report.sh` then rejected the rows as `stale or mixed commits`
  (correctly).
- The second machine has a 4 h limit: the Redis and Valkey comparison, H1 and H7 take about
  1.7 h. `bench-h5.sh` (about 4 h more) does not fit in the same session.
- Not rehearsed: `bench-run.sh` (wipes a drive), a real cache trace for H2 and H3, and
  anything that needs 16 physical cores.

## Campaign update (2027-01-02)

- The H4 pilots found [BUG-7](../bugs/BUG-7.md). Durable writes could hit
  `ERR_FULL` while reclaimable segments waited for a checkpoint. The D-42
  fix was merged, and all four H4 pilots on `b9b100b` completed with zero
  `ERR_FULL`. [Pilot results](h4-few-connections.md).
- Before any long run, the recorded `durable-basic` seed 1 digest caught a
  checkpoint regression from 44 to 80. Commit `6743a96` restricted the dead
  replay-segment trigger to blocked writes and restored the baseline count.
  [BUG-7 review](review-BUG-7.md#correction).
- The 75-minute mixed and 30-minute durable soak pilot on `69737e8` recorded
  `PASS`. After `kill -9` and restart, all 1,000,000 sampled keys verified.
  `rss_ratio` was 1.0007, with zero `ERR_FULL`, read errors or checksum errors.
- Simulation scenario `all` passed 200,000 seeds.

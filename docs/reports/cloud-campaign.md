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

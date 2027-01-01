# Stage 4 close

- **Last commit:** `afae4c0` (before the commit `stage-4: close`)
- **Date:** 2026-12-26

## Tasks
| Task | Commit | Review |
|---|---|---|
| T-4.1 | `413baa7`, `9d635fb` | PASS at round 1; findings fixed |
| T-4.2 | `98e5a52`, `daff70e` | PASS at round 1; findings fixed |
| T-4.3 | `991369f`, `6a301d6` | BLOCK at round 1; fixed; PASS |
| T-4.4 | `2825256`, `d39ad97`, `7e79891`, `a792062` | BLOCK at round 1; fixed; `burst` and `burst-fast` added and reviewed apart, PASS |
| T-4.5 | `b379ab0`, `3c8d677` | PASS at round 1; findings fixed |
| T-4.6 | `9a53494`, `3710523` | not needed; reviewed anyway, BLOCK (BUG-2), fixed |
| T-4.7 | `67b45f7` | not needed |
| BUG-2 | `9b207ec` | found by the review of T-4.6 |
| BUG-3 | `fde63ca` | not needed (a test) |
| D-27 | `a26fd15`, `3554fdc` | PASS |

## Gates
The full simulation ran on several machines, one commit per scenario (D-29): the first three on GitHub Actions at `488a7e7`, the last two on the development machine at `74f4ec4`. Between those two commits, and from there to `afae4c0`, nothing under `crates/`, `scripts/` or in the Cargo files changed except one test of `emberkv-server` (`3710523`). The other gates ran at `afae4c0`.

| Gate | Command | Result |
|---|---|---|
| Quick check | `scripts/check.sh` | `CHECK OK` |
| Full simulation | `cold-read`, seeds 0 to 99 999 | 100000 of 100000 passed |
| | `durable-basic`, seeds 0 to 19 999 | 20000 of 20000 passed |
| | `cache-ram`, seeds 0 to 19 999 | 20000 of 20000 passed |
| | `burst`, seeds 0 to 19 999 | `PASS 20000` |
| | `burst-fast`, seeds 0 to 19 999 | `PASS 20000` |
| Planted bugs | `scripts/mutants.sh all` (including `T-4.4` 6/6) | `MUTANTS OK 16/16` |
| Process kill | `cargo test --release -p emberkv-server --test store -- --ignored kill_9_200_rounds` | 200 rounds, no acknowledged key lost |
| Review of T-4.1 to T-4.5 | review reports | PASS |

## Measurements
Stage 4 has no hypothesis to measure. `scripts/bench.sh cold`, run at `afae4c0`:

```
cold: ram_hit=0.7489 reads_per_cold_get=1.0000 gets=401185 cold_gets=100724 read_retries=0
```

A cold GET costs one read, inside the accepted 1.00 to 1.01. 160 000 durable keys of 4 KiB over 64 MiB of RAM segments, about ten times the RAM, Zipf 0.99.

This Zipf result was measured with unscrambled ranks (hot keys adjacent) and is not comparable with later ones (`review-measurement.md`).

Machine: AMD Ryzen AI 9 365, WSL2 (kernel 6.18.58.1-microsoft-standard-WSL2), ext4 on a virtual disk. Counts are exact; latency and throughput on this machine say nothing about a real SSD.

## Deviations from the documents
- **D-26:** the repository is in English. Commits before it keep their Vietnamese messages.
- **D-27:** the slot of a candidate that cannot be read is kept when the record of the key itself is found.
- **D-29:** the gates also run on GitHub Actions, and the full simulation may be split over machines at one commit per scenario.
- **Target missed:** T-4.4 asks for at most 1 second per seed of `cold-read`. One run takes about 1.6 seconds. Three turns of the RAM need 200 000 steps, and coverage was kept.
- `burst` and `burst-fast` are not in the original plan. They feed several events per tick, as the real driver does.
- `main` received `stage/4` several times before this close, at the request of the human (for the public guide and the workflows). `process/PROCESS.md` allows a merge only at the close.
- T-4.3 has a recheck of the reading cursor that only unit tests guard well: `burst-fast` reaches it in 3 of 24 seeds.

## Bugs of the stage
| Bug | Status | Invariant |
|---|---|---|
| BUG-2: `format --force` deletes files it does not hold the lock of | FIXED | INV-5 |
| BUG-3: the test for a shortage of file descriptors did not wait for its precondition | FIXED | none (a test) |

The kill test and the superblock tests also had a flaky case: a test wrote `0xFF` over a random byte, which changes nothing once in 256 runs. Fixed in `3710523`.

## Core files to reread
- `crates/emberkv-core/src/ops.rs`: cold GET, the verification read, the key lock held until the reply.
- `crates/emberkv-core/src/ram.rs`: eviction of D0 images, hot copies, emergency eviction inside `handle`.
- `crates/emberkv-core/src/recover.rs`: verification reads during replay.
- `crates/emberkv-uring/src/`: `O_DIRECT` reads and writes, the order of trims.
- `crates/emberkv-server/src/store.rs`: `format`, the lock on the file.

## Carried to the next stage
- `kill -9` tests a process crash only. Power loss is covered by the simulation until there is a machine to test it on.
- GETs of one cold key wait for each other and each reads the SSD (`docs/roadmap.md`, deferred work).
- D0 space is never reclaimed yet: a store fills up with durable writes and then answers `ERR_FULL` (stage 7).
- Who confirms the close: the human. The user authorized closing the stage without waiting; the user reads this report later.

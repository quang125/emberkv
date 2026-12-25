# Stage 3 close

- **Last commit:** `d2cb99d` (before the commit `stage-3: close`)
- **Date:** 2026-12-25

## Tasks
| Task | Commit | Review |
|---|---|---|
| T-3.1 | `b8b2040` | PASS at round 1 |
| T-3.2 | `78cc7e6` | PASS at round 1 |
| T-3.3 | `3701bb6` | PASS at round 1 |
| T-3.4 | `2eaf176` | PASS at round 1 |
| T-3.5 | `a482b05` | PASS at round 1 |
| T-3.6 | `9e3ee8f` | not needed |
| BUG-1, D-24 | `64f05c0` | PASS (shared review report review-T-3.5.md) |
| D-25 | `1a2906a` | PASS (shared review report review-T-3.5.md) |

## Gates
Full simulation ran at `9e3ee8f`. From there to `d2cb99d`, `emberkv-core` did not change; the changes are in the simulation (the superblock check) and the docs, and were rerun with 3,000 seeds of `durable-basic` (`PASS 3000`).

| Gate | Command | Result (last line of the command) |
|---|---|---|
| Quick check | `scripts/check.sh` | `CHECK OK` |
| Full simulation | `scripts/sim.sh full` (`100000 durable-basic`, `20000 cache-ram`) | `SIM OK 120000` |
| Planted bugs | `scripts/mutants.sh all` (including `T-3.5` 6/6) | `MUTANTS OK 10/10` |
| Review T-3.1 to T-3.5 | review report | PASS |

## Measurements
Stage 3 has no hypothesis to measure.

## Deviations from the documents
- D-24: the record's `crc` now also covers the low 8 bytes of `store_id`. This is an on-disk format change compared with the original document package (`formats.md` section 6). The superblock and record format versions stay at 1, because no store exists outside tests. The coordinator approved this under delegated authority; it needs review by the human.
- D-25: when replaying D0 shows evidence that durable data is missing, `Fatal` is raised instead of treating it as the end of the log. About 3% of random single-bit flips still lose data without a report (corruption in one or two of the last commits, or when every later commit ends exactly at the start of a block). A store corrupted in the middle of the log cannot be opened, and there is no tool yet for deliberately cutting the log.
- The image of the CKPT line is not counted in `ram_segs` (`architecture.md` section 8.1); the T-3.1 contract was updated accordingly.
- A durable PUT that finds the index full at install time is `Fatal` and gets no reply (added to D-22).
- `durable-basic`: 20% of seeds use a store of 24 segments, and 15% of seeds send 90% durable commands, to make `ERR_FULL` occur both because the SSD ran out and because the RAM ran out. Up to 1,024 keys per class.

## Bugs of the stage
| Bug | Status | Invariant |
|---|---|---|
| BUG-1: bytes inside a client's value are read as a record when the store is opened | FIXED (D-24) | INV-1, INV-6 |

## Core files to reread
- `crates/emberkv-core/src/commit.rs`: the write order, sync, and buffering of each batch.
- `crates/emberkv-core/src/recover.rs`: the replay rules, the D-25 check, the superblock order, `Ready`, `Trim`.
- `crates/emberkv-core/src/ops.rs`: the durable command path, key locks and the queue.
- `docs/bugs/BUG-1.md` and D-24, D-25 in `docs/decisions.md`.

## Carried to the next stage
- The store's `format` command (stage 5) must take `store_id` from the operating system's random source, independently of `hash_seed`.
- The command-line scenarios do not prove that any durable command was acknowledged: a shard that returns `ERR_FULL` for every command still passes `emberkv-sim`. Only `cargo test` (`every_element_of_durable_basic_happens`) catches it.
- Every D0 image lives in RAM; a store reopened with `ram_segs` smaller than the number of D0 segments is `Fatal`. Stage 4 removes this limit.
- Who confirms the close: the human. The user authorized closing the stage without waiting; the user reads this report later.

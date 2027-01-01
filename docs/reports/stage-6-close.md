# Stage 6 close

- **Last commit:** `3190cc7` (before the commit `stage-6: close`)
- **Date:** 2027-01-01

## Tasks
| Task | Commit | Review |
|---|---|---|
| T-6.1 | `fc1f5e0` | not required |
| T-6.2 | `67fe58d`, `4a06ef8`, `4634cdd`, `d0021cd` | PASS at round 1 of part B; a test added |
| T-6.3 | `bbe5daa`, `f73a9e5`, `f8e4b87`, `2097c60`, `3a9ec87`, `996316d`, `8aebd4b`, `0215518`, `5873f37`, `1853339`, `f8851f8`, `069c0f1`, `801718a`, `a3f48ec`, `37aef14`, `3c89c93`, `7fb1ff6`, `c1e6f1d` | part A: BLOCK at round 1, fixed; part B: BLOCK at round 1, fixed |
| T-6.4 | `2a0e38b`, `fbb0109`, `d76c838`, `7ca4c91`, `10d7e4c`, `495c45b`, `4516bdb` | BLOCK at round 1, fixed |
| T-6.5 | `73041af`, `161e448`, `fe08d0e`, `98b76cc`, `51238f6`, `d54d2e8`, `d673e14`, `38be6e0`, `a3a9924`, `bba98fd`, `7f23acb`, `df59eba`, `a3974d2`, `b1f1212`, `bd81bfb`, `64015e0`, `07c2668`, `2af1777` | part A: BLOCK at rounds 1 and 2, fixed; part B: see `review-T-6.5b.md` and `review-T-6.5b-2.md` |
| T-6.6 | `dd2a6c4`, `61c47fb` | not needed |

The whole stage was reviewed once more at the end: PASS (`review-stage-6.md`); its findings C-1 to C-4 are fixed.

## Gates
| Gate | Command | Result |
|---|---|---|
| Quick check | `scripts/check.sh` | `CHECK OK` |
| Full simulation, on GitHub Actions (D-29) at `3190cc7` | `ckpt`, 100 000 seeds | passed |
| | `cache-ssd`, 20 000 seeds | passed |
| | `cold-read`, 20 000 seeds | passed |
| | `durable-basic`, 20 000 seeds | passed |
| | `cache-ram`, 20 000 seeds | passed |
| Planted bugs | `scripts/mutants.sh T-6.5` | `MUTANTS OK 7/7` |
| T-6.6 acceptance 4 | 200 `kill -9` rounds with checkpoints on, and 100 rounds with four shards | no acknowledged key lost |
| H8 | `scripts/bench.sh h8` at 5, 10 and 20 GB | **INCONCLUSIVE** (see below) |

The `kill -9` rounds ran on `c2103fd` (stage/8, which contains this stage), not on the last commit of stage/6.

## Measurements
H8 asks for a median of at most 10 seconds at 80 GB, on Linux directly on the machine. That machine was not available, so three smaller sizes were measured and H8 stays `INCONCLUSIVE` (T-6.6 acceptance 2).

Conditions: WSL2 on a notebook that did other work at the same time (load average 4 to 7 on 20 CPUs), 2 GB of RAM for the store, 10 rounds for each size, `H8_SEED=20270101`, kill 5 to 30 seconds after the load started, binaries of commit `8e9aa4b` (branch task/T-7.6). Times are seconds from the start of the server to the first answer.

| Data | Median | Maximum | Loading the checkpoint | Replaying D0 | The rest | Replayed records | Verification reads | `ssd_bytes_ckpt / ssd_bytes_d0` |
|---|---|---|---|---|---|---|---|---|
| 5 GB | 6.92 | 12.81 | 0.16 to 0.22 | 2.5 to 12.5 | 0.04 to 0.08 | 798 661 to 1 405 144 | 76 022 to 534 199 | no checkpoint |
| 10 GB | 4.93 | 8.67 | 0.35 to 0.43 | 0.2 to 8.2 | 0.05 to 0.11 | 13 986 to 1 761 655 | 10 167 to 366 794 | 0.086 |
| 20 GB | 9.90 | 13.97 | 0.64 to 0.84 | 0.2 to 13.1 | 0.11 to 0.15 | 11 306 to 1 833 119 | 7 706 to 797 937 | 0.162 |

- At 5 GB no checkpoint completed during the load, so the script itself reports `INCONCLUSIVE`; the median was computed by hand from its ten lines. A first run at 5 GB stopped in round 6, because the port the script had chosen was in use; the script now takes ports that Linux does not give to outgoing connections (`c08aa2e`).
- The replay is nearly all of the time. It grows with the D0 bytes written since the last checkpoint, at most `ckpt_d0_bytes` (2 GiB) plus what arrives during a checkpoint, and with the number of overwrites, each of which costs a verification read. It does not follow the size of the data: right after a checkpoint the store is open in less than a second.
- Loading the checkpoint grew with the data, about 0.04 seconds for each GB. Extrapolated to 80 GB that is about 3 seconds; this is an estimate, not a measurement.
- So the median is near the threshold, and it depends on where in the 2 GiB the kill comes. If H8 is missed at 80 GB, the first knob is a smaller `ckpt_d0_bytes`, paid with more checkpoint bytes. The default was not changed (it needs a `D-n`).
- Checkpoint write volume: 9 and 16 percent of the D0 bytes at 10 and 20 GB, each from a single checkpoint. This is too little to state a ratio for H4; stage 7 measures it.

## Deviations from the documents
- D-31 to D-36 were decided by the coordinator and wait for the human.
- Parts of this stage were merged into `main` before the close, at the request of the human.

## Bugs of the stage
None with a number. The bugs found by the reviews were fixed inside their tasks; see the reports.

## Core files to reread
- `crates/emberkv-core/src/ckpt.rs`: the steps of a checkpoint and when the old segments are released.
- `crates/emberkv-core/src/recover.rs`: the replay, the chain of D0 segments, the warm start.
- `crates/emberkv-core/src/drain.rs`: the clean shutdown.

## Carried to the next stage
- Finding N-1 of the stage review: with a cleaner, the older superblock copy can name segments that were reused. Stage 7 writes both copies before it releases a segment (D-38).
- Finding N-2, a limit of D-25: if the medium damages the first block of a D0 segment that holds a single commit, the chain ends before it. Media damage, not a crash.
- H8 at 80 GB on Linux directly on the machine, and with it the default of `ckpt_d0_bytes`.
- Who confirms the close: the human. The user authorized closing the stage without waiting; the user reads this report later.

# Roadmap

Ten stages, numbered 0 to 9. Each stage ends with something that runs and a gate. The next stage does not open until the previous stage is closed.

## 1. The stages

| Stage | Name | What exists after this stage | Main gate | Measurement |
|---|---|---|---|---|
| 0 | Environment and repo skeleton | An empty workspace that builds, and the gate scripts run | `check.sh` passes | |
| 1 | Deterministic foundation | Buffers, hashing, base types, and a simulator that catches a deliberately wrong store | All 5 planted bugs are caught | |
| 2 | RAM shard for the cache class | A pure-RAM cache server that talks over the network | 20,000 seeds of `cache-ram` | H1 |
| 3 | Durable log D0 | The durable class survives a crash (in simulation) | 100,000 seeds of `durable-basic` | |
| 4 | SSD read path and real disk | Data larger than RAM; runs on real files | 100,000 seeds of `cold-read`; a `kill -9` test | |
| 5 | Cache stream on SSD | The cache spills to SSD, and expiry drops whole segments | 100,000 seeds of `cache-ssd` | H2, H3 |
| 6 | Checkpoint, fast recovery, clean shutdown | Fast recovery; warm start | 100,000 seeds of `ckpt` | H8 |
| 7 | Durable-class cleaner | Space in the durable class is reclaimed | 200,000 seeds of `all`; a 24-hour run | H4 |
| 8 | Multiple shards | One shard per core, clients route requests | Multi-shard integration test | H7 |
| 9 | Measurement campaign | A report comparing emberkv with other systems | A report with its configuration | H5, H6 |

Definitions and thresholds of `H1` to `H8`: `design.md` section 6. A hypothesis that fails or is inconclusive does not block closing a stage; how to record it is in `process/PROCESS.md` section 5.

The "Main gate" column lists only the headline number. The full list is in the "Stage gates" section of each spec.

## 2. Level of detail of the specs

| Stage | Spec in the initial package |
|---|---|
| 0 to 3 | Complete: each task has files, a contract, and tests |
| 4 to 9 | Each task has a goal, the documentation sections to read, and acceptance criteria. The agent writes the files and function signatures into the spec when the stage opens, and the human approves them (`process/PROCESS.md` section 5) |

Reason: after the first four stages (0 to 3), the real code will differ from what we imagine now. Writing function signatures for stage 7 today means writing something that will certainly have to be changed.

## 3. The human's work at each stage

| When | Task | Estimated time |
|---|---|---|
| Opening a stage | Read the stage spec, answer the agent's questions, approve | One reading session |
| During a stage | Answer when the agent stops to ask; approve `D-n` | A few minutes each time |
| Closing a stage | Read the stage close report and at most 5 core files; use prompt P8 to get an explanation | One to two sessions |

## 4. Machines needed for each stage

| Stage | Machine |
|---|---|
| 0 to 3 | WSL2 or any Linux. No dedicated SSD needed |
| 4 to 8 | Can run on WSL2 for development. The measurements H2, H3, H4, H7, H8 should run on Linux directly on the machine |
| 9 | Linux directly on the machine is required, with a drive or a partition of SSD dedicated to it |

Measurements from stage 4 to stage 8 should run on Linux directly; at stage 9 this is required.

## 5. Deferred work

This belongs to no stage. Do it only after the ten stages above are closed, and each item needs a `D-n` to be included.

- Cold index on SSD for small records.
- Read-modify-write commands (increment, compare-and-swap).
- RESP compatibility gateway, to borrow Redis benchmarking tools.
- Replication with Raft.
- FDP-based write streams on drives that support it.
- Coalescing duplicate cold reads of the same key.
- Splitting TTL classes in RAM.
- Checkpoints that write only changed pages.
- In-place update in RAM for cache records of the same size.
- Merging fsync across shards on commodity drives.

## 6. Stage close log

The agent adds one line each time a stage closes.

| Stage | Closed on | Git tag | Report |
|---|---|---|---|
| 0 | 2026-12-25 | `stage-0` | `docs/reports/stage-0-close.md` |
| 1 | 2026-12-25 | `stage-1` | `docs/reports/stage-1-close.md` |
| 2 | 2026-12-25 | `stage-2` | `docs/reports/stage-2-close.md` |
| 3 | 2026-12-25 | `stage-3` | `docs/reports/stage-3-close.md` |
| 4 | 2026-12-26 | `stage-4` | `docs/reports/stage-4-close.md` |
| 5 | 2026-12-26 | `stage-5` | `docs/reports/stage-5-close.md` |

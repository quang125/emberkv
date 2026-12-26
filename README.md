# emberkv

[![CI](https://github.com/quang125/emberkv/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/quang125/emberkv/actions/workflows/ci.yml) [![Nightly](https://github.com/quang125/emberkv/actions/workflows/nightly.yml/badge.svg?branch=main)](https://github.com/quang125/emberkv/actions/workflows/nightly.yml) [Guide](https://quang125.github.io/emberkv/)

A single-machine key-value store that uses RAM and SSD as one system, written in Rust.

Every key belongs to one of two classes. A write to the **durable** class is acknowledged only after it is on the SSD, and it survives a crash. The **cache** class trades that guarantee for speed and may be evicted at any time. Both share the same index, the same RAM and the same network protocol.

- **A pure core.** All storage logic is a deterministic state machine (`emberkv-core`) with no I/O, clock, threads, randomness or `unsafe`. The driver around it does the real work.
- **Deterministic simulation.** The core runs against a fake disk that tears writes, drops unsynced data and crashes at any step. A failing run is reproduced from its seed.
- **Planted bugs.** Known bugs are kept as patch files, and a gate checks that the simulator still catches every one of them.
- **Thread per shard.** Each shard has one thread, one file and one `io_uring` loop, with direct I/O and group commit.
- **Few dependencies.** At run time the only external crates are `io-uring` and `libc`.

New here? The [guide](guide/src/introduction.md) explains the problem, the design and the testing in a few short pages, and how a team of AI agents builds the project.

## Status

Work in progress, not ready for real data. The project is built in ten stages; `docs/STATE.md` says which one is open.

| Stage | Result | State |
|---|---|---|
| 0 | Workspace and gate scripts | closed |
| 1 | Buffers, hashing, base types, the simulator | closed |
| 2 | A pure-RAM cache server over the network | closed |
| 3 | A durable class that survives crashes, in simulation | closed |
| 4 | Data larger than RAM, running on real files | closed |
| 5 | Cache spilling to SSD | planned |
| 6 | Checkpoints, fast recovery, clean shutdown | planned |
| 7 | The durable-class cleaner (space reclamation) | planned |
| 8 | Multiple shards | planned |
| 9 | The measurement campaign and final report | planned |

The on-disk format may still change between stages without a migration path. The design makes eight measurable claims (H1 to H8 in `docs/design.md`); each gets a published result of `MET`, `MISSED` or `INCONCLUSIVE`.

## Build and run

You need Linux with kernel 6.1 or later (WSL2 works for development), a C toolchain and `rustup`. The Rust version is pinned in `rust-toolchain.toml`. On WSL2, keep the repo inside the Linux file system, not under `/mnt/c/`.

```
cargo build --release

# RAM only
target/release/emberkv-server run --ram-only --port 7000 --ram-gb 1 --max-keys 1000000

# On an SSD directory
target/release/emberkv-server format --dir /data/ember --shards 1 --shard-gb 16 --max-keys 10000000
target/release/emberkv-server run --dir /data/ember --port 7000 --ram-gb 2

# Load it
target/release/emberkv-bench mix --port 7000 --keys 100000 --get-pct 90 --seconds 10 --conns 8 --zipf 0.99
```

The server has no authentication and no encryption. Do not expose it to a network you do not trust.

## Gates

| Command | What it does | Last line when it passes |
|---|---|---|
| `scripts/check.sh` | Formatting, clippy with no warnings, all tests, the core lint | `CHECK OK` |
| `scripts/sim.sh quick` | The simulator on the regression seeds and the quick seed set | `SIM OK <n>` |
| `scripts/sim.sh full` | The full seed set of the open stage, also written to `target/sim-full.log` | `SIM OK <n>` |
| `scripts/mutants.sh all` | Applies each planted bug to a copy and expects the simulator to catch it | `MUTANTS OK <n>/<n>` |

## Layout

| Crate | Content |
|---|---|
| `emberkv-core` | The storage state machine: index, RAM segments, durable log, replay |
| `emberkv-sim` | Fake disk, reference model, scenarios, planted bugs |
| `emberkv-uring` | The `io_uring` driver |
| `emberkv-server`, `emberkv-client`, `emberkv-bench` | The programs and the client library |
| `emberkv-proto`, `emberkv-buf`, `emberkv-hash` | Protocol frames, aligned buffers, hashing |

| Document | Content |
|---|---|
| `docs/design.md` | The overall design, the reasons for it and the eight hypotheses |
| `docs/architecture.md` | Crates, types, algorithms, every processing path |
| `docs/formats.md`, `docs/protocol.md` | Every byte in RAM, on the SSD and on the network |
| `docs/invariants.md` | 24 invariants, each with an ID and a machine check |
| `docs/sim.md` | The simulator, its checking rules, planted bugs |
| `docs/decisions.md` | Every decision with its context, options and cost |
| `docs/roadmap.md`, `docs/stages/` | The stages, their tasks and acceptance criteria |
| `docs/reports/`, `docs/bugs/` | Reviews, stage closing reports with measurements, bugs with root causes |

## How it is built

The code is written by coding agents under a written process (`AGENTS.md`, `process/`), directed by one person. The rules that matter most:

- **The documents are the truth.** Code that deviates from them is fixed, or a decision `D-n` changes the document first.
- **Every change has a source:** a task `T-N.x`, a bug `BUG-n`, a decision `D-n` or a process step.
- **Machines decide what is done.** An agent never declares its own work finished; the gates do.
- **Fresh eyes review the hard tasks.** Another agent reviews them in a separate session, tries to break them, and its report is kept.
- **Bugs become tests** before they are fixed.
- **Missed hypotheses are not hidden,** and thresholds are not changed after the numbers have been seen.
- **Only generated data or public traces** are used, never code, accounts or data of any company.

To work on the repo with an agent, start from `AGENTS.md` and `process/PROMPTS.md`.

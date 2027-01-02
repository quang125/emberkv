# emberkv

[![CI](https://github.com/quang125/emberkv/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/quang125/emberkv/actions/workflows/ci.yml) [![Nightly](https://github.com/quang125/emberkv/actions/workflows/nightly.yml/badge.svg?branch=main)](https://github.com/quang125/emberkv/actions/workflows/nightly.yml) [Guide](https://quang125.github.io/emberkv/)

A single-machine key-value store that uses RAM and SSD as one system, written in Rust.

Every key belongs to one of two classes. A write to the **durable** class is acknowledged only after it is on the SSD, and it survives a crash. The **cache** class trades that guarantee for speed and may be evicted at any time. Both share the same index, the same RAM and the same network protocol.

- **A pure core.** All storage logic is a deterministic state machine (`emberkv-core`) with no I/O, clock, threads, randomness or `unsafe`. The driver around it does the real work.
- **Deterministic simulation.** The core runs against a fake disk that tears writes, drops unsynced data and crashes at any step. A failing run is reproduced from its seed.
- **Planted bugs.** Known bugs are kept as patch files (`crates/emberkv-sim/mutants/`), and a gate checks that the simulator still catches every one of them.
- **Thread per shard.** Each shard has one thread, one file (`shard-000.dat`, ...), one `io_uring` loop and one port (`port_base + shard_id`), with direct I/O, group commit, optional core pinning (`--pin`) and client-side routing (`emberkv-client`).
- **Checkpoints and warm start.** The index and segment table snapshot to disk so crash recovery replays only the log tail after the checkpoint. A clean stop (`SIGINT`/`SIGTERM`) flushes open cache buffers and writes a clean checkpoint so the next start keeps cached SSD data warm.
- **Few dependencies.** At run time the only external crates are `io-uring` and `libc`.

New here? The [guide](guide/src/introduction.md) explains the problem, the design and the testing in a few short pages, and how a team of AI agents builds the project. For every CLI flag and the client API, see [Commands and client](guide/src/usage.md).

## Status

Work in progress, not ready for real data. The project is built in ten stages; `docs/STATE.md` records stages 0 to 5 as closed and stage 6 as open. Stages 6 to 9 are all open: code from stages 6, 8 and 9 is already merged on this branch while stage 7 is not built yet.

| Stage | Scope | State on this branch |
|---|---|---|
| 0 | Workspace and gate scripts | closed (`docs/reports/stage-0-close.md`) |
| 1 | Buffers, hashing, base types, the simulator | closed (`docs/reports/stage-1-close.md`) |
| 2 | A pure-RAM cache server over the network | closed (`docs/reports/stage-2-close.md`) |
| 3 | A durable class that survives crashes, in simulation | closed (`docs/reports/stage-3-close.md`) |
| 4 | Data larger than RAM, running on real files | closed (`docs/reports/stage-4-close.md`) |
| 5 | Cache spilling to SSD | closed (`docs/reports/stage-5-close.md`) |
| 6 | Checkpoints, fast recovery, clean shutdown, warm start | open; T-6.1 to T-6.5 done (core, `ckpt` scenario, 7 planted bugs, server flags, `scripts/bench.sh h8`); T-6.6 part B (full H8 measurement) and close remain |
| 7 | The durable-class cleaner (space reclamation) | open, **not built yet** (cleaner, `cleaner`/`all` scenarios, `scripts/bench.sh h4`) |
| 8 | Multiple shards, routing client, clean stop of the store | open; T-8.1 to T-8.5 code merged (shards, `--pin`, routing client, multi-shard stop/restart, `mix`/`ycsb --threads`, `scripts/bench.sh h7`); H7 not measured yet (`docs/reports/h7.md`) |
| 9 | Workload suite, comparison with other systems, final report | open; T-9.1 `emberkv-bench` YCSB, mixed-class, open-loop and `--embedded` modes merged; discipline, `fsync-floor`, comparison runbooks and final report not done |

**Important limit:** the durable-class cleaner (stage 7) is not built yet. Overwritten and deleted durable records are not reclaimed, so a store of durable data fills up over time and then refuses durable writes with `ERR_FULL`.

The on-disk format may still change between stages without a migration path. The design makes eight measurable claims (H1 to H8 in `docs/design.md`); each gets a published result of `MET`, `MISSED` or `INCONCLUSIVE`. Only H1 (index RAM per key) is `MET` so far; no official performance measurement exists yet. See [Measurements](guide/src/measurements.md) for current hypothesis status and how to run `scripts/bench.sh`.

## Build and run

You need Linux with kernel 6.1 or later (WSL2 works for development), a C toolchain and `rustup`. The Rust version is pinned in `rust-toolchain.toml`. On WSL2, keep the repo inside the Linux file system, not under `/mnt/c/`.

```sh
cargo build --release
```

### RAM-only single shard

```sh
target/release/emberkv-server run --ram-only --port 17200 --ram-gb 0.0625 --max-keys 10000
target/release/emberkv-bench fill --port 17200 --keys 1000 --key-size 16 --value-size 64 --class cache
target/release/emberkv-bench mix --port 17200 --keys 1000 --get-pct 90 --seconds 1 --conns 4 --zipf 0.99 --key-size 16 --value-size 64 --class cache
```

### Multi-shard SSD store, clean stop and warm start

Format two shards (shard 0 listens on `17210`, shard 1 on `17211`), run with core pinning and a small checkpoint threshold, load durable keys, then run a YCSB workload and stop cleanly with `SIGTERM`:

```sh
target/release/emberkv-server format --dir target/doc-demo-2 --shards 2 --shard-gb 0.0625 --max-keys 10000
target/release/emberkv-server run --dir target/doc-demo-2 --port 17210 --ram-gb 0.125 --pin --ckpt-d0-mb 1 --ckpt-interval-s 60
target/release/emberkv-bench fill --port 17210 --keys 2000 --key-size 16 --value-size 512 --class durable
target/release/emberkv-bench ycsb --workload a --port 17210 --keys 2000 --seconds 1 --threads 4 --key-size 16 --value-size 512 --class durable
```

Sending `SIGTERM` (or `SIGINT`) drains every shard, writes a clean checkpoint and exits with status `0`. Starting the server again on the same directory loads the checkpoint and resumes warm (`recover_replayed=0`). Sending a second `SIGTERM` during shutdown exits immediately with a non-zero code (`128 + signal`) so unfinished shards recover via the crash path on the next start.

To run the measurement scripts (`h1`, `cold`, `h2`, `h3`, `h7`, `h8`), see `scripts/bench.sh` and [Measurements](guide/src/measurements.md).

The server binds `127.0.0.1` only, has no authentication and no encryption. Do not expose it to a network you do not trust. For every flag of `emberkv-server`, all `emberkv-bench` subcommands (`fill`, `stats`, `mix`, `ycsb`, `trace`, `--embedded`) and the `emberkv-client` Rust API, see [Commands and client](guide/src/usage.md).

## Gates

| Command | What it does | Last line when it passes |
|---|---|---|
| `scripts/check.sh` | Formatting, clippy with no warnings, all tests, the core and shared-state lint, planted-bug patch apply check | `CHECK OK` |
| `scripts/sim.sh quick` | 200 seeds of the default scenario (`ckpt`) and all regression seeds | `SIM OK <n>` |
| `scripts/sim.sh full` | The full seed set of the open stage, also written to `target/sim-full.log` | `SIM OK <n>` |
| `scripts/mutants.sh all` | Applies each of the 31 planted bugs to a copy and expects the simulator to catch it | `MUTANTS OK <n>/<n>` |

GitHub Actions runs the same scripts: `.github/workflows/ci.yml` runs `check.sh` and `sim.sh quick` on every push and pull request; `.github/workflows/nightly.yml` runs 2,000 fresh seeds per night for seven shard scenarios (`durable-basic`, `cache-ram`, `cold-read`, `cache-ssd`, `burst`, `burst-fast`, `ckpt`) plus `scripts/mutants.sh all`; `.github/workflows/sim-full.yml` splits stage-closing seed ranges across up to 20 runners.

## Layout

| Crate | Content |
|---|---|
| `emberkv-core` | Pure storage state machine: index, RAM segments, durable log, cache streams, checkpoints, recovery, clean drain |
| `emberkv-sim` | Fake disk, reference model, scenarios, planted bugs |
| `emberkv-uring` | The `io_uring` driver, safe `libc` wrappers (`sys`), shared shard-directory open/lock/check helpers (`store`) |
| `emberkv-server` | Multi-shard server binary (`format` and `run`) |
| `emberkv-client` | Synchronous Rust client library with `HELLO` discovery, key routing and multi-shard pipelining |
| `emberkv-bench` | Load generator (`fill`, `stats`, `mix`, `ycsb`, `trace`, plus `--embedded` in-process mode) |
| `emberkv-proto`, `emberkv-buf`, `emberkv-hash` | Protocol frames, 4096-byte aligned buffers and CPU CRC32C dispatch, hand-written XXH64 and CRC32C |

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
- **Only generated data or public traces** are used, never code or data of any company.

To work on the repo with an agent, start from `AGENTS.md` and `process/PROMPTS.md`.

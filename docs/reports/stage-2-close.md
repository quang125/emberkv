# Stage 2 close

- **Last commit:** `2c9c5ba` (before the commit `stage-2: close`)
- **Date:** 2026-12-25

## Tasks
| Task | Commit | Review |
|---|---|---|
| T-2.1 | `9c65e18` | PASS at round 2 |
| T-2.2 | `5bae23d` | PASS at round 3 |
| T-2.3 | `e85ae93` | not needed |
| T-2.4 | `c7252b3` | PASS at round 2; the v6 update part PASS |
| T-2.5 | `094beeb` | PASS at round 1 |
| T-2.6 | `1e1bb83` | PASS at round 1 |
| T-2.7 | `52800a1` | PASS at round 2 |
| T-2.8 | `78cb432` | PASS at round 2 |
| T-2.9 | `cd07ffc` | PASS at round 2 |
| T-2.10 | `67a734c` | not needed |
| T-2.11 | `9e94484` | not needed |

## Gates
Full simulation, planted bugs and H1 ran at `cf5ef46`. Afterwards `stage/2` only changed one server test file (`crates/emberkv-server/tests/ram_only.rs`), and `check.sh` was rerun at `2c9c5ba`.

| Gate | Command | Result (last line of the command) |
|---|---|---|
| Quick check | `scripts/check.sh` | `CHECK OK` |
| Full simulation | `scripts/sim.sh full` (`sim-full: 20000 cache-ram`) | `SIM OK 20000` (1,182 seconds) |
| Planted bugs | `scripts/mutants.sh all` | `MUTANTS OK 4/4` |
| Lint self-test | `scripts/lint-core.sh --self-test` | `LINT SELF-TEST OK` |

## Measurements
Machine: AMD Ryzen AI 9 365 (20 logical CPUs), 13.8 GB RAM, WSL2, kernel 6.18.58.1, release build.

| Hypothesis | Threshold | Measured | Result |
|---|---|---|---|
| H1: RAM for the index per key, a store with enough `max_keys` = 10,000,000 keys | not larger than 13 bytes | `index_bytes=128665344`, `index_used_slots=10000000`, 12.8665 bytes | MET |

`emberkv-bench mix --keys 1000000 --get-pct 90 --seconds 30 --conns 16 --zipf 0.99`:

| `ops_per_s` | `p50_us` | `p99_us` | `p999_us` |
|---|---|---|---|
| 33226 | 461.8 | 755.7 | 1069.1 |

This Zipf result was measured with unscrambled ranks (hot keys adjacent) and is not comparable with later ones (`review-measurement.md`).

Throughput is lower than the spec's 100,000 milestone, so it was investigated. The server spends about 50 microseconds in the kernel and 3 microseconds in project code per operation. A single-thread echo server on the same machine (`poll`, `read`, `write`, 40-byte frames, no emberkv code) reached 34,675 operations per second with 16 connections, measured right after `mix`. So the limit is the TCP loopback of WSL2, not the driver. Batched sending (`fill`): 1,000,000 PUTs in 2.47 seconds, about 400,000 commands per second. This needs re-measuring on native Linux running directly on the machine.

## Deviations from the documents
- D-22: `Index::insert` returns `Result<(), IndexFull>`; PUT inserts the slot with a placeholder address before writing the record (`architecture.md` section 9.2 was updated accordingly).
- D-23: frames the driver answers itself also count toward the burst-send limit.
- `Driver::local_addr` was added to the T-2.8 contract (recorded in `docs/STATE.md`).
- `ERR_FULL` cannot occur in a scenario with only cache classes: `tick` always pushes enough room after each event. The urgent-push path is run in `crates/emberkv-sim/tests/stage2_burst.rs`; `ERR_FULL` is covered by the core's unit tests.
- The server listens on `127.0.0.1` because the spec gives no address. `emberkv-bench` gained a subcommand `stats` so `bench.sh` can read the counters.
- When pushing urgently, a hot record with no room left in `RAM_HOT` is dropped. This is correct per `architecture.md` section 8.1, but a burst of PUTs can drop a whole segment of records being read.

## Bugs of the stage
| Bug | Status | Invariant |
|---|---|---|
| (none) | | |

Two bugs were fixed in review of T-2.9, before merge: a connection was closed when the kernel cancelled one send while signals came in a rapid burst; a connection that had just been accepted was not closed when the driver was cancelled. The server's tests once failed at random because a child process inherited the port of another test; fixed in `2c9c5ba`.

## Core files to reread
- `crates/emberkv-core/src/ops.rs`: the order of the PUT steps and the table of candidate handling.
- `crates/emberkv-core/src/ram.rs`: pushing new regions out, the hot region, and urgent push.
- `crates/emberkv-core/src/check.rs`: what is checked for INV-7, INV-8, INV-15.
- `crates/emberkv-uring/src/driver.rs`: the `unsafe` blocks, buffer lifetimes, and the shutdown sequence.

## Carried to the next stage
- The PUT placeholder address lives in segment 0. From stage 3, segment 0 is a real SSD segment; safety relies only on no record being as short as `REC_ALIGN`.
- A client that closes while it still owes replies is detected only when a reply is sent. This matters when a command has to wait for the SSD.
- `check_ram_budget` counts only RAM segments; T-3.3 must also count the D0 images.
- T-3.1 and T-3.2 were finished on their task branch before stage 2 closed.
- Who confirms the close: the human. The user authorized closing the stage without waiting (see session memory); the user reads this report later.

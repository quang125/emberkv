# Testing by simulation

Crash bugs hide in rare timing. Ordinary tests seldom reach them, and a failure on real hardware can rarely be repeated. emberkv follows the approach known from systems such as TigerBeetle: run the real core in a simulated world and make bad things happen often.

## The simulated world

Everything random comes from one seed: the commands, the timing, the faults.

- **The disk** remembers which writes are durable. On a crash, each write that was not synced is lost, kept, cut short or torn with holes, in pieces of 512 bytes.
- **Time** is a number the simulator moves forward.
- **A reference model** knows for each key which values are allowed. After a crash an acknowledged write must be there, and a write without a reply may or may not be.
- **24 invariants** describe what must always hold, for example "at most one slot per key" or "a block is never overwritten within a run". Most are checked by the simulator, the others by the lint or by tests. A few belong to stages that are not built yet.

The first 1,000 seeds of a run are executed twice and must give the same digest, which proves that a run depends on nothing but its seed. A failure is reported with its seed and step, so it can be replayed exactly.

## Does the simulator catch anything?

A test suite that never fails proves little, so the project tests its tests. Known bugs are stored as patch files, such as "reply before the sync" or "accept a record with a gap before it". `scripts/mutants.sh` applies each one to a copy and requires the simulator to find it, with the expected invariant.

Reviewers do the same by hand: they plant bugs of their own and report which survive. Several tests in the repository exist because a reviewer's bug got through.

## The gates

| Gate | What it runs |
|---|---|
| `scripts/check.sh` | Format (`cargo fmt`), clippy with no warnings, all workspace unit and integration tests, the core and shared-state lint (`scripts/lint-core.sh`), and checking that all 31 planted-bug patches still apply |
| `scripts/sim.sh quick` | 200 seeds of the default scenario (`ckpt`) plus all regression seeds, on every change |
| `scripts/sim.sh full` | The full seed set of the open stage when it closes: 120,000 seeds in stage 3 (`docs/reports/stage-3-close.md`), 180,000 in stage 4 (`docs/reports/stage-4-close.md`), 160,000 in stage 5 (`docs/reports/stage-5-close.md`) |
| `scripts/mutants.sh all` | All 31 planted bugs (`crates/emberkv-sim/mutants/`: 4 for T-2.6, 6 for T-3.5, 6 for T-4.4, 8 for T-5.5, 7 for T-6.5) |
| Kill tests | A real server on real files, killed with `kill -9` under write load, then checked for lost durable keys: 200 rounds on 1 shard (`docs/reports/stage-4-close.md`) and 100 rounds on 4 shards (`crates/emberkv-server/tests/store.rs`, marked `#[ignore]`) |

## Scenarios

`emberkv-sim` currently defines 13 scenarios (`SCENARIOS` in `crates/emberkv-sim/src/scenario.rs`):

- **7 shard scenarios:** `cache-ram`, `durable-basic`, `cold-read`, `burst`, `burst-fast`, `cache-ssd`, and `ckpt` (default, added in T-6.5).
- **6 stage-1 toy scenarios:** `toy`, `toy-StaleRead`, `toy-WrongKey`, `toy-AckBeforeSync`, `toy-IgnoreTtl`, and `toy-NonDeterministic`.

The stage-7 scenarios (`cleaner` and `all`) are not added yet.

## GitHub Actions

Three simulation and build workflows run the same scripts as local development (decision D-29):

- **CI** (`.github/workflows/ci.yml`): runs `scripts/check.sh` and `scripts/sim.sh quick` on every push and pull request.
- **Nightly** (`.github/workflows/nightly.yml`): runs once a night on `main` with 2,000 seeds per scenario from a fresh seed range that no earlier night has used, across six shard scenarios (`durable-basic`, `cache-ram`, `cold-read`, `cache-ssd`, `burst`, `burst-fast`), plus `scripts/mutants.sh all`. (`ckpt` is the default for `sim.sh quick` and is not yet in the nightly matrix.)
- **Full simulation** (`.github/workflows/sim-full.yml`): started manually when closing a stage to split a large seed range across up to 20 runners.

The kill tests cover process crashes only. Power loss is covered by the simulation until there is a machine to pull the plug on.

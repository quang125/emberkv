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
| `check.sh` | Format, clippy without warnings, about 1,040 tests, the core lint |
| `sim.sh quick` | Regression seeds plus 200 seeds, on every change |
| `sim.sh full` | The full seed set of the stage when it closes: 120,000 seeds in stage 3, 180,000 in stage 4, 160,000 in stage 5 |
| `mutants.sh all` | All planted bugs |
| Kill test | A real server on a real file, killed with `kill -9` 200 times under write load, then checked for lost keys |

The kill test covers process crashes only. Power loss is covered by the simulation until there is a machine to pull the plug on.

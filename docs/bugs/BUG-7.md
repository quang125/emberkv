# BUG-7: Durable writes were refused while SSD space could be reclaimed

- **Status:** OPEN pending the H4 pilots and simulation gates.
- **Found by:** The H4 pilots after BUG-6, with 2 GiB of SSD space, 0.5 GiB of RAM and a 75% fill.
- **Symptom:** The overwrite phase returned `ERR_FULL` with live data at the target fill. The first refusal at 32 connections came with the free count at `RESERVE_PUT` (44), with 54 swept segments pending for Zipf or 16 for uniform. At eight connections, uniform had 17 segments pending.
- **Root cause:** The client could consume free segments faster than the cleaner and checkpoint returned them. After the fill, a checkpoint had yet to cover the sealed D0 segments. The first space-triggered checkpoint started with only 74 free segments, leaving little headroom for the cleaner.
- **Fix:** D-42 parks durable writes at their reserve while reclamation can help. Parked writes keep their per-key order without holding the key lock or taking an LSN. A checkpoint can start at `LOW_WATER` to let the cleaner begin, or when queued writes have exhausted the work the cleaner can do before a checkpoint. Writes still receive a finite `ERR_FULL` if reclamation cannot make room. INV-6, INV-22 and INV-23 cover ordering, completion and replies.

## H4 pilots

Each pilot overwrites one SSD capacity after filling 75%. The table gives
`ERR_FULL` counts for incomplete runs and total write amplification for completed
runs. The before measurements were taken after BUG-6.

| Connections | Distribution | Before D-42 | After D-42 |
|---:|---|---|---|
| 8 | Zipf 0.99 | Complete, WAF 3.51 | Repeat running |
| 8 | Uniform | Incomplete, 8 refusals | Repeat running |
| 32 | Zipf 0.99 | Incomplete, 32 refusals | 0 refusals, WAF 2.6378 |
| 32 | Uniform | Incomplete, 32 refusals | 0 refusals, WAF 4.1820 |

The 32-connection runs each completed 2,003,250 overwrites. Both reported zero
`space_waits`. The early checkpoint gave reclamation enough headroom in these
pilots. The seeded regression requires actual waits in addition to zero
refusals.

```sh
H4_SHARD_GB=2 H4_RAM_GB=0.5 H4_OVERWRITE_MULT=1 H4_CONNS=32 H4_DIR=/data/work/bp/h4 scripts/bench.sh h4
```

## Regression coverage

- `reclaim_tests.rs` covers admission after reclaim, a genuinely full live
  store, finite refusal after unproductive checkpoints, cold verification,
  request order, no timer spin while waiting for I/O, connection close,
  shutdown, and crash recovery with parked writes.
- `cstream.rs` covers a parked PUT while cache eviction can make space,
  before the eviction starts and while its read is in flight.
- `stage3_runner.rs` preserves the durable-basic coverage of the reserve. The
  24-segment stores in the regular workload park at the reserve and reclaim
  space. An 18-segment variant demonstrates an SSD refusal under the same live
  workload.
- `stage4_runner.rs` and `stage6_runner.rs` keep exact digest and counter
  checks. Removing the new STATS line recovered the old digests except where
  reclamation changed. Disabling row d2 recovered both changed `cache-ssd`
  digests. In `durable-basic` seed 1, the 24-segment store completed 44
  checkpoints instead of 43 and crashed once during a checkpoint sync.
- `stage7_space.rs` fills a simulated SSD and overwrites it with concurrent
  requests. It requires parked writes, zero SSD refusals, exact replies in
  per-key order, and structural invariants. Its release seed gate can be run
  with `cargo test --release -p emberkv-sim --test stage7_space space_wait_seeds -- --ignored --nocapture`.

The workspace check passed, including Clippy with `-D warnings`, all workspace
tests, the core lint, and mutant patch applicability. The release simulator's
three pinned regressions also passed.

# Review T-4.2

- **Commit:** `98e5a52` (T-4.2). Scope `git show 98e5a52`; T-4.1 (`413baa7`) was read only where T-4.2 depends on it.
- **Gates rerun:** not rerun, as requested (the author ran them).
- **Verdict:** PASS. No `BLOCK`.

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to verify / reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX (test) | `crates/emberkv-core/src/recover.rs`, `walk`, the `Ok(false)` branch | No test holds the rule "each D0 segment is re-read at most once" when the walk has stopped to wait for a verification `Read`. The code is correct now. | Planted bug D: add `r.reread = false` when setting `paused`. It survives the unit tests, `stage3_recover`, `stage4_verify`, `stage4_get`, 1,000 `durable-basic` seeds and 1,000 of my random-test seeds. Proposed test 1 catches it (`read_retries` is 2 instead of 1). |
| 2 | SHOULD FIX (test) | `recover.rs`, `apply` | The contract requires checking `REPLAY_READS_MAX` before updating the counters, but only `recover_replayed` is tested, not the segment counters. `check_records` also does not compare `rec_total` with the number of records when the segment still has its image (`skip_cold` does compare). The code is correct now. | Planted bug F: call `segs.replayed` before the limit check. It survives everything in item 1; the final segment's `rec_total` becomes 1,145 instead of 701. Proposed test 2 catches it. |
| 3 | NOTE (document, a `D-n` needed if changed) | `architecture.md` section 9.3, last three rules; `ops.rs`, `verify_read_done` | When a candidate matching the key exists, under INV-8 the failed candidate is a different key, yet its slot is still removed when the matching copy is cold. When the matching copy is in RAM, the slot is kept. Consequence: a different key, confirmed, returns `NOT_FOUND` instead of keeping the slot (GET can read it again, or `ERR_CORRUPT`). This happens only when two reads fail. The code follows the contract. Proposal: keep the slot in both cases. | Two keys with the same tag, both cold; PUT key 2, both reads of key 1 fail: GET key 1 returns `NOT_FOUND`, and reopening the store brings the old value back. Same failure with the matching copy in RAM: the value remains. Run. |
| 4 | NOTE | `check.rs`, `check_waiting_writes`, `verify_reads_counted` | The new check reports `INV-17`, but INV-17 is about commit and `SyncDone`, not about the number of verification reads. The `Pending::Replay` branch never has any effect, because `check_invariants` returns `Ok` at once while the shard is not yet open. During opening, the number of in-flight `Read`s is checked only by the test harness. | Read the code. |
| 5 | NOTE (for stage 6) | `recover.rs`, `replay_segment`; `segtab.rs`, `drop_image` | If the first segment of the chain receives no records, `durable < fill`, so `drop_image` returns `false`, and the store goes `Fatal` if the chain continues. This cannot be reached at this stage: LSN 1 is always in the first segment. When the replay starting point comes from a checkpoint, it may lie after the last record of a segment. | Read the code; not yet reproducible at this stage. |

### Proposed tests

1. `with_history(b"k", [put 1, put 2])`; write garbage into the block right after `fill` of segment 1; the first read of segment 1 returns an error; complete everything except the last verification `Read`, then complete that too. Require `Ready` and `read_retries == 1`.
2. `overwritten(700)`; `hold_records()` until exactly `REPLAY_READS_MAX` reads are in flight; `settle()`. Require `rec_total == last_lsn - first_lsn + 1` in every segment that has records. Or add this comparison to `check_records`.

## Points checked closely

- **Asynchronous replay:** the walk stops before a record that has a held lock and changes nothing. `paused` always comes with at least one verification `Read` in flight, so there is no hang; when no `Read` is in flight, the limit does not apply. `end_replay` runs only when `verify_reads == 0`, so the superblock and `Ready` come after every install. `epoch`, `prev_epoch` and `next_lsn` are updated when a record is received and do not depend on `Read`. D-25 still gives `Fatal` before any write.
- **Durable PUT and DELETE on cold keys:** `finish_durable` requires both `committed` and `Done`, and removes the operation from the table before installing, so the install, reply and lock release each happen exactly once. A read error does not break the command. A full index at install time is `Fatal`, per D-22.
- **Damaged candidate next to a matching copy in RAM:** the author's decision is correct under the contract and INV-8. The slot changes only through `replace`, so the damaged copy cannot be an old copy of the same key; no second slot is left behind, and no key is lost.
- **Slot or segment moving between submit and `ReadDone`:** the lock holds the slots; at this stage no D0 segment is reclaimed. `IoId`s that are old are ignored.
- **Checks and rewritten tests:** no weakening found. `a_chain_longer_than_ram_opens_with_every_key` is stronger than the old version. `stage4_get.rs` only adds two counter names.
- **Planted bug `T-3.5-d`:** still the old one, installing a slot before the record is durable. `find_in_ram` is called again because `old` is no longer a variable at that point. Checked by eye, not rerun.

## What was checked

- **Own random test** on the real `Shard` and `SimDisk`: 2,500 seeds, 15,829 crashes (including during opening), 1.99 million durable commands confirmed, 0.51 million GETs, 268,629 verification reads, 45,830 transient read failures, 812 failed `Sync`s. Duplicate-tag keys, TTL, closed connections, `Shutdown`, `Trim` with no effect, four completion-order patterns. No violations. The first run (6,000 seeds) reported 345 failing seeds; every one I looked at came from the test harness injecting errors into the second read of a segment, which is outside the error model. After fixing the harness, seeds 0 to 2,499 were rerun and the failures disappeared.
- **8 planted bugs of mine** (each: a unit test, three test files, 1,000 `durable-basic` seeds, 1,000 seeds of its own test):

| Bug | Description | Result |
|---|---|---|
| A | `span` is 0 in `Pending::Replay` | caught |
| B | finish as soon as a match is seen, without waiting for the remaining `Read` | caught |
| C | `prev_epoch` not updated while a `Read` is still in flight | only `durable-basic` catches it (seed 50, INV-6) |
| D | forget `reread` when pausing | **survived** (finding 1) |
| E | drop D-25 while a `Read` is still in flight | only `stage4_verify` catches it |
| F | count a record into the segment before the limit check | **survived** (finding 2) |
| G | an expired record waiting to be installed is treated as alive | only `stage4_verify` catches it |
| H | a candidate with a different key clears `found` | caught |

## Not checked

- `ERR_FULL` and a full index: my random test never reached either; only code reading and the existing tests.
- Two consecutive read failures are not in my random test; relies on the author's unit tests and a manual test (finding 3).
- Pushing the D0 image out while the store is running (T-4.3) is not yet implemented, so cold candidates appear only when the store is reopened.

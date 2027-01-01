# Invariants

An invariant is something that must always hold. Each invariant has a fixed ID, a machine check, and the stage from which it is in force. Adding, changing, or relaxing an invariant needs a `D-n`. There are currently 24 invariants, INV-1 to INV-24.

The "Checked by" column uses these terms: **model** (compare answers with the reference model, `sim.md` sections 6.1 to 6.3 and 6.7), **structure** (`check_invariants` and `check_quick`, `sim.md` section 6.4), **fake disk** (`SimDisk` checks itself and `Runner` checks disk contents, `sim.md` section 3), **deterministic** (each seed runs twice and gives the same `digest`, `sim.md` section 6.5), **complete replies** (`sim.md` section 6.6), **lint** (`scripts/lint-core.sh`), **test** (unit test or integration test).

## Group A: what the user sees

| ID | Invariant | Checked by | From stage |
|---|---|---|---|
| INV-1 | Every durable-class PUT or DELETE that has returned `OK` is still in effect after any crash and recovery | model | 3 |
| INV-2 | GET never returns the value of a different key or of a different class | model | 2 |
| INV-3 | GET never returns a version older than the newest version that reached the shard before it on the same key | model | 2 |
| INV-4 | When the store reopens through the crash recovery path, every cache-class key is `NOT_FOUND` until it is written again | model | 3 |
| INV-5 | GET never returns a record that has expired by the store's time (`architecture.md` section 4.1) | model | 2 |
| INV-6 | Commands on the same key take effect in the order they arrived. After a crash, the state of each durable key is the result of the latest acknowledged command or of a command that arrived after it | model: reports when GET returns the value of a write that arrived after it, or when the post-crash state matches no permitted write (for example the value of a command that received an error code) | 2 for the GET part, 3 for the post-crash part |
| INV-22 | Each request that is valid at the framing level receives exactly one response, unless the connection closes first. This includes durable commands parked for space during operation or shutdown (D-42, `architecture.md` section 7.2) | complete replies (`sim.md` section 6.6) | 2 |
| INV-23 | The shard returns an error code only in the circumstances where it is allowed, and each command receives the kind of reply that belongs to it (`sim.md` section 6.7) | model, structure (from stage 4) | 2 |

## Group B: internal structure

| ID | Invariant | Checked by | From stage |
|---|---|---|---|
| INV-7 | Each non-empty slot points to a valid record whose hash falls in the correct bucket, with the correct tag and the correct class of the slot, and its segment is not in state `Free` or `Reserved` | structure | 2 |
| INV-8 | No two slots point to records of the same (class, key) | structure | 2 |
| INV-9 | The original of every hot copy that a slot points to exists, is valid, has the same key, and is in a segment that has not been returned (only the durable class has hot copies) | structure | 4 |
| INV-15 | The number of RAM segments in use does not exceed `ram_segs` (counting rules in `architecture.md` section 8.1) | structure | 2 |
| INV-16 | The number of SSD segments in use does not exceed `ssd_segs`; the reserve levels in `architecture.md` section 7.2 are respected | structure: every SSD segment in use has `free_at_alloc > reserve_at_alloc`, two fields of `SegMeta` written at allocation (the number of free segments, and the reserve level that applies to its stream: CKPT is 0; D1, D2 are `RESERVE_CKPT`; D0 is `RESERVE_CLEAN`; stream C is `RESERVE_CACHE`) | 3 |
| INV-18 | The record that a durable-class slot points to (going through `home` if it is a hot copy) always has an fsynced copy, with the same key and the same `lsn`, in a segment that has not been reused | structure | 3 |
| INV-21 | The shard rejects every key that does not belong to it with `ERR_WRONG_SHARD` | test | 8 |
| INV-24 | While a per-key lock is held, only the operation holding the lock may change, remove, or move the slots that belong to that lock | structure: for every operation holding a lock, every candidate address it remembers (`cur` of `GetCold`; `found`, `damaged` and `old` of `Verify`) still has a slot belonging to that lock pointing to it | 4 |

## Group C: disk and durability

| ID | Invariant | Checked by | From stage |
|---|---|---|---|
| INV-10 | Within one run (from open to stop or crash), a block in the segment region of the file (offset from `SEG_BASE`) that has had a write submitted must not have a write submitted again until its segment is returned (`Trim`). The superblock region may be rewritten freely | fake disk | 3 |
| INV-11 | The LSNs of consecutive records in the D0 chain increase by exactly 1 and `epoch` does not decrease; `ckpt_lsn <= install_mark <= durable_lsn < next_lsn`; the segment after the open D0 segment is in state `Reserved`; every D0 segment from the replay segment onward is not in `PendingFree` or `Free` | structure, test | 3 (`install_mark` exists from stage 6) |
| INV-12 | Within one run, a D0, D1, or D2 segment leaves state `Sealed` only through the sweep procedure; it enters `PendingFree` only when its `last_lsn` is not greater than the `ckpt_lsn` of the most recent durable checkpoint; no slot and no `home` points into a `PendingFree` segment; and it may be reused only after a durable checkpoint that began after it entered `PendingFree` (durable: both superblock copies name it, D-38) | structure | 7 |
| INV-17 | Each shard has at most one commit in flight. A durable command may return `OK` only after a `SyncDone` that covers its LSN | structure, model | 3 |
| INV-19 | There is always at least one valid superblock on disk. A checkpoint takes effect only after both superblock copies pointing to it have been fsynced, one at a time (D-38) | fake disk (before each crash and after each `SyncDone`, `Runner` decodes the two superblocks on the durable part and requires at least one to be valid; the machine emitting `Fatal` during reopen, after a crash or after a clean shutdown, is also a violation), model | 3 for the first clause, 6 for the second |
| INV-20 | After a warm start, the superblock with `clean = 0` is fsynced before the shard accepts requests | structure, model | 6 |

## Group D: properties of the code

| ID | Invariant | Checked by | From stage |
|---|---|---|---|
| INV-13 | With the same configuration and the same sequence of events, the core emits the same sequence of actions, identical byte for byte | deterministic (`sim.md` section 6.5) | 1 |
| INV-14 | `emberkv-core` does not use `std::fs`, `std::net`, `std::thread`, `std::time::Instant`, `std::time::SystemTime`, `std::collections::HashMap`, `std::collections::HashSet`, or `rand`, and has no `unsafe` | lint | 0 |

## What is not an invariant

Listed so that nobody tries to protect them:

- The cache class does not promise to keep any record. A cache key may disappear at any time, even right after a PUT returns `OK`.
- `rec_live` of a D0, D1 or D2 segment and the counters in `Stats` need not be exact. `rec_live` of a cache segment is exact.
- The order of replies across different keys on one connection is not guaranteed.
- When the system clock is turned back between two runs, the store's time stays at `wall_floor` until the real clock passes it. `wall_floor` on disk is updated only when the superblock is written, so a record that expired between the last superblock write and the crash may come back to life after a clock rollback.

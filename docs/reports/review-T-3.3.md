# Review T-3.3 and T-3.4

- **Commit:** `3701bb6` (T-3.3), `2eaf176` (T-3.4). Scope `git diff 93694fb..2eaf176`.
- **Gates rerun:** not rerun, as requested (the author ran them).
- **Verdict:** T-3.3 PASS. T-3.4 PASS. No `BLOCK`.

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX (T-3.4, fix in the document first) | [recover.rs:381](crates/emberkv-core/src/recover.rs:381), [recover.rs:438](crates/emberkv-core/src/recover.rs:438), [formats.md 7.6](docs/formats.md:233) | A real break in the middle of the log is taken as the end of the log. All confirmed data after it is lost, the shard still goes to `Ready`, no `Fatal`, and no counter increases. Right after that, `Trim` deletes the segments behind it and overwrites the tail, so even fixing the break later cannot recover the data. The code does what the document says (`formats.md` 7.6 step 3; `architecture.md` 13.2 "read error when replaying D0" and section 18), and `sim.md` section 9 states clearly that this error is outside the model, so it is not a `BLOCK`. But it can be told apart from a torn write, costs no I/O and does not change the format: see "Proposal for finding 1". A `D-n` is needed because the rule in 7.6 changes. | 1,100 durable PUTs returned `OK`, value of 100 bytes, one commit per command; flip 1 bit, then reopen. Flip in the first part of segment 0: 0 records remain. In block 100 of segment 0: 100 remain. In the first part of segment 1: 256 remain. Then flip the bit back and open again: only 256 to 512 records come back. Run. |
| 2 | NOTE (T-3.4) | [recover.rs:138](crates/emberkv-core/src/recover.rs:138) | A read region that comes back entirely as byte 0 is treated as empty and is not read again (as 13.2 requires). If the first read returns 0 by mistake for one block, the log is cut there as in finding 1, even though the disk is fine. The error model in `sim.md` section 4 includes only bit flips and read errors, so this is outside the scope. The check in finding 1 catches most of it: when it reports and the segment has not been reread, it rereads; if it still reports, `Fatal`. | Random test, change a 512-byte part of the first read to 0: fails in 3 of 18 seed groups (for example seed 4567). Without this error, 0 failures. |
| 3 | NOTE (T-3.3) | [ops.rs:862](crates/emberkv-core/src/ops.rs:862), [decisions.md D-22](docs/decisions.md:179) | A full index during the install step is `Fatal`, with no reply. This is correct: the record is already durable, so neither `OK` nor `ERR_FULL` would be right. Normal load does not reach it: the limit is 2^32 - 1 overflow buckets, 256 GiB of index for one shard. But D-22 and section 9.3 step 4 do not mention this case. If the index is full of durable keys, reopening is also `Fatal` forever, because replay hits that same record again. A sentence should be added to D-22; to block it fully, `index_has_room` would also count the new PUT inserts waiting for commit. | The existing test `a_slot_lost_during_the_commit_is_fatal_and_not_a_false_reply` (the index limit is lowered). The number 256 GiB is calculated from `OVF_BUCKETS_MAX`. |
| 4 | NOTE (T-3.3) | [stats.rs](crates/emberkv-core/src/stats.rs), [stage-3.md:153](docs/stages/stage-3.md:153) | The "Files touched" of T-3.3 is missing `stats.rs`, although the Contract requires adding counters; that of T-3.4 is missing `check.rs`, `stats.rs`, `lib.rs`. The commits do not mention it. Only the list in the spec needs fixing. | `git show --stat 3701bb6 2eaf176`. |

### Proposal for finding 1

Seeing one record with a higher `lsn` is **not** enough to conclude anything: a torn batch with holes leaves exactly such records, with the same epoch, and the first batch of the next run does too, with a higher epoch.

The sufficient sign is the **boundary between two batches**. Within one batch, the records in the same segment lie next to each other. If record `L` ends in the middle of a block, and `L + 1` with the same epoch starts at the beginning of the next block, then the two records belong to two batches. The later batch is submitted only after `SyncDone` of the earlier one (INV-17), so every LSN up to `L` is durable. If `L >= want` when the chain ends, durable data is missing: reread the segment if not yet done, and if it still fails, `Fatal` before the superblock is written.

The check runs at the start of `end_replay`, on the two buffers already in RAM (the last segment of the chain and the next segment just read): from offset 64 and from each block start, walk the adjacent records with consecutive LSNs and the same epoch, then look at the record at the start of the next block. About 30 lines.

The prototype of this was tried (without the reread step before `Fatal`):

- False alarms: 0 in 2,000 random seeds, 10,951 crashes plus 5,653 crashes around opening, with batches spanning two segments and `Trim` having no effect.
- Caught 11 of 12 single-bit flips (three value sizes, four positions). The miss happens when all records are exactly one block long, so there is no padding to act as a marker.
- Not caught when there is no batch boundary in the two segments after the break, for example a break in the second-to-last batch.

To cover the rest, the format must change: write `next_lsn` at opening into the reserved part of the superblock, and write the distance from `first_lsn` to `durable_lsn` at segment opening into the 4 reserved bytes of the D0 segment header. This can wait.

## Points checked closely

- **Order of append, write, sync, install, reply:** the `Reply` `OK` is produced only by `finish_durable`, and this runs only for LSNs not greater than `durable_lsn` after `SyncDone`. The lock is held from append until after the reply; the queue runs in arrival order and stops when an operation holds the lock. A command is taken out of the queue only if its LSN is greater than the `durable_lsn` being processed, so it is never answered early.
- **Write or sync error:** `Fatal`, moves to `Stopped`, and no further action follows. A batch that was written but not synced is not acknowledged.
- **`ERR_FULL`:** every refusal condition (reserve level, index room, RAM) is checked before append. With the two thresholds `RESERVE_PUT` and `RESERVE_DELETE`, `reserve_ssd` of D0 cannot fail after the push has started, so no refused command has already pushed cache data away.
- **Placeholder address:** segment 0 is now the real D0 segment, but offset `SEG_SIZE - 8` can never be the start of a record. The placeholder slot does not live across a call, and no step in between edits `rec_live` or reads a record through it.
- **Superblock and `Trim`:** nothing is written before the new superblock. `Ready` and `Trim` come only after its `SyncDone`. The new superblock always goes to the slot not currently selected. `Trim` covers only `Free` segments, that is, segments outside the chain and not reserved.
- **Data read but not yet durable** (process dies, machine does not lose power): the `Sync` of the superblock before `Ready` also covers it.

## What was checked

- **Random crashes on the real `Shard` and `SimDisk`** (temporary test, control and model written separately). There are PUT, DELETE, TTL, GET in both classes on 11 keys, with 3 pairs sharing (bucket, tag); `nbuckets` of 1, 2 or 64; I/O completing in random order; closed connections; `Shutdown` in the middle of a commit; `Write` and `Sync` errors; read errors and bit flips on the first read when opening; crashes while opening and double crashes; `Trim` with no effect; five fates.
  - Result: 7,600 seeds, 41,779 crashes, plus 21,816 crashes around opening, 8.57 million durable commands confirmed, 16,347 batches spanning two segments, 4,285 write errors. No violations within the error model of `sim.md`.
  - 1,894 runs ended with RAM using at least 31 of 32 segments, and those stores reopen correctly. Millions of `ERR_FULL` because SSD or RAM ran out: no refused value ever came back.
  - The model compares each key with the set of allowed states (the last confirmed command or any command that comes after it), requires exactly one reply per command in the right order per key, and requires the cache class to be empty after reopening. `check_quick` runs after each round (less often on heavy seeds), `check_invariants` periodically.
- **8 mutants**, all caught by existing tests: removing the `epoch` check; not removing the image tail; not recording the epoch of a dropped record; `Ready` before the `Sync` of the superblock; entering the next segment without requiring its first record; not holding the lock; not jumping to the next block after a torn spot; ignoring an error from `SyncDone`. My random test caught 5 of them; removing the `epoch` check showed up only in 2 of 16 groups of 800 seeds, matching the warning in the spec about `T-3.5-f`.
- **Acceptance:** T-3.3 items 1 to 16 and T-3.4 items 1 to 25 each have a matching test (checked by comments and test names, not by running each one separately).
- **R4 and D-21 by eye:** the new code has no I/O, clock, random numbers or threads.

## Not checked

- A superblock that is the newest one but corrupt, after a record from that run was already written: not in the random test; relies only on the existing test for acceptance 17.
- A store reopened with a smaller `ram_segs` than last time: only code reading and the existing tests; `Fatal` and no write.
- The `durable-basic` scenario and the planted bugs of T-3.5 are not on this branch yet.

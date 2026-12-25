# Stage 6: Checkpoint, fast recovery, graceful shutdown

Spec status: DRAFT. When the stage opens, the agent adds "Files touched" and "Contract" for each task.

## Goal

Recovery time is no longer proportional to the whole history of D0: the index is snapshotted to the SSD periodically, and recovery replays only the part of D0 from the checkpoint's replay point. A graceful shutdown keeps the part of the cache that is already on the SSD.

## Scope

- In: the install mark, writing a checkpoint, starting from a checkpoint, graceful shutdown, warm start, crashes at each checkpoint step in the simulation, the H8 measurement.
- Out: the cleaner (the "returned" set in step 3 of the checkpoint is always empty in this stage, and the fourth trigger condition in `architecture.md` section 12.1 has no effect yet), a checkpoint that writes only changed pages.

The counters marked "From stage 6" in the table in `architecture.md` section 19 are added in this stage, in the first task that uses them.

Configuration changes in this stage: the three fields `ckpt_d0_bytes`, `ckpt_max_interval_s` and `ckpt_pages_per_tick` of `ShardConfig` (`architecture.md` section 4.1) take effect, with defaults `CKPT_D0_BYTES`, `CKPT_MAX_INTERVAL_S` and `CKPT_PAGES_PER_TICK`. The simulator sets them very small. The number of segments a checkpoint needs (`N` in `architecture.md` section 7.2) is, from this stage on, a real number, computed with the formula in that section.

Tests that need a simulated disk live in `crates/emberkv-sim/tests/` and use `Harness`. "Hand-built simulated disk" means the same as in `stage-4.md`: the test writes bytes straight into the simulated disk with `SimDisk::poke`, or feeds a `ReadDone` carrying an error into the machine itself.

## Tasks

### T-6.1 Install mark

- **Goal:** The core always knows the largest LSN such that every durable command with an LSN not greater than it has entered the index.
- **Read first:** `architecture.md` sections 9.3, 12.2, 12.3 (step 2), 13.2; `invariants.md` INV-11.
- **Acceptance:**
  1. Installing in the order 1, 2, 3: the mark is 3 and the `installed` set is empty.
  2. Installing in the order 2, 3, 1: the mark is 0, 0, 3 in turn.
  3. A durable command that gets `ERR_FULL` before it is given an LSN creates no gap in the LSN sequence.
  4. Every LSN that has been issued reaches the install step, even when its connection has closed.
  5. After recovery, the mark equals the LSN of the last record accepted. If no record is accepted: the mark equals `ckpt_lsn` and `next_lsn = ckpt_lsn + 1`.
  6. The core keeps a `BTreeMap<Lsn, Addr>` of LSNs that have been issued but not installed. The address of the smallest element is the replay point; if the table is empty, the replay point is the D0 tail. Test: three durable commands are waiting with LSN 5, 6, 7; install 5 and 7, and the smallest element is LSN 6 with the exact address of its record; install 6 as well, and the table is empty.
  7. `check_invariants` also checks the clause `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` of INV-11.
- **Invariants:** INV-11, INV-18.
- **Review:** not needed.

### T-6.2 Writing a checkpoint

- **Goal:** Snapshot the index and the segment table to stream CKPT while commands keep running.
- **Read first:** `architecture.md` sections 4.1 (the convention of `Sync`), 7.2, 7.3, 12.1, 12.3, 12.4; `formats.md` sections 7.1, 8.1, 9.
- **Acceptance:**
  1. A fixed byte sample of each entry type encodes and decodes correctly: type 1 (main index page, word 7 of each bucket carries the number of overflow slots of that bucket's chain), type 2 (overflow slots of that page), type 3 (segment table chunk), type 4 (state, with every field including `epoch` and `replay_chain_seq`), type 5 (end).
  2. A checkpoint is triggered exactly by the first three conditions in `architecture.md` section 12.1; a store with only cache-class commands has no periodic checkpoint.
  3. A slot that points to a hot copy is written with the `home` address, with `span` recomputed for the original: `span_of(offset of home, total_len of the hot copy - 8)`. A slot that points to a record that exists only in RAM, with no original, is written as 0. Every slot is written with `freq` equal to 0. These three rules apply to type 1 entries and type 2 entries alike.
  4. Each `tick` copies no more than `ckpt_pages_per_tick` main pages. A main page and all its overflow slots are copied in the same `tick`, with `export_page` (declared in T-2.2). GET and PUT commands are still served between those `tick`s.
  5. The order of actions follows `architecture.md` section 12.3 exactly: the `Write`s of CKPT, `Sync`, the superblock `Write`, `Sync`. The first `Sync` is issued only when every `WriteDone` of the CKPT segments has arrived. The new superblock is not submitted before the `SyncDone` of the checkpoint data arrives. The second `Sync` is issued only when the `WriteDone` of the superblock has arrived.
  6. After the checkpoint takes effect: the CKPT segments of the previous checkpoint return to `Free` and get a `Trim`, and ranges adjacent in increasing `seg_id` are merged into one `Trim`; the first checkpoint returns nothing. A CKPT segment goes through `Reserved`, `Open`, `Sealed` and then back to `Free`, never through `PendingFree`.
  7. An entry does not span two segments; CKPT segments are linked through `next_seg`, with `chain_seq` 1, 2, 3, ... within one checkpoint; each CKPT segment is written with exactly one `Write` covering `[0, min(SEG_SIZE, round_up(fill + 16, BLOCK)))` from an image that was blanked; no CKPT block is written twice. At any time there is only one buffer building a CKPT segment: the next segment is built only after the `WriteDone` of the previous one has arrived.
  8. A CKPT segment cannot be allocated: the checkpoint is aborted, `ckpt_aborted` increases by 1, the CKPT segments already taken for it return to `Free` (with `Trim`), and the store keeps running with the old checkpoint and an unchanged superblock. When a free segment is available again, a later checkpoint runs to completion and takes effect.
  9. State entry: `ckpt_lsn` equals the install mark at the start; `replay_seg` and `replay_off` point to the record with LSN equal to `ckpt_lsn + 1`, or to the D0 tail if that record does not exist yet; `replay_chain_seq` equals the `chain_seq` of the segment `replay_seg`; `epoch` equals the epoch of the run; `n_main_pages = ceil(nbuckets / 64)`; `n_overflow_slots` and `n_seg_entries` match the number of overflow slots and segment table entries written.
  10. Entry order: for each main page in increasing number, the type 1 entry and then its type 2 entries; after that the segment table chunks, one state entry, one end entry. A page with no overflow slot has no type 2 entry. A page with more than `CKPT_OVF_SLOTS_MAX` overflow slots has several consecutive type 2 entries. A segment table with more than `CKPT_SEGTAB_MAX` entries has several type 3 entries, with `id` 0, 1, 2, ... At the last page of the main table, the missing part of the buckets is written as 0 bytes.
  11. The segment table in a checkpoint records only SSD segments other than `Free`, and does not record: the CKPT segments of this checkpoint itself, the CKPT segments of the previous checkpoint, segments in the set to be returned.
  12. The number of segments a checkpoint needs follows the formula `N` in `architecture.md` section 7.2 exactly. Example: `n_main_pages = 16`, `n_overflow_slots = 0`, `n_segs_in_use = 10` give `N = 2` and `RESERVE_CKPT = 6`. CKPT segments are allocated with `reserve_at_alloc = 0` (INV-16).
- **Invariants:** INV-10, INV-16, INV-19.
- **Review:** required.
- **Depends on:** T-6.1.

### T-6.3 Starting from a checkpoint

- **Goal:** Open the store by loading the checkpoint and then replaying the part of D0 from the replay point.
- **Read first:** `architecture.md` sections 13.1, 13.2, 13.5, 18; `formats.md` sections 7.5, 7.6, 9.
- **Acceptance:**
  1. A store with a checkpoint: `recover_replayed` equals exactly the number of accepted records with LSN greater than `ckpt_lsn`.
  2. A store with no checkpoint still opens as in stage 3.
  3. After recovery, every cache-class slot has been removed, and every stream C segment is `Free` and has a `Trim` (adjacent ranges are merged into one `Trim`).
  4. A record after the replay point overwrites a key that has a slot in the checkpoint: after recovery only one slot remains, pointing to the new record.
  5. A record after the replay point to which the slot in the checkpoint already points exactly (because of a fuzzy checkpoint): nothing changes, no second slot is created.
  6. A delete record after the replay point removes exactly the slot loaded from the checkpoint.
  7. Every read of a CKPT segment follows the read-again-once rule. If the checkpoint is still invalid after the re-read, `Fatal`: the `crc` of an entry is wrong, the end entry is missing, the counts do not match the state entry, or the header of a segment in the chain is invalid (wrong `stream`, `seg_id`, `store_id` or `chain_seq` order).
  8. The segment table after opening matches `architecture.md` section 13.5. The test builds each situation: (a) a D0 segment before the replay segment takes its state from the checkpoint's table; (b) the D0 segments from the replay segment onward are rebuilt from the chain found during replay, and their entries in the table are ignored; (c) `next_seg` of the segment containing the tail is `Reserved` for D0, even if the table records it in another state; (d) a CKPT segment of the previous checkpoint left on the disk is `Free`; (e) every segment that belongs to no group in section 13.5 is `Free` and has a `Trim`, with adjacent ranges merged into one `Trim`.
  9. After recovery, then running on, then crashing again before the next checkpoint: all data of both runs is still there.
  10. A record after the replay point is accepted only per `formats.md` section 7.6, with the initial expected LSN `ckpt_lsn + 1` and the initial `epoch` floor equal to the `epoch` in the checkpoint's state entry. Test (hand-built simulated disk): at the replay point there is a record that is valid by CRC and has the right LSN, but its `epoch` is smaller than the `epoch` in the state entry; it is not accepted and not applied.
  11. The replay point points into a D0 segment that has no valid header on the disk yet (the commit containing its block 0 was lost in the crash): the chain is empty, no `Fatal`; the D0 tail is the replay point; the segment is opened anew with `chain_seq` equal to `replay_chain_seq`, and its header goes to disk with the first commit.
  12. Loading the checkpoint rebuilds the overflow area with `import_page` (declared in T-2.2): the main bucket comes from the type 1 entry with word 7 reset to 0; the overflow slots of the type 2 entries are inserted again into newly allocated overflow buckets, linked into the right chain according to the count in word 7; a slot equal to 0 in the overflow run is skipped. After loading, the overflow area has no half-finished free bucket, and `candidates` of every key gives exactly the slots that were snapshotted.
  13. A checkpoint taken while a bucket chain was changing still loads correctly. Test with `ckpt_pages_per_tick = 1`: main bucket B has the chain B, O0, O1, and durable key K is in O1; after the page of B has been copied, the only slot of O0 is removed and O0 is given to the chain of a bucket that belongs to a page not yet copied; the checkpoint takes effect, crash, reopen: GET K returns the correct value and `check_invariants` passes.
  14. When loading the segment table: `flushed = durable = fill`. A D0 segment before the replay segment (and, from stage 7, every D1 and D2 segment) has `last_lsn = ckpt_lsn` and `first_lsn = 0`. D0 segments from the replay segment onward take `first_lsn`, `last_lsn` and `fill` from the walk during replay.
  15. When reading the CKPT chain: if the number of bytes left in the segment is smaller than 16, or the next 16 bytes are all 0, move to the next segment in the chain.
  16. `next_seg_seq` after recovery is the largest of `next_seg_seq` in the state entry and the largest `seg_seq` seen in all segment headers read, plus 1.
  17. The part of the replay segment that lies before the replay point is checked before the buffer is kept as an image (`architecture.md` section 13.2 step 5). Test: the replay segment is also the segment containing the tail; its first read has one bit flipped in the value of a record that lies before the replay point and that the slot in the checkpoint still points to. The segment is read again exactly once (`read_retries` equals 1), GET of that key returns the correct value, and `check_invariants` passes. Second test: there is a real tear left over from the previous crash there; the store opens, no `Fatal`, `err_corrupt` does not increase. Third test (hand-built simulated disk): that record is really corrupt on the disk; GET of that key returns `ERR_CORRUPT`, a PUT overwriting it returns `OK` and a GET after that returns the new value.
- **Invariants:** INV-1, INV-4, INV-6, INV-7, INV-8, INV-11, INV-19.
- **Review:** required.
- **Depends on:** T-6.2.

### T-6.4 Graceful shutdown and warm start

- **Goal:** `Shutdown` ends with a checkpoint that can be used for the cache class too; the next open replays nothing.
- **Read first:** `architecture.md` sections 4.2, 13.3, 13.4, 13.5; `formats.md` section 7.6; `protocol.md` section 3 (`ERR_SHUTTING_DOWN`).
- **Acceptance:**
  1. After `Shutdown`: a new request gets `ERR_SHUTTING_DOWN`; every waiting operation gets a reply before `Stopped`.
  2. Before the final checkpoint, every open buffer of stream C has been written and every `WriteDone` of theirs has arrived. From step 3 of `architecture.md` section 13.3 onward, eviction from RAM accepts no more records into stream C.
  3. The final superblock has `clean = 1`; the state entry has `has_cache = 1`.
  4. Reopen: no D0 record is replayed (`recover_replayed = 0`); a cache key that was on the SSD at shutdown returns the correct value on GET; a cache key that was only in RAM at shutdown gets `NOT_FOUND`.
  5. On the warm start path, a superblock with `clean = 0` and `epoch` increased by 1 is written and fsynced before the shard answers any request with a code other than `ERR_NOT_READY`.
  6. Graceful shutdown, reopen, then crash at once: the next open takes the crash recovery path, and every cache key is `NOT_FOUND`.
  7. A crash in the middle of a graceful shutdown (before the final superblock): the next open takes the crash recovery path, and no acknowledged durable key is lost.
  8. When `emberkv-server` receives `SIGTERM`, it shuts down gracefully and exits with code 0; an integration test checks that a cache key survives a restart.
  9. The warm start still reads the D0 segment at the replay point to build the image of the open segment. If there is a record there that is accepted under `formats.md` section 7.6, then this superblock is not the latest: the shard abandons the warm path and takes the crash recovery path. Test (hand-built simulated disk): graceful shutdown, reopen, write more durable commands that are acknowledged, stop abruptly, then corrupt the latest copy of the superblock so that the store falls back to the copy with `clean = 1`; the next open must take the recovery path, and every acknowledged durable command of the second run is still present.
  10. After a warm start, the segment table matches `architecture.md` section 13.5: the stream C entries are kept as they are, and only the stream C segment that was `Open` at shutdown becomes `Sealed`. Cache records accepted afterwards go into a new segment.
  11. `Shutdown` arrives while the shard is `Booting`: it is remembered, and the shard moves to `Draining` as soon as it reaches `Ready`. `Shutdown` arrives while a periodic checkpoint is running: that checkpoint finishes, and then the graceful shutdown checkpoint runs.
  12. The warm start checks the part of the image that lies before the replay point as in T-6.3 acceptance 17. Test: flip one bit on the first read of that D0 segment; the segment is read again exactly once and GET returns the correct value.
- **Invariants:** INV-4, INV-10, INV-19, INV-20.
- **Review:** required.
- **Depends on:** T-6.3.

### T-6.5 Simulation scenarios

- **Goal:** Crash at every step of the checkpoint and of the graceful shutdown, on an index large enough that the checkpoint really copies across many `tick`s.
- **Read first:** `sim.md` sections 3, 4, 6.2, 6.3, 6.4, 6.7, 8, 10; `architecture.md` section 12.3.
- **Acceptance:**
  1. Scenario `ckpt`: `ram_segs = 32`, RAM smaller than the data; an index of 16 pages or more (`nbuckets` from 1024), a key set large enough that many buckets have an overflow chain; `ckpt_pages_per_tick = 1`; a checkpoint after every few tens of KiB of D0; slow reads, to get commands that are durable but not yet installed; bit flips on read and read errors, including during `Booting`; the cache stream on the SSD turned on with remaining lifetime from 600 seconds; a workload with DELETE and repeated PUT on the cache class, so that overflow buckets are removed and reused while a checkpoint runs; crashes aimed at each step of `architecture.md` section 12.3 (between the `Write`s of CKPT, before and after each `Sync`, in the middle of writing the superblock); graceful shutdown then reopen; a crash right after a warm start. This changes `DEFAULT_SCENARIO` to `ckpt` in the same commit (`sim.md` section 7).
  2. `emberkv-sim --seeds 0..5000 --scenario ckpt` prints `PASS 5000`.
  3. Planted bugs (`sim.md` section 10): each bug below is a patch file `crates/emberkv-sim/mutants/T-6.5-<letter>.patch` with `# scenario: ckpt` and `# seeds: 1000`; the invariants in parentheses are its `# expect:` line. `scripts/mutants.sh T-6.5` prints `MUTANTS OK 7/7`. (a) write the superblock before the checkpoint data is fsynced (INV-19); (b) take `ckpt_lsn` equal to `durable_lsn` instead of the install mark (INV-1 or INV-11); (c) the warm start does not write `clean = 0` before accepting requests (INV-20 or INV-4); (d) return the old CKPT segments before the new superblock is durable (INV-19); (e) write the slot of a hot copy with the RAM address instead of `home` (INV-7 or INV-1); (f) recovery does not remove cache-class slots when `clean = 0` (INV-7 or INV-4); (g) copy a main page and its overflow slots in two different `tick`s (INV-1, INV-7, INV-8 or INV-19).
  4. `check_invariants` adds INV-20. At each reopen (after a crash or after a graceful shutdown) `Runner` still does the two things it has done since stage 1, and the `ckpt` scenario must go through both. One: call `check_invariants` as soon as the shard reaches `Ready`, before GET of every key. Two: if the shard emits `Fatal` during the reopen, the `FAIL` line carries `inv=INV-19` in place of `inv=FATAL`, because the store must be reopenable from what is already durable (`sim.md` section 6.4 and section 7). The superblock check of INV-19 on the simulated disk (`sim.md` section 3) exists since stage 3 and still runs.
- **Invariants:** INV-1, 4, 6, 7, 8, 10, 11, 13, 19, 20.
- **Review:** required.
- **Depends on:** T-6.4.

### T-6.6 H8 measurement

- **Goal:** The time from start to `Ready` after a `kill -9`.
- **Read first:** `design.md` section 6; `architecture.md` section 19.
- **Acceptance:**
  1. `scripts/bench.sh h8`: load durable data with 1 KiB values; run a load of 50% reads and 50% overwrites, Zipf 0.99, closed loop with 64 connections; `kill -9` at a random moment; restart; measure the time from start until `HELLO` is answered and then a GET receives a reply other than `ERR_NOT_READY`. Repeat 10 times, print the median and the maximum. H8 compares the median with the threshold of 10 seconds.
  2. Run at 80 GB on Linux directly on the machine if there is enough space. If not: run at three sizes, 5, 10 and 20 GB, report all three, and record H8 as `INCONCLUSIVE`.
  3. The report splits the time into three parts: loading the checkpoint, replaying D0, the rest. It includes `recover_replayed` and `recover_verify_reads` of each recovery, and the ratio `ssd_bytes_ckpt / ssd_bytes_d0` of the load phase.
  4. The 200 `kill -9` rounds of stage 4 (T-4.6 acceptance 3) are rerun with checkpoints on: no acknowledged key is lost.
- **Invariants:** INV-1.
- **Review:** not needed.
- **Depends on:** T-6.5.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below.
- sim-full: 100000 ckpt
- sim-full: 20000 cache-ssd
- sim-full: 20000 cold-read
- sim-full: 20000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-6.5` prints `MUTANTS OK 7/7`.
- The H8 measurement has been run and is in the stage close report (threshold: median not more than 10 seconds at 80 GB).
- Review of T-6.2, T-6.3, T-6.4, T-6.5 passes.

## Risks and decisions for the human

- **H8 `MISSED` because of D0 replay.** Each replayed record that overwrites a cold key costs one verification read. With a heavy overwrite load, this part dominates the checkpoint loading time. The first knob is `ckpt_d0_bytes`; changing the default needs a `D-n`. H8 `MISSED` or `INCONCLUSIVE` does not block closing the stage; the human writes the decision into the stage close report, and the threshold is not changed after the numbers have been seen.
- **Checkpoint write volume.** Each checkpoint rewrites the whole index (D-12). The ratio `ssd_bytes_ckpt / ssd_bytes_d0` measured in T-6.6 acceptance 3 is stated in the stage close report; this figure goes into H4 in stage 7.
- **No fallback to an older checkpoint.** If the latest checkpoint is corrupt, the store cannot be opened. This was accepted for the first version; to change it, open a `D-n`.

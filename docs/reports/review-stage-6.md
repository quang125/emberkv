# Review of stage 6

- Commit reviewed: `2af1777` (task/T-6.5-b).
- Verdict: PASS. No BLOCKER.
- Scope: `ckpt.rs`, `ckpt_format.rs`, `ckpt_load.rs`, `recover.rs`, `drain.rs`,
  `superblock.rs` in `emberkv-core`, and what they call.

## Findings

C-1 to C-4 came from a separate comparison of documents and code. This review
verified them; the other rows are its own.

| # | Level | Where | Finding | Verified by |
|---|---|---|---|---|
| C-1 | SHOULD FIX | `docs/formats.md` 7.6 | An invalid replay header "ends the chain", while D-33 and the code give `Fatal` when `replay_off > 64`. The `Fatal` for a checkpoint epoch above the superblock epoch (`recover.rs`, `Seen::EpochConflict`) was in no document. | reading |
| C-2 | SHOULD FIX | `recover.rs:243` (`walk_before`) | Every record with a valid CRC before the replay point was counted. A torn write can leave a record of an older run right behind a record of the log; it raised `rec_total` (and `max_expire`), against the count `check.rs:511` (`skip_cold`) requires of a segment without image. | unit test: 3 counted, 2 in the log. The INV-11 report that would follow was not reproduced end to end. |
| C-3 | SHOULD FIX | `recover.rs:828` (`walk`) | An accepted record did not raise `max_epoch`; section 13.1 takes the largest epoch met. Every writer starts a commit at a block, where `note_epochs` sees it, so only a disk no writer leaves can tell the difference. | unit test: new epoch 2 where 6 is due |
| C-4 | SHOULD FIX | `shard.rs:265`, `drain.rs:49` | `Shutdown` with the wall clock set back dated the header of the clean checkpoint with the raw time, not store time. Nothing reads `created_s` for a decision. | unit test: 500 where 1000 is due |
| N-1 | NOTE | `recover.rs:516` (`pick_superblock` call) | When the newer superblock copy cannot be read or decoded, the open takes the older one without a word beyond a counter. In stage 6 this is safe: no D0 segment is ever returned, and a returned CKPT chain that was trimmed or reused fails to load. Once stage 7 returns D0 segments after a checkpoint, the older copy can name a replay through reused segments. Look at it before stage 7. | reading |
| N-2 | NOTE | `recover.rs` (`leave_chain`) | The limit of D-25: if the first block of the next D0 segment is damaged for good and the segment holds a single commit, the chain ends before it, although that commit was acknowledged. Media damage, not a crash. | reading |

## The six questions

1. Order of writes and syncs. Looked at: D0 commit (reply only after its
   `Sync`); CKPT writes, `Sync`, superblock write, `Sync`, and only then
   release and `Trim`; opening (nothing is written before the new superblock,
   `Ready` after its `Sync`, `Trim` after that); clean shutdown (C writes done
   before the checkpoint starts, its `Sync` covers them); warm opening (the
   dirty superblock is stable before `Ready`); a checkpoint that is durable
   while records at its replay point are not (the point is then at a block, or
   inside the commit of record `ckpt_lsn`, which is durable). No point found
   where a crash loses a confirmed record, brings back an old version or a
   deleted key.
2. Repeated crashes. The new superblock always goes over the copy that was not
   chosen; `sb_seq` and the epoch are checked for overflow; a new run's epoch is
   above those of the superblock, the headers, the state entry and the commits
   met. Ghost records of torn commits are refused by `lsn` or epoch. See C-3, N-1.
3. Checkpoint beside sealing and reuse. Table and replay point agree when D0
   opens or seals segments during the copy; `seg_seq` of the replay segment
   comes from the table; CKPT segments carry `seg_seq` in their completions.
   D0 segments are not reclaimed in this stage.
4. Warm start. Cache PUT and DELETE drop every cold slot of the tag, so a
   checkpoint that writes a RAM slot as 0 leaves no older version behind; the
   drain stops eviction, expiry and reclaim before the table and the pages are
   taken, and abandons a running reclaim before it flushes the open C buffers.
   Nothing found.
5. Limits and sizes from disk. `replay_off`, chain numbers, LSNs, `seg_seq`,
   `sb_seq`, epoch, table rows, overflow counts and slot ranges are bounded or
   checked. Nothing new beyond the closed findings.
6. What the simulator does not produce: damage to synced bytes (only by `poke`
   or a flip in a test); data that the next run can read but that is not yet
   durable, as after a killed process without power loss (the `Sync` of the new
   superblock flushes the device, so replayed records become durable before
   `Ready`); a `Trim` that runs late (the uring layer holds a `Write` behind the
   `Trim`s it touches).

## Not checked

- `ckpt_format.rs` encoding and decoding line by line (covered by T-6.2 A and
  T-6.3 A); `check.rs` beyond the D0 walk; `ram.rs` and the reclaim in
  `cstream.rs` beyond the calls of the drain.
- `emberkv-uring` and the server, apart from the names of the `Trim` ordering
  tests.
- Writes of a killed process that are still in flight when the next one opens.
- No planted bugs and no crash runs of this review's own beyond the gates.

## Resolution

On branch `task/T-6-fixes`; no on-disk format changed, no invariant loosened.

1. C-1: `formats.md` 7.6 now states the D-33 rule and the epoch conflict. Text
   only; it describes what the code and its tests already do. A change of a
   specification, for the human to confirm.
2. C-2: `walk_before` counts a record only when it is durable, its LSN is past
   the one counted before and at most `ckpt_lsn`, and its epoch is not lower;
   section 13.5 of `architecture.md` says so (also a text change to confirm).
   Test `a_stale_record_before_the_replay_point_is_not_counted`.
3. C-3: `walk` raises `max_epoch` on every accepted record. Test
   `the_new_epoch_is_above_every_accepted_record`.
4. C-4: `drain_step` takes store time before it starts the checkpoint. Test
   `the_clean_checkpoint_is_dated_by_store_time`.
5. N-1, N-2: left open.

Each of the three tests failed before its fix. The line added for C-3 moved
the context of the planted bug `T-4.4-e`; its patch was refreshed and plants
the same bug.

Gates, on the final code:

- `scripts/check.sh`: `CHECK OK` (a first run failed only on the stale patch).
- `ckpt`, `durable-basic`, `cold-read`, `cache-ssd`: `PASS 500` each.
- `scripts/mutants.sh T-4.4`: `MUTANTS OK 6/6`.
- `scripts/mutants.sh T-6.5`: `MUTANTS OK 7/7`.

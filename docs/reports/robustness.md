# Robustness of store opening and of the network input (T-8.4)

## What the tests send and damage

| File | Input | What is required |
|---|---|---|
| `emberkv-proto/tests/hunt_proto.rs` | Seeded random and structured request bytes (20,000 cases), split and merged streams, boundary lengths, unknown opcodes and classes | The parser agrees with `protocol.md` and does not panic |
| `emberkv-uring/tests/hunt_net.rs` | Real loopback TCP: truncated, oversized and malformed frames, wrong shard, pipelining past `CONN_PENDING_MAX`, clients that stop reading, reset or half-close; RAM-only and file-backed | No hang, no panic, no wrong value for a healthy client beside them; memory per connection is checked |
| `emberkv-server/tests/hunt_files.rs` | Real files and the real server: truncated and extended files, bit flips, zeroed blocks, blocks mixed between a clean and a killed state, a superblock with too many segments | Refused with a non-zero exit and a message, or served with written values only; no panic |
| `emberkv-sim/tests/hunt_damaged.rs` | Simulated disk: 400 seeded corruptions (flips, zeroed and swapped blocks, old blocks, read errors) and fields that are wrong but pass their CRC; reproducers H1 to H7 | A `Fatal` without a write to disk, or only written values; no panic, loop or absurd allocation |

## What the store refuses

Superblock (`format`, opening, recovery):

- A copy with `sb_seq` 0 or in the other copy's slot is not used; the server says `sb_seq is 0 or in the wrong superblock copy` when neither is valid.
- `nbuckets` above `ssd_segs * 254 * 64` (D-40): `superblock nbuckets N exceeds the limit M for S SSD segments`, from the server `superblock nbuckets N is outside 1..=M for S segments`.
- `emberkv-server format`: `--max-keys N is more than a shard of S segments can index (at most M); use a larger --shard-gb`, before any file is touched.

Checkpoint:

- `a slot starts too close to the end of its segment`
- `replay_off N is not inside the segment`
- `replay_chain_seq is 0`, `replay_chain_seq is at u64::MAX; D0 chain numbers are used up`
- `next_seg_seq is 0`, `next_lsn N is not greater than ckpt_lsn M`
- `table entry of reserved segment S has seg_seq N`, `table entry of segment S has seg_seq 0`
- `checkpoint table entry for segment S has seg_seq N not below next_seg_seq M`

Log and records:

- `D0 segment S contains a hot-copy record at offset N`.
- An index slot that leads to a delete record, or on the SSD to a hot copy, is not served as the key's value.

Besides the refusals, a send buffer of a connection that grew past 64 KiB is given back once it is sent.

## Findings of the review of commit 9cc9a28

| Finding | Fix | Test |
|---|---|---|
| 1, blocker: the bound on `nbuckets` counted SSD records and refused healthy stores | Bound from the checkpoint pages per segment, one function for `format`, opening and recovery (D-40) | `a_small_ssd_sized_for_many_ram_keys_opens_again_after_a_checkpoint`, the bound test of `superblock.rs` |
| 2, blocker: `format --force` removed the old store before the refusal | The plan step refuses | `a_refused_format_force_leaves_the_store_as_it_was` |
| 3: the writer could produce a `replay_chain_seq` the reader refuses | The D0 log stops one number earlier | `next_chain_seq_stays_below_the_value_a_checkpoint_refuses` |
| 4: a dead record ahead of the replay cursor was judged damaged without a re-read | It is read again | `a_tombstone_ahead_of_the_replay_cursor_is_read_again_not_judged_damaged` |
| 5, note: a log segment with `seg_seq` 0 was caught only after the table was taken over | Refused while the checkpoint is read | `harden_checks_state_ranges_table_seg_seq_slot_end_and_lazy_index` |

Each of these tests was seen to fail with its fix undone.

The reproducer H7 of `hunt_damaged.rs` used `63 * 254 * 64` buckets, which is under the bound of D-40. It now uses the first value above it. A value under the bound is allocated only after the first checkpoint segment has been read and checked.

Notes left as they are:

- 5, the other half: `seg_seq` not below `next_seg_seq` is still checked at the end of replay, without the re-read that checkpoint loading has.
- 6: a warm checkpoint with a cache slot less than 40 bytes before the fill of its segment makes the open fail instead of starting cold. Only a wrong writer can produce it.
- 7: one call of `shrink_send_buf` in `conn.rs` never does anything.

## Not covered

- The hunt tests are seeded and bounded. They are not coverage-guided fuzzing and do not show that no other input fails.
- Damage that keeps every CRC and every checked range right is not detected in general; a CRC32C is not protection against someone who writes the file on purpose.
- The bound on `nbuckets` allows an index as large as the file. A large file with a large `nbuckets` can still need more memory than the machine has.
- No failing hardware, power loss or block device was tried; the disks here are files or the simulator.
- The segments of D1 and D2 do not exist in this tree, so nothing here tests them.

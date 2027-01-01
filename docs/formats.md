# Data formats

All multi-byte numbers are little-endian. All lengths are in bytes. Changing anything in this file needs a `D-n`.

## 1. Constants

Each constant is declared exactly once. Most are in `crates/emberkv-core/src/consts.rs`. There are two exceptions because of the direction of dependencies: `ALIGN` in `emberkv-buf` (the core defines `BLOCK` from it), and `KEY_MIN`, `KEY_MAX`, `VAL_MAX` in `emberkv-hash` (the core re-exports them). Do not write these numbers again anywhere else. The network protocol constants are in `protocol.md` section 1 and declared in `emberkv-proto`.

| Name | Value | Meaning |
|---|---|---|
| `ALIGN` | 4096 | Alignment of I/O buffers. Declared in `emberkv-buf` |
| `BLOCK` | 4096 | Unit of SSD reads and writes. Equal to `ALIGN` |
| `SEG_SIZE` | 1,048,576 | Size of one segment (1 MiB) |
| `SEG_HDR` | 64 | Size of the segment header |
| `REC_HDR` | 32 | Size of the record header |
| `REC_ALIGN` | 8 | A record starts and ends at a multiple of 8 |
| `KEY_MIN`, `KEY_MAX` | 1, 255 | Key length. Declared in `emberkv-hash` |
| `VAL_MAX` | 8192 | Largest value length. Declared in `emberkv-hash` |
| `SEG_ID_BITS` | 23 | Number of bits of a segment ID |
| `OFF_BITS` | 17 | Number of bits of the position within a segment, in units of 8 bytes |
| `RAM_SEG_BASE` | 4,194,304 (2^22) | Segment IDs from here upward live only in RAM |
| `MAX_SSD_SEGS` | 4,194,304 (2^22) | Maximum number of SSD segments of one shard. `format` rejects a larger `ssd_segs` |
| `SLOTS_PER_BUCKET` | 7 | Number of data slots in one bucket |
| `BUCKET_SIZE` | 64 | Size of one bucket |
| `BUCKETS_PER_PAGE` | 64 | Number of buckets in one 4096-byte index page |
| `FREQ_MAX` | 3 | Largest value of the read counter |
| `SB_SIZE` | 4096 | Size of one superblock |
| `SEG_BASE` | 1,048,576 | Offset in the file of segment number 0 |
| `MIN_SSD_TTL` | 600 | Minimum remaining lifetime (seconds) for a cache record to go to SSD |
| `NEW_AREA_PCT` | 10 | Percentage of RAM segments given to the new region |
| `GHOST_SLOTS` | 1,048,576 | Number of slots of the "recently dropped" filter |
| `CKPT_D0_BYTES` | 2,147,483,648 | Amount of additional D0 written after which a checkpoint is due |
| `CKPT_MAX_INTERVAL_S` | 600 | Maximum interval between two checkpoints when D0 has changes |
| `REINSERT_MAX_PCT` | 25 | Maximum share of a cache segment that is kept when it is evicted |
| `TICK_BUDGET` | 256 | Maximum number of records each background task handles in one tick |
| `RAM_SEGS_MIN` | 8 | Smallest `ram_segs` of a RAM-only shard |
| `RAM_SEGS_MIN_SSD` | 32 | Smallest `ram_segs` of a shard with SSD |
| `RAM_FREE_MIN` | 4 | Number of free RAM segments below which eviction from RAM runs |
| `RAM_FIT_SPARE_SEGS` | 6 | RAM segments left out of the room for live records of a RAM-only shard (`architecture.md` section 8.6) |
| `RAM_FIT_PCT` | 85 | A RAM-only shard with live record bytes at most this percentage of that room drops no live record (section 8.6) |
| `REPLAY_READS_MAX` | 256 | Maximum number of concurrent verification reads when replaying D0 |
| `CKPT_PAGES_PER_TICK` | 64 | Maximum number of index pages the checkpoint copies per tick |
| `CKPT_OVF_SLOTS_MAX` | 8192 | Maximum number of overflow slots in one checkpoint entry of kind 2 |
| `CKPT_SEGTAB_MAX` | 1024 | Maximum number of segments in one checkpoint entry of kind 3 |
| `RESERVE_CLEAN_SEGS` | 4 | Reserve for D1, D2 above the checkpoint level |
| `RESERVE_DELETE_SEGS` | 2 | Reserve for delete records above the cleaner level |
| `RESERVE_PUT_SEGS` | 2 | Distance between the threshold for accepting durable DELETE and the threshold for accepting durable PUT |
| `RESERVE_CACHE_SEGS` | 4 | Segments kept for durable PUTs above the level at which they are refused; the cache streams stop there (D-28) |
| `LOW_WATER_MIN_SEGS` | 16 | The fixed part of `LOW_WATER` |
| `LOW_WATER_PCT` | 6 | The proportional part of `LOW_WATER` (percent of the number of SSD segments, rounded down) |
| `LOW_WATER_SLACK` | 8 | Eviction of cache segments stops when the free count exceeds `LOW_WATER` plus this number |
| `CKPT_FREE_DIV` | 4 | A checkpoint because of lack of space is considered when the free count is not greater than `RESERVE_PUT` plus the margin divided by this number |
| `CKPT_YIELD_DIV` | 2 | In that case, the checkpoint runs if the number of `PendingFree` segments is at least the margin divided by this number |
| `CKPT_URGENT_DIV` | 4 | When the free count is not greater than `RESERVE_PUT`, the checkpoint runs if the number of `PendingFree` segments is at least the margin divided by this number |
| `DURABLE_GARBAGE_PCT` | 33 | Garbage ratio of the durable class above which the cleaner runs while cache segments have to be evicted |
| `SPACE_WAIT_MAX` | 4096 | Most durable commands waiting for a free SSD segment (D-42) |
| `SPACE_WAIT_CKPTS_MAX` | 4 | Checkpoints in a row that free nothing more before waiting commands are refused (D-42) |
| `CONN_PENDING_MAX` | 1024 | Maximum number of unanswered requests of one connection |
| `TICK_WAKE_NS` | 1,000,000 | The `WakeAt` interval while background work is unfinished |
| `NONE_U32` | 0xFFFF_FFFF | "None" for a u32 field |

`LSN`, `seg_seq` and `chain_seq` start at 1. The value 0 means "none".

## 2. Hashing and use of each bit

```
h = XXH64(seed = hash_seed, data = [class_byte] ++ key)
class_byte: 0 = cache, 1 = durable
```

`hash_seed` is generated randomly when the store is created and lives in the superblock. `store_id` is not derived from `hash_seed` (section 8.1). A RAM-only shard has no superblock and takes `hash_seed` from the command line (`architecture.md` section 17).

| Bits of `h` | Name | Used for |
|---|---|---|
| 63..48 (16 bits) | `hs` | Choosing the shard: `shard = (hs * nshards) >> 16` |
| 47..16 (32 bits) | `hm` | Choosing the bucket: `bucket = (hm * nbuckets) >> 32` |
| 15..0 (16 bits) | `tag` | Stored in the index slot |

The multiplication is done on `u64`. `nbuckets` need not be a power of 2.

## 3. Address

A 40-bit address names a position within a segment.

```
addr = (seg_id << 17) | (offset / 8)
seg_id : 23 bits
offset : bytes within the segment, a multiple of 8, from 64 to SEG_SIZE - 8
```

- `addr = 0` means "none". No record is at offset 0 because the first 64 bytes are the segment header.
- `seg_id < RAM_SEG_BASE`: the segment has a place on SSD, at file offset `SEG_BASE + seg_id * SEG_SIZE`.
- `seg_id >= RAM_SEG_BASE`: the segment lives only in RAM.

## 4. Index slot (8 bytes)

| Bits | Field | Meaning |
|---|---|---|
| 0..39 | `addr` | Address of the record |
| 40..55 | `tag` | Low 16 bits of the hash |
| 56 | `class` | 0 = cache, 1 = durable |
| 57..58 | `freq` | Read counter, saturates at 3 |
| 59..60 | `span` | Number of 4096-byte blocks the record touches, minus 1 |
| 61..63 | reserved | Always 0 |

A slot with value 0 is an empty slot.

`span` is computed at write time by the function `span_of(offset, total_len)`: `span = (offset + total_len - 1) / BLOCK - offset / BLOCK`. With the limits in section 1, `span` is always from 0 to 3.

## 5. Bucket (64 bytes) and the index table

```
bucket = [u64; 8]
  word 0..6 : seven index slots
  word 7    : meta
      bit 0..31  : (index of the overflow bucket) + 1; 0 means there is no overflow bucket
      bit 32..63 : reserved, 0
```

- **Main table:** an array of `nbuckets` buckets, allocated once at startup, never resized. `nbuckets = ceil(max_keys / 7)`, with `max_keys` taken from the configuration. When the store holds a full `max_keys` keys, random hashing gives about 40% of the main buckets an overflow bucket, and the index costs about 12.9 bytes per key.
- **Overflow area:** an array of buckets that grows in pages of 64 buckets. Overflow buckets are linked into a chain through word 7. An overflow bucket that becomes completely empty is removed from the chain and put on the free list. An overflow bucket on the free list is always all 0 bytes, word 7 included. The free list is kept in a separate structure, not threaded through word 7.
- **Index page:** 64 consecutive buckets, exactly 4096 bytes. A page has meaning only for the checkpoint. Page `p` of the main table consists of buckets `64p` to `64p + 63`. The main table has `ceil(nbuckets / 64)` pages; the last page may be missing buckets.

Lookup order: the main bucket from slot 0 to slot 6, then each overflow bucket along the chain.

## 6. Record

Common to all segments, in RAM and on SSD.

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 4 | `crc` | CRC32C of the low 8 bytes of `store_id` (the first 8 bytes of the 16-byte field, that is, offsets 16 to 23 of the superblock, section 8.1; exactly the 8 bytes at offset 40 of the segment header, section 7.1), followed by the bytes of the record from offset 4 to the end of `total_len` |
| 4 | 4 | `total_len` | Total length including the header and the padding. A multiple of 8. 0 means there are no more records in this block |
| 8 | 8 | `lsn` | Sequence number of the shard. Cache records use 0 |
| 16 | 4 | `expire_at` | Unix seconds at expiry. 0 means no expiry |
| 20 | 2 | `key_len` | 1 to 255 |
| 22 | 1 | `flags` | bit 0: class (1 = durable). bit 1: delete record. bit 2: hot copy (only in the durable class). Other bits are 0 |
| 23 | 1 | `ver` | Equal to 1 |
| 24 | 4 | `val_len` | 0 to 8192. A delete record uses 0 |
| 28 | 4 | `epoch` | Epoch of the run that wrote the record, see section 8.1 |
| 32 | 8 | `home` | Present only when bit 2 of `flags` is set: address of the original, low 40 bits |
| next | `key_len` | key | |
| next | `val_len` | value | |
| next | 0..7 | padding | Bytes of 0, up to a multiple of 8 |

`total_len = round_up_8(32 + (8 if it is a hot copy) + key_len + val_len)`.

The `epoch` of a new record is the current epoch of the shard, for durable records and cache records alike. A copy made by the cleaner keeps the `epoch` of the source record.

A record is valid when all of the following hold:

1. `total_len` is a multiple of 8, not less than 40, and `offset + total_len <= SEG_SIZE`.
2. `ver = 1`, and the reserved bits are 0.
3. `key_len` and `val_len` are within limits, and `total_len` matches the formula.
4. `crc` matches.

None of these four conditions may be skipped when reading from SSD.

`store_id` is included in `crc` so that bytes sent by a client can never pass the check (D-24). A value up to 8192 bytes long can cover the start of one or two blocks, and the D0 replay rule (section 7.6) reads a record at the start of a block. `store_id` is generated randomly when the store is created and is never sent to a client in any form. The rule applies equally to records in RAM and on SSD; a store without a file uses `store_id` equal to 0.

## 7. Segment

### 7.1 Header (64 bytes)

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 4 | `magic` | The bytes `K`, `S`, `E`, `G` |
| 4 | 2 | `ver` | Equal to 1 |
| 6 | 1 | `stream` | Write stream code, see 7.2 |
| 7 | 1 | `flags` | Equal to 0 |
| 8 | 4 | `seg_id` | The ID of this segment itself |
| 12 | 4 | `created_s` | Unix seconds at opening |
| 16 | 8 | `seg_seq` | Sequence number of segment opening in the shard, increasing across all streams |
| 24 | 8 | `first_lsn` | First LSN, for D0. Other streams use 0 |
| 32 | 4 | `next_seg` | Next segment in the chain, for D0 and CKPT. `NONE_U32` if none |
| 36 | 4 | `epoch` | Epoch when the segment was opened |
| 40 | 8 | `store_id` | Low 8 bytes of the store ID |
| 48 | 8 | `chain_seq` | Position in the chain: for D0 it increases by 1 with each segment (the first D0 segment of a store is 1); for CKPT it is 1, 2, 3... within one checkpoint; other streams use 0 |
| 56 | 4 | reserved | Equal to 0 |
| 60 | 4 | `crc` | CRC32C of bytes 0 to 59 |

A header is valid when `magic` and `ver` are correct, `flags` and the reserved part are 0, `stream` is a code in 7.2, and `crc` matches.

The first record starts at offset 64.

### 7.2 Write stream codes

| Code | Name | Lives on | Contains |
|---|---|---|---|
| 0 | `D0` | SSD | Every write and delete command of the durable class, in LSN order |
| 1 | `D1` | SSD | Durable records that survive from D0 |
| 2 | `D2` | SSD | Durable records that survive from D1 and D2 |
| 8..15 | `C0`..`C7` | SSD | Cache records that were admitted, by TTL class |
| 16 | `CKPT` | SSD | Checkpoint |
| 32 | `RAM_NEW` | RAM | Cache records just written |
| 33 | `RAM_HOT` | RAM | Hot records and hot copies |

### 7.3 TTL class of a cache stream

The class is chosen by the remaining lifetime at the moment the record is admitted to SSD.

| Stream | Remaining lifetime (seconds) |
|---|---|
| C0 | 600 to under 1,800 |
| C1 | 1,800 to under 7,200 |
| C2 | 7,200 to under 28,800 |
| C3 | 28,800 to under 86,400 |
| C4 | 86,400 to under 345,600 |
| C5 | 345,600 to under 1,382,400 |
| C6 | 1,382,400 or more |
| C7 | no expiry |

A record with a remaining lifetime under 600 seconds does not go to SSD.

### 7.4 Rule for reading a segment

Start at offset 64. Loop:

1. If `offset + 40 > SEG_SIZE`: stop.
2. Read `total_len`. If `total_len = 0`: set the new position to `(offset / BLOCK + 1) × BLOCK`; if it exceeds `SEG_SIZE`, stop, otherwise go back to step 1. If `total_len` is not 0: go to step 3.
3. Check the record per section 6. If it is not valid: stop, and report the position where it stopped.
4. If it is valid: return the record, and add `total_len` to the offset.

The division in step 2 is integer division, so the new position is always the start of the next block, even when `offset` is exactly at the start of a block.

This rule relies on 0 bytes in places that have not been written: the image of a segment is zeroed each time it is allocated, even when an old buffer is reused.

Two cases do not use this rule. Replaying D0 during recovery uses the rule in section 7.6. The cleaner walking a D0, D1, or D2 segment uses the tolerant walk in `architecture.md` section 7.4: on an invalid record it jumps to the start of the next block and keeps walking to the end of the segment, because the tear of a lost batch stays in the D0 segment permanently. That walk also treats `total_len = 0` where the rest of the block is other than 0 as an invalid region, which step 2 above ignores.

### 7.5 The D0 chain

When opening a D0 segment, the shard reserves the next segment ahead of time and writes its ID into `next_seg`. The first D0 segment of a store has `chain_seq` equal to 1; each next segment in the chain has a `chain_seq` exactly 1 greater than the previous one.

The header of every D0 segment, the first one included, goes to disk with the first commit into that segment. Within one run it is not written again (INV-10). `format` writes only the two superblocks (section 8.1) and writes nothing into the segment region, so the segment `d0_first_seg` of a newly created store has no header on disk yet.

The next segment in the chain is valid when its header is valid (section 7.1), `stream` is D0, `seg_id` equals the ID of the segment being read, `store_id` matches, and `chain_seq` equals the `chain_seq` of the previous segment plus 1. `seg_seq` takes no part in this condition: it is a counter shared by all streams, so two consecutive D0 segments usually do not have consecutive `seg_seq`.

Recovery follows the chain and ends the chain by the rule in section 7.6.

### 7.6 D0 replay rule

The replay point comes from the checkpoint's state entry (section 9.4): the segment `replay_seg`, the offset `replay_off`, and the expected `chain_seq` of that segment, `replay_chain_seq`. When there is no checkpoint: the replay point is offset 64 of `d0_first_seg`, the expected `chain_seq` is 1, and `ckpt_lsn` is 0. The segment containing the replay point is called the replay segment.

State during the walk: the expected LSN `want` (the last accepted LSN plus 1; initially `ckpt_lsn + 1`), and `prev_epoch` (the epoch of the last accepted record; initially the `epoch` in the checkpoint's state entry, or 0).

A record at position `p` is **accepted** when all four hold: it is valid per section 6; the class bit is durable; `lsn == want`; `epoch >= prev_epoch`. There is no upper bound on `epoch`: the epoch of a new run is taken greater than every epoch seen (`architecture.md` section 13).

Walking one segment, starting at `p` (offset 64, or `replay_off` for the replay segment):

1. If `p + 40 > SEG_SIZE`: end of segment.
2. If the record at `p` is accepted: apply it, `p += total_len`, repeat.
3. If it is not accepted (including `total_len = 0`, wrong CRC, wrong LSN, wrong epoch): if `p` is not a multiple of `BLOCK`, set `p = round_up(p, BLOCK)` and repeat; if `p` is a multiple of `BLOCK`, end of segment.

When a segment ends, for whatever reason, always consider its `next_seg`: its header must be valid per section 7.5 (CRC, `stream` is D0, `seg_id` exactly equal to the ID of the segment being read, `store_id` matches, `chain_seq` equals that of the previous segment plus 1) **and** the record at its offset 64 must be accepted. If both are met, keep walking that segment from offset 64. If not, the chain ends.

The replay segment must also have a header that passes the checks above, with `chain_seq` equal to the expected value. If it does not pass after the one reread of `architecture.md` section 13.2: when `replay_off` is greater than 64, the open ends with `Fatal` (D-33); when it is 64, no record is accepted and the chain ends immediately.

One case ends the open instead of the chain. When the state entry of the checkpoint has a higher `epoch` than the chosen superblock (no writer leaves such a disk), a durable record with `lsn == want` and an `epoch` lower than that of the state entry is neither accepted nor passed over: the segment is read again once, and then the open ends with `Fatal`, before anything is written.

Why this rule is correct: each commit batch starts at the start of a block, so after a torn batch, the first record of the next run is always exactly at the start of the block that follows the last accepted record. The leftover torn part lies in the middle of a block and is jumped over. An old record left at the start of a later block is rejected thanks to `lsn` or `epoch`. The start of the next block may also lie in the middle of the value of a torn record; the bytes there are chosen by the client, and are rejected thanks to the `crc` that includes `store_id` (section 6).

**Sign of missing durable data (D-25).** A tear of the last batch and damage in the middle of the log look alike at the stopping position, but differ in what lies beyond. Within the same segment, suppose there are two records valid per section 6 such that:

- the first record has `lsn = L`, `L >= want`, and ends in the middle of a block;
- the second record is at the start of the next block, has `lsn = L + 1` and the same `epoch`.

Within one batch, the records of the same segment are adjacent, so these two records belong to two batches. The later batch is submitted only after the `SyncDone` of the earlier one (INV-17), so every LSN up to `L` is durable, and the replay is missing at least the record `want`. A single record with a high `lsn` alone proves nothing: a batch torn into holes leaves exactly such records.

The sign is looked for in two places, on the buffer already read: from the end of the last accepted record of a segment, each time the walk ends that segment; and from offset 64 of the segment that ends the chain, even when its header is not valid. The search method: at a position with no valid record, jump to the start of the next block. If the sign is found, the chain must not end there: handle it per `architecture.md` section 13.2.

After the chain ends:

- The D0 tail is determined in `architecture.md` section 13.2, with "the last accepted record" understood per the rule above.
- `next_lsn` equals `want` when the chain ended. If no record was accepted: `next_lsn = ckpt_lsn + 1` and (from stage 6) `install_mark = ckpt_lsn`.
- `next_seg_seq` after recovery is the largest of `next_seg_seq` in the state entry (or 1) and the largest `seg_seq` seen in all segment headers read, plus 1.

## 8. File of one shard

```
offset 0         : superblock A (4096 bytes)
offset 4096      : superblock B (4096 bytes)
offset 8192      : unused, up to 1,048,575
offset SEG_BASE  : segment 0
...              : segment ssd_segs - 1
```

File name: `shard-NNN.dat`, where `NNN` is the three-digit shard number. When the store is created, the file is always created new and fully allocated (`fallocate`), so the segment region of a newly created store is all 0 bytes. The file does not change size.

### 8.1 Superblock

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 8 | `magic` | The bytes `EMBRKVSB` |
| 8 | 4 | `ver` | Equal to 1 |
| 12 | 2 | `shard_id` | |
| 14 | 2 | `nshards` | |
| 16 | 16 | `store_id` | Store ID, taken from the operating system's random source at creation, independent of `hash_seed` (D-24) |
| 32 | 8 | `hash_seed` | |
| 40 | 4 | `seg_size` | Must equal `SEG_SIZE` |
| 44 | 4 | `block` | Must equal `BLOCK` |
| 48 | 4 | `ssd_segs` | Number of segments in the file. Not greater than `MAX_SSD_SEGS` |
| 52 | 4 | `nbuckets` | Size of the main index table. From 1 to `ssd_segs * 254 * 64`, at most 2^32 - 1: the main index pages fit in `ssd_segs` CKPT segments of 254 pages (section 9). `format`, opening and recovery refuse a larger value (D-40) |
| 56 | 8 | `sb_seq` | Sequence number of the superblock, increasing with each write |
| 64 | 1 | `clean` | 1 if the most recent shutdown was a clean shutdown |
| 65 | 7 | reserved | Equal to 0 |
| 72 | 4 | `ckpt_first_seg` | First segment of the newest checkpoint. `NONE_U32` if there is none |
| 76 | 4 | `d0_first_seg` | The first D0 segment of the store |
| 80 | 8 | `ckpt_lsn` | LSN mark of the newest checkpoint. 0 if there is none |
| 88 | 4 | `wall_floor` | Largest Unix seconds the store has ever seen |
| 92 | 4 | `epoch` | Epoch of the most recent opening of the store, see the rule below |
| 96 | 3996 | reserved | Equal to 0 |
| 4092 | 4 | `crc` | CRC32C of bytes 0 to 4091 |

Rules:

- Alternating writes: a write with odd `sb_seq` goes to copy A, an even one to copy B. Each write is accompanied by an fsync.
- Reading: take the copy with a correct `crc` and the largest `sb_seq`. If both copies are damaged, the store cannot be opened.
- Creating the store: `format` writes both copies and then `Sync`. Copy A has `sb_seq = 1`, copy B has `sb_seq = 2`; the two are identical in every other field: `epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`.
- `epoch`: each time the store is opened successfully (recovery after a crash or warm start), the new epoch equals the larger of the `epoch` of the chosen superblock and the largest epoch seen during replay, plus 1 (`architecture.md` section 13.1). It is written in the last superblock of the opening process, to both copies (D-38), fsynced before the shard moves to `Ready`. Records and segment headers written during that run carry this new value.
- `wall_floor` is written again at every superblock write (`architecture.md` section 4.1).

## 9. Checkpoint

A checkpoint is a chain of segments of the `CKPT` stream, linked through `next_seg`, with `chain_seq` equal to 1, 2, 3... in turn. The superblock points to the first segment. Inside those segments is a sequence of entries, starting at offset 64.

### 9.1 Entry header (16 bytes)

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 1 | `kind` | 1 = main index page, 2 = overflow slots of that page, 3 = segment table chunk, 4 = state, 5 = end |
| 1 | 3 | reserved | Equal to 0 |
| 4 | 4 | `len` | Length of the body |
| 8 | 4 | `id` | Page number (kinds 1 and 2) or chunk number (kind 3) |
| 12 | 4 | `crc` | CRC32C of bytes 0 to 11 and the whole body |

After the body are padding bytes up to a multiple of 8. An entry does not span two segments: if there is not enough room, the entry starts in the next segment.

Reading rule when an entry does not fit in the segment: if the number of bytes left in the segment is less than 16, or the next 16 bytes are all 0, go to the next segment in the chain. Each CKPT segment is written with exactly one `Write` covering `[0, min(SEG_SIZE, round_up(fill + 16, BLOCK)))` from an image zeroed beforehand. The extra 16 is so that the 16 bytes of 0 right after the last entry of the segment always lie in the written region, even when `fill` falls exactly on a multiple of `BLOCK`.

### 9.2 Body by kind

| Kind | Body |
|---|---|
| 1 | The 4096 bytes of the 64 main buckets of page `p`, where word 7 of each bucket is written as the number of overflow slots of that bucket's chain (0 if there is none) |
| 2 | A sequence of 8-byte slots: the non-empty overflow slots of the 64 chains belonging to page `p`, in increasing bucket number and then in the walk order of the chain |
| 3 | A sequence of 32-byte entries, one per segment, see 9.3 |
| 4 | State, see 9.4 |
| 5 | Empty |

Each entry of kind 2 holds at most `CKPT_OVF_SLOTS_MAX` slots; more than that becomes several consecutive entries of kind 2. The kind 2 entries of page `p` come right after the kind 1 entry of that page. A page with no overflow slots has no kind 2 entry. In the last page of the main table, the missing buckets (section 5) are written as 0 bytes.

Each entry of kind 3 holds at most `CKPT_SEGTAB_MAX` 32-byte entries, in increasing `seg_id`. The `id` of the first chunk is 0, and later chunks increase by 1.

A main page together with all of its overflow slots is copied in one uninterrupted step (the same `tick`), so each chain is consistent at the time of copying.

Index slots are written by three rules, applying to kind 1 and kind 2 alike:

- A slot pointing to a hot copy: write the address of the original instead of the address of the copy, with `freq` equal to 0. `span` is recomputed for the original: `span_of(offset of home, total_len of the copy − 8)`.
- A slot pointing to a RAM-only segment with no original: write 0.
- Other slots: write as they are, with `freq` equal to 0.

The number of overflow slots in word 7 counts every slot of the chain that is present in the kind 2 sequence, including a slot written as 0 by the second rule.

On load: the main buckets come from kind 1 (word 7 reset to 0), then the overflow slots are inserted again into newly allocated overflow buckets, linked into the correct chain according to the count in word 7. A slot written as 0 in the overflow sequence is skipped on load. A slot whose `freq` is not 0 makes the segment invalid, like a wrong CRC: no writer makes one. After loading, the overflow area has no half-filled free bucket.

### 9.3 One entry of the segment table (32 bytes)

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `seg_id` |
| 4 | 1 | `state`: 0 `Free`, 1 `Reserved`, 2 `Open`, 3 `Sealed`, 4 `PendingFree` |
| 5 | 1 | `stream` |
| 6 | 2 | reserved |
| 8 | 4 | `fill`: bytes written |
| 12 | 4 | `rec_total` |
| 16 | 4 | `rec_live` (estimate) |
| 20 | 4 | `max_expire` |
| 24 | 8 | `seg_seq` |

Only SSD segments other than `Free` are written. Not written: the CKPT segments of this checkpoint itself (they are found through the `next_seg` chain); the CKPT segments of the previous checkpoint; segments in the set being returned (`architecture.md` section 12.3 step 3). The last two kinds become free when the checkpoint takes effect.

The other fields of `SegMeta` (`architecture.md` section 7.1) are not stored. When loading the segment table:

- `flushed = durable = fill`.
- D0 segments before the replay segment and all D1, D2 segments: `last_lsn = ckpt_lsn`, `first_lsn = 0`.
- D0 segments from the replay segment onward: `first_lsn`, `last_lsn`, `fill` come from the walk during replay. The chain found during replay wins over the segment table.

The state of each segment after opening the store is rebuilt per `architecture.md` section 13.5.

### 9.4 State (kind 4)

The body is 64 bytes long.

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 8 | `ckpt_lsn` | Install mark when the checkpoint began |
| 8 | 8 | `next_lsn` | The next LSN to be issued, at the time this entry was written |
| 16 | 8 | `next_seg_seq` | |
| 24 | 4 | `replay_seg` | The D0 segment containing the replay point |
| 28 | 4 | `replay_off` | Offset of the replay point: a multiple of 8, not less than 64 |
| 32 | 4 | `wall_floor` | |
| 36 | 4 | `n_main_pages` | Number of main index pages |
| 40 | 4 | `n_overflow_slots` | Total number of overflow slots written |
| 44 | 4 | `n_seg_entries` | Total number of segment table entries |
| 48 | 1 | `has_cache` | 1 if the cache-class slots in this checkpoint are usable (only after a clean shutdown) |
| 49 | 3 | reserved | Equal to 0 |
| 52 | 4 | `epoch` | Epoch of the run that wrote the checkpoint |
| 56 | 8 | `replay_chain_seq` | `chain_seq` of the segment `replay_seg` |

Order of entries in one checkpoint: for each main page in increasing number: kind 1, then its kind 2 entries; after that the segment table chunks; one state entry; one end entry.

A checkpoint is valid when it can be read up to the end entry, every `crc` is correct, the header of each segment in the chain is valid (section 7.1) with `stream` equal to `CKPT`, the correct `seg_id`, a matching `store_id` and `chain_seq` in the correct order, and the counts match the state entry: the number of kind 1 entries equals `n_main_pages`, the total number of slots in the kind 2 entries equals `n_overflow_slots`, and the total number of 32-byte entries in the kind 3 entries equals `n_seg_entries`. `n_main_pages = ceil(nbuckets / 64)`.

## 10. Checklist when changing a format

Changing any field above requires:

1. An approved `D-n`.
2. Increase `ver` of the changed structure.
3. Change this file in the same commit.
4. Add a test that reads a fixed byte sample of the new version.

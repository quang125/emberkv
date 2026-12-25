# Stage 2: RAM shard for the cache class

Spec status: APPROVED

## Goal

A pure-RAM cache server that runs over the network: GET, PUT, DELETE, TTL, and automatic eviction of cold data when full. There is no SSD yet and no durable class. Every data structure in RAM that later stages need (record, index, segment, new region, hot region) is built here.

## Scope

- In: the modules `record`, `index`, `segtab` (RAM part), `ram`, `ops` (cache class), `sched`, `stats`, `check`, `shard` of `emberkv-core`; `emberkv-proto`; the network part of `emberkv-uring` and its module `sys`; `emberkv-server run --ram-only`; a single-shard `emberkv-client`; a minimal `emberkv-bench`; the scenario `cache-ram`; `scripts/mutants.sh`.
- Out: files, D0, the durable class, cold reads, multiple shards. Durable-class commands get `ERR_BAD_REQUEST`.

The configuration of this stage always has `ram_only = true`. The rows "store with SSD" and the hot copy row in the two tables in `architecture.md` sections 8.3 and 8.4 do not apply yet. The `epoch` of every record and every segment header in this stage is 0.

## Tasks

Eleven tasks, done in numeric order. Conventions common to this stage:

- Every type and function named in a "Contract" is `pub`. Pure data types (structs and enums that carry only values) have `Debug`, `Clone`, `PartialEq`; enums that carry no data also have `Copy`, `Eq`.
- Unit tests live in the task's own source file. A test that must run the core through many events uses `Harness` and lives in `crates/emberkv-sim/tests/`. Integration tests of other crates live in the `tests/` directory of that crate.
- A criterion written as a command (`emberkv-sim …`, `scripts/…`) is run with exactly that command. The last line of the command is pasted into the task report.

### T-2.1 Record and segment

- **Goal:** Encode, decode and check records and segment headers; walk a segment.
- **Read first:** `formats.md` sections 6, 7.1, 7.2, 7.4.
- **Files touched:** `crates/emberkv-core/src/record.rs`.
- **Contract:**

```rust
pub struct RecordRef<'a> { pub lsn: Lsn, pub epoch: u32, pub expire_at: u32, pub class: Class, pub tombstone: bool,
                           pub home: Option<Addr>, pub key: &'a [u8], pub value: &'a [u8], pub total_len: u32 }
pub struct RecordSpec<'a> { pub lsn: Lsn, pub epoch: u32, pub expire_at: u32, pub class: Class, pub tombstone: bool,
                            pub home: Option<Addr>, pub key: &'a [u8], pub value: &'a [u8] }
pub enum RecordError { TooShort, BadLength, BadVersion, BadReserved, BadLimits, BadCrc, BadMagic }

pub fn encoded_len(key_len: usize, val_len: usize, hot_copy: bool) -> u32;
pub struct RecordCrc { /* CRC state after store_id, computed once per store */ }                   // D-24
impl RecordCrc { pub fn new(store_id: u64) -> RecordCrc; }                                             // D-24
pub fn encode(spec: &RecordSpec, crc: &RecordCrc, out: &mut [u8]) -> u32; // returns total_len; out must be long enough
pub fn decode<'a>(buf: &'a [u8], max_len: u32, crc: &RecordCrc) -> Result<RecordRef<'a>, RecordError>;
pub fn set_home(buf: &mut [u8], home: Addr, crc: &RecordCrc);             // changes home and recomputes crc

pub struct SegHeader { pub stream: Stream, pub seg_id: SegId, pub created_s: u32, pub seg_seq: u64,
                       pub first_lsn: Lsn, pub next_seg: Option<SegId>, pub epoch: u32, pub store_id: u64,
                       pub chain_seq: u64 }
pub fn encode_seg_header(h: &SegHeader, out: &mut [u8]);
pub fn decode_seg_header(buf: &[u8]) -> Result<SegHeader, RecordError>;

pub enum WalkStop { End, Stopped { offset: u32 }, Invalid { offset: u32, err: RecordError } }
pub fn walk_segment<'a>(seg: &'a [u8], from: u32, crc: &RecordCrc, f: impl FnMut(u32, RecordRef<'a>) -> bool) -> WalkStop;
```

  - `epoch` is the epoch of the run that wrote the record (`formats.md` section 6). A record with a `home` value is a hot copy.
  - `encode`: an `out` shorter than `total_len` is a programming error (panic). The padding is 0 bytes.
  - `decode(buf, max_len)`: `max_len` is the number of bytes from the start of the record to the end of the segment. The checks follow `formats.md` section 6, considered in this order: a `buf` shorter than 40 bytes is `TooShort`; a `total_len` that is not a multiple of 8, is less than 40, or exceeds `max_len` is `BadLength`; a `buf` shorter than `total_len` is `TooShort`; a `ver` other than 1 is `BadVersion`; a reserved bit of `flags` other than 0 is `BadReserved`; a `key_len` or `val_len` out of limits, or a `total_len` that does not match the formula, is `BadLimits`; a wrong `crc` is `BadCrc`.
  - `decode_seg_header` follows the validity conditions in `formats.md` section 7.1: a `buf` shorter than 64 bytes is `TooShort`; a wrong `magic` is `BadMagic`; a `ver` other than 1 is `BadVersion`; `flags` or a reserved area other than 0 is `BadReserved`; a `stream` code that is not in section 7.2 is `BadLimits`; a wrong `crc` is `BadCrc`. A `next_seg` equal to `NONE_U32` on disk is `None`.
  - `walk_segment` walks by `formats.md` section 7.4, starting at `from`. The function `f` receives the offset and the record, and returns `true` to continue, `false` to stop. When `f` returns `false`, the result is `WalkStop::Stopped { offset }`, where `offset` is the position of the next record not yet visited, so that background work can continue at the next `tick`. Reaching the end of the segment is `End`. Meeting a record that is not valid is `Invalid` with its position.
  - `BadMagic` is also used for the superblock in stage 3.
- **Acceptance:**
  1. Encoding then decoding returns every field exactly, including `epoch`, with keys of 1 and 255 bytes, values of 0 and 8192 bytes, with and without `home`.
  2. A fixed byte sample written by hand in the test decodes to exactly the expected values (this locks the format). A second sample for the segment header, with `epoch` and `chain_seq` not 0.
  3. Flipping one bit at a time of a valid record: `decode` never returns `Ok` with content different from the original, and never panics.
  4. `decode` on 100,000 random buffers does not panic.
  5. `walk_segment` returns the right number of records; skips over a run of 0 bytes to the next block by rule 7.4; stops with `Invalid` at the first corrupt record.
  6. `set_home` leaves the record valid with the new `home`.
  7. `decode` with a `max_len` smaller than the `total_len` of a valid record returns `BadLength`.
  8. Encoding then decoding the segment header returns every field exactly. A wrong `magic` returns `BadMagic`. Flipping one bit at a time of a valid header: `decode_seg_header` never returns `Ok` with content different from the original.
  9. `walk_segment` with `f` returning `false` at the second record: `f` is called exactly twice, and the result is `Stopped` with the `offset` of the third record. Calling again from that `offset` visits exactly the remaining records.
- **Invariants:** INV-7.
- **Review:** required.
- **Depends on:** stage 1.

### T-2.2 Index

- **Goal:** A fixed-size main table, an overflow area, and seven operations.
- **Read first:** `formats.md` sections 4, 5, 9.2 (types 1 and 2); `architecture.md` section 6.1.
- **Files touched:** `crates/emberkv-core/src/index.rs`.
- **Contract:** `Probe` and the seven operations in `architecture.md` section 6.1 (`candidates`, `insert`, `replace`, `remove`, `bump_freq`, `set_freq`, `remove_where`), with exactly the signatures there, all `pub` and all functions of `Index`. The seventh operation and the remaining functions of `Index`:

```rust
pub struct Index { /* private */ }
impl Index {
    pub fn new(nbuckets: u32) -> Index;
    pub fn remove_where(&mut self, f: impl FnMut(u32, Slot) -> bool) -> u64;
    pub fn used_slots(&self) -> u64;
    pub fn overflow_buckets(&self) -> u32;
    pub fn memory_bytes(&self) -> u64;                       // main table + overflow area
    pub fn for_each_slot(&self, f: impl FnMut(u32 /*primary bucket*/, Slot));
    pub fn export_page(&self, page: u32, primary: &mut [u64; 512], overflow: &mut Vec<u64>);
    pub fn import_page(&mut self, page: u32, primary: &[u64; 512], overflow: &[u64]);
}
```

  - `candidates` returns slots in the walk order of `formats.md` section 5. The return type is `Candidates`: a type written in the project (no added library) that holds 8 slots on the stack and spills into a `Vec`; it has `len`, `is_empty`, `iter`. `iter` yields the `Slot`s in exactly the walk order.
  - `remove_where`: the first argument of `f` is the primary bucket number. The function removes every slot for which `f` returns `true` and returns the number of slots removed. An overflow bucket that becomes empty is removed from the chain as in `remove`. Where it is used later: removing every cache-class slot at recovery (stage 3), and sweeping the index when a cache segment has a corrupt record (stage 5).
  - An overflow bucket in the free list is always all 0 bytes, word 7 included. The free list is kept in a separate structure, not threaded through word 7.
  - `for_each_slot` visits every non-empty slot, together with the primary bucket number of the chain that holds it.
  - `export_page` and `import_page` serve the checkpoint; the place that uses them is T-6.2. This task declares, implements and tests both. Page `page` consists of primary buckets `64 × page` to `64 × page + 63`; the main table has `ceil(nbuckets / 64)` pages.
    - `export_page` copies the 512 words of the page into `primary`, where word 7 of each bucket is written as the number of overflow slots in that bucket's chain (0 if none). The missing buckets of the last page are word 0. Then it appends to `overflow` the non-empty overflow slots of the 64 chains, ordered by increasing bucket number and then by the walk order of the chain.
    - `import_page` does the reverse on a freshly created index: primary buckets come from `primary` (word 7 reset to 0), then the overflow slots are inserted again into newly allocated overflow buckets, linked into the right chain according to the count in word 7. A 0 slot in `overflow` still counts toward the chain's count but is skipped on insertion.
- **Acceptance:**
  1. Insert then look up finds it; `replace` changes exactly the slot that has the old address; `remove` makes the slot disappear.
  2. Insert 8 keys in the same bucket: the eighth slot is in an overflow bucket; lookup still finds all eight.
  3. Remove all slots of an overflow bucket: that bucket is removed from the chain, is all 0 bytes (word 7 included) while in the free list, and is reused at the next overflow.
  4. Two slots with the same tag and the same class in a chain: `candidates` returns both, in the right order. Nine slots with the same tag and the same class in a chain: `candidates` returns all nine, in the right order.
  5. A slot with the same tag but a different class does not appear in `candidates`.
  6. Against a `BTreeMap` model over 1,000,000 random operations, including `remove_where`: the contents always match.
  7. With `nbuckets = ceil(max_keys / 7)` and `max_keys = 1,000,000`, loading all `max_keys` keys that have random hashes: `memory_bytes / used_slots <= 13.0`.
  8. `remove_where` removes exactly the slots for which `f` returns `true`, returns the exact number removed, and removes from the chain every overflow bucket that becomes empty.
  9. Build an index that has an overflow chain up to three buckets long and an `nbuckets` that is not a multiple of 64. Call `export_page` for every page, then `import_page` into an `Index::new` with the same `nbuckets`: the `candidates` of every `Probe` return the same sequence of slots as the original index, and `used_slots` are equal. Word 7 of each bucket in `primary` equals the number of overflow slots of that chain.
  10. Set one slot in `overflow` to 0 before `import_page`: that slot is not in the new index, and the other slots still go back to their own chains.
- **Invariants:** INV-7, INV-8.
- **Review:** required.
- **Depends on:** stage 1.

### T-2.3 Segment table and the RAM segment store

- **Goal:** Allocate, hold and return segments that live only in RAM; two FIFO queues.
- **Read first:** `architecture.md` sections 7.1, 7.3, 8.1; `formats.md` sections 7.1, 7.4.
- **Files touched:** `crates/emberkv-core/src/segtab.rs`.
- **Contract:**

```rust
pub struct SegTab { /* private */ }
impl SegTab {
    pub fn new(ram_segs: u32, ssd_segs: u32, store_id: u64) -> SegTab;         // stage 2 calls it with (ram_segs, 0, 0)
    pub fn alloc_ram(&mut self, stream: Stream, now: Time) -> Option<SegId>;   // the smallest free id; the segment header is already in place
    pub fn free_ram(&mut self, seg: SegId);
    pub fn meta(&self, seg: SegId) -> Option<&SegMeta>;
    pub fn meta_mut(&mut self, seg: SegId) -> Option<&mut SegMeta>;
    pub fn append(&mut self, seg: SegId, spec: &RecordSpec) -> Option<Addr>;   // None if there is not enough room
    pub fn read(&self, addr: Addr) -> Option<Result<RecordRef<'_>, RecordError>>;   // None if the segment has no image
    pub fn seal(&mut self, seg: SegId);
    pub fn ram_free(&self) -> u32;
    pub fn ram_used(&self) -> u32;
}

pub struct Fifo { /* private */ }     // queue of closed SegIds, first in first out
impl Fifo {
    pub fn new() -> Fifo;
    pub fn push_back(&mut self, seg: SegId);
    pub fn pop_front(&mut self) -> Option<SegId>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
```

  - `SegMeta`, `SegState`, `SegImage` are exactly as in `architecture.md` section 7.1, with every field `pub`. `SegState` carries the numeric codes `Free = 0, Reserved = 1, Open = 2, Sealed = 3, PendingFree = 4`. This task creates `SegMeta` with every field, including the ones that later stages use (`flushed`, `durable`, `first_lsn`, `last_lsn`, `bad`, `free_at_alloc`, `reserve_at_alloc`). A RAM segment has `bad = false`, `free_at_alloc = NONE_U32`, `reserve_at_alloc = 0`.
  - `alloc_ram` accepts `Stream::RamNew` or `Stream::RamHot`. The id of a RAM segment is `RAM_SEG_BASE` plus the index; it always takes the smallest free id. A new segment is in state `Open`, has a `Mutable` image and `fill = 64`.
  - The image of a segment is zeroed each time it is allocated, even when an old buffer is reused. The walk rule in `formats.md` section 7.4 depends on this.
  - The header of a RAM segment: `seg_seq` is the shard's next number (starting from 1), `first_lsn = 0`, `next_seg = NONE_U32`, `chain_seq = 0`, the current `epoch` (0 in stage 2), the given `store_id`, `created_s = now.wall_s`. `SegTab` keeps the `seg_seq` counter, shared by all write streams, and keeps the current `epoch`.
  - `append` appends a record at `fill` of a `Mutable` image, then updates `fill`, `rec_total` and `max_expire`. `read` decodes the record at `addr` from the image. `seal` moves the segment to `Sealed`. `free_ram` returns the segment and drops the image.
  - `ram_used` counts according to `architecture.md` section 8.1; in this stage that is the number of RAM segments currently allocated. `ram_free` equals `ram_segs` minus `ram_used`.
- **Acceptance:**
  1. After allocating `ram_segs` segments, the next allocation returns `None`; return one and exactly that id can be allocated again.
  2. `append` returns increasing addresses, multiples of 8; when there is not enough room it returns `None` and does not change `fill`.
  3. `read` returns exactly the record just appended; with the address of a segment that was returned, it returns `None`.
  4. Every newly allocated segment has a header that is valid under `decode_seg_header`: `seg_seq` increases by 1 with each allocation starting from 1, `first_lsn = 0`, `next_seg` is `None`, `chain_seq = 0`, `epoch = 0`, `store_id` equals the value passed to `new`, `created_s = now.wall_s`.
  5. `rec_total` increases exactly with the number of appends.
  6. Allocate a segment, append a few records, return it, then allocate again: the new image is all 0 bytes from offset 64, and `walk_segment` on that image returns `End` without visiting any record.
  7. The `SegMeta` of a newly allocated RAM segment has `bad = false`, `free_at_alloc = NONE_U32`, `reserve_at_alloc = 0`.
  8. `Fifo` returns the ids in exactly the order they were pushed; `is_empty` is true if and only if `len` equals 0.
- **Invariants:** INV-15.
- **Review:** not needed.
- **Depends on:** T-2.1.

### T-2.4 GET, PUT, DELETE for the cache class

- **Goal:** The three commands run entirely in RAM, with the right rules for tag collisions and expiry.
- **Read first:** `architecture.md` sections 4.1, 4.2, 6.2, 6.3, 8.2, 9.1 (steps 1 to 3), 9.2, 9.4, 18, 19; `protocol.md` section 3; `sim.md` section 6.7.
- **Files touched:** `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/stats.rs`, `crates/emberkv-core/src/shard.rs`.
- **Contract:**
  - `Shard` has the functions in `architecture.md` section 4.1 and implements `Machine`, `phase` included. `Shard::open` builds `Index::new(cfg.nbuckets)` and `SegTab::new(cfg.ram_segs, 0, 0)`; hashing uses `cfg.hash_seed`. `check_invariants` returns `Ok(())` until T-2.6.
  - `Shard::open` with `ram_only = true` goes to `Ready` at once, emitting no action. If `ram_segs` is less than `RAM_SEGS_MIN`, `open` emits `Fatal`.
  - The order of checks for every command: length limits (an empty key gets `ERR_BAD_REQUEST`; a key longer than `KEY_MAX` or a value longer than `VAL_MAX` gets `ERR_TOO_LARGE`), class (`Durable` gets `ERR_BAD_REQUEST` in this stage), shard (`ERR_WRONG_SHARD` if `nshards > 1` and it is wrong), and only then processing.
  - Time: every expiry comparison uses `wall = max(now.wall_s, wall_floor)` (`architecture.md` section 4.1). On a pure-RAM shard, `wall_floor` starts at 0 and rises with the largest `wall` ever seen.
  - `expire_at = wall + ttl_s` if `ttl_s > 0`, using saturating addition; otherwise 0. `wall` here is the store time at the moment the request reached the shard, not the moment the command was rerun after being queued behind a lock.
  - Comparing keys means comparing both the bytes of the key and the class bit of the record with the class of the slot (`architecture.md` section 6.2).
  - A candidate for which `SegTab::read` returns `None` or `Err` on a pure-RAM shard is an error of the store, and must not cause a panic: the core skips that candidate, and `check_invariants` is where the error is reported (INV-7).
  - A PUT that overwrites a key already in RAM: after replacing the slot, `freq` of the slot is set according to `architecture.md` section 8.2 (0, or 1 if it hits the "recently dropped" filter).
  - In this task there is no eviction yet (T-2.5): when no free RAM segment is left, PUT gets `ERR_FULL`.
  - The per-key lock table (`BTreeMap<u64, VecDeque<OpId>>`) and the type `OpId` (a 32-bit index plus a 32-bit generation number) are present with exactly the structure in `architecture.md` section 6.3, although in this stage no operation holds a lock. The table of pending operations (`architecture.md` section 9.5) belongs to T-3.3.
  - `Stats` is a struct with `pub u64` fields. This task creates every field marked "From stage 2" in the table in `architecture.md` section 19, with exactly those names and in the table's order. `Op::Stats` returns one `name=value` line per field, in that order.
  - `Event::Shutdown`: go to `Draining`; new requests get `ERR_SHUTTING_DOWN`; in stage 2 there is no pending operation, so it emits `Action::Stopped` in that same `handle` call; after that it ignores every event. `ConnClosed`: does nothing. `ReadDone`, `WriteDone`, `SyncDone` in stage 2: ignored.
- **Acceptance:**
  1. PUT then GET returns the right value. PUT twice then GET returns the later one.
  2. DELETE then GET returns `NOT_FOUND`. DELETE of a key that does not exist returns `OK`.
  3. PUT with `ttl_s = 10`; GET when `wall_s` has risen by 9 returns the value; risen by 10 returns `NOT_FOUND`, and the slot has been removed.
  4. Two different keys forced into the same bucket and the same tag (pick the seed and keys in the test): both GETs are correct; PUTting one key again does not lose the other.
  5. The same key string in the cache class and the durable class: the durable-class command gets `ERR_BAD_REQUEST`, and does not affect the cache-class key.
  6. A 0-byte key gets `ERR_BAD_REQUEST`. A key of `KEY_MAX + 1` bytes and a value of `VAL_MAX + 1` bytes get `ERR_TOO_LARGE`.
  7. Each `Request` gets exactly one `Reply`.
  8. After a series of PUTs that overwrite the same key, `rec_live` of the old segments decreases accordingly.
  9. `STATS` has all the stage 2 names in the table in `architecture.md` section 19, in exactly the table's order. After one PUT, one GET that hits and one GET that misses: `put_cache`, `hit_ram_cache`, `miss_cache` each equal 1 and `get_cache` equals 2.
  10. `Shutdown`: that `handle` call emits exactly one `Action::Stopped`; `phase()` returns `Stopped`; a `Request` arriving after that produces no action.
  11. `ConnClosed`, `ReadDone`, `WriteDone`, `SyncDone` produce no action and do not change the state of the shard.
  12. `Shard::open` with `ram_segs = RAM_SEGS_MIN - 1` emits `Fatal`. With `ram_segs = RAM_SEGS_MIN`, `phase()` returns `Ready` and there is no action.
  13. PUT with `ttl_s = 10` at `wall_s = 1000`; another request arrives at `wall_s = 1011`; then the clock goes back to 1005 and GET that key: it returns `NOT_FOUND`.
  14. PUT a key, GET it three times, then PUT over it: `freq` of the new slot equals 0.
- **Invariants:** INV-2, INV-3, INV-5, INV-8, INV-22, INV-23.
- **Review:** required.
- **Depends on:** T-2.2, T-2.3.

### T-2.5 Eviction from RAM and the background schedule

- **Goal:** When RAM is full, cold records are dropped and hot records stay.
- **Read first:** `architecture.md` section 6.3 (the paragraph "Background work and locks"), 8, 15, 19; `formats.md` section 7.4.
- **Files touched:** `crates/emberkv-core/src/ram.rs`, `crates/emberkv-core/src/sched.rs`, `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/shard.rs`.
- **Contract:**
  - The new region and the hot region are two `Fifo`s. The quota of the new region is `max(1, ram_segs × NEW_AREA_PCT / 100)` (integer division); the hot region gets the rest.
  - Eviction runs when the number of free RAM segments is below `RAM_FREE_MIN`: it takes the head of the new-region queue if the new region exceeds its quota, otherwise the head of the hot-region queue. If the chosen queue is empty, it takes the other one.
  - Evicting a `RAM_NEW` segment follows the table in `architecture.md` section 8.3 (without the row "store with SSD"). Evicting a `RAM_HOT` segment follows the table in section 8.4 (without the hot copy row and the row "store with SSD").
  - The first row of both tables must be present, although in this stage no operation holds a lock: a live record whose lock is held is left in place; the segment is not freed and is considered again at the next `tick`.
  - If a `RAM_HOT` segment cannot be allocated to copy into, the record is handled as if it had `freq = 0`.
  - Eviction runs in `tick`, at most `TICK_BUDGET` records each time, and remembers the position it is walking between runs (`WalkStop::Stopped`).
  - Urgent eviction: when a PUT cannot allocate a segment, evict one whole segment right in `handle`, then try again once. If eviction by `tick` is in the middle of a segment, urgent eviction continues that same segment to the end before considering the next segment in the queue. A segment that still has locked records is skipped, and the next segment in the queue is tried. If no segment can be freed, or the retry still cannot allocate, the command gets `ERR_FULL`.
  - The "recently dropped" filter follows `architecture.md` section 8.5.
  - `tick` emits `WakeAt` at `now.mono_ns + TICK_WAKE_NS` while eviction work is unfinished.
  - This task increases the counters `ram_drop_cold`, `ram_drop_expired`, `ram_to_hot`, with the meaning in the table of `architecture.md` section 19.
- **Acceptance:**
  1. Write 10 times the RAM, reading nothing: no PUT gets `ERR_FULL`; the number of RAM segments in use never exceeds `ram_segs`.
  2. A key that is GET regularly while writes overflow RAM: that key can still be GET at the end.
  3. A key that is never read: after writes overflow RAM, GET returns `NOT_FOUND`.
  4. A key that was dropped and then PUT again at once: the new record has `freq = 1` (the filter hits).
  5. An expired record in a segment being evicted: the slot is removed, and the record is not copied anywhere.
  6. A record in the hot region that is no longer read is copied back at most three times, and leaves the hot region at the fourth eviction pass at the latest.
  7. The quota of the new region is 1 segment with `ram_segs` equal to 8 and to 16, and 3 segments with `ram_segs` equal to 32.
  8. The test itself holds the lock of a live record by writing directly into the lock table. Eviction in `tick` leaves that record, its slot is unchanged, and the segment is not freed. Release the lock and `tick`: the segment is freed. While the lock is still held, urgent eviction skips that segment and takes the next segment in the queue.
  9. An eviction pass by `tick` stops in the middle (a segment with more than `TICK_BUDGET` records): that `tick` emits a `WakeAt` at `now.mono_ns + TICK_WAKE_NS`. At that moment, send a PUT when no free segment is left: urgent eviction continues that same unfinished segment to the end, and none of its records is considered twice. When there is no eviction work left, `tick` emits no `WakeAt`.
  10. After acceptance items 3 and 5, `ram_drop_cold` and `ram_drop_expired` are greater than 0. After acceptance item 2, `ram_to_hot` is greater than 0.
- **Invariants:** INV-3, INV-8, INV-15.
- **Review:** required.
- **Depends on:** T-2.4.

### T-2.6 Structure checks, the scenario `cache-ram`, `mutants.sh`

- **Goal:** The real shard runs under the simulator, and the simulator proves that it catches bugs in the real shard.
- **Read first:** `sim.md` sections 2, 5, 6.4, 6.7, 7, 8, 10; `invariants.md` group B.
- **Files touched:** `crates/emberkv-core/src/check.rs`, `crates/emberkv-core/src/shard.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/workload.rs`, `crates/emberkv-sim/tests/stage2_check.rs`, `scripts/mutants.sh`, `crates/emberkv-sim/mutants/T-2.6-a.patch` to `T-2.6-d.patch`.
- **Contract:**
  - `Shard::check_invariants` calls into `check.rs`. It checks INV-7 (each slot points to a valid record, rehashing matches the bucket, tag and class, and its segment is not in state `Free` or `Reserved`), INV-8 (no two slots with the same key; use a `BTreeSet` of keys), INV-15.
  - `Shard::check_quick` checks the same invariants, but for each record reads only the header and the key: `ver`, the reserved bits, the length limits, the `total_len` formula, the hash of the key. It does not read the value and does not compute the CRC (`sim.md` section 6.4). From this stage on, any structural invariant that is added is added to both functions.
  - The error string of `check_invariants` starts with the invariant ID, for example `INV-7: …`.
  - The scenario `cache-ram`:
    - the machine is a `Shard` with `ram_only = true`, `shard_id = 0`, `nshards = 1`, `ram_segs = 16`, `nbuckets = 64`, and the fixed `hash_seed` of the table of keys that force a tag collision in `crates/emberkv-sim/src/workload.rs`;
    - cache class only; 64 to 4096 keys; values mostly 2 to 8 KiB;
    - 20% of PUTs have a TTL of 1 to 60 seconds; there are DELETEs;
    - the clock jumps; there is a forced tag collision mode; connections are closed and opened; there are deliberately wrong commands (empty key, key or value over the limit);
    - no disk, no crash;
    - the number of steps per seed is chosen so that RAM turns over at least three times.
  - `run_seed` builds a `Shard` for the scenario `cache-ram`, with the function that opens the machine calling `Shard::open`.
  - This task changes `DEFAULT_SCENARIO` in `crates/emberkv-sim/src/scenario.rs` to `cache-ram`, in the same commit.
  - `scripts/mutants.sh <T-N.x>|all` follows exactly the contract in `sim.md` section 10: for each patch file, make a copy of the working directory outside the repo (including uncommitted changes, without keeping file modification times), apply the patch file, build, run the simulation according to the first three comment lines of the file, and require the run to exit non-zero with one of the invariants on the `expect` line. The working directory is not changed. The last line when every bug is caught: `MUTANTS OK <n>/<n>`.
  - Four planted bugs, one patch file each `crates/emberkv-sim/mutants/T-2.6-<letter>.patch`, with the first three lines `# scenario: cache-ram`, `# seeds: 500`, and a line `# expect:` according to the table:

| Patch file | Bug planted in the core | `# expect:` |
|---|---|---|
| `T-2.6-a.patch` | PUT does not remove the old slot when the key is already in RAM | `INV-8, INV-3` |
| `T-2.6-b.patch` | GET does not compare the key when the tag matches | `INV-2` |
| `T-2.6-c.patch` | Drops the expiry check | `INV-5` |
| `T-2.6-d.patch` | Evicts a segment without removing the slots | `INV-7` |

- **Acceptance:**
  1. `emberkv-sim --seeds 0..2000 --scenario cache-ram` prints the last line `PASS 2000`.
  2. `scripts/mutants.sh T-2.6` prints `MUTANTS OK 4/4`. Before and after the command, `git status --porcelain` gives the same result.
  3. Temporarily add a patch file that only adds one comment line to the core (no change of behavior): `scripts/mutants.sh T-2.6` exits non-zero and prints the name of that file. Remove the file and it passes again.
  4. `scripts/sim.sh quick` prints `SIM OK` with the new `DEFAULT_SCENARIO`: 200 seeds of `cache-ram`, each seed run twice with the same `digest`.
  5. The test in `crates/emberkv-sim/tests/stage2_check.rs` rebuilds with `Harness` each scenario of acceptance items 1 to 6 of T-2.5 and calls `check_invariants` after each scenario: all pass.
  6. A unit test in `check.rs` corrupts the index by hand (inserting a slot that points into a segment with no image): `check_invariants` returns an `Err` whose string starts with `INV-7`. Another test inserts a second slot for the same key: the string starts with `INV-8`. `check_quick` gives the same result in both tests. Flipping one bit in the value of a live record: `check_invariants` returns an `INV-7` error, while `check_quick` returns `Ok`.
  7. The average time of one `cache-ram` seed (release build, the progress line of `emberkv-sim --seeds 0..2000`) is recorded in the task report, and is no more than 2 seconds on one core (`sim.md` section 7).
- **Invariants:** INV-2, 3, 5, 7, 8, 13, 15, 22, 23.
- **Review:** required.
- **Depends on:** T-2.5.

### T-2.7 Protocol

- **Goal:** Encoding and framing, pure, shared by the server and the client.
- **Read first:** all of `protocol.md`; `architecture.md` section 3.
- **Files touched:** `crates/emberkv-proto/src/lib.rs`.
- **Contract:**

```rust
pub const PROTO_VER: u32 = 1;
pub const FRAME_REQ_MIN: u32 = 12;
pub const FRAME_REQ_MAX: u32 = 1_048_576;
pub const FRAME_RESP_MIN: u32 = 8;

#[repr(u8)] pub enum Opcode { Hello = 0, Get = 1, Put = 2, Delete = 3, Stats = 4 }
#[repr(u8)] pub enum Status { Ok = 0, NotFound = 1, ErrFull = 2, ErrTooLarge = 3, ErrBadRequest = 4,
                              ErrWrongShard = 5, ErrCorrupt = 6, ErrShuttingDown = 7, ErrNotReady = 8 }
pub struct RequestFrame { pub opcode: Opcode, pub class: Class, pub req_id: u32, pub ttl_s: u32,
                          pub key: Vec<u8>, pub value: Vec<u8> }
pub struct ResponseFrame { pub status: Status, pub req_id: u32, pub payload: Vec<u8> }
pub struct Hello { pub proto_ver: u32, pub shard_id: u16, pub nshards: u16, pub hash_seed: u64,
                   pub key_max: u16, pub val_max: u32 }
impl Hello { pub fn encode(&self, out: &mut Vec<u8>); pub fn decode(payload: &[u8]) -> Option<Hello>; }

pub enum Parsed<T> { NeedMore, Frame { frame: T, consumed: usize }, Fatal }     // Fatal: the connection must be closed
pub fn parse_request(buf: &[u8]) -> Parsed<Result<RequestFrame, (u32 /*req_id*/, Status)>>;
pub fn parse_response(buf: &[u8]) -> Parsed<ResponseFrame>;
pub fn encode_request(r: &RequestFrame, out: &mut Vec<u8>);
pub fn encode_response(r: &ResponseFrame, out: &mut Vec<u8>);
```

  - The four constants above are declared only in this crate (`protocol.md` section 1). `Class`, `KEY_MAX`, `VAL_MAX` come from `emberkv-hash`; this crate does not declare them again.
  - The numeric codes of `Opcode` and `Status` follow the two tables in `protocol.md` sections 2 and 3. Commands that need no class (`HELLO`, `STATS`) carry class byte 0, that is `Class::Cache`.
  - `parse_request`: not enough bytes for the frame is `NeedMore`. A `frame_len` less than `FRAME_REQ_MIN` or greater than `FRAME_REQ_MAX` is `Fatal`. A frame with enough bytes but a wrong field inside is `Frame` carrying `Err((req_id, status))`, with `consumed` covering the whole frame:
    - `ERR_BAD_REQUEST`: unknown `opcode`, unknown `class`, `key_len` exceeding the body, `key_len` equal to 0 for a command that needs a key, `key_len` not 0 for `HELLO` and `STATS`, extra bytes after the key for a command that has no value (GET, DELETE, `HELLO`, `STATS`);
    - `ERR_TOO_LARGE`: a key longer than `KEY_MAX` or a value longer than `VAL_MAX`.

    The conditions of `ERR_BAD_REQUEST` are considered first.
  - `ttl_s` is kept unchanged in `RequestFrame`. The place that uses it ignores it for a command that is not PUT.
  - `parse_response`: a `frame_len` less than `FRAME_RESP_MIN` or exceeding the response limit in `protocol.md` section 1 is `Fatal`. An unknown `status` code is also `Fatal`.
  - `Hello::encode` appends exactly 24 bytes following the table in `protocol.md` section 4. `Hello::decode` returns `None` when the payload is not exactly 24 bytes long.
- **Acceptance:**
  1. Encoding then framing returns the request and response exactly, for every command.
  2. Feeding in one byte at a time: `NeedMore` until the last byte, then exactly one frame.
  3. Two frames stuck together: they can be split out one after the other, with the right `consumed`.
  4. A request with a `frame_len` less than `FRAME_REQ_MIN` or greater than `FRAME_REQ_MAX`: `Fatal`. A response with a `frame_len` less than `FRAME_RESP_MIN` or over the limit: `Fatal`.
  5. Unknown `opcode`, unknown `class`, `key_len` exceeding the body, `key_len` equal to 0 for GET, `key_len` not 0 for `STATS`, extra bytes after the key for GET: `Frame` carrying the error `ERR_BAD_REQUEST` with the right `req_id`.
  6. 100,000 random buffers do not cause a panic.
  7. A PUT with a key of `KEY_MAX + 1` bytes, or a value of `VAL_MAX + 1` bytes, in a valid frame: `Frame` carrying the error `ERR_TOO_LARGE` with the right `req_id`, and the next frame in the same buffer can still be split out.
  8. `Hello::encode` then `Hello::decode` returns every field exactly; the payload is 24 bytes long; `decode` on a 23-byte and a 25-byte payload returns `None`.
  9. The numeric code of every variant of `Opcode` and `Status` (cast to `u8`) matches the two tables in `protocol.md`.
- **Invariants:** INV-22.
- **Review:** required.
- **Depends on:** stage 1.

### T-2.8 io_uring: the loop and basic networking (accept, read, framing, write, `HELLO`)

- **Goal:** The real control layer can run a `Machine` over the network: receive requests, return responses.
- **Read first:** `architecture.md` sections 2, 3, 4.3, 16; `protocol.md` sections 1 to 5.
- **Files touched:** `crates/emberkv-uring/src/driver.rs`, `crates/emberkv-uring/src/conn.rs`, `crates/emberkv-uring/tests/net.rs`.
- **Contract:**

```rust
pub struct Driver<M: Machine> { /* private */ }
impl<M: Machine> Driver<M> {
    pub fn new(machine: M, listen: std::net::SocketAddr, hello: Hello) -> std::io::Result<Self>;
    pub fn run(&mut self, stop: &std::sync::atomic::AtomicBool) -> std::io::Result<()>;
    pub fn local_addr(&self) -> std::net::SocketAddr;                       // the address being listened on; gives the real port when `listen` uses port 0
}
```

  - `Driver::new` and `Driver::run` must be called on the same thread (a constraint of the `SINGLE_ISSUER` flag).
  - Add `io-uring` and `libc` with the versions in the table of `architecture.md` section 2. Every `unsafe` has a `// SAFETY:` comment.
  - The buffer of a submitted operation lives until that operation completes, even when `run` returns early or the `Driver` is dropped (`architecture.md` section 16, the bullet "Buffer lifetime").
  - The ring is opened according to `architecture.md` section 16, including the fallback path when the kernel rejects the two flags.
  - The loop has exactly the four steps in `architecture.md` section 4.3; `tick` is called after each batch of events.
  - Networking: listen at `listen` with a socket that has `SO_REUSEADDR` (`architecture.md` section 16), accept connections, read into the connection's buffer, split frames with `parse_request`. A valid frame becomes an `Event::Request` with the corresponding `Op` (`Get`, `Put`, `Delete`, `Stats`). A frame that carries an error from `parse_request` is answered directly with that error code, without going through the machine. A result of `Parsed::Fatal` closes that connection. When a connection closes, `Event::ConnClosed` is fed to the machine.
  - `Action::Reply` is converted into a `ResponseFrame` according to the status table in `protocol.md` section 3 (`Value` and `Stats` are `OK` with a payload), encoded with `encode_response`, and then written to exactly that connection.
  - `HELLO` is answered right here: `OK` with the payload `hello.encode`. The machine does not see this command.
  - The `Time` fed to the machine is the raw clock, not clamped (the core clamps it itself): `mono_ns` is monotonic, `wall_s` is Unix seconds. In this task it is taken with `std::time`; T-2.9 switches to `sys::now`.
  - In this task, when `stop` is set, `run` returns `Ok(())` at the next loop iteration. The loop does not sleep so long that it misses the flag: `run` returns within 1 second of the flag being set, even if there is no event.
  - `WakeAt`, `Stopped`, `Fatal` and the full stop sequence belong to T-2.9; in this task `Driver` ignores those three actions.
  - In this stage, on meeting `Action::Read`, `Write`, `Sync`, `Trim`, `run` returns `Err` with the message "not supported yet".
  - Integration tests talk to `Driver` with `std::net::TcpStream` and the functions of `emberkv-proto`. The client library exists from T-2.10.
- **Acceptance:**
  1. Integration test: a fake `Machine` that only echoes requests; 1,000 requests sent in a burst on one connection receive all 1,000 replies with the right `req_id`.
  2. 64 concurrent connections, 1,000 requests each: all replies arrive, no hang.
  3. The client closes the connection midway: the server does not panic, the machine receives `ConnClosed`.
  4. A frame with a wrong `frame_len`: the connection is closed, other connections are not affected.
  5. A frame that carries an error inside (unknown `opcode`): the client receives `ERR_BAD_REQUEST` with the right `req_id`, the connection is kept, and the machine receives no `Request` for that frame.
  6. Send `HELLO`: receive `OK` with a payload that decodes to exactly the `Hello` passed to `Driver::new`; the machine receives no `Request`.
  7. Set `stop` when there is no connection: `run` returns `Ok(())` within 1 second.
  8. Drop the `Driver` while 64 connections are still open and each connection still has one pending read, and then the client sends more data into those connections. Repeat 100 times: no hang, no panic. The `// SAFETY:` comment at the place where the operation is submitted states exactly what keeps the buffer alive in this case.
- **Invariants:** INV-22.
- **Review:** required (has `unsafe`).
- **Depends on:** T-2.7.

### T-2.9 io_uring: timers, backlog, stop, `Fatal`, module `sys`

- **Goal:** The rest of the control layer for this stage: the `WakeAt` marks, the limit on unanswered requests, the stop sequence, the fatal error, and the `libc` calls wrapped as safe functions.
- **Read first:** `architecture.md` sections 3, 4.2, 4.3, 16, 17; `protocol.md` section 5.
- **Files touched:** `crates/emberkv-uring/src/sys.rs`, `crates/emberkv-uring/src/driver.rs`, `crates/emberkv-uring/src/conn.rs`, `crates/emberkv-uring/tests/flow.rs`, `crates/emberkv-uring/tests/signal.rs`.
- **Contract:**

```rust
// crates/emberkv-uring/src/sys.rs: every libc call about signals and clocks is here, wrapped as a safe function
/// Raw clock: mono_ns from CLOCK_MONOTONIC, wall_s from CLOCK_REALTIME. Not clamped.
pub fn now() -> Time;
/// Installs a handler for SIGINT and SIGTERM. Both signals set the returned flag. Calling it many times returns the same flag.
pub fn stop_flag() -> std::io::Result<&'static std::sync::atomic::AtomicBool>;
```

  - The project's `unsafe` exists only in `emberkv-buf` and `emberkv-uring`. Every `libc` call is in the module `emberkv_uring::sys` and is wrapped as a safe function; the two functions above are part of stage 2. Another crate that needs signals or the clock calls them.
  - From this task, `Driver` takes `Time` from `sys::now`.
  - Timers: after an `Action::WakeAt { mono_ns }`, the loop wakes up no later than the earliest pending mark and calls `tick`.
  - Backlog: when a connection has `CONN_PENDING_MAX` unanswered requests, `Driver` stops reading that connection, and reads again when this number drops. A request is "unanswered" when it has been fed into the machine but the last byte of its response has not been written into the socket.
  - Stop: when `stop` is set, feed `Event::Shutdown` into the machine, keep running until it receives `Action::Stopped`, then `run` returns `Ok(())`. A signal that arrives while the ring is waiting makes the wait call return `EINTR`; `run` must not return `Err` because of that (`architecture.md` section 16).
  - `Action::Fatal`: `run` returns `Err` with the reason.
- **Acceptance:**
  1. A fake machine returns an 8 KiB payload for each request, so that the socket buffer fills. One connection sends 2,000 requests without reading the replies: the number of requests the machine has received never exceeds the number of responses fully written plus `CONN_PENDING_MAX`. When the client reads, the rest are processed and the client receives all 2,000 replies.
  2. `WakeAt` after 5 ms: `tick` is called again within 5 to 50 ms.
  3. Set `stop` when there is no connection: the machine receives `Event::Shutdown`, and `run` returns `Ok(())` within 1 second after the machine emits `Stopped`.
  4. A fake machine emits `Action::Fatal { reason }`: `run` returns `Err`, and the error message contains `reason`.
  5. `sys::now` called twice in a row: `mono_ns` does not decrease; `wall_s` differs by no more than 1 second from `std::time::SystemTime`.
  6. After `sys::stop_flag`, a `SIGTERM` sent to the test process itself sets the flag, and the process is not killed. Calling `stop_flag` a second time returns the same flag. With a running `Driver` that has no events, `SIGTERM` makes `run` return `Ok(())`, not `Err`. The stop flag is shared by the whole process and cannot be reset, so every experiment that sends a signal is in a single test, in a separate test file (`crates/emberkv-uring/tests/signal.rs`).
- **Invariants:** INV-22.
- **Review:** required (has `unsafe`).
- **Depends on:** T-2.8.

### T-2.10 Single-shard server and client

- **Goal:** Run `emberkv-server run --ram-only` and talk to it with the client library.
- **Read first:** `architecture.md` sections 3, 4.1, 17; `protocol.md` sections 4, 5; `formats.md` sections 2, 5.
- **Files touched:** `crates/emberkv-server/src/lib.rs`, `crates/emberkv-server/src/main.rs`, `crates/emberkv-server/tests/ram_only.rs`, `crates/emberkv-client/src/lib.rs`.
- **Contract:**
  - The command line is exactly as in `architecture.md` section 17: `emberkv-server run --ram-only --port <base port> --ram-gb <g> --max-keys <k> [--hash-seed <s>]`. `--ram-only` always runs exactly one shard (`nshards = 1`); `--hash-seed` defaults to 0. A wrong argument prints the usage and exits with code 2.
  - `main.rs` only parses the command line and then calls into `lib.rs`. `emberkv-server` has `#![forbid(unsafe_code)]`. `emberkv-server` depends on `emberkv-proto` (to build `Hello`), and uses `emberkv-client` as a dev-dependency for the integration test.
  - The `ShardConfig` of the run: `shard_id = 0`, `ram_only = true`, `nshards = 1`, `hash_seed` from `--hash-seed`, `nbuckets = ceil(max_keys / SLOTS_PER_BUCKET)`, `ram_segs` is the number of `SEG_SIZE` segments that fit in `--ram-gb` GiB. The three checkpoint knobs take their default values.
  - The server calls `Shard::open` with `Time` taken from `emberkv_uring::sys::now`. If `open` emits `Fatal`, it prints the reason to stderr and exits with code 1.
  - The server builds `Hello { proto_ver: PROTO_VER, shard_id: 0, nshards: 1, hash_seed, key_max: KEY_MAX, val_max: VAL_MAX }` and passes it to `Driver::new`. The shard listens on port `<base port>`. `Driver::new` and `Driver::run` are called on the same thread.
  - The stop flag comes from `emberkv_uring::sys::stop_flag`: `SIGINT` and `SIGTERM` set the flag. If `Driver::run` returns `Ok`, exit with code 0. If it returns `Err` (including from `Action::Fatal`), print the reason to stderr and exit with code 1.
  - Client:

```rust
pub struct Reply { pub status: Status, pub payload: Vec<u8> }

pub struct Client { /* private */ }
impl Client {
    pub fn connect(host: &str, port_base: u16) -> std::io::Result<Client>;
    pub fn get(&mut self, class: Class, key: &[u8]) -> std::io::Result<Result<Option<Vec<u8>>, Status>>;
    pub fn put(&mut self, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> std::io::Result<Result<(), Status>>;
    pub fn delete(&mut self, class: Class, key: &[u8]) -> std::io::Result<Result<(), Status>>;
    pub fn stats(&mut self, shard: u16) -> std::io::Result<String>;
    pub fn pipeline(&mut self) -> Pipeline<'_>;
}

pub struct Pipeline<'a> { /* private */ }
impl Pipeline<'_> {
    pub fn get(&mut self, class: Class, key: &[u8]) -> usize;        // returns the ordinal of the command in the batch
    pub fn put(&mut self, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> usize;
    pub fn delete(&mut self, class: Class, key: &[u8]) -> usize;
    pub fn finish(self) -> std::io::Result<Vec<Reply>>;              // in exactly the order added
}
```

  - `Class` and `KeyHash` come from `emberkv-hash`; `Status` and the frame functions come from `emberkv-proto`.
  - `Client::connect` calls `HELLO` on the base port to get `nshards` and `hash_seed`, then opens one connection to each shard. A `proto_ver` other than `PROTO_VER` is an error. Each command computes the hash with `key_hash` and chooses the shard with `KeyHash::shard`. In this stage `nshards = 1`, so every command goes to shard 0; multi-shard routing belongs to stage 8.
  - `Client::get` returns `Ok(Some(v))` on `OK`, `Ok(None)` on `NOT_FOUND`, `Err(status)` on receiving an error code. `put` and `delete` return `Ok(())` on `OK`, `Err(status)` on receiving any other code.
  - `stats(shard)` sends `STATS` to that shard and returns the counter text. A shard that does not exist, or a response that is not `OK`, is a `std::io::Error`.
  - `Pipeline::finish` sends the whole batch and then reads all the replies, matching them to the commands by `req_id`. The caller keeps each batch under the limit on unanswered requests of one connection (`protocol.md` section 5), otherwise the two ends may wait on each other.
- **Acceptance:**
  1. An integration test starts the server on a free port, runs PUT, GET, DELETE, TTL through the client, then stops the server with a signal.
  2. `stats` returns text that has `get_cache`, `put_cache`, `index_used_slots`.
  3. The server exits with code 0 within 2 seconds after `SIGTERM`.
  4. `Client::get` with the durable class returns `Ok(Err(Status::ErrBadRequest))`. `Client::get` of a key that does not exist returns `Ok(Ok(None))`.
  5. A batch of 1,000 PUT commands then a batch of 1,000 GET commands through `Pipeline`: each `finish` returns all 1,000 `Reply`s, in exactly the order added.
  6. Run the server without `--port`: it prints the usage, exit code 2.
- **Invariants:** INV-22.
- **Review:** not needed.
- **Depends on:** T-2.6, T-2.9.

### T-2.11 Minimal load generator and the H1 measurement

- **Goal:** Measure the RAM of the index per key, and have a throughput number for reference.
- **Read first:** `design.md` section 6; `architecture.md` sections 17, 19.
- **Files touched:** `crates/emberkv-bench/src/lib.rs`, `crates/emberkv-bench/src/main.rs`, `crates/emberkv-bench/src/hist.rs`, `scripts/bench.sh`.
- **Contract:**
  - The command line follows `architecture.md` section 17: `emberkv-bench <subcommand> --host <host, default 127.0.0.1> --port <base port> …`. `main.rs` only parses the command line and then calls into `lib.rs`. Every subcommand talks to the server through `emberkv-client`.
  - `emberkv-bench fill --keys <n> --key-size <k> --value-size <v> --class cache`: PUT `n` different keys. Send in batches smaller than the limit on unanswered requests of one connection (`protocol.md` section 5).
  - `emberkv-bench mix --keys <n> --get-pct <p> --seconds <s> --conns <c> --zipf <θ>`: run a closed loop on `c` connections, then print four `name=value` lines: `ops_per_s`, `p50_us`, `p99_us`, `p999_us`.
  - A percentile meter written in the project, in `hist.rs`:

```rust
pub struct Histogram { /* private */ }
impl Histogram {
    pub fn new() -> Histogram;
    pub fn record(&mut self, nanos: u64);
    pub fn merge(&mut self, other: &Histogram);        // combines the results of many connections
    pub fn percentile(&self, p: f64) -> u64;           // p in (0, 100]; returns nanoseconds
    pub fn count(&self) -> u64;
}
impl Default for Histogram;
```

    The bins are on a log scale: 128 sub-bins for each power of 2, so the relative error of each bin is no more than 1%. It covers 1 microsecond to 100 seconds; samples outside the range are folded into the first or the last bin.
  - `scripts/bench.sh h1`: start the server `--ram-only` with `--max-keys` of 10 million, load all 10 million keys with a 16-byte value (RAM must be enough that no key is evicted), read `STATS`, print H1 = `index_bytes / index_used_slots`. The script checks that `index_used_slots` equals 10 million before printing; otherwise it exits non-zero. The script only prints the measured number and does not compare it with a threshold itself.
- **Acceptance:**
  1. `scripts/bench.sh h1` runs to the end and prints H1 = `index_bytes / index_used_slots`.
  2. `mix` runs for 30 seconds with 16 connections with no errors and prints all four lines.
  3. With 1,000,000 samples produced by a fixed generator, spread over many orders of magnitude: p50, p99, p99.9 of `Histogram` deviate by no more than 1% from the value computed by sorting.
  4. Two `Histogram`s that receive the two halves of the same sequence of samples and then `merge`: every percentile equals that of one `Histogram` that received the whole sequence.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-2.10.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` runs the `sim-full` line below and prints `SIM OK` with the total number of seeds.
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-2.6` prints `MUTANTS OK 4/4`.
- The H1 measurement has been run and is in the stage close report (threshold: not more than 13 bytes per key when the store holds all `max_keys` keys).
- The results of `scripts/bench.sh h1` and of `emberkv-bench mix`, with the machine configuration, are in the stage close report `docs/reports/stage-2-close.md`.
- Reviews of T-2.1, T-2.2, T-2.4, T-2.5, T-2.6, T-2.7, T-2.8, T-2.9 are PASS.

## Risks and decisions for the human

- **H1 `MISSED`.** The calculation gives about 12.9 bytes per key. If the measurement comes out higher than 13, check that overflow buckets are returned to the free list before thinking about changing the bucket structure. A result of `MISSED` or `INCONCLUSIVE` does not block closing the stage; do not change the threshold after seeing the numbers.
- **io_uring on WSL2.** If the kernel rejects the `DEFER_TASKRUN` flag, the control layer must fall back to a configuration without that flag by itself (`architecture.md` section 16).
- **Unexpectedly low throughput.** This stage optimizes nothing. Investigate only if it is below 100,000 operations per second on one core.

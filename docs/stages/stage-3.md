# Stage 3: Durable log D0

Spec status: APPROVED

## Goal

The durable class works and survives crashes, in the simulator. Durable commands are appended to the D0 log, committed in batches, and acknowledged only after fsync. Recovery replays the whole D0 chain from the start. There is no checkpoint yet, no cold read, and no run on real files.

## Scope

- In: the SSD part of `segtab`, `superblock`, `io` (the table of pending I/O), `commit`, the durable-class commands in `ops`, `recover` (full replay), the scenario `durable-basic` with crashes on a real shard.
- Out: evicting D0 images from RAM, reading the SSD to serve commands, the cache stream on the SSD, checkpoint, the cleaner, real file I/O.

Two temporary limits of this stage:

- Every D0 segment keeps its image in RAM forever. The image of a fully durable D0 segment still enters the new-region queue (`architecture.md` section 10.3), but the evictor skips it because there is no SSD read path yet. When RAM has no room left for D0 images, durable commands get `ERR_FULL`.
- During recovery, every D0 segment is read in and kept as an image, so the verification step always compares keys in RAM.

## Tasks

Six tasks, done in numeric order. Conventions common to this stage:

- The conventions about `pub`, about derive, and about acceptance criteria that can be run as commands are the same as in stage 2 (`docs/stages/stage-2.md`, start of the section "Tasks").
- Unit tests live in the task's own source file. Tests that need a fake disk are placed in `crates/emberkv-sim/tests/stage3_*.rs` and use `Harness` (`docs/stages/stage-1.md`, T-1.8). When the thing under test is not a `Machine` (the function `format`, `D0Log`), the test calls `SimDisk` directly.
- Lost writes, torn writes and junk bytes on disk are built with `Harness::crash` using a `CrashProfile` that forces one fate, or with `SimDisk::poke` together with the functions `encode_seg_header` and `encode`.
- The number of segments a checkpoint needs in this stage is `N = 0`. According to the table in `architecture.md` section 7.2 and the constants in `formats.md` section 1, the reserve levels are: `RESERVE_CKPT = 2`, `RESERVE_CLEAN = 6`, `RESERVE_DELETE = 8`, `RESERVE_PUT = 10`.
- Every record and every segment header written in a run carries the `epoch` of that run (`formats.md` section 8.1).

### T-3.1 SSD segments, superblock, creating a store

- **Goal:** Allocate SSD segments, read and write the superblock, and the procedure that creates a new store.
- **Read first:** `formats.md` sections 7.1, 7.5, 8; `architecture.md` sections 7.1, 7.2, 7.3, 8.1, 17.
- **Files touched:** `crates/emberkv-core/src/superblock.rs`, `crates/emberkv-core/src/segtab.rs`, `crates/emberkv-sim/tests/stage3_format.rs`.
- **Contract:**

```rust
// superblock.rs
pub struct Superblock { pub shard_id: u16, pub nshards: u16, pub store_id: [u8; 16], pub hash_seed: u64,
                        pub ssd_segs: u32, pub nbuckets: u32, pub sb_seq: u64, pub clean: bool,
                        pub ckpt_first_seg: Option<SegId>, pub d0_first_seg: SegId, pub ckpt_lsn: Lsn, pub wall_floor: u32,
                        pub epoch: u32 }
pub fn encode_superblock(sb: &Superblock, out: &mut [u8; 4096]);
pub fn decode_superblock(buf: &[u8]) -> Result<Superblock, RecordError>;
pub fn pick_superblock(a: &[u8], b: &[u8]) -> Option<Superblock>;       // the valid copy with the largest sb_seq
pub fn superblock_offset(sb_seq: u64) -> u64;                           // odd: 0; even: 4096

pub struct FormatConfig { pub shard_id: u16, pub nshards: u16, pub ssd_segs: u32, pub nbuckets: u32 }
/// Emits the write actions for a new store: two superblocks, then Sync. Writes nothing to the segment area.
pub fn format(cfg: &FormatConfig, store_id: [u8; 16], hash_seed: u64, now: Time, out: &mut Vec<Action>);

// segtab.rs
impl SegTab {
    pub fn set_epoch(&mut self, epoch: u32);                                    // epoch written into the header of segments opened afterwards
    pub fn alloc_ssd(&mut self, stream: Stream, now: Time) -> Option<SegId>;    // according to the reserve levels in section 7.2
    pub fn reserve_ssd(&mut self, stream: Stream) -> Option<SegId>;             // state Reserved
    pub fn open_reserved(&mut self, seg: SegId, first_lsn: Lsn, next_seg: Option<SegId>, chain_seq: u64, now: Time) -> bool;
    pub fn ssd_free(&self) -> u32;
}
```

  - `Superblock` follows the table in `formats.md` section 8.1. `ckpt_first_seg` is `None` when the value on disk is `NONE_U32`.
  - `decode_superblock`: a `buf` shorter than 4096 bytes is `TooShort`; a wrong `magic` is `BadMagic`; a `ver` other than 1 is `BadVersion`; a reserved area that is not 0 is `BadReserved`; a `seg_size` other than `SEG_SIZE`, a `block` other than `BLOCK`, or an `ssd_segs` greater than `MAX_SSD_SEGS` is `BadLimits`; a wrong `crc` is `BadCrc`.
  - `format` is in `superblock.rs`. It emits exactly three actions: `Write` copy A (offset 0, `sb_seq = 1`, `IoId(1)`), `Write` copy B (offset 4096, `sb_seq = 2`, `IoId(2)`), then `Sync` (`IoId(3)`). The two copies are the same in every other field: `epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`, `wall_floor = now.wall_s`.
  - `format` writes nothing to the segment area, and assumes that area is all 0 bytes (the file has just been created). The header of the first D0 segment reaches the disk with the first commit, like every other D0 segment.
  - `format` is not a state machine. The caller performs the three actions in order and waits for each to complete: `Sync` is submitted only after both `Write`s have completed.
  - `ssd_segs` greater than `MAX_SSD_SEGS`: `format` emits a single `Action::Fatal`.
  - The SSD part of `SegTab`: the free list is a `BTreeSet<SegId>`, and the smallest id is always taken. `alloc_ssd` and `reserve_ssd` allocate only when the number of free segments is greater than the reserve level that applies to that stream (`architecture.md` section 7.2): CKPT is 0; D1, D2 are `RESERVE_CKPT`; D0 is `RESERVE_CLEAN`; stream C is `RESERVE_PUT`. At allocation time, `SegMeta` records `free_at_alloc` (the number of free segments just before the allocation) and `reserve_at_alloc` (the level just applied).
  - `alloc_ssd`: `Free` to `Open`. The segment gets a `Mutable` image that has been zeroed, a header like that of a RAM segment (`first_lsn = 0`, `next_seg = NONE_U32`, `chain_seq = 0`), and `fill = 64`. The image counts toward `ram_segs`, except for the CKPT stream (`architecture.md` section 8.1); if there is no RAM segment left for an image, it returns `None` and takes no SSD segment.
  - `reserve_ssd`: `Free` to `Reserved`, with no image yet. D0 uses it to reserve the next segment in advance.
  - `open_reserved`: `Reserved` to `Open`. It allocates a `Mutable` image that has been zeroed, writes the header into the image (the shard's next `seg_seq`, the current `epoch`, `store_id`, `created_s = now.wall_s`, together with the given `first_lsn`, `next_seg`, `chain_seq`), and sets `fill = 64`. It returns `false` and changes nothing when `seg` is not `Reserved`, or when there is no RAM segment left for the image.
  - `set_epoch` sets the epoch that `SegTab` writes into the header of every segment opened afterwards, RAM and SSD alike. Before the first call the epoch is 0.
- **Acceptance:**
  1. Encoding then decoding a superblock returns every field exactly, including `epoch`; a fixed byte sample decodes correctly. A wrong `magic` returns `BadMagic`.
  2. `pick_superblock`: two valid copies choose the larger `sb_seq`; one corrupt copy chooses the other; both corrupt gives `None`.
  3. `superblock_offset(1) == 0`, `superblock_offset(2) == 4096`.
  4. `alloc_ssd` and `reserve_ssd` always return the smallest id that is still free and respect the reserve levels: stream C cannot allocate when the free count is not greater than `RESERVE_PUT`; D0 cannot allocate when the free count is not greater than `RESERVE_CLEAN`; D1 and D2 cannot allocate when the free count is not greater than `RESERVE_CKPT`; CKPT can allocate as long as any segment is free.
  5. After `format` on an empty `SimDisk`, reading back shows two valid superblocks: copy A has `sb_seq = 1`, copy B has `sb_seq = 2`, every other field is the same (`epoch = 0`, `clean = 0`, no checkpoint, `d0_first_seg = 0`, `ckpt_lsn = 0`). `format` emits no `Write` with an offset from `SEG_BASE` on, and the segment area is still all 0 bytes: there is no D0 segment header on disk yet.
  6. A freshly allocated SSD segment has `free_at_alloc` equal to the number of free segments just before the allocation, `reserve_at_alloc` equal to the level of its stream, and `free_at_alloc > reserve_at_alloc`.
  7. `reserve_ssd` then `open_reserved`: the segment goes to `Open`; the image has a valid header with exactly the given `first_lsn`, `next_seg`, `chain_seq`, an `epoch` equal to the value of the most recent `set_epoch`, the `store_id` of the `SegTab`, and a `seg_seq` greater than every `seg_seq` allocated before, including those of RAM segments. `open_reserved` on a `Free` segment returns `false`.
  8. `format` with `ssd_segs = MAX_SSD_SEGS + 1` emits a single `Fatal`.
- **Invariants:** INV-16, INV-19.
- **Review:** required.
- **Depends on:** stage 2.

### T-3.2 The D0 log and commit

- **Goal:** Append records to D0 and push them to disk in batches.
- **Read first:** `architecture.md` sections 4.1 (the convention on `Sync`), 9.5, 10; `formats.md` sections 7.1, 7.4, 7.5.
- **Files touched:** `crates/emberkv-core/src/commit.rs`, `crates/emberkv-core/src/io.rs`, `crates/emberkv-core/src/segtab.rs`, `crates/emberkv-sim/tests/stage3_commit.rs`.
- **Contract:**

```rust
// io.rs: the table of pending I/O
pub struct IoTable { /* private */ }                                  // slab
impl IoTable {
    pub fn new() -> IoTable;
    pub fn alloc(&mut self, purpose: IoPurpose) -> IoId;
    pub fn take(&mut self, io: IoId) -> Option<IoPurpose>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
pub enum IoPurpose { /* variants are added stage by stage: CommitWrite, CommitSync, BootRead, SbWrite, SbSync, GetRead, VerifyRead, SegWrite, BgRead, CkptWrite, CkptSync */ }

// commit.rs
pub struct D0Record<'a> { pub expire_at: u32, pub tombstone: bool, pub key: &'a [u8], pub value: &'a [u8] }

pub struct D0Log { /* private */ }
impl D0Log {
    pub fn new(first_seg: SegId, epoch: u32) -> D0Log;                                   // a store that was just created
    pub fn resume(tail: Addr, reserved: Option<SegId>, next_lsn: Lsn, chain_seq: u64, epoch: u32) -> D0Log;   // after recovery
    /// Appends one record; the next LSN is issued only when the append succeeds. None if it cannot append.
    pub fn append(&mut self, segtab: &mut SegTab, rec: &D0Record, now: Time) -> Option<(Lsn, Addr)>;
    /// Starts a commit if the conditions are met. Returns true if it emitted an action.
    pub fn pump(&mut self, segtab: &mut SegTab, io: &mut IoTable, out: &mut Vec<Action>) -> bool;
    pub fn on_write_done(&mut self, io: IoId, out: &mut Vec<Action>);
    /// Returns the new LSN mark that is now durable.
    pub fn on_sync_done(&mut self, io: IoId, segtab: &mut SegTab) -> Lsn;
    pub fn durable_lsn(&self) -> Lsn;
    pub fn in_flight(&self) -> bool;
}
```

  - `IoTable` is a slab. `alloc` issues an `IoId` that does not collide with any `IoId` still pending; `take` removes the entry and returns its purpose, or `None` for an unknown `IoId`. This task creates the two variants `CommitWrite` and `CommitSync` of `IoPurpose`; T-3.4 adds `BootRead`, `SbWrite`, `SbSync`; the remaining variants belong to later stages. The fields of each variant are set by the task that creates it.
  - The state of the segments is set up in advance by the caller in `SegTab` before creating the `D0Log`:
    - `D0Log::new(first_seg, epoch)`: `first_seg` is `Reserved` for D0. The first `append` opens it with `chain_seq = 1` and `first_lsn = 1`. The first LSN issued is 1.
    - `D0Log::resume(tail, reserved, next_lsn, chain_seq, epoch)`: `chain_seq` is that of the segment containing `tail`. Either that segment is `Open` (it has an image, and `fill` equals the offset of `tail`) and `reserved` is its next `Reserved` segment; or that segment is `Reserved`, `tail` is at offset 64 and `reserved` is `None`, in which case the first `append` opens it with the given `chain_seq`.
  - `append` builds a durable-class record from the `D0Record`: the next `lsn`, the `epoch` of the `D0Log`, no `home`. The record is appended at `fill` of the open D0 segment.
  - Opening a D0 segment (the first append, or when `fill + total_len > SEG_SIZE`): first reserve the next segment with `reserve_ssd(Stream::D0)`, then call `open_reserved` with `next_seg` being the segment just reserved and `chain_seq` equal to that of the previous segment plus 1. The old segment, if any, is closed (`seal`). If the next segment cannot be reserved, or `open_reserved` returns `false`, nothing is opened: `append` returns `None`, no LSN is issued, and all state stays unchanged.
  - The header of a D0 segment, with the `next_seg` that was reserved, is in the image from the moment it is opened and reaches the disk in the first write into that segment. This holds for the first D0 segment of the store as well.
  - The condition for starting a commit (`architecture.md` section 10.2 step 1): no commit is running, and there is at least one record not yet submitted. A segment that has only a header has nothing to submit.
  - The write range of each segment in a batch is `[flushed, round_up(fill, BLOCK))`, copied into a new `AlignedBuf`.
  - After submitting, `fill` of the open segment equals `flushed`: the next record starts in a new block.
  - `pump` issues through `IoTable` one `IoId` for each `Write` of the batch (`CommitWrite`) and one `IoId` for the batch's `Sync` (`CommitSync`). `Sync` is emitted only after every `WriteDone` of the batch has arrived; `on_write_done` emits it with the `IoId` issued in advance.
  - `on_sync_done` sets `durable_lsn` to the last LSN of the batch, and `durable` of the segments in the batch to the `flushed` value at submit time.
  - `on_write_done` and `on_sync_done` accept only events that carry no error. Events that carry an error are handled by `Shard::handle` in T-3.3.
- **Acceptance:**
  1. Append three records then `pump`: one `Write` starting at offset 0 of the segment (including the segment header), with a length that is a multiple of `BLOCK`; after `WriteDone` there is exactly one `Sync`; after `SyncDone`, `durable_lsn` equals 3.
  2. Append more while a commit is running: `pump` emits nothing; after `SyncDone`, `pump` emits the next batch, and that batch starts at a new block.
  3. Append until the segment overflows: the next segment is exactly the one that was reserved; its header has a `chain_seq` equal to that of the previous segment plus 1, a `seg_seq` greater than that of the previous segment, and a new `next_seg`; a batch that straddles two segments emits two `Write`s and one `Sync`.
  4. Walking the image of a D0 segment with `walk_segment` returns every record in LSN order, skipping the padding. Every record and the segment header carry the `epoch` that was passed to `D0Log`.
  5. No `Write` touches a block that was submitted before: the test in `crates/emberkv-sim/tests/stage3_commit.rs` submits every `Write` of many consecutive batches to `SimDisk::submit_write` and none is ever rejected.
  6. The number of free segments is not greater than `RESERVE_CLEAN` when a new segment must be opened: `append` returns `None` and issues no LSN. A smaller record that still fits in the open segment can be appended afterwards, and gets the LSN right after the previous LSN.
  7. `D0Log::resume` on an `Open` segment that has only a header (`fill = 64`, `flushed = 0`): `pump` emits nothing until a record is appended; the first batch after that writes from offset 0 of the segment.
  8. `IoTable`: `take` returns the purpose that was given to `alloc`; a second `take` with the same `IoId` returns `None`; `len` equals the number of entries still pending.
- **Invariants:** INV-10, INV-11, INV-17.
- **Review:** required.
- **Depends on:** T-3.1.

### T-3.3 Durable PUT and DELETE

- **Goal:** Durable commands go the whole way: append, commit, install, reply.
- **Read first:** `architecture.md` sections 4.1, 4.2, 6.2, 6.3, 7.2, 8.1, 9.3, 9.4, 9.5, 10.3, 13.3 (steps 1 and 2), 15, 19; `sim.md` sections 6.4, 6.7; `invariants.md` INV-11, INV-16, INV-17, INV-18.
- **Files touched:** `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/shard.rs`, `crates/emberkv-core/src/sched.rs`, `crates/emberkv-core/src/ram.rs`, `crates/emberkv-core/src/check.rs`, `crates/emberkv-core/src/stats.rs`.
- **Contract:**
  - When `ram_only = false`, `Shard` holds an `IoTable` and a `D0Log`. `tick` pumps the commit at step 1 of `architecture.md` section 15. `handle` looks up the `IoTable` to route the `WriteDone` and `SyncDone` of a commit back to `D0Log`. A `WriteDone` or `SyncDone` that carries an error: emit `Fatal`.
  - The table of pending operations is a slab, with the enums `Pending` and `Verify` exactly as in `architecture.md` section 9.5. The table of pending I/O is the `IoTable` of T-3.2.
  - The admission threshold, checked when a command starts running, before taking the lock, appending the record and issuing the LSN (`architecture.md` section 9.3 step 1): a durable PUT gets `ERR_FULL` when the number of free SSD segments is not greater than `RESERVE_PUT`; a durable DELETE gets `ERR_FULL` when the free count is not greater than `RESERVE_DELETE`.
  - After that: take the lock, append the record with `D0Log::append`. If `append` returns `None`, the command gets `ERR_FULL` and the lock is released; no LSN is issued.
  - Durable PUT and DELETE hold the per-key lock from the moment they start running until they reply.
  - Another command on the same lock, GET included, is queued (`Pending::Queued`) and runs again from the start when the lock is released. The lock includes the class (`architecture.md` section 6.3), so a cache-class command never waits for a durable-class command.
  - A queued operation keeps the `Time` at which it arrived. `expire_at` is always computed from the store time at the moment the request reached the shard, not the moment it was rerun.
  - The verification step in this stage always finishes at once, because every durable candidate has its image in RAM.
  - A durable-class slot is created or changed only at the install step, after the LSN of the record is not greater than `durable_lsn`. The install step sets `freq` of the slot to 0. The install mark (`architecture.md` section 9.3 step 5) exists from stage 6.
  - A durable DELETE that is accepted returns `OK` whether or not the key exists.
  - A durable-class GET runs like a cache-class GET in RAM.
  - `ConnClosed` does not cancel a pending operation; it only drops the `Reply`.
  - A durable record with a TTL: once expired it is treated as deleted; the slot is removed when it is met.
  - A D0 segment that is closed and fully durable: its image changes to `Frozen` and goes to the end of the new-region queue (`architecture.md` section 10.3). In this stage the evictor skips D0 images in the new-region queue, and treats a queue that holds only D0 images as empty when choosing a queue to evict from.
  - `Shutdown`: go to `Draining`, wait for every pending operation and the last commit (`architecture.md` section 13.3 steps 1 and 2) then emit `Stopped`; steps 3 to 5 belong to stage 6. A request that arrived before `Shutdown`, even one queued behind a lock, is completed. Only a request that arrives after the shard is `Draining` gets `ERR_SHUTTING_DOWN`.
  - `check_invariants` adds INV-11, INV-16, INV-17, INV-18, as stated in `invariants.md`. INV-17 and INV-18 use `DiskView::is_stable`. INV-16 requires that every SSD segment in use has `free_at_alloc > reserve_at_alloc`. In this stage there is no install mark yet, so the clause `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` of INV-11 shrinks to `durable_lsn < next_lsn`.
  - `Stats` adds the fields marked "From stage 3" in the table in `architecture.md` section 19, except `ssd_bytes_ckpt` and `recover_replayed` (T-3.4).
  - The tests of this task are unit tests in `emberkv-core`: they feed `WriteDone` and `SyncDone` into `handle` themselves. They build a `Ready` shard with an empty D0 using a `#[cfg(test)]` helper function in `shard.rs`, because the boot path from disk belongs to T-3.4.
- **Acceptance:**
  1. A durable PUT has no `Reply` before `SyncDone`; there is exactly one `Reply` `OK` after it.
  2. A GET that arrives while a PUT on the same key is pending: the `Reply` of the GET comes after the `Reply` of the PUT and carries the new value.
  3. Two PUTs on the same key arriving back to back: both `OK`; the GET after that returns the value of the later command; only one slot remains for the key.
  4. Three PUTs on different keys in the same batched `handle` call: they share one D0 commit batch.
  5. Durable DELETE: after `OK`, GET returns `NOT_FOUND`; there is one delete record in D0.
  6. DELETE of a key that does not exist: returns `OK`, and there is still a delete record in D0.
  7. A cache-class PUT and a durable-class PUT on the same key string: two GETs return two different values.
  8. The connection closes while a durable PUT is pending: no `Reply`; a GET from another connection afterwards sees the new value.
  9. The number of free SSD segments is not greater than `RESERVE_PUT`: a durable PUT gets `ERR_FULL` at once, no record is appended and the next LSN does not change; a durable DELETE is still accepted and returns `OK`. The free count is not greater than `RESERVE_DELETE`: a durable DELETE also gets `ERR_FULL`. Each time, `full_ssd` increases by 1. After each `ERR_FULL`, the lock is released and the next command on that key can run.
  10. A durable PUT with `ttl_s = 5`: after 5 seconds a GET returns `NOT_FOUND`.
  11. RAM has no room left for a D0 image: a durable PUT that needs to open a new segment gets `ERR_FULL`; the next LSN does not change; the lock is released.
  12. A durable PUT on K is waiting for `SyncDone`. A second durable PUT on K with `ttl_s = 10` arrives at `wall_s = 1000` and is queued. The clock jumps 100 seconds and then `SyncDone` arrives: the record of the second command has `expire_at = 1010`, and a GET at 1101 returns `NOT_FOUND`.
  13. `Shutdown` arrives while a durable PUT is waiting for `SyncDone` and a GET on the same key is queued behind it: both are still answered correctly after `SyncDone`; a request that arrives after `Shutdown` gets `ERR_SHUTTING_DOWN`; then the shard emits `Stopped` exactly once and `phase()` returns `Stopped`.
  14. A `WriteDone` that carries an error: `Fatal`. A `SyncDone` that carries an error: `Fatal`.
  15. Write until a D0 segment is closed and fully durable: its image is in the new-region queue. Keep writing the cache class until RAM overflows: the evictor never drops a D0 image, and a GET of a durable key in that segment still returns the correct value.
  16. `STATS` has all the names marked "From stage 3" that belong to this task, in the exact order of the table. After one durable PUT is acknowledged: `put_durable`, `commits`, `commit_records` each equal 1, and `ssd_bytes_d0` equals the length of the `Write` that was submitted.
- **Invariants:** INV-3, INV-6, INV-8, INV-11, INV-16, INV-17, INV-18, INV-22, INV-23.
- **Review:** required.
- **Depends on:** T-3.2.

### T-3.4 Boot and replay of D0

- **Goal:** Open a store that already has data and rebuild the index of the durable class.
- **Read first:** `architecture.md` sections 4.1, 4.2, 7.3, 13.1, 13.2, 13.5, 18; `formats.md` sections 7.4, 7.5, 7.6, 8.1.
- **Files touched:** `crates/emberkv-core/src/recover.rs`, `crates/emberkv-core/src/shard.rs`, `crates/emberkv-core/src/commit.rs`, `crates/emberkv-core/src/segtab.rs`, `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/io.rs`, `crates/emberkv-core/src/check.rs`, `crates/emberkv-core/src/stats.rs`, `crates/emberkv-sim/tests/stage3_recover.rs`.
- **Contract:** the sequence for opening a store that has a file.
  1. `Shard::open` with `ram_only = false`: if `ram_segs` is less than `RAM_SEGS_MIN_SSD`, emit `Fatal`. Otherwise go to `Booting` and emit two `Read`s for the two superblocks.
  2. Choose the superblock with `pick_superblock`. No valid copy: `Fatal`. Its `shard_id` differs from `cfg.shard_id`: `Fatal`. The core takes `nshards`, `hash_seed`, `nbuckets`, `ssd_segs` from the superblock, then builds `Index::new(nbuckets)` and `SegTab::new(cfg.ram_segs, ssd_segs, store_id)`. Here `store_id` is the first 8 bytes of `Superblock::store_id`, read little-endian.
  3. Replay D0 by exactly the rules in `formats.md` section 7.6. In this stage there is no checkpoint: the replay point is offset 64 of `d0_first_seg`, the expected `chain_seq` is 1, the first expected LSN is 1, and `prev_epoch` starts at 0. Each segment of the chain is read with one 1 MiB `Read`. Those rules decide which record is accepted, when to jump to the start of the next block, and that `next_seg` is always considered at the end of a segment. There is no upper bound on the `epoch` of a record.
  4. Each accepted record is applied in order, like the verification and install steps of a durable PUT or DELETE but without committing and without replying to anyone (`architecture.md` section 13.2): a PUT replaces or inserts the slot; a delete record removes the slot; an expired record only removes the old version.
  5. Each D0 segment that was read in is kept as an image.
  6. The D0 tail when at least one record was accepted: let `e` be the end position of the last accepted record, in segment `S`. The tail is `round_up(e, BLOCK)`, which is `e` itself if `e` is already a multiple of `BLOCK`. `S` becomes `Open` with `fill = flushed = durable = tail`. The reserved segment is the `next_seg` in the header of `S`; whatever content that segment has on disk is ignored and will be overwritten. Every byte of the image of `S` from `e` to the end of the segment is set to 0, so that the padding of later commits does not carry stale bytes left on disk. If the tail equals `SEG_SIZE` then `S` becomes `Sealed`, and the tail is offset 64 of the reserved segment; this segment is opened fresh at the first append with the next `chain_seq`.
  7. The D0 tail when no record was accepted: the tail is the replay point. If the header of `d0_first_seg` is valid with `chain_seq = 1`, keep its header and its `next_seg`: the segment becomes `Open` with `fill = 64`, `flushed = 0`, its image is set to 0 from offset 64 onward, and the `next_seg` segment becomes `Reserved`. If the header is not valid, the segment becomes `Reserved` and is opened fresh at the first append with `chain_seq = 1`. In both cases, block 0 of the segment reaches the disk with the first commit.
  8. `next_lsn` equals the last accepted LSN plus 1, or 1 if no record was accepted. The next `seg_seq` counter equals the larger of 1 and the largest `seg_seq` seen in all segment headers that were read, plus 1.
  9. Rebuild the segment table following `architecture.md` section 13.5: the D0 segments that were walked through are `Sealed`; the segment containing the tail is `Open`; its reserved segment is `Reserved` for D0. Every SSD segment that is not in the D0 chain and is not its reserved segment is `Free`, with a `Trim`; contiguous runs in increasing `seg_id` order are merged into one `Trim`. A segment rebuilt at store open has `bad = false`, `reserve_at_alloc = 0`, `free_at_alloc = NONE_U32`.
  10. The epoch of the new run equals `max(epoch in the chosen superblock, largest epoch met during replay) + 1`. "Met" counts every valid segment header and every valid record that was read, including records that were not accepted. The core calls `SegTab::set_epoch` with this value and builds the `D0Log` with `D0Log::resume`, or with `D0Log::new` when `d0_first_seg` has no valid header yet.
  11. Write the new superblock at `superblock_offset(sb_seq)`, with `sb_seq` increased by 1, the new `epoch`, `clean = 0`, and `wall_floor` updated. `Sync` is emitted only after the `WriteDone` of the superblock has arrived. Only after its `SyncDone` does the shard go to `Ready`.

  Accompanying rules:
  - In `Booting`, every `Request` gets `ERR_NOT_READY`, and `phase()` returns `Booting`.
  - `Shutdown` arrives while `Booting`: remember it, and go to `Draining` as soon as `Ready` is reached.
  - Every read at boot follows the read-once-more rule in `architecture.md` section 18: a corrupt result (a superblock, segment header or record that is not valid) or a `ReadDone` that carries an error is read again exactly once before concluding. After the re-read: if a superblock is still corrupt, use the other copy, and if both are corrupt, `Fatal`; if the `ReadDone` of a D0 segment still carries an error, `Fatal`; if a record is still not valid, handle it by `formats.md` section 7.6.
  - A `WriteDone` or `SyncDone` of the superblock that carries an error: `Fatal`.
  - This task adds the variants `BootRead`, `SbWrite`, `SbSync` of `IoPurpose`, and the two counters `ssd_bytes_ckpt` (superblock bytes submitted) and `recover_replayed`.
- **Acceptance:** the tests are in `crates/emberkv-sim/tests/stage3_recover.rs`, using `Harness`.
  1. A store that was just created: it opens and goes to `Ready` with an empty index. The new superblock has `sb_seq = 3`, `epoch = 1`, `clean = 0`. The first durable command gets LSN 1, and its record carries `epoch = 1`.
  2. Write 1,000 durable keys, stop abruptly after the last `SyncDone`, reopen: all 1,000 keys are there, with the right values.
  3. A PUT then a DELETE on the same key before stopping: after reopening, GET returns `NOT_FOUND`.
  4. The last batch was not synced and is lost: the keys of that batch have the state of the previous write; there is no `Fatal`.
  5. The last batch is torn in the middle of a record: the torn record is not accepted; a new write after that starts at the beginning of the block following the last accepted record, with a consecutive LSN.
  6. After reopening, writing more and reopening again: all data from both runs is still there.
  7. A D0 chain longer than one segment is replayed in full.
  8. A request that arrives during `Booting` gets `ERR_NOT_READY`.
  9. Both superblocks corrupt: `Fatal`.
  10. The last batch torn in the middle of a record; reopen; write more and get it acknowledged; crash; reopen: the data from both runs is all there.
  11. A batch that straddles two segments, the write to the earlier segment is lost, the write to the later segment is applied; reopen; write exactly as many records as were lost and get them acknowledged; crash; reopen: the old record in the later segment is not accepted, and the new value is still there.
  12. A D0 segment is closed while its last block was never written, and that block holds junk bytes: the chain still continues to the next segment.
  13. A record that ends exactly at a multiple of `BLOCK`; reopen; write more; crash; reopen: all data is there.
  14. The last accepted record is in the last block of a segment: after reopening, that segment is `Sealed`; the next durable command opens its reserved segment and writes at offset 64; crash then reopen: all data is there.
  15. Superblock A is corrupted with `SimDisk::poke`: the `Read` at offset 0 is emitted exactly twice (the first time and one re-read), then the store opens with copy B.
  16. When the newest superblock is intact, the `epoch` written at each store open equals the old `epoch` plus 1 (acceptance item 17 is the remaining case). As soon as `phase()` returns `Ready`, the area of that superblock is already durable (`is_stable`). Records written after that carry the new epoch.
  17. After a run that has written records with epoch `e + 1`, corrupt the newest superblock with `poke`: the next open chooses the old copy (epoch `e`), still accepts the records that carry `e + 1`, and writes a new superblock with epoch `e + 2`.
  18. The segment table after recovery: the D0 segments that were walked through are `Sealed`, the segment containing the tail is `Open`, its reserved segment is `Reserved`, every other SSD segment is `Free`. The `Free` segments get `Trim`, one action per contiguous run. Every rebuilt segment has `bad = false`, `reserve_at_alloc = 0`, `free_at_alloc = NONE_U32`.
  19. In `action_log`, the `Sync` of the superblock comes after the `step` that completed its `Write`, and no `Reply` other than `ERR_NOT_READY` appears before that `Sync` completes.
  20. After recovery, the next segment opened (RAM or SSD) has a `seg_seq` greater than every `seg_seq` in the headers that were read.
  21. `Shutdown` arrives while `Booting`: the shard finishes opening, goes to `Draining` as soon as it reaches `Ready`, then emits `Stopped`.
  22. After each scenario above, `check_invariants` passes, with the `SimDisk` of `Harness` as the `DiskView`.
  23. `STATS` has `ssd_bytes_ckpt` and `recover_replayed` at the right position in the table. After acceptance item 2, `recover_replayed` equals 1,000.
  24. `Shard::open` with `ram_only = false` and `ram_segs = RAM_SEGS_MIN_SSD - 1` emits `Fatal`.
  25. The last batch spans many blocks and is torn in patches, leaving old non-zero bytes after the tail. Reopen, write one durable command and let it be acknowledged: read the block of that command on the fake disk, and every byte from the end of the record to the end of the block equals 0.
- **Invariants:** INV-1, INV-6, INV-10, INV-11, INV-16, INV-19, INV-23.
- **Review:** required.
- **Depends on:** T-3.3.

### T-3.5 Crashes in the simulator

- **Goal:** The simulator crashes the real shard at any moment and checks the promise of the durable class.
- **Read first:** `sim.md` sections 2, 3, 4, 6.2, 6.4, 6.7, 7, 8, 10; `invariants.md` group C; `docs/stages/stage-1.md` T-1.9.
- **Files touched:** `crates/emberkv-sim/src/disk.rs`, `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/src/workload.rs`, `crates/emberkv-sim/tests/stage3_runner.rs`, `crates/emberkv-sim/mutants/T-3.5-a.patch` to `T-3.5-f.patch`.
- **Contract:**
  - Causing a crash and reopening in `Runner` has existed since T-1.9. This task extends it to a real shard that has a file:
    - `run_seed` builds a `Shard` for the scenario `durable-basic`. Before the first open, it performs the actions of `format` on `SimDisk`, waiting for each action to complete. The function that opens the machine calls `Shard::open` with `ram_only = false`.
    - After each reopen, as soon as `phase()` returns `Ready` and before GETting every key, `Runner` calls `Checker::check_now`.
    - The machine emits `Fatal` while reopening after a crash (from the time the machine is opened until `Ready`): the run fails with ID `INV-19`, not the label `FATAL`. The store must be able to reopen from what is durable.
    - The superblock check of INV-19 (`sim.md` section 3): before each crash and after each `SyncDone`, `Runner` decodes the two superblocks on the durable part and requires at least one valid copy. A copy counts when all 4096 of its bytes are durable (`is_stable`) and it decodes correctly. The check starts once the two superblocks from `format` are durable.
  - INV-10 is checked by `SimDisk` itself (`sim.md` section 3). `Runner` marks no area.
  - `SimDisk` adds `pub fn trim_noop(&mut self, offset: u64, len: u64)`: it only clears the INV-10 mark of the area, and keeps the content and the list of writes that are not yet durable. `Runner` calls it instead of `trim` with the scenario's probability (`sim.md` section 4). From `durable-basic` on, every scenario that has a disk enables this fault.
  - The scenario `durable-basic`:
    - the machine is a `Shard` with a file, with `shard_id = 0`, `nshards = 1`, `ram_segs = 32`, 256 SSD segments, `nbuckets = 64`, and the fixed `hash_seed` of the table of keys that force a tag collision in `crates/emberkv-sim/src/workload.rs`;
    - 50% of commands are durable class, 50% cache class; there are DELETEs in both classes;
    - values are mostly 2 to 8 KiB, so that D0 segments turn over often;
    - each run has 1 to 5 crashes; `CrashProfile` includes lost writes, torn headers, patchy tears, and fully applied writes;
    - forced straddling-batch mode: when a commit batch has `Write`s into two different segments, `Runner` causes a crash before the `SyncDone` of that batch arrives, with the scenario's probability;
    - double-crash mode: after a crash caused by the forced straddling-batch mode, with probability one half or more, the workload sends only 1 to 8 durable commands, waits for them to be acknowledged, and then `Runner` crashes again. A leftover old record has exactly the expected LSN only in this situation, so without this mode the planted bug `T-3.5-f` is almost never caught;
    - the other parameters are like `cache-ram`: number of keys, TTL, clock jumps, forced tag collisions, closing and opening connections, deliberately wrong commands;
    - the number of steps per seed is chosen so that the D0 chain is three or more segments long without RAM running out of room for D0 images.
  - This task changes `DEFAULT_SCENARIO` in `crates/emberkv-sim/src/scenario.rs` to `durable-basic`, in the same commit.
  - Six planted bugs (`sim.md` section 10), one patch file each `crates/emberkv-sim/mutants/T-3.5-<letter>.patch`, with the first three lines `# scenario: durable-basic`, `# seeds: 1000`, and a line `# expect:` according to the table:

| Patch file | Bug planted in the core | `# expect:` |
|---|---|---|
| `T-3.5-a.patch` | Returns `OK` right after `WriteDone`, before `SyncDone` | `INV-17, INV-1` |
| `T-3.5-b.patch` | Commit rewrites the last block of the previous batch instead of starting a new block | `INV-10` |
| `T-3.5-c.patch` | During replay, after a record that is not accepted in the middle of a block, keeps reading at `p + total_len` of what was read instead of jumping to the start of the next block | `INV-1, INV-6, INV-11, INV-19` (foreseen by D-25: the replay skips over batches that are durable, and the next open sees them behind it) |
| `T-3.5-d.patch` | Installs the slot before the commit is done | `INV-18` |
| `T-3.5-e.patch` | Drops the check for consecutive LSNs during replay | `INV-11` |
| `T-3.5-f.patch` | Replay drops the `epoch` check | `INV-11, INV-1, INV-6` |

- **Acceptance:**
  1. `emberkv-sim --seeds 0..5000 --scenario durable-basic` prints the last line `PASS 5000`.
  2. `scripts/mutants.sh T-3.5` prints `MUTANTS OK 6/6`.
  3. `scripts/sim.sh quick` prints `SIM OK` with the new `DEFAULT_SCENARIO`: 200 seeds of `durable-basic`, each seed run twice with the same `digest`, including across crashes.
  4. A fake machine overwrites both superblocks with junk bytes and then `Sync`s: the run fails with `INV-19`.
  5. A fake machine emits `Fatal` when it is reopened after a crash: the `FAIL` line has `inv=INV-19`. A fake machine that emits `Fatal` in the middle of a normal run: the label is still `FATAL`.
  6. `trim_noop` on an area that has been written and is durable: `read` still sees the old data, and `submit_write` into that area is accepted.
  7. A fake machine counts how many times `check_invariants` is called: after each reopen there is one call as soon as it goes to `Ready`, before the first GET of the observation pass.
- **Invariants:** INV-1, 4, 6, 10, 11, 13, 17, 18, 19.
- **Review:** required.
- **Depends on:** T-3.4.

### T-3.6 Two classes running together

- **Goal:** Make sure the two classes do not mix, and that the cache class comes back empty after a crash.
- **Read first:** `design.md` section 2; `architecture.md` sections 6.3, 13.2 step 1.
- **Files touched:** `crates/emberkv-core/src/recover.rs`, `crates/emberkv-sim/tests/stage3_groups.rs`.
- **Contract:**
  - After reopening, there is no cache-class slot left and every `RAM_NEW`, `RAM_HOT` segment is unallocated.
  - The per-key lock includes the class, so a cache-class command never waits for a durable-class command, even when the two commands have the same key string.
- **Acceptance:** the tests are in `crates/emberkv-sim/tests/stage3_groups.rs`, using `Harness`.
  1. Write to both classes, crash, reopen: every cache key is `NOT_FOUND`; every acknowledged durable key is intact.
  2. A cache key and a durable key with the same (bucket, tag) but different classes: a command on one class does not remove the slot of the other.
  3. A burst of cache PUTs while a durable commit is running: no cache command has to wait for the commit, even a cache command that has the same key string as a pending durable command.
- **Invariants:** INV-2, INV-4.
- **Review:** not needed.
- **Depends on:** T-3.5.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` runs every `sim-full` line below and prints `SIM OK` with the total number of seeds.
- sim-full: 100000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-3.5` prints `MUTANTS OK 6/6`.
- Reviews of T-3.1, T-3.2, T-3.3, T-3.4, T-3.5 are PASS.

## Risks and decisions for the human

- **This is the stage most likely to produce data loss bugs.** When closing the stage, the human should read `commit.rs` and `recover.rs`, and use prompt P8 for "the durable-class write path" and "crash recovery".
- **Planted bugs that are hard to catch.** In a trial model of the log part alone, dropping the `epoch` check showed up in only about 1 to 2 percent of seeds, and only when the double-crash mode was on. If `scripts/mutants.sh T-3.5` does not catch a bug, raise the probability of the two modes, forced straddling batch and double crash; do not raise the number of seeds and do not drop the planted bug.
- **Space wasted by padding.** Every commit pads to the end of a block. Under light load, most of D0 is padding bytes. This cost is accepted; the cleaner in stage 7 reclaims it.
- **D0 images occupy RAM.** A temporary limit of this stage. Do not optimize it; stage 4 removes it.

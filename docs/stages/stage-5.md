# Stage 5: Cache streams on the SSD

Spec status: APPROVED

## Goal

Cache records worth keeping spill to the SSD instead of being dropped. SSD space is taken back by dropping whole expired segments and, when space runs short, by dropping the oldest cache segment. This is the stage that tests the two hypotheses about the write volume of the cache class (H2, H3).

## Scope

- In: admission of cache records into the eight C streams, segment writes, cold reads for the cache class, whole-segment expiry, eviction with reinsertion, the reserve levels applied to the C streams, the trace replay tool, and three flags that exist only for measurement (`--wall-scale` and `--no-ttl-classes` of the server, `--speed` of the load generator).
- Out: checkpoint (so the cache class is still lost on every restart, a clean one included), the cleaner of the durable class.

Counters marked "from stage 5" in the table of `architecture.md` section 19 are added in this stage, by the first task that uses them.

Tests that need a fake disk live in `crates/emberkv-sim/tests/` and use `Harness`. "Hand-built disk" means what it means in `stage-4.md`: the test writes bytes straight into the disk with `SimDisk::poke`, or hands the machine a `ReadDone` of its own. The faults of the simulator are transient, so they never produce two failed reads in a row.

## Tasks

Six tasks. The stage starts from `stage/4` after T-4.1 to T-4.4 are merged.

| Task | Class | Depends on | Can run in parallel with |
|---|---|---|---|
| T-5.1 | routine | T-4.3 | nothing in this stage |
| T-5.2 | hard (cold reads, lifetime of images) | T-5.1 | T-5.6; part A of T-5.5 |
| T-5.3 | hard (reuse of segments) | T-5.2 | T-5.6; part A of T-5.5 |
| T-5.4 | hard (reuse of segments, reserves) | T-5.3 | T-5.6; part A of T-5.5 |
| T-5.5 | routine, review required | part A: T-4.4; part B: T-5.4 | part A: T-5.2 to T-5.4, T-5.6 |
| T-5.6 | routine | code: T-5.1; measurement: T-5.4 | T-5.2 to T-5.5 |

T-5.1 to T-5.4 change the same core files and are done one after the other. The parallel groups touch disjoint files.

Conventions of this stage:

- The rules on `pub`, on derives and on criteria that are commands are those of stage 4 (`docs/stages/stage-4.md`, start of the tasks section). A function used only inside the core is `pub(crate)`.
- Unit tests of the core use `D0Rig` (`shard.rs`, module `testkit`) and live in the source file. Tests with a fake disk live in `crates/emberkv-sim/tests/stage5_*.rs`. They use `Harness`, or a small driver on `SimDisk` as in `stage4_verify.rs` when the test has to inject a `ReadDone` or reorder I/O.
- A task that adds a counter changes `stats_fields!`, the `NAMES` array and the text test in `stats.rs`, and the test in `ops.rs` that lists the names. The order is that of `architecture.md` section 19. The eight counters of this stage: `hit_ssd_cache`, `ssd_bytes_c`, `ram_drop_short_ttl`, `ram_drop_no_space`, `ram_to_ssd`, `cseg_freed_expired`, `cseg_freed_evicted`, `cseg_reinsert_bytes`.
- `now.wall_s` below is the store time that `handle` and `tick` already pass on (never lower than `wall_floor`).
- Rules for the I/O of the C streams (`architecture.md` sections 7.3 and 18, D-15): an unknown `IoId` is ignored; a completion for a segment that now has another `seg_seq` is ignored; a `ReadDone` whose buffer does not have the requested length is invalid data (never read past its end, never panic); an error of a cache segment write is `Fatal`, with no retry.
- From T-5.1 on, every store with a file spills cache records, so the older scenarios `durable-basic` and `cold-read` run the new code too. Each core task ends with `emberkv-sim --seeds 0..1000 --scenario <s>` printing `PASS 1000` for `durable-basic`, `cold-read` and `cache-ram`.
- A patch of an older planted bug (`T-2.6-*`, `T-3.5-*`, `T-4.4-*`) that no longer applies is refreshed with the same meaning (`sim.md` section 10).
- An existing test that asserts "a cache record leaving RAM is always dropped" on a store with a file is rewritten in the task that lifts the limit, and named in the task report. No other test is deleted or weakened.

### Life of a C segment

| State | Where it is kept | Image in RAM | Leaves the state by |
|---|---|---|---|
| open | `cstreams.open[class]` | `Mutable`, counts in `ram_segs` | full, or flushed early (T-5.2) |
| writing | `cstreams.writing` | `Frozen`, counts in `ram_segs` | `WriteDone` |
| closed | `cstreams.closed` | none | chosen for expiry (T-5.3) or eviction (T-5.4) |
| reclaimed | `cstreams.reclaim` | none; the read buffer is outside `ram_segs` | last slot gone, then `Free` and `Trim` |

A C segment in use is in exactly one of the four places. `D0Rig::check` asserts this from T-5.1 on (a test helper, not a new invariant). Answers for what can happen meanwhile, valid for all tasks:

- **Records overwritten, deleted, expired or promoted** while their segment is open, being written or closed: the slot changes at once, `rec_live` goes down, the bytes become garbage. The segment is still written and later reclaimed as usual. `rec_live == 0` never frees a segment.
- **GET of a record whose segment is open or being written** reads the image: `hit_ram_cache`, no `Read`.
- **GET that waits for a cold cache read** holds the key lock (bucket, tag, class) from the `Read` until after the `Reply`. Reclaim skips such a record and keeps the segment until the lock is released, so the segment cannot be freed, trimmed or reused under the read (INV-24). A PUT or DELETE of the key queues behind the GET. A closed connection changes nothing: the operation runs to its end.
- **Write error**: `Fatal`. **Crash**: `recover` builds the index and the segment table from the D0 chain only, so every C segment comes back `Free` and is trimmed, and `cstreams` starts empty (INV-4). Cache records have `lsn = 0` and class cache, so leftovers of a C segment inside a reused D0 segment are never replayed and never trigger D-25.
- **Shutdown**: steps 1, 2 and 6 of `architecture.md` section 13.3, as in stage 4. Waiting GETs finish first, because they are in `ops`. `Stopped` does not wait for C writes, reclaim reads or trims: the driver waits for them or cancels them, and the cache class is lost anyway. While `Draining`, background work goes on.
- **Verification reads** (T-4.2) read D0 segments only, and those are never freed in this stage. The lock includes the class, so cache and durable operations never wait for each other.
- **Hot copies** exist only for the durable class. A cache record in `RAM_HOT` is the only copy: it has no `home`.
- **An SSD full of D0** (there is no cleaner yet): C streams get no segment, and admitted records are dropped (`ram_drop_no_space`). Durable writes get `ERR_FULL` as in stage 4.

### T-5.1 Admission of cache records to the SSD

- **Goal:** Eviction from RAM puts each eligible record into the right C stream.
- **Read first:** `architecture.md` sections 7.2, 8.1, 8.3, 8.4 (the rows "store with SSD"), 11.1; `formats.md` sections 7.2, 7.3.
- **Files touched:** new `crates/emberkv-core/src/cstream.rs`; in the same directory `lib.rs`, `api.rs`, `ram.rs`, `shard.rs`, `check.rs`, `stats.rs`, `ops.rs` (tests); every place that builds a `ShardConfig` literally, for the new field only: `testkit`, `crates/emberkv-server/src/lib.rs`, `src/store.rs`, `tests/store.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/tests/stage2_*.rs`, `stage3_*.rs`, `stage4_*.rs`, and `crates/emberkv-bench/src/embedded.rs` if T-9.1 is merged by then; new `crates/emberkv-sim/tests/stage5_admit.rs`.
- **Contract:**

```rust
// api.rs
pub struct ShardConfig { /* as before, plus */
    /// Measurement only: every admitted cache record goes to C7. Default false.
    pub no_ttl_classes: bool,
}

// cstream.rs (new; `pub mod cstream;` in lib.rs)
pub const C_STREAMS: usize = 8;
pub(crate) const C_NO_EXPIRY: u8 = 7;

#[derive(Debug, Default)]
pub struct CacheStreams {
    /// Open segment of each stream C0..C7. None when the stream holds no buffer.
    pub(crate) open: [Option<SegId>; C_STREAMS],
}
impl CacheStreams {
    pub fn open_seg(&self, class: u8) -> Option<SegId>;   // None also for class > 7
}

impl Shard {
    /// Stream for a record at store time `wall`. None when less than MIN_SSD_TTL is left.
    pub(crate) fn cache_ttl_class(&self, expire_at: u32, wall: u32) -> Option<u8>;
    /// Moves a live cache record from RAM into a C stream, or drops it. Its lock is free
    /// and it is not expired. Never fails, never waits.
    pub(crate) fn admit_cache(&mut self, h: KeyHash, probe: Probe, addr: Addr, rec: &OwnedRec, now: Time);
    /// Appends to the open segment of `class`, opening one when there is none.
    /// None, and nothing changed for the record, when there is no room.
    pub(crate) fn append_cache(&mut self, class: u8, spec: &RecordSpec, now: Time) -> Option<Addr>;
}

// shard.rs
pub struct Shard { /* as before, plus */ pub(crate) cstreams: CacheStreams }
impl Shard { pub fn cstreams(&self) -> &CacheStreams; }
```

  - `cache_ttl_class`: `ttl_class(None)` when `expire_at == 0`, else `ttl_class(Some(expire_at.saturating_sub(wall)))`. When the result is `Some(_)` and `cfg.no_ttl_classes` is set, return `Some(C_NO_EXPIRY)`. The threshold `MIN_SSD_TTL` therefore holds in both modes.
  - What `evict_record` does with a **live cache record whose lock is free and which is not expired** (all other cases stay as in T-4.3):

| Area | `freq` | Action |
|---|---|---|
| `RAM_NEW` | 0 | drop as today (`ram_drop_cold`), whatever its TTL |
| `RAM_NEW` | 1 | `admit_cache` |
| `RAM_NEW` | 2 or more | copy to `RAM_HOT` as today; if no hot segment can be had, `admit_cache` |
| `RAM_HOT` | 1 or more | copy inside `RAM_HOT` as today; if no hot segment can be had, `admit_cache` |
| `RAM_HOT` | 0 | `admit_cache` |

  - With `cfg.ram_only`, every `admit_cache` of the table is the drop of today (`unlink`, `ghost.insert`, `ram_drop_cold`). The scenario `cache-ram` behaves as before.
  - The record is copied out of the image first (`OwnedRec::copy` with `home = None`, reusing `copy_buf` as `copy_from_image` does), because `append_cache` changes the segment table.
  - `admit_cache`, in order:
    1. `cache_ttl_class(rec.expire_at, now.wall_s)` is `None`: `unlink`, `ghost.insert(h)`, `ram_drop_short_ttl += 1`. Done.
    2. `append_cache` with `RecordSpec { lsn: 0, epoch: self.epoch, expire_at, class: Cache, tombstone: false, home: None, key, value }`.
    3. `Some(new)`: `index.replace(probe, addr, new, span_of(new.offset(), encoded_len(key, value, false)))`, `index.set_freq(probe, new, 0)`, `lower_live(addr.seg())`, `raise_live(new.seg())`, `ram_to_ssd += 1`.
    4. `None`: `unlink`, `ghost.insert(h)`, `ram_drop_no_space += 1`.
  - `append_cache`: with an open segment, `segs.append`. With none, `segs.alloc_ssd(Stream::C(class), now)`, which already checks `ssd_free > reserve_put()` (`reserve_cache()` from T-5.4 on) and `ram_free > 0`; on success set `open[class]`, `segs_opened += 1`, append. **In this task only**, an open segment without room for the record returns `None`; T-5.2 replaces that branch.
  - Do not open a segment for a record that is then not appended: a stream without records holds no buffer.
  - `SegTab::append` already maintains `max_expire` (`merge_expire`). Nothing to add. With `no_ttl_classes`, C7 may have `max_expire != 0`; expiry looks at C0 to C6 only, so this is harmless.
  - Emergency eviction (`evict_urgent`, RAM full): `alloc_ssd` returns `None`, so admission never takes the RAM segment that is being freed. Records still go into an open buffer with room; the others are dropped. The victim is always freed.
  - `check.rs`: `ram_places` gets every `Some(seg)` of `open` with state `Open` and stream `C(class)`, or INV-15 reports a leak.
- **Acceptance:**
  1. A cache record with `freq = 1` and 3 600 seconds left leaves the new area: it is in the buffer of stream C1, the slot has the new address, `freq` is 0, `ram_to_ssd` rose by 1.
  2. A cache record with `freq = 1` leaves the new area with 599 seconds left: not admitted, slot removed, `ram_drop_short_ttl` rose by 1. Without an expiry: goes to C7.
  3. A cache record with `freq = 0` leaves the new area: not admitted, however long its TTL; `ram_drop_cold` rose by 1.
  4. An admitted record that is not yet on the SSD is served by GET from the buffer without a `Read`.
  5. A C stream gets a segment only when the number of free segments is greater than `RESERVE_PUT` (`RESERVE_CACHE` from T-5.4 on, D-28). When it gets none, the record is dropped (slot removed, hash put in the filter of recent drops), `ram_drop_no_space` rises by 1, and the running command is not held up. Tested for no free SSD segment above the reserve, and for `ram_free == 0`.
  6. `max_expire` of a segment equals the latest expiry of its records; a C7 segment has `max_expire = 0` (with TTL classes on).
  7. A cache record with `freq = 0` leaves the hot area with at least `MIN_SSD_TTL` left, or without an expiry: admitted into the stream of its TTL class. With less left: slot removed.
  8. A record with `freq = 2` in the new area, and one with `freq = 1` in the hot area, while no hot segment can be had but the C buffer has room: admitted, with `freq` 0.
  9. With `no_ttl_classes`: records with 3 600 seconds left and without expiry both go to C7; one with 599 seconds left is still dropped. With `ram_only`: `ram_to_ssd` stays 0.
  10. A PUT and a DELETE of a key whose record is in an open C buffer: the next GET returns the new value or `NOT_FOUND`, and no slot points at the old record.
- **Invariants:** INV-3, INV-7, INV-8, INV-15.
- **Review:** required.
- **Depends on:** T-4.3.

### T-5.2 Writing cache segments and cold cache reads

- **Goal:** A full buffer becomes one 1 MiB write without fsync, and cache records on the SSD can be read back.
- **Read first:** `architecture.md` sections 4.1, 6.2, 7.1, 8.1, 9.1 (steps 4 to 9), 9.2, 9.4, 11.1 (step 4), 18; D-13, D-15.
- **Files touched:** in `crates/emberkv-core/src/`: `cstream.rs`, `io.rs`, `segtab.rs`, `ram.rs`, `ops.rs`, `sched.rs`, `shard.rs` (with `testkit`), `check.rs`, `stats.rs`; in `crates/emberkv-sim/`: `src/runner.rs`, `tests/stage4_get.rs` (order of counters), new `tests/stage5_cwrite.rs`.
- **Contract:**

```rust
// io.rs
pub enum IoPurpose { /* as before */ CacheWrite { seg: SegId, seg_seq: u64 } }

// cstream.rs
pub struct CacheStreams { /* as before, plus */
    /// Closed, image Frozen, WriteDone not yet here.
    pub(crate) writing: BTreeSet<SegId>,
    /// Written, no image. Key: seg_seq, so the first entry is the oldest.
    pub(crate) closed: BTreeMap<u64, SegId>,
    /// The entries of `closed` in C0..C6 with max_expire != 0, by (max_expire, seg_seq).
    pub(crate) expiry: BTreeSet<(u32, u64, SegId)>,
}
impl Shard {
    /// Closes the open segment of `class` and emits its Write. Nothing to do when none is open.
    pub(crate) fn flush_cache_seg(&mut self, class: u8, full: bool, out: &mut Vec<Action>);
    /// Closes early the open C segment with the largest fill (equal fill: lower class). False when none is open.
    pub(crate) fn flush_fullest_open_cache(&mut self, out: &mut Vec<Action>) -> bool;
    /// WriteDone(Ok) of a CacheWrite: writing -> closed, image dropped.
    pub(crate) fn cache_write_done(&mut self, seg: SegId, seg_seq: u64);
}
```

  - **`out: &mut Vec<Action>` is threaded** through `evict_tick`, `evict_urgent`, `walk_cursor`, `recheck_parked`, `recheck_one`, `evict_record`, `admit_cache`, `append_cache`, `put_cache` and `start_durable`. A refused PUT still changes nothing and emits nothing (D-22): `evict_urgent` runs only after all the checks that can refuse.
  - **`append_cache` when the record does not fit:** `flush_cache_seg(class, true, out)`, then allocate a new segment and append. If none can be had, return `None`; `open[class]` stays `None`, and the old segment is still written.
  - **After a successful append**, if less than the smallest record is left (`SEG_SIZE - fill < (REC_HDR + KEY_MIN).next_multiple_of(REC_ALIGN)`, 40 bytes): `flush_cache_seg(class, true, out)` at once.
  - **`flush_cache_seg`:** take `seg` out of `open`; `segs.seal(seg)`; `len` is `SEG_SIZE` when `full`, else `fill.next_multiple_of(BLOCK)`; `meta.flushed = len`, and `meta.durable` stays 0 because nothing is synced; turn the image from `Mutable` into `Frozen(Rc)`; insert in `writing`; `ssd_bytes_c += len`; emit one `Write` with `IoBuf::Shared { buf, start: 0, len }` at `ssd_offset(seg, 0)` and purpose `CacheWrite`. No `Sync`. `fill` is not changed: it is the end of the records.
  - **`io_done`:** an error is `Fatal`, as for every write. On success `cache_write_done` checks that the segment is in use with the same `seg_seq` and removes it from `writing` (otherwise it ignores the event), calls `drop_image`, and inserts it in `closed`, and in `expiry` when its stream is C0 to C6 and `max_expire != 0`.
  - **`SegTab::drop_image`:** for `Stream::C(_)` the condition is `Sealed && flushed >= fill && image present`. The caller guarantees that the `WriteDone` came. All other streams keep `durable >= fill`.
  - **Early flush** (acceptance 8), at the end of `evict_tick`: when `ram_free() == 0`, `urgent_victim()` is `None` and `writing` is empty, call `flush_fullest_open_cache(out)`. The last condition prevents one buffer after another from being closed while the first write is under way. Until the `WriteDone`, a PUT that needs a segment gets `ERR_FULL`; that is legal and always ends (`WriteDone` or `Fatal`).
  - **Cold GET (`ops.rs`)** is the machinery of T-4.1, now for both classes. `is_cold`, `get` and the candidate walk lose their durable-only condition. Differences by class:

| Event in `get_read_done` | Durable (unchanged) | Cache |
|---|---|---|
| first failure | re-read once, `read_retries`, `ssd_reads_get` | the same |
| still bad after the re-read | `err_read` or `err_corrupt`; keep the slot; `bad_seen`; next candidate | `err_read` or `err_corrupt` (never both); **remove the slot**; no `bad_seen`; next candidate |
| valid, other key | next candidate | the same |
| match, expired | remove the slot, `NOT_FOUND`, `miss_durable` | the same with `miss_cache` |
| match, live | `bump_freq`, `hit_ssd_durable`; hot copy with `home` | `bump_freq`, `hit_ssd_cache`; promotion, see below |
| no candidate left | `ERR_CORRUPT` when `bad_seen`, else `NOT_FOUND` and `miss_durable` | always `NOT_FOUND`, `miss_cache` |

  - `next_cold` looks for the first cold candidate **after** the slot at `cur`, so `cur` must still be in the index when it searches. For the cache class, find the next candidate first, then `unlink` the bad slot, then issue the read or finish. Give `next_cold` a parameter `drop_cur: bool` for this.
  - **Promotion:** `freq` after the bump is `HOT_ENTRY_FREQ` or more: `copy_to_hot` with `HOT_ENTRY_NEW_FREQ` and `home = None`. The value of the reply comes from the read buffer. `ram_to_hot` does not rise. With no hot segment to be had, the slot stays cold and the value is still returned.
  - **`copy_to_hot` must lower `rec_live` of the source** when `addr.seg().is_ram_only() || rec.home.is_none()`. Today it does so only for RAM segments, which would leave a promoted C record counted for ever.
  - PUT and DELETE of the cache class already remove every cold candidate with the same tag in the bucket chain, without a `Read` (D-13). Keep it, and cover it with tests now that such slots exist.
  - **`check.rs`:** `ram_places` gets the segments of `writing` (state `Sealed`, any C stream). `check_slot` must accept a cold slot in a closed C segment and read the record through `DiskView`.
  - **`testkit::D0Rig::take_actions`:** support `IoBuf::Shared`. A `Sync` covers only D0 writes, and the assertion "no `Write` in flight at a `Sync`" applies to D0 writes only: a cache write is independent of the commit work (`architecture.md` section 4.1). A completed cache write is on the `MemDisk` but not stable.
  - **`runner.rs`:** today every `Write` at or above `SEG_BASE` counts as a commit write (`batch_segs`, `on_straddle`). Exclude cache writes: a `Write` that starts at offset 0 of a segment and whose header (`decode_seg_header`) has a stream `C(_)` is not put in `batch_segs` and does not count in `writes_in_flight` (it has its own counter, `RunStats::crash_cache_write_in_flight`). Without this, a cache write next to a commit is taken for a batch over two segments, and the crash modes of `durable-basic` lose their target.
  - **Stage-4 tests to rewrite:** `a_cache_slot_without_an_image_is_skipped_and_not_read` in `ops.rs` (such a slot is now read), and the comments on `is_cold` that name stage 5.
  - Counters: `hit_ssd_cache` (before `hit_ssd_durable`), `ssd_bytes_c` (before `ssd_bytes_ckpt`). `ssd_reads_get` counts the reads of both classes.
- **Acceptance:**
  1. A full buffer emits exactly one `Write` of 1 MiB and no `Sync`. `ssd_bytes_c` rises by exactly `SEG_SIZE`.
  2. The image stays in RAM until `WriteDone`, then it is dropped. After that a GET of a record in the segment emits one `Read`, and `hit_ssd_cache` rises by 1.
  3. Each C stream has at most one open segment; a stream without records holds no buffer.
  4. A written segment can be read back with `walk_segment`; its header is valid and has the right `stream`.
  5. A cold cache record with `freq = 0` is read by GET twice. The second GET copies it to the hot area as a plain cache record (no hot-copy flag, no `home`), and the slot points at the new record with `freq` 1. A third GET emits no `Read`. The record on the SSD is garbage: no slot points at it, and `rec_live` of its segment fell by 1.
  6. PUT and DELETE of the cache class on a key with a cold slot: no `Read`; every cold cache slot with the same tag in the bucket chain is removed; the next GET returns the new record (after PUT) or `NOT_FOUND` (after DELETE).
  7. GET of a cold cache record whose read is corrupt, or whose `ReadDone` carries an error: read again exactly once, `read_retries` rises by 1. Still bad (hand-built disk): the slot is removed and the GET goes on as if the record did not exist, and a second cold candidate with the right key is still found. The cache class never gets `ERR_CORRUPT`.
  8. Open C buffers count in `ram_segs`; the read buffer of reclaim (T-5.3) does not. With no free RAM segment and nothing in either queue that can be freed, the open C buffer with the largest `fill` is closed and written early, `ssd_bytes_c` rises by `fill` rounded up to a block, and no second buffer is closed before the `WriteDone`.
  9. A `WriteDone` with an error gives `Fatal`. A second `WriteDone` for the same `IoId`, and one for a segment with another `seg_seq`, change nothing.
  10. A crash with a cache write in flight or done: the store opens, every cache key is `NOT_FOUND`, every durable key is there. Also with a D0 segment that reuses the place of an old C segment whose valid records are still behind the D0 records (`SimDisk::poke`).
  11. A PUT of a key queued behind a cold GET of that key runs after the reply of the GET, and the GET returns the old value.
- **Invariants:** INV-2, INV-3, INV-4, INV-7, INV-15, INV-23, INV-24.
- **Review:** required (the original goals said "not needed"; raised because this task changes the read path and the lifetime of images).
- **Depends on:** T-5.1.

### T-5.3 Whole-segment expiry

- **Goal:** A segment whose records have all expired is freed without writing a byte.
- **Read first:** `architecture.md` sections 6.1 (`remove_where`), 6.3, 7.3, 7.4, 11.2, 15, 18.
- **Files touched:** in `crates/emberkv-core/src/`: `cstream.rs`, `io.rs`, `segtab.rs`, `ram.rs` (visibility of `sweep_segment`), `sched.rs`, `shard.rs` (with `testkit`), `stats.rs`, `ops.rs` (tests); new `crates/emberkv-sim/tests/stage5_expire.rs`.
- **Contract:**

```rust
// io.rs
pub enum IoPurpose { /* as before */ CacheRead { seg: SegId, seg_seq: u64, reread: bool } }

// segtab.rs
impl SegTab {
    /// Makes an SSD segment Free. False, nothing changed, for a RAM segment, a free segment,
    /// a segment that still has an image, or one that is not Sealed.
    pub(crate) fn free_ssd(&mut self, seg: SegId) -> bool;
}

// cstream.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimKind { Expired, Evict }            // Evict is built from T-5.4 on

#[derive(Debug)]
pub(crate) enum ReclaimPhase {
    /// Waiting for the ReadDone of the whole segment.
    Reading,
    /// `next`: offset of the next record; `left`: offsets of live records whose lock was held.
    Walking { buf: AlignedBuf, next: u32, visited: u32, left: BTreeSet<u32> },
    /// Walk complete; only the records of `left` remain.
    Draining { buf: AlignedBuf, left: BTreeSet<u32> },
    /// The index was swept instead of the walk; some slots were held.
    Sweeping,
}

#[derive(Debug)]
pub(crate) struct CacheReclaim {
    pub seg: SegId,
    pub seg_seq: u64,
    pub kind: ReclaimKind,
    pub reread: bool,
    /// Bytes reinserted from this segment, both walks together (T-5.4).
    pub reinserted: u32,
    pub phase: ReclaimPhase,
}
pub struct CacheStreams { /* as before, plus */
    /// At most one segment is reclaimed at a time: one read buffer outside `ram_segs`.
    pub(crate) reclaim: Option<CacheReclaim>,
    #[cfg(test)] pub(crate) sweeps: u64,                  // segments that took the remove_where path
}

impl Shard {
    /// Step 3 of `tick` (`architecture.md` section 15). At most `budget` records.
    pub(crate) fn cache_reclaim_tick(&mut self, budget: u32, now: Time, out: &mut Vec<Action>);
    /// True in Walking, Draining and Sweeping. False in Reading (its ReadDone wakes the shard) and with no reclaim.
    pub(crate) fn cache_reclaim_pending(&self) -> bool;
    pub(crate) fn cache_read_done(&mut self, seg: SegId, seg_seq: u64, reread: bool,
                                  result: Result<AlignedBuf, IoError>, out: &mut Vec<Action>);
}
```

  - **`run_background`:** `pump_commit`, `evict_tick`, `cache_reclaim_tick(TICK_BUDGET, now, out)`, then `WakeAt` after `TICK_WAKE_NS` when `eviction_pending() || cache_reclaim_pending()`. An idle shard is not woken for an expiry in the future: the segment is reclaimed at the next event. Until then it only holds space, and an expired record is never served.
  - **`cache_reclaim_tick`** loops: carry on with the current reclaim while budget is left; when there is none, choose the next segment and issue its `Read`; stop when it is in `Reading`, the budget is used up, records wait for locks, or there is nothing to choose. So "no reclaim" after a tick always means "nothing to do".
  - **Choice:** the first entry of `expiry` with `max_expire <= now.wall_s`. Remove it from `expiry` and `closed`, set `reclaim` to `Reading`, `ssd_reads_bg += 1`, emit one `Read` of `SEG_SIZE` at `ssd_offset(seg, 0)`. Never scan all closed segments in a tick. Open and writing segments and C7 are never in `expiry`. When the clock jumps and many segments expire at once, they are handled one after the other.
  - **`cache_read_done`:** ignore it unless `reclaim` has the same `seg`, `seg_seq` and `reread` and is in `Reading`. Then:
    1. An error or a wrong length is a failed attempt, see below.
    2. Otherwise set the bytes of the buffer from `fill` to the end to zero (remains of an earlier use, `architecture.md` section 7.4) and go to `Walking { next: SEG_HDR, visited: 0, left: empty }`. The walk itself runs in `tick`.
  - **Walking**, one record at a time with `walk_segment` from `next`. Each record costs 1 budget and adds 1 to `visited`. Look for the slot whose address is exactly this record's address:
    - no such slot: garbage, skip it;
    - the lock of the slot is held: add the offset to `left` and do not touch the slot (INV-24);
    - otherwise handle the record. For `Expired`: `unlink`, whatever the expiry in the record says.
  - **End of the walk:** complete means `visited == rec_total` and the walk did not stop with `Invalid`. Both conditions are needed: a `total_len` that is read as 0 makes `walk_segment` skip to the next block without an error. Complete with `left` empty: finish. Before finishing, also after `Draining`, `rec_live` of the segment must be 0; otherwise it is a failed attempt. Complete with records in `left`: `Draining`. Otherwise it is a failed attempt.
  - **Failed attempt, `reread == false`:** drop the buffer, `reread = true`, `Reading`, `read_retries += 1`, `ssd_reads_bg += 1`, emit the same `Read` again. The new walk starts at `SEG_HDR` with `visited = 0` and an empty `left`; records already handled have no slot any more and count as garbage.
  - **Failed attempt, `reread == true`:** exactly one of `err_read += 1` (the `ReadDone` carried an error) and `err_corrupt += 1` (invalid data, wrong length, too few records). Then `sweep_segment(seg)` (make it `pub(crate)`): it removes every slot in the segment whose lock is free and returns the offsets of the others. No offset returned: finish. Otherwise `Sweeping`.
  - **Draining:** look at each offset of `left` again, one budget each, with the same rules as in the walk. The buffer is kept for this. **Sweeping:** run `sweep_segment(seg)` again, once per tick, until it returns nothing. It scans the whole index, but only after two failed reads of a segment with a waiting GET in it.
  - **Finish:** `segs.free_ssd(seg)`, `segs_freed += 1`, `cseg_freed_expired += 1`, one `Trim` of `SEG_SIZE` at `ssd_offset(seg, 0)`, `reclaim = None`. The segment may be allocated again at once; the driver holds back a `Write` that overlaps an unfinished `Trim`, and a new use has a new `seg_seq`.
  - Reclaim never takes a lock. It runs only in `tick` and in `ReadDone`, never inside a PUT, so it never sees the placeholder address that `put_cache` uses.
  - **`D0Rig::take_actions`:** a `Trim` clears the `submitted` marks and the blocks of its range on the `MemDisk`, and is still listed in `others`.
- **Acceptance:** (criteria that count calls of `remove_where` are unit tests in `cstream.rs` using `sweeps`)
  1. A C0 segment whose `max_expire` has passed: one `Read` of the whole segment, every slot pointing into it is removed, the segment becomes `Free`, exactly one `Trim` for the whole segment, no `Write`. `cseg_freed_expired` rises by 1. It happens in `tick` right away, without waiting for a lack of SSD space.
  2. A C7 segment never expires this way, also not with `no_ttl_classes`, where its records have expiries.
  3. A segment with a `Write` in flight is not considered for expiry or eviction. It is considered only after its `WriteDone`; its image is gone by then, so the walk always starts with a `Read` of the whole segment. The segment is also not freed while a background `Read` of it is in flight.
  4. The work respects `TICK_BUDGET` and goes on in the next `tick` (a segment with more than 256 records; `WakeAt` is emitted).
  5. After the segment was freed and used again, no slot points at the old content.
  6. A live record whose lock is held (a cold GET waits for its `Read` on that key) is skipped and looked at again later. The slot does not change until the GET has replied. The segment becomes `Free` only after every such record was handled.
  7. Before the walk, the buffer from `fill` on is set to zero. Test: a segment closed early, lying over valid records of an earlier use (`SimDisk::poke`), is reclaimed in one walk without `remove_where`. The walk is complete when the number of records visited equals `rec_total`. If it is not, or the `ReadDone` carries an error, the segment is read again exactly once and walked from the start. Test: the first read has the `total_len` of a 2 048-byte record turned into 0 (the test injects the `ReadDone`); every slot is still removed, `read_retries` rises by 1, `remove_where` is not called. Still incomplete after the second read (hand-built disk): `remove_where` removes every cache slot whose address is in this segment (a slot whose lock is held waits until it is released); `err_corrupt` rises by 1 if the data was invalid, `err_read` by 1 if the `ReadDone` carried an error; only then is the segment freed. No slot points into it afterwards.
  8. A `ReadDone` that is late or repeated, or belongs to another `seg_seq`, changes nothing. One with a short buffer is invalid data and causes no panic.
  9. Two segments expired at the same time are freed one after the other, the one with the smaller `max_expire` first, with at most one background `Read` in flight.
- **Invariants:** INV-5, INV-7, INV-24.
- **Review:** required.
- **Depends on:** T-5.2.

### T-5.4 Eviction when space is short, and the reserve levels

- **Goal:** The SSD never fills up because of the cache class; the durable class always has its reserve.
- **Read first:** `architecture.md` sections 6.3, 7.1 to 7.4, 11.3; INV-16; D-17.
- **Files touched:** in `crates/emberkv-core/src/`: `cstream.rs`, `segtab.rs`, `check.rs`, `stats.rs`, `ops.rs` (tests); new `crates/emberkv-sim/tests/stage5_evict.rs`.
- **Contract:**

```rust
// segtab.rs
impl SegTab {
    pub fn ssd_segs(&self) -> u32;
    /// reserve_put() + RESERVE_CACHE_SEGS (D-28): the level of the C streams.
    pub fn reserve_cache(&self) -> u32;
    /// reserve_put() + max(LOW_WATER_MIN_SEGS, ssd_segs * LOW_WATER_PCT / 100), computed in u64.
    pub fn low_water(&self) -> u32;
}
// cstream.rs
pub(crate) const REINSERT_MAX_BYTES: u32 = SEG_SIZE * REINSERT_MAX_PCT / 100; // 262 144
pub struct CacheStreams { /* as before, plus */
    /// Eviction is on: set at LOW_WATER, cleared above LOW_WATER + LOW_WATER_SLACK.
    pub(crate) evicting: bool,
}
```

  - **Choice of the next segment** (replaces the choice of T-5.3), each time there is no current reclaim:
    1. `ssd_free() <= low_water()`: `evicting = true`. `ssd_free() > low_water() + LOW_WATER_SLACK`: `evicting = false`. In between it keeps its value.
    2. An expired segment, chosen as in T-5.3: `Expired`. Expired segments always go first.
    3. `evicting` and `closed` not empty: its first entry (smallest `seg_seq` over all C streams): `Evict`. Remove it from `closed` and from `expiry`.
    4. `closed` empty: `evicting = false`. The next tick sets it again if space is still short; there is no wake-up loop when the SSD holds only D0.
  - A segment that expires while it is being evicted is finished as `Evict`. The reverse cannot happen.
  - **A record with a slot and a free lock, kind `Evict`.** It is copied when all of this holds, otherwise `unlink`:
    - not expired at `now.wall_s`;
    - `freq` of the slot is 1 or more;
    - `cache_ttl_class(rec.expire_at, now.wall_s)` is `Some(target)`; `target` may differ from the old stream;
    - `reclaim.reinserted + total_len <= REINSERT_MAX_BYTES`.
  - **Copy:** `append_cache(target, …)` with the current epoch and `lsn: 0`. The record borrows from the read buffer, so take the buffer out of `reclaim` during the walk step and put it back.
    - `Some(new)`: `index.replace`, `index.set_freq(new, freq - 1)`, `lower_live` of the old and `raise_live` of the new segment, `reinserted += total_len`, `cseg_reinsert_bytes += total_len`. Not `ram_to_ssd`.
    - `None` (the target stream gets no segment): `unlink`. No entry in the filter, no `ram_drop_no_space`: those are for records that leave RAM.
  - `reinserted` survives the second read, so a segment never writes more than `REINSERT_MAX_BYTES`. Draining applies the same rules, with the time and `freq` of that moment. Sweeping copies nothing.
  - **Finish** counts `cseg_freed_evicted` instead of `cseg_freed_expired`.
  - Progress: each evicted segment frees 1 MiB and writes at most 256 KiB, so eviction always gains space.
  - **Reserves (D-28):** `RESERVE_CACHE_SEGS = 4` in `consts.rs`; `pick_ssd` uses `reserve_cache()` for C streams instead of `reserve_put()`. Nothing changes for D0, durable commands or `low_water()`. Tests of T-5.1 that count on the old level are moved to the new one.
  - **`check.rs`:** `check_reserves` also requires `reserve_at_alloc >= reserve_cache()` for every C segment in use, or it returns `INV-16: …`. Without it, a C stream that uses a lower reserve is not seen, because `free_at_alloc > reserve_at_alloc` still holds. `RESERVE_PUT` is constant in this stage; stage 6 makes it vary and must revisit this check.
- **Acceptance:**
  1. The number of free segments is not greater than `LOW_WATER`: expired segments are handled first, then the closed cache segment with the smallest `seg_seq` over all C streams. Eviction repeats until the number of free segments exceeds `LOW_WATER + LOW_WATER_SLACK`, or no closed cache segment is left.
  2. A live, unexpired record with `freq >= 1` in an evicted segment is copied to the open segment of a C stream with `freq` lowered by 1, at most `REINSERT_MAX_PCT` percent of the segment size; every other slot pointing into the segment is removed. The segment becomes `Free`, with a `Trim`. `cseg_freed_evicted` rises by 1; `cseg_reinsert_bytes` rises by exactly the bytes copied.
  3. The record is copied to the stream of its current remaining time, which may differ from the old one. Less than `MIN_SSD_TTL` left: not copied, slot removed.
  4. Writing ten times the SSD capacity of cache data: the number of segments in use never exceeds `ssd_segs`; a C stream never gets a segment when the number of free segments is not greater than `RESERVE_CACHE`.
  5. SSD full of cache data, a durable PUT arrives: with C streams stopped by their reserve, exactly `RESERVE_CACHE` segments are free; durable PUTs that open `RESERVE_CACHE_SEGS` new D0 segments all succeed without waiting for eviction, and eviction then brings the free segments above `LOW_WATER`. With exactly `RESERVE_PUT` free it gets `ERR_FULL` without a change of state, and succeeds after one cache segment was reclaimed (see "Risks", first item).
  6. `check_invariants` extends INV-16 to the C streams: every C segment in use has `free_at_alloc > reserve_at_alloc`, with `reserve_at_alloc` equal to `RESERVE_CACHE` at the time of allocation. A test sets a lower `reserve_at_alloc` by hand and gets an error with `INV-16`.
  7. A live record in an evicted segment whose lock is held is skipped and looked at again later. The segment becomes `Free` only after every such record was handled.
  8. An evicted segment where the walk is still incomplete after the second read: handled as in T-5.3 acceptance 7 (`remove_where`, `err_corrupt` rises by 1, then the segment is freed). Records copied in the first walk stay readable at their new place, and the total copied stays within the limit.
  9. An evicted segment holds the old version of a cache record that was copied to the hot area (T-5.2 acceptance 5): the old version is not live and is not copied. After the segment is freed, a GET of the key returns the right value from RAM without a `Read`.
  10. SSD holding only D0 and open C segments, free segments below `LOW_WATER`: no `Read`, no repeated `WakeAt`.
- **Invariants:** INV-7, INV-16, INV-24.
- **Review:** required.
- **Depends on:** T-5.3.

### T-5.5 Simulation scenario

- **Goal:** The simulation covers the cache streams on the SSD.
- **Read first:** `sim.md` sections 4, 5, 6.7, 7, 8, 10.
- **Files touched:**
  - part A (can be coded before T-5.4 is done): `crates/emberkv-sim/src/scenario.rs`, `src/workload.rs`;
  - part B: `src/runner.rs` (observation counters in `RunStats`), `src/cli.rs` if a test uses the default there; tests that assert the default scenario (`tests/stage2_check.rs`, `stage3_runner.rs`, `stage4_runner.rs`); new `tests/stage5_runner.rs`; new `mutants/T-5.5-a.patch` to `T-5.5-h.patch`.
- **Contract:**

```rust
// scenario.rs
pub const DEFAULT_SCENARIO: &str = "cache-ssd";           // part B
pub struct Scenario { /* as before, plus */
    /// Draw the TTL evenly over six bands (below 600 s, C0, …, C4 up to `ttl_max_s`)
    /// instead of evenly over [ttl_min_s, ttl_max_s].
    pub ttl_spread: bool,
}
```

  - Why `ttl_spread`: an even draw over 1 to 172 800 seconds puts 0.35 % of the TTLs below 600 seconds and 0.7 % in C0. With `ttl_spread`, `Workload::put_op` draws one of the bands `1..=599`, `600..=1799`, `1800..=7199`, `7200..=28799`, `28800..=86399`, `86400..=ttl_max_s`, then a value in the band. The band limits come from the constants of the TTL classes. With `false` no extra random number is drawn, so the older scenarios keep their digests.
  - Parameters of `cache-ssd`, as tuned with the measuring test; "start" is the value this table had before. The measured rates are in the comment above `SEEDS` in `tests/stage5_runner.rs`.

| Parameter | Value | Why it changed |
|---|---|---|
| `ram_segs`, `ssd_segs`, `nbuckets` | 32, 64, `COLLIDE_NBUCKETS` with `collide_tags = true` | |
| `steps`, `check_every` | 90 000 (start 80 000), 512 (start 256) | More steps to fill the SSD past `LOW_WATER`, so most seeds evict; the structural check costs a third of a seed at 256, and the checks are still 176 per seed |
| durable, get, put, delete (percent) | 3, 30, 66, 4 (start 3, 45, 45, 8) | The live data fits in RAM with few writes: a record reaches the SSD only when it leaves RAM after a GET, and the SSD fills only by bytes written. More PUTs turn the RAM over eight times and fill it |
| values | 6 000 to 8 192 bytes (start 2 to 8 KiB), 10 % short (up to 512 bytes) | Bytes per PUT: with 2 KiB as the lower end eviction came in 20 % of the seeds, with 6 000 in 80 % |
| keys per class | 3 072 to 4 096 (start 256 to 2 048) | 2 048 keys of 5 KiB fit in RAM, so a segment leaves RAM with few live records; more keys make the RAM drop and admit |
| TTL | `ttl_pct = 90` (start 80), `ttl_min_s = 1`, `ttl_max_s = 172_800`, `ttl_spread = true` | Fewer records without a TTL, which no C0 to C4 segment holds and only eviction frees |
| clock jumps, normal mode | chance 1/3 000 (start 1/1 000), up to 3 600 s | Expiry came in all seeds only at the price of an SSD that never filled; expiry and eviction both come in about 80 % of the seeds this way |
| `io_lat_max_ns` | 6 ms (start the 90 µs of `durable-basic`) | A 1 MiB `Write` is in flight for a moment only; a crash with a cache write in flight came in 1 seed of 100 at 90 µs and in 3 at 6 ms |
| `HotMode` | `seed_pct = 50`, `keys_min = 3 000` (start 1 024), `recent = 3 000` (start 400), `recent_pct = 90` (start 70), clock jump 1/2 000 up to 1 800 s (start 1/3 000, 600 s) | Records need a GET before they leave RAM to be admitted to the SSD; the larger jumps expire the C0 and C1 segments in the reading seeds as well |
| read faults | flip 1/20, error 1/40, slow 1/20 (1 to 5 ms) | |
| `DurableModes` | crashes 1 to 3, `reopen_crash = 1/2`, `reopen_window = 40`, `straddle = 1/2`, `straddle_max = 2`, `double = 1/2`, `double_cmds = 1..=6`, `small_ssd_pct = 15`, `small_ssd_segs = 24`, `heavy_pct = 0`, `inflight_pct = 50`, `inflight_wait = 64`, `inflight_cache_pct = 60`, `inflight_cache_wait = 8 000` (both new) | A planned crash waited only for a write of D0. A share of them now waits for the write of a cache segment: 16 seeds of 100 instead of 3 |
| `trim_noop`, `crash` | 1/2, `Chance::NEVER` (crashes come from `DurableModes`) | |

  - `small_ssd_pct = 15` is decided. A store of 24 segments is always below `LOW_WATER` (30 since stage 6), so it evicts all the time and comes near `RESERVE_CACHE` (18 since stage 6): this covers `ram_drop_no_space` and planted bug (d). The other seeds have 64 segments, of which D0 uses a few.
  - **Measuring test** in `stage5_runner.rs`: 100 seeds. More than half of them have each of: RAM turned over at least three times, `ram_to_ssd`, `ram_drop_short_ttl`, `ram_drop_cold`, `hit_ssd_cache`, `read_retries`, `cseg_freed_expired`, `cseg_freed_evicted` and `cseg_reinsert_bytes` above 0, and a crash. At least one seed has `ram_drop_no_space > 0`, at least one a crash with a cache write in flight. No 64-segment seed ends with D0 holding more than half the SSD. Goal: under 2 seconds per seed in a release build.
  - **Planted bugs.** Each patch starts with `# scenario: cache-ssd`, `# seeds: 1000` and its `# expect:` line. (a) to (d) are the approved four; (e) to (h) are added for the new states.

| File | Change | `# expect:` |
|---|---|---|
| `T-5.5-a.patch` | `cstream.rs`: an expired segment is freed without removing the slots that point into it | `INV-7` |
| `T-5.5-b.patch` | `ops.rs`: `put_cache` removes only the first cold slot with the same tag instead of all | `INV-8, INV-3, INV-6` |
| `T-5.5-c.patch` | `cstream.rs`: eviction copies the record to the new segment but does not update the slot; `rec_live` of both segments still moves | `INV-7` |
| `T-5.5-d.patch` | `segtab.rs`: a C stream allocates out of the reserve of the durable class (`reserve_clean()` instead of `reserve_cache()`) | `INV-16` |
| `T-5.5-e.patch` | `cstream.rs`: the image is dropped when the `Write` is submitted, not at `WriteDone` | `INV-7` |
| `T-5.5-f.patch` | `ram.rs` or `ops.rs`: promotion of a cold cache record inserts a second slot instead of replacing the old one | `INV-8` |
| `T-5.5-g.patch` | `cstream.rs`: reclaim ignores held locks | `INV-24, INV-7` |
| `T-5.5-h.patch` | `cstream.rs`: a walk that stops at an invalid record, or has visited too few, counts as complete | `INV-7` |

  - A bug that is not caught in 1 000 seeds: tune the parameters of `cache-ssd`; never widen `# expect:`. Caught with another ID: `sim.md` section 10.
- **Acceptance:**
  1. The scenario `cache-ssd`: 64 SSD segments (24 in the small-SSD seeds), `ram_segs = 32`, values mostly 6 to 8 KiB, enough steps per seed for RAM to turn over at least three times, TTL from 1 second to 2 days, large clock jumps, bit flips on read, read errors, crashes, forced tag collisions; durable commands are only a few percent, so that D0 does not take over the 64 segments. The same commit makes `cache-ssd` the `DEFAULT_SCENARIO`.
  2. `emberkv-sim --seeds 0..5000 --scenario cache-ssd` prints `PASS 5000`.
  3. `scripts/mutants.sh T-5.5` prints `MUTANTS OK 8/8` (stricter than the approved 4/4, which are patches a to d).
  4. The measuring test passes, and the digests of the older scenarios are unchanged by part A.
- **Invariants:** INV-3, 4, 5, 7, 8, 13, 16, 24.
- **Review:** required.
- **Depends on:** part A: T-4.4. Part B: T-4.4, T-5.4.

### T-5.6 Trace replay and measurement of H2 and H3

- **Goal:** The two numbers that decide the cache part of the design.
- **Read first:** `design.md` section 6; `architecture.md` sections 4.1 (`wall_floor`), 17, 19.
- **Files touched:** `crates/emberkv-uring/src/driver.rs`; `crates/emberkv-server/src/lib.rs`, `tests/store.rs`; `scripts/bench.sh`. The load generator half (`crates/emberkv-bench/src/lib.rs`, `src/trace.rs`) exists on branch `task/T-5.6` and is merged, not written again.
- **Contract:**

```rust
// emberkv-uring/src/driver.rs
impl<M: Machine> Driver<M> {
    /// Store time runs `scale` times as fast as real time from this call on. 0 counts as 1; 1 changes nothing.
    pub fn with_wall_scale(self, scale: u32) -> Self;
}
/// scale <= 1: `now` unchanged. Otherwise mono_ns unchanged and
/// wall_s = start_wall_s + (now.mono_ns - start_mono_ns) * scale / 1e9, in u128, saturating.
pub(crate) fn scale_wall(now: Time, start_mono_ns: u64, start_wall_s: u32, scale: u32) -> Time;

// emberkv-server/src/lib.rs
pub struct RunArgs   { /* as before, plus */ pub wall_scale: u32 }
pub struct StoreArgs { /* as before, plus */ pub wall_scale: u32, pub no_ttl_classes: bool }
```

  - **Load generator (done, for reference):** `emberkv-bench trace --file <csv> --port <p> [--host <h>] [--speed <k>] [--max-seconds <s>]` with `parse_trace_line`, `TraceCfg`, `replay_trace`, `TraceSummary`. It replays `get` and `gets` (GET), `set` (PUT) and `delete` (DELETE). Decided: every other operation, a malformed line, a key or a value over the limits counts as skipped. `ERR_FULL` is counted and the replay goes on. Output: `total`, `sent`, `skipped`, `skipped_pct`, `err_full`. The value bytes are generated.
  - **`--wall-scale <k>`:** for `--dir` and `--ram-only`; an integer of 1 or more, default 1; anything else is a usage error (exit code 2). The driver applies `scale_wall` to every `Time` it passes to `handle` and `tick`. It derives `wall_s` from `mono_ns`, not from whole seconds times `k`, so that store time does not move in steps of `k` seconds. The deadlines of `WakeAt` use `mono_ns` and do not change.
  - **`--no-ttl-classes`:** for `--dir` only; `--ram-only` rejects it (exit code 2). It sets `ShardConfig::no_ttl_classes`, which T-5.1 added. No change in the core here.
  - **`scripts/bench.sh h2` and `h3`** share one function. Variables: `TRACE_FILE` (unpacked CSV outside the repo), `TRACE_SPEED` (default 60), `TRACE_SECONDS` (default 86400), `TRACE_RAM_GB`, `TRACE_SSD_GB`, `TRACE_MAX_KEYS`.
    - Two runs, each on a new temporary store that is deleted at the end: TTL classes on, then `--no-ttl-classes`. The server gets `--wall-scale "$TRACE_SPEED"` and the load generator the same `--speed`.
    - Each run takes `STATS` before and after the replay and uses the differences: `H2 = ssd_bytes_c / client_bytes_cache`; `H3 = 100 * cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)`.
    - It prints for each run the raw differences, `err_corrupt`, `err_read`, `ram_drop_no_space`, `err_full`, `skipped_pct`, `k`, RAM size, SSD size, and whether it runs on WSL2 or on Linux directly. It does not compare with the thresholds.
    - `TRACE_FILE` missing, or a denominator of 0: it prints `H2=INCONCLUSIVE reason=…` (or `H3=…`) and exits with a code other than 0.
  - **H2 and H3 are recorded as INCONCLUSIVE when no public trace is available.** A run on a self-made CSV only shows that the script works; its numbers are never reported as H2 or H3.
- **Acceptance:**
  1. `emberkv-bench trace --file <path>` reads a public Twitter cache trace and replays `get`, `set` and `delete` to the cache class. The source is the repository `github.com/twitter/cache-trace`: CSV packed with zstd, small samples in its `samples` directory, full traces from CMU PDL or SNIA. The file is unpacked beforehand with the `zstd` command of the system; `emberkv-bench` reads plain CSV and gets no unpacking library (R5). Columns: timestamp, key, key size, value size, client, operation, TTL, checked against the README of that repository. The tests use a few lines written by hand in the test (R11).
  2. `scripts/bench.sh h2` prints H2 = `ssd_bytes_c / client_bytes_cache`, from the differences of the counters between the start and the end of the replay.
  3. `scripts/bench.sh h3` prints H3 = `cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)` for the same period.
  4. Each measurement runs twice: with TTL classes on and off (off: every record goes to C7). The thresholds of H2 and H3 apply to the run with TTL classes on.
  5. The report names the trace cluster, the part used, `k`, RAM size, SSD size, the share of skipped requests, the results of both runs, and whether it ran on WSL2 or on Linux directly.
  6. `emberkv-server run --wall-scale <k>`: the `wall_s` given to the core runs `k` times as fast from the start on. The flag is for measurement only, on a store made for it. Test: with `--wall-scale 60`, a cache record with `ttl_s = 120` can be read after 1 real second and is `NOT_FOUND` after 3 real seconds.
  7. `emberkv-bench trace --speed <k>` replays `k` times as fast by the timestamp column. H2 and H3 are measured with the same `k` in the server and in the load generator.
  8. The measurement uses the first 24 hours of a cluster with TTLs. Requests with a value larger than `VAL_MAX` are skipped, and `emberkv-bench trace` prints the share of skipped requests.
  9. Unit tests of `scale_wall`: scale 0 and 1 change nothing; scale 60 after 1.5 seconds adds 90; no overflow at the limits. Usage tests: `--wall-scale 0`, `--wall-scale x`, and `--ram-only --no-ttl-classes` exit with code 2.
- **Invariants:** none.
- **Review:** not required.
- **Depends on:** T-5.1 for the flags and the script; T-5.4 for the measurement.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below.
- sim-full: 100000 cache-ssd
- sim-full: 20000 cold-read
- sim-full: 20000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-5.5` prints `MUTANTS OK 8/8`.
- The H2 measurement was run and is in the stage close report (threshold: at most 0.6, TTL classes on), or H2 is recorded there as INCONCLUSIVE with the reason.
- The H3 measurement was run and is in the stage close report (threshold: at least 70 %, TTL classes on), or H3 is recorded there as INCONCLUSIVE with the reason.
- The reviews of T-5.1, T-5.2, T-5.3, T-5.4 and T-5.5 have the verdict PASS.

## Risks and decisions for the human

- **A higher reserve for the C streams** was proposed here and is decided: D-28. The C streams stop at `RESERVE_CACHE = RESERVE_PUT + 4`; T-5.4 brings it into the code.
- **H2 or H3 is FAIL or INCONCLUSIVE.** This does not block closing the stage. Thresholds are not changed after the numbers are known. The real result goes into the close report; the human accepts it or opens a `D-n` on `MIN_SSD_TTL`, the `freq` condition or the number of TTL classes.
- **A trace without TTLs or with very long ones** says nothing about H3. Use another cluster and note the reason, or record H3 as INCONCLUSIVE.
- **Traces are downloaded data.** Never commit them (R11 and `.gitignore`).
- **A store that ran with `--wall-scale` cannot be used again.** Its `wall_floor` is ahead of the real clock. Make a new store for every measurement.
- **RAM held by segments being written.** If the SSD is slower than eviction, buffers in `writing` use up `ram_segs` and PUTs get `ERR_FULL` until a `WriteDone`. This is legal. If the measurement shows it (`err_full` in the output), propose a limit on the segments being written.
- **Index space.** Cold cache slots stay in the index until their segment is reclaimed. With `--max-keys` too small, a durable PUT can get `ERR_FULL` because of them. Size `--max-keys` for both classes.
- **No cleaner before stage 7.** D0 only grows, so with enough durable writes the cache streams lose all their space. This is why durable commands are only 3 % in `cache-ssd`.

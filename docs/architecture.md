# Detailed design

This file describes the code structure and the algorithms. The byte-level formats are in `formats.md`. Each section says which stage implements it.

## 1. Principles

1. **The core is a pure state machine.** The core takes events and returns actions. It does not call the operating system, read a clock, or generate random numbers. The same sequence of events always produces the same sequence of actions.
2. **One shard, one thread.** There are no locks and no variables shared between shards.
3. **Do not trust outside data.** Every byte read from the SSD or from the network is checked before use.
4. **A write error is a fatal error.** If a write or fsync returns an error, the shard stops. It does not retry (D-15).
5. **Counters are for estimates only.** No decision to delete durable data is made from a counter.

## 2. Technology

| Item | Choice | Notes |
|---|---|---|
| Language | Rust stable, edition 2021 | Version pinned in `rust-toolchain.toml` at stage 0 |
| Operating system | Linux x86-64, kernel 6.1 or later | WSL2 can be used for development and simulation |
| I/O | io_uring, files opened with `O_DIRECT` | One ring per shard |
| Build | Cargo workspace | |
| Checks | `cargo fmt`, `cargo clippy`, `cargo test`, a hand-written simulator | |

External libraries allowed:

| Crate | Line in `Cargo.toml` | Used in | Kind | Why |
|---|---|---|---|---|
| `io-uring` | `io-uring = "0.7"` | `emberkv-uring` | runtime | Thin wrapper over io_uring calls |
| `libc` | `libc = "0.2"` | `emberkv-uring` | runtime | File open flags, `fallocate`, signals, core pinning, clock |
| `xxhash-rust` | `xxhash-rust = { version = "0.8", features = ["xxh64"] }` | `emberkv-hash`, `[dev-dependencies]` only | test only | Cross-check for the hand-written XXH64 |
| `crc32c` | `crc32c = "0.6"` | `emberkv-hash`, `[dev-dependencies]` only | test only | Cross-check for the hand-written CRC32C |

Anything outside this table needs a `D-n`. Do not use Tokio, do not use any async runtime, and do not use any storage library.

## 3. Workspace layout

```
Cargo.toml                 workspace
Cargo.lock                 committed
rust-toolchain.toml
scripts/                   check.sh, lint-core.sh, sim.sh, bench.sh, mutants.sh (stage 9 adds bench-env.sh)
docs/                      documentation set; adds reports/, bugs/, and bench/ (stage 9)
crates/
  emberkv-buf/              4096-byte aligned buffer; constant ALIGN; CPU CRC32C wrapper
  emberkv-hash/             hand-written XXH64 and CRC32C; Class, KeyHash, key and value limits
  emberkv-core/             shard state machine; no I/O; unsafe forbidden
  emberkv-proto/            protocol encoding and decoding; pure
  emberkv-sim/              deterministic simulator, reference model, checkers
  emberkv-uring/            io_uring loop: socket, file, timer; module sys wraps every libc call; module store opens, locks and checks a shard directory
  emberkv-server/           the executable: creates the store, spawns shard threads (reuses emberkv_uring::store to open)
  emberkv-client/           synchronous client library, with routing by shard
  emberkv-bench/            load generator and trace replayer
```

Every crate has a `Cargo.toml` and `src/lib.rs`. The three executable crates (`emberkv-sim`, `emberkv-server`, `emberkv-bench`) also have `src/main.rs`: `lib.rs` holds all modules (`pub mod …`), and `main.rs` only parses the command line and calls into the library. This lets integration tests call into all three.

Allowed dependencies between crates. An arrow means "uses".

```
emberkv-buf    → (nothing)
emberkv-hash   → emberkv-buf
emberkv-core   → emberkv-buf, emberkv-hash
emberkv-proto  → emberkv-hash
emberkv-sim    → emberkv-core, emberkv-proto, emberkv-buf, emberkv-hash
emberkv-uring  → emberkv-core, emberkv-proto, emberkv-buf
emberkv-server → emberkv-uring, emberkv-core, emberkv-proto, emberkv-buf
emberkv-client → emberkv-proto, emberkv-hash
emberkv-bench  → emberkv-client, emberkv-proto, emberkv-hash
                (from stage 9 adds emberkv-uring, emberkv-core, emberkv-buf for embedded mode and fsync-floor)
```

- `emberkv-core` never depends on `emberkv-uring`, `emberkv-sim` or `emberkv-proto`.
- `[dev-dependencies]`: `emberkv-uring`, `emberkv-server` and `emberkv-bench` may use `emberkv-client` to write integration tests.
- Tests that need a fake disk or need to run the core through many events go in `crates/emberkv-sim/tests/` (the core does not depend on `emberkv-sim`). Unit tests of pure functions stay in `emberkv-core`.
- `unsafe` appears only in `emberkv-buf` and `emberkv-uring`. Every `libc` call (signals, core pinning, `fallocate`, clock) is in the module `emberkv_uring::sys` and is wrapped as a safe function. `emberkv-hash`, `emberkv-core` and `emberkv-server` forbid `unsafe` (`#![forbid(unsafe_code)]`).
- For CRC32C, `emberkv-buf` checks CPU support before calling the SSE4.2 or
  AArch64 CRC instructions (D-44). `emberkv-hash` owns the table fallback and
  the public CRC API. The default build retains the baseline CPU requirements.
- `emberkv-buf` also exposes safe cache-prefetch hint helpers (`prefetch_read`,
  `prefetch_bytes`) backed by x86-64 `_mm_prefetch` with a no-op fallback on
  other targets. They are pure performance hints with no observable effect.
- The module `emberkv_uring::sys` consists of safe functions that wrap `libc`: the signal-driven stop flag and the clock (stage 2), file space allocation (stage 4), core pinning (stage 8), and process CPU time via `getrusage` (stage 9).

Shared constants and types live in the bottom crate, because a crate higher up must not pull the core in backwards:

- `emberkv-buf`: `pub const ALIGN: usize = 4096;`, `AlignedBuf`, `crc32c_hardware_update` (D-44), and `prefetch_read`/`prefetch_bytes`. In the core: `pub const BLOCK: u32 = emberkv_buf::ALIGN as u32;`.
- `emberkv-hash` contains: `xxh64`, `key_hash`, `crc32c`, `Crc32c`, `Class`, `KeyHash` (with `shard`, `bucket`, `tag`, `hm`, `hs`), and `KEY_MIN`, `KEY_MAX`, `VAL_MAX`. `emberkv-core` re-exports (`pub use`) these in `types` and `consts`. `emberkv-proto` and `emberkv-client` take them from `emberkv-hash`.
- The protocol constants (`PROTO_VER`, `FRAME_REQ_MIN`, `FRAME_REQ_MAX`, `FRAME_RESP_MIN`) are declared in `emberkv-proto`; the values are in `protocol.md` section 1.

Modules in `emberkv-core`. Each module is a file `crates/emberkv-core/src/<name>.rs`.

| Module | Responsibility | Stage |
|---|---|---|
| `consts` | Constants from `formats.md` section 1; `BLOCK`; re-exports `KEY_MIN`, `KEY_MAX`, `VAL_MAX` | 1 |
| `types` | `SegId`, `Addr`, `Slot`, `Lsn`, `Time`, `Stream`, `ttl_class`, `span_of`; re-exports `Class`, `KeyHash` | 1 |
| `api` | `Event`, `Action`, `Op`, `Response`, `IoBuf`, `IoId`, `IoError`, `ShardConfig`, `Machine`, `Phase`, `DiskView` | 1 |
| `record` | Encode, decode and check records; walk a segment | 2 |
| `index` | Main table, overflow area, lookup, insert, replace, remove | 2 |
| `segtab` | Segment table, allocation, state, FIFO queue | 2, 3 |
| `ram` | New region, hot region, the "recently dropped" filter, evicting from RAM | 2, 4, 5 |
| `ops` | Handling of GET, PUT, DELETE; the pending operation table; per-key locks | 2, 3, 4 |
| `shard` | The `Shard` struct, lifecycle, `handle`, `tick` | 2 onward |
| `io` | The pending I/O table `IoTable` | 3 |
| `superblock` | Encode, choose a copy, `format` | 3 |
| `commit` | D0 log, batched commit | 3 |
| `recover` | Startup, D0 replay, loading a checkpoint | 3, 4, 6 |
| `cstream` | Cache stream on the SSD: intake, write, expiry, eviction | 5 |
| `ckpt` | Checkpoint | 6 |
| `ckpt_format` | Checkpoint entry encoding and decoding | 6 |
| `ckpt_load` | Checkpoint chain loader and validation | 6 |
| `drain` | Clean shutdown drain steps | 6 |
| `cleaner` | Durable class cleaner | 7 |
| `sched` | Background task schedule inside `tick` | 2 onward |
| `stats` | Counters | 2 onward |
| `check` | `check_invariants()` for the simulator | 2 onward |

## 4. Core model

Implemented in: stage 1 (types), stage 2 onward (behavior).

### 4.1 Main types

```rust
pub struct Time { pub mono_ns: u64, pub wall_s: u32 }      // module types

pub enum Class { Cache = 0, Durable = 1 }                  // emberkv-hash; re-exported by the core

pub enum Op {
    Get    { class: Class, key: Vec<u8> },
    Put    { class: Class, key: Vec<u8>, value: Vec<u8>, ttl_s: u32 },
    Delete { class: Class, key: Vec<u8> },
    Stats,
}

pub enum Event {
    Request   { conn: u64, req_id: u32, op: Op },
    ConnClosed{ conn: u64 },
    ReadDone  { io: IoId, result: Result<AlignedBuf, IoError> },
    WriteDone { io: IoId, result: Result<(), IoError> },
    SyncDone  { io: IoId, result: Result<(), IoError> },
    Shutdown,
}

pub enum Action {
    Reply { conn: u64, req_id: u32, resp: Response },
    Read  { io: IoId, offset: u64, len: u32 },
    Write { io: IoId, offset: u64, buf: IoBuf },
    Sync  { io: IoId },
    Trim  { offset: u64, len: u64 },
    WakeAt{ mono_ns: u64 },
    Stopped,
    Fatal { reason: String },
}

pub enum IoBuf {
    Owned(AlignedBuf),
    Shared { buf: Rc<AlignedBuf>, start: u32, len: u32 },
}

pub struct Shard { /* private */ }

impl Shard {
    pub fn open(cfg: ShardConfig, now: Time, out: &mut Vec<Action>) -> Shard;
    pub fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>);
    pub fn tick(&mut self, now: Time, out: &mut Vec<Action>);
    pub fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String>;
    pub fn phase(&self) -> Phase;
    pub fn stats(&self) -> &Stats;
}
```

The remaining types of module `api`:

```rust
pub struct IoId(pub u64);
pub enum IoError { Os(i32), ShortRead }          // OS errno; fewer bytes read than requested
pub enum Phase { Booting, Ready, Draining, Stopped }

pub struct ShardConfig {
    pub shard_id: u16,
    pub ram_segs: u32,
    pub ram_only: bool,
    // Used only when ram_only = true. A file-backed store takes these three values from the superblock:
    pub nshards: u16,
    pub hash_seed: u64,
    pub nbuckets: u32,
    // Checkpoint tuning parameters (stage 6). Defaults: CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S:
    pub ckpt_d0_bytes: u64,
    pub ckpt_max_interval_s: u32,
    pub ckpt_pages_per_tick: u32,   // default CKPT_PAGES_PER_TICK
    // Measurement only (stage 5). Default: false:
    pub no_ttl_classes: bool,
}

pub trait DiskView {
    fn read_at(&self, offset: u64, len: usize) -> Vec<u8>;
    fn is_stable(&self, offset: u64, len: usize) -> bool;
}

pub trait Machine {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>);
    /// Runs a batch of events in order; default delegates to `handle`. `Shard`
    /// overrides this to issue two-stage read prefetches (buckets, then
    /// candidate RAM records) while preserving exact sequential ordering,
    /// actions, and state.
    fn handle_batch(&mut self, now: Time, events: &mut Vec<Event>, out: &mut Vec<Action>) {
        for ev in events.drain(..) {
            self.handle(now, ev, out);
        }
    }
    fn tick(&mut self, now: Time, out: &mut Vec<Action>);
    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String>;
    /// Light version of check_invariants: does not read values, does not compute record CRCs (sim.md section 6.4).
    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> { self.check_invariants(disk) }
    fn phase(&self) -> Phase;
}

pub enum Response {
    Ok, Value(Vec<u8>), NotFound, Stats(String),
    ErrFull, ErrTooLarge, ErrBadRequest, ErrWrongShard, ErrCorrupt, ErrShuttingDown, ErrNotReady,
}
```

- `Shard` implements the trait `Machine`: the four required functions `handle`, `tick`, `check_invariants`, `phase`, and `check_quick` (from T-2.6). Other machines use the default `check_quick`. The control layer knows only `Machine`, so the simulator can run both the real shard and the toy store of stage 1.
- `Response` corresponds to the status table in `protocol.md` section 3, except that `OK` is split into `Ok`, `Value(Vec<u8>)` and `Stats(String)`.
- `DiskView`: `read_at` returns the durable content covered by the completed writes; `is_stable` tells whether the whole range has been fsynced. `check_invariants` uses `is_stable` for INV-17 and INV-18.
- The error string of `check_invariants` starts with the invariant ID, for example `INV-7: …`.
- `ShardConfig` of a file-backed store: after reading the superblock, the core checks that `shard_id` matches, then takes `nshards`, `hash_seed`, `nbuckets`, `ssd_segs` from it. If `shard_id` does not match, it emits `Fatal`.
- If `ram_segs` is smaller than `RAM_SEGS_MIN` (RAM-only) or `RAM_SEGS_MIN_SSD` (with SSD), `Shard::open` emits `Fatal`.

Conventions:

- `offset` and `len` of `Read` and `Write` are always multiples of `BLOCK`. `offset` is counted within the shard's file.
- Each `Read`, `Write`, `Sync` is answered by exactly one `...Done` event carrying the same `io`. `Trim` has no reply event.
- `IoId` is issued by the core and is not reused while the action is still pending.
- A `Sync` guarantees only the `Write`s that already had `WriteDone` before the `Sync` was emitted. The core never emits `Sync` for a task while a `Write` of that task still has no `WriteDone`.
- The core holds no reference to the outside. Every buffer is passed back and forth by ownership or by `Rc`.

Store time:

- The control layer puts the raw clock into `Time`. The core clamps it itself: every computation of a deadline and every comparison with a deadline uses `wall = max(now.wall_s, wall_floor)`.
- `wall_floor` is loaded from the superblock (and from the state entry of the checkpoint) at open, rises with the largest `wall` ever seen, and is written out on every superblock write. A RAM-only shard starts with `wall_floor = 0`.
- Consequence: within one run, `wall` never goes backwards. When the system clock is set backwards between two runs, store time stays still at `wall_floor` until the real clock passes it.
- In the later sections, "store time" and `wall` both mean this value.

### 4.2 Shard lifecycle

```
Booting ──loaded──▶ Ready ──Shutdown──▶ Draining ──done──▶ Stopped
   │                                                            ▲
   └──────────────── unrecoverable error: Fatal ────────────────┘
```

- `Booting`: `open` emits the commands that read the superblock. Every `Request` arriving during this phase gets `ERR_NOT_READY`. A `Shutdown` arriving during this phase is remembered, and the shard moves to `Draining` as soon as it reaches `Ready`. A RAM-only shard (`ram_only = true`) goes to `Ready` inside `open`, emitting no action.
- `Ready`: serves normally.
- `Draining`: a request arriving from now on gets `ERR_SHUTTING_DOWN`. A request that arrived before `Shutdown`, including a request queued behind a lock, is completed and answered normally. After that the shard performs the clean shutdown steps in section 13.3.
- `Stopped`: emits `Action::Stopped`. After that the core ignores every event.
- `Fatal`: the core emits `Action::Fatal`, goes to `Stopped` without emitting `Action::Stopped`, and ignores every later event.
- `phase()` returns the current phase.

`Shutdown` by stage. Stage 2: no operation waits, so `Stopped` is emitted right in the `handle` call that receives `Shutdown`. Stages 3 to 5: do steps 1 and 2 of section 13.3, then emit `Stopped`. From stage 6: all six steps.

### 4.3 What the control layer must do

The control layer is `emberkv-uring` or `emberkv-sim`. Its loop:

1. Take the events that are ready. Call `handle` for each event.
2. Call `tick` once.
3. Perform every action in `out` in the exact order emitted.
4. Sleep until a new event arrives or the earliest `WakeAt` time.

- `emberkv-uring` calls `tick` after each batch of events. `emberkv-sim` calls `tick` after each event (`sim.md` section 2).
- While a background task is unfinished, `tick` emits `WakeAt` after `TICK_WAKE_NS` (section 15), so `tick` is called again at least every millisecond when the shard is not idle.
- The control layer puts the raw clock into `Time`. Clamping by `wall_floor` is done by the core (section 4.1).

## 5. Identity

Hashing and the bit split: `formats.md` section 2. Addresses: `formats.md` section 3. `KeyHash` and `Class` live in `emberkv-hash`, so that the core, `emberkv-proto` and the client share one copy.

The shard checks every request: if the `shard` computed from the hash differs from its own `shard_id`, it returns `ERR_WRONG_SHARD`. The client gets `nshards` and `hash_seed` through the `HELLO` command (`protocol.md` section 4).

## 6. Index

Implemented in: stage 2. Structure: `formats.md` sections 4 and 5.

### 6.1 Operations

```rust
pub struct Probe { pub hm: u32, pub tag: u16, pub class: Class }

pub fn candidates(&self, p: Probe) -> Candidates;      // every slot matching tag and class, in walk order
pub fn insert(&mut self, p: Probe, addr: Addr, span: u8, freq: u8) -> Result<(), IndexFull>; // D-22
pub fn replace(&mut self, p: Probe, old: Addr, new: Addr, span: u8) -> bool;
pub fn remove(&mut self, p: Probe, addr: Addr) -> bool;
pub fn bump_freq(&mut self, p: Probe, addr: Addr);
pub fn set_freq(&mut self, p: Probe, addr: Addr, freq: u8);
pub fn remove_where(&mut self, f: impl FnMut(u32, Slot) -> bool) -> u64;
```

- The seven operations above, `Probe`, `Index`, `SegTab` and `SegMeta` are all `pub`.
- `Candidates` is a hand-written type that keeps 8 slots on the stack and spills into a `Vec`; it has `len`, `is_empty`, `iter`.
- Every modifying operation identifies a slot by the pair (hash position, address). Do not keep a pointer to a slot across an I/O wait, because the overflow area may change.
- `insert` finds the first empty slot in walk order. If there is no room, it takes an overflow bucket from the free list, or grows the overflow area by one page.
- `remove` empties the slot. If an overflow bucket becomes completely empty, it is unlinked from the chain and returned to the free list.
- `remove_where`: the first argument of `f` is the main bucket number. The function removes every slot for which `f` returns `true` and returns the number of slots removed; an overflow bucket that becomes empty is unlinked from the chain as in `remove`. It is used for two tasks: removing every cache class slot during recovery (section 13.2), and sweeping the index when a cache segment has a corrupt record (section 7.4).
- An overflow bucket in the free list is always all 0 bytes, including word 7. The free list is kept in a separate structure, not threaded through word 7.
- The checkpoint reads and loads the index page by page with `export_page` and `import_page` (sections 12.3, 13.1).

### 6.2 Rules on tag collision

A tag match does not prove the key is right. Only comparing the key on the record is certain. Everywhere in this document, "compare the key" means comparing both the bytes of the key and the class bit in the record's `flags` with the class of the slot. The table below applies to each candidate slot on PUT or DELETE:

| Candidate slot | Record is in | Handling |
|---|---|---|
| Cache class | RAM | Compare the key. If equal, this is the old version of the key. If different, skip this slot |
| Cache class | SSD only | Remove the slot without reading (D-13). If it was a different key, that key is dropped, which the cache class allows |
| Durable class | RAM | Compare the key as above |
| Durable class | SSD only | Read the record to compare the key. The read runs in parallel with the commit. A bad read: section 18 |
| Class differs from the command | any | Not a candidate; the `class` filter already excluded it |

A consequence to remember: a cache class write or delete removes **every** cold cache slot with the same tag in the bucket chain, not only the first one. This way an old version of that very key is never left behind (INV-3). Cold cache slots exist only from stage 5.

On GET, every candidate is compared by key. GET never returns the value of a different key (INV-2).

### 6.3 Per-key locks

Implemented in: the lock table in stage 2, operations holding locks from stage 3, rules for background tasks from stage 4.

An operation that must wait for I/O must keep its order with the other operations on the same key.

- The lock is the triple (main bucket number, tag, class), packed into a `u64`.
- The lock table is a `BTreeMap<u64, VecDeque<OpId>>`.
- When an operation arrives: if the lock is held, it is placed in the queue. Otherwise it runs. If it has to wait for I/O, it holds the lock until the reply is sent.
- When the lock is released: take the operation at the head of the queue and run it again from the start, repeating until the queue is empty or an operation holds the lock.
- An operation queued behind a lock keeps the `Time` at which it arrived. `expire_at` is always computed from the store time at which the request reached the shard, not the time it was run again.

Every operation that waits for I/O holds the lock: cold GET, durable PUT, durable DELETE. Cache class PUT and DELETE never wait for I/O, so they do not hold the lock, but they still must queue if the lock is held. The lock includes the class, so a cache class command never waits for a durable class command.

**A write that waits for space** (section 7.2, D-42) is ahead of every later command on its lock: they queue behind it in arrival order and run when it has run. It does not hold the lock for background tasks, because it has appended nothing and looked at no slot, so they may move and drop the key's records.

**Background tasks and locks.** While a lock is held, only the operation holding the lock may change, remove or move the slots that belong to that lock (every slot with the same main bucket, tag and class). When a background task (evicting from RAM, expiring a cache segment, evicting a cache segment, the cleaner) meets a live record whose lock is held, it skips that record and comes back later; the segment containing it is not released until every such record has been handled. The lock is held only while waiting for I/O, so the background task is delayed by only a few ticks. Thanks to this rule, the result of a verification read and the candidate address that a waiting operation remembers are still correct when it resumes (INV-24).

## 7. Segments and write streams

Implemented in: stage 2 (RAM), 3 (D0), 5 (cache streams), 6 (CKPT), 7 (D1, D2).

### 7.1 Segment table

One entry for each segment ID in use:

```rust
pub struct SegMeta {
    pub state: SegState,
    pub stream: Stream,
    pub image: Option<SegImage>,  // image in RAM
    pub fill: u32,                // bytes appended so far
    pub flushed: u32,             // bytes submitted for writing (D, C and CKPT streams)
    pub durable: u32,             // bytes confirmed by fsync
    pub rec_total: u32,           // number of records appended
    pub rec_live: u32,            // estimate
    pub max_expire: u32,          // farthest expiry; 0 if any record has no expiry
    pub seg_seq: u64,
    pub chain_seq: u64,           // chain_seq in the header; 0 without a chain
    pub first_lsn: u64, pub last_lsn: u64,
    pub bad: bool,                // segment is quarantined (section 7.4)
    pub free_at_alloc: u32,       // number of free segments at allocation (INV-16)
    pub reserve_at_alloc: u32,    // reserve level that applied to its stream at allocation (INV-16)
}

pub enum SegState { Free = 0, Reserved = 1, Open = 2, Sealed = 3, PendingFree = 4 }   // numeric codes equal the codes in the checkpoint
pub enum SegImage { Mutable(AlignedBuf), Frozen(Rc<AlignedBuf>) }
```

- SSD segments use an array indexed by `seg_id`. RAM-only segments use a second array indexed by `seg_id - RAM_SEG_BASE`.
- An address can be read from RAM when its segment has an `image`.
- The image of a segment is zeroed on every allocation, including when the buffer is reused.
- `seg_seq` is the shard-wide counter for all streams, including RAM segments, starting from 1. Each segment gets the next number when it is opened.
- `rec_live` counts live records in the sense of section 14.3 step 4: a slot points directly at it, or a slot points at its hot copy. It decreases when such a slot is removed or replaced by another record. Copying a durable record into a hot copy, and pointing the slot back to `home` when the copy is evicted, do not change the `rec_live` of the segment holding the original. It is used to decide when to sweep and which segment to choose. For a D0, D1 or D2 segment it is an estimate and never a reason to release the segment. For a cache segment it is exact: it equals the number of slots that point into the segment, because no hot copy names a cache record. There `rec_live = 0` is a condition for release (section 7.4), never a sufficient one.
- `free_at_alloc` and `reserve_at_alloc` are recorded when an SSD segment is taken from the free list. `free_at_alloc` is the number of free segments just before the take, counted the same way as in the allocation decision (section 7.2). `reserve_at_alloc` depends on the stream: CKPT is 0; D1, D2 are `RESERVE_CKPT`; D0 is `RESERVE_CLEAN`; the C streams are `RESERVE_CACHE`. The structure checker requires `free_at_alloc > reserve_at_alloc` for every SSD segment in use (INV-16). From stage 6, `N` changes during a run, so the checker compares a cache segment with the lowest `RESERVE_CACHE` this store can have.
- RAM segments, and every segment rebuilt when the store is opened (section 13.5), have `bad = false`, `free_at_alloc = NONE_U32`, `reserve_at_alloc = 0`.

### 7.2 Allocating SSD segments

- The free list is a `BTreeSet<SegId>`. Always take the smallest ID. The number of free segments is the number of segments in state `Free`.
- Let `N` be the number of segments a checkpoint needs. In stages 3 to 5, `N = 0`. From stage 6: `N = ceil((n_main_pages × 4128 + n_overflow_slots × 8 + n_segs_in_use × 32 + 4096) / (SEG_SIZE − 64)) + 1`, recomputed from the current index size every time an allocation decision needs it. `n_segs_in_use` is the number of SSD segments not in state `Free`.
- The reserve levels, counted in free segments:

| Name | Value | When the number of free segments is not greater than this level |
|---|---|---|
| `RESERVE_CKPT` | `2 × N + 2` | Only the CKPT stream is given segments |
| `RESERVE_CLEAN` | `RESERVE_CKPT + RESERVE_CLEAN_SEGS` | Adds D1, D2 (the cleaner) |
| `RESERVE_DELETE` | `RESERVE_CLEAN + RESERVE_DELETE_SEGS` | Adds D0. A durable DELETE waits for space or returns `ERR_FULL` (D-42) |
| `RESERVE_PUT` | `RESERVE_DELETE + RESERVE_PUT_SEGS` | A durable PUT waits for space or returns `ERR_FULL` (D-42) |
| `RESERVE_CACHE` | `RESERVE_PUT + RESERVE_CACHE_SEGS` | Durable commands still run; the C streams are not given segments (D-28) |
| `LOW_WATER` | `RESERVE_PUT + max(LOW_WATER_MIN_SEGS, LOW_WATER_PCT% of the number of segments)` | Every stream is still given segments, but reclamation runs |

- The margin is `LOW_WATER − RESERVE_PUT`. The cleaner needs it, because space the cleaner recovers can be reused only after a checkpoint: from the moment sweeping starts until the checkpoint takes effect, durable commands and the cleaner's copies both take segments from the margin.
- Read the table from top to bottom: each row adds a right over the row above it. A write stream is given a segment when the number of free segments is greater than its level: CKPT greater than 0; D1, D2 greater than `RESERVE_CKPT`; D0 greater than `RESERVE_CLEAN`; the C streams greater than `RESERVE_CACHE`.
- When comparing with `RESERVE_CLEAN`, `RESERVE_DELETE`, `RESERVE_PUT`, `RESERVE_CACHE` and `LOW_WATER`, the number of free segments is increased by the number of segments the running checkpoint has taken. Those segments are made up for when the checkpoint takes effect and the old checkpoint is returned, so a running checkpoint does not wrongly make durable commands get `ERR_FULL`.
- Whether to accept a durable command is decided when the command starts to run (right when it arrives, or when it is taken from the queue of a lock), before the record is appended and before an LSN is assigned. There is too little space when the number of free segments is not greater than `RESERVE_PUT` for a durable PUT, or `RESERVE_DELETE` for a durable DELETE. A command with too little space **waits** while reclamation can still make progress, and gets `ERR_FULL` when it cannot (D-42).
- **Waiting for space.** A waiting command has no record, no LSN and no reply. Waiting commands form one FIFO queue. Only the head is looked at: it starts as soon as its level is passed, or, once reclamation cannot make progress, starts and gets `ERR_FULL`. A durable PUT that finds the queue not empty joins it even when there is space; a durable DELETE with space does not. At most `SPACE_WAIT_MAX` durable writes wait across the queue and its per-lock followers. A durable write that would be added behind a parked lock at capacity gets `ERR_FULL`, including a follower transferred from a released key lock. The queue is looked at after every event and at the start of every `tick`.
- **Reclamation can make progress** while the shard is `Ready` if a checkpoint is running or a durable write is still awaiting its commit. Otherwise the shard gives up after `SPACE_WAIT_CKPTS_MAX` consecutive checkpoints have left no more free segments than the best checkpoint since the queue formed, last admitted a write, or a committed DELETE last removed a live durable record. Until then, it can make progress if any of these apply:
  - The cleaner has an active sweep, can start or resume one, or stalled with room on SSD while RAM eviction is pending.
  - The cache reclaimer has a segment to process or a closed segment to evict.
  - I/O that could unblock reclamation is in flight. This includes a durable verification read after its write has committed, a cleaner read, D1 or D2 write or sync, or a cache read or write.
  - A checkpoint may be attempted (section 12.3), and there is a `PendingFree` segment, a sweep candidate blocked by its `last_lsn`, or a sealed replay segment eligible under row e of section 12.1.
- Entering `Draining` ends the wait before the checkpoint of section 13.3: a waiting write runs if space is already above its reserve, or gets `ERR_FULL` otherwise. Requests behind a waiting write run in key order after it. A crash discards the queue.
- The D0 replay segment of the checkpoint in effect occupies space even if it is sealed and holds garbage. It does not count as free for `ERR_FULL`. A `PendingFree` segment counts as free only once the checkpoint that returns it takes effect. The adjustment for segments held by the running checkpoint still applies.
- D0 needs to be given a segment only when the number of free segments is greater than `RESERVE_CLEAN`; with the two thresholds above, that is always true. If a segment still cannot be given, the command gets `ERR_FULL`.
- If the C stream cannot be given a segment, the record being admitted is dropped (`ram_drop_no_space`); no command has to wait.
- While durable commands are waiting or getting `ERR_FULL`, reclamation still runs under exactly the conditions in sections 11.3, 12.1 and 14.1. There is no separate reclamation mode for this situation.

### 7.3 Segment states

```
D0:       Free ─▶ Reserved ─▶ Open ─▶ Sealed ─▶ PendingFree ─▶ Free
D1, D2:   Free ─▶ Open ─▶ Sealed ─▶ PendingFree ─▶ Free
CKPT:     Free ─▶ Reserved ─▶ Open ─▶ Sealed ─▶ Free
C0..C7:   Free ─▶ Open ─▶ Sealed ─▶ Free
```

- `Reserved`: the next D0 or CKPT segment, reserved in advance.
- `PendingFree` applies only to D0, D1, D2 segments: a segment that has been swept but not yet reused, waiting for the next checkpoint (section 12.4).
- A CKPT segment goes back to `Free` when the next checkpoint takes effect, or when its own checkpoint is cancelled (section 12.3).
- A quarantined durable segment stays `Sealed` with `bad = true` (section 7.4).
- Every time an SSD segment goes back to `Free`, the core emits `Trim` for the whole segment. When several consecutive segments are returned in the same step (during recovery, when a checkpoint takes effect), ranges adjacent by increasing `seg_id` are merged into one `Trim`.
- A segment must not go back to `Free` while a `Write` into it is still in flight or a `Read` by a background task is still reading it. The I/O entry that names a segment also remembers `seg_seq`; a `WriteDone` or `ReadDone` that comes back for a segment that now carries a different `seg_seq` is ignored.

### 7.4 Reclaiming a segment that has a corrupt record

Before walking a segment just read from the SSD, the background task sets to 0 every byte of the buffer from the segment's `fill` onward. That part may still hold content from an earlier use, when a `Trim` had no effect (section 16) or was lost in a power loss.

Reclaiming a closed segment (expiring or evicting a cache segment, sweeping a durable segment) requires finding every slot that still points into it, by walking its records. The walk rule in `formats.md` section 7.4 stops at the first invalid record, and after that the record boundaries are no longer known.

**Cache segment.** The walk is sufficient when it did not stop at an invalid record, the number of records visited equals the segment's `rec_total`, and, once every record found has been handled, `rec_live` of the segment is 0. The last condition catches a read that brought as many valid records as were written, but not the same ones. If the number of records visited is smaller than `rec_total` (including when the walk reaches the end of the segment without meeting any corrupt record), or the `ReadDone` carries an error, read again exactly once (section 18) and walk again from offset 64 on the new buffer, counting from the start. A record handled in the earlier pass has no slot pointing at it, so it is skipped. If it is still short after the second read: call `remove_where` to remove every cache class slot whose segment ID in the address equals this segment, and only then return the segment. A slot whose lock is held waits for the lock to be released before it is removed (section 6.3). Counters: `err_corrupt` increases if the cause is invalid data, `err_read` increases if it is a `ReadDone` that carries an error.

**Durable segment (D0, D1, D2).** The torn remainder of a lost batch stays permanently in the D0 segment (the rule in `formats.md` section 7.6 jumps over it), so the cleaner must not stop at the first invalid record:

1. The cleaner walks leniently: on meeting an invalid record at position `p`, it sets `p = (p / BLOCK + 1) × BLOCK` and keeps walking, until the end of the segment. Every valid record found is judged live or dead by address as usual. An old leftover record has no slot pointing at it, so it is treated as dead. Two things count as an invalid region: a record that is invalid under `formats.md` section 6; and `total_len = 0` at `p` while the bytes from `p` to the end of the block are not all 0. The second kind must be checked separately: a read that flips a bit can turn `total_len` from 2048 into 0, and the walk rule in `formats.md` section 7.4 (function `walk_segment`) jumps over that place without reporting anything. Without this check, a live record is treated as absent, the segment is returned, and durable data is lost.
2. The walk met no invalid region: the segment goes to `PendingFree` as in section 14.3.
3. The walk met at least one invalid region: before moving the segment to `PendingFree`, the cleaner scans the index and the hot copies to find every slot and every `home` that still points into this segment. No reference remains: the segment is clean and goes to `PendingFree`.
4. References remain: rescue each record at the exact address in the slot or in `home`. Check the record at that address under `formats.md` section 6; if valid, copy it away and fix the slot or `home` as in step 6 of section 14.3. A reference that belongs to a lock that is held waits for the lock to be released (section 6.3).
5. A reference points at an invalid record: read the segment again exactly once and check again. If it is still invalid, **quarantine** the segment: it keeps state `Sealed` with `bad = true` and is never chosen for sweeping again; records already copied keep their result; slots that still point into it are left unchanged; `clean_quarantined` and `err_corrupt` increase.
6. If the segment `ReadDone` still carries an error after the second read, stop the sweep and skip the segment as described in section 14.2.

`bad` is not in the checkpoint. After a reopen, a quarantined segment has `bad = false` (section 13.5) and will be quarantined again if the cleaner meets exactly the same error.

## 8. RAM

Implemented in: stage 2 (new region, hot region), stage 4 (evicting images of D0 segments, hot copies), stage 5 (the streams of "store with SSD").

### 8.1 Budget

`ram_segs` is the maximum number of RAM segments for record images, taken from the configuration. It is not smaller than `RAM_SEGS_MIN` for a RAM-only shard and `RAM_SEGS_MIN_SSD` for a shard with SSD (section 4.1). It consists of:

- **New region:** a FIFO queue of closed segments, with an indexed min-heap of live bytes over its `RAM_NEW` segments for fit-mode reclamation (section 8.6). It holds `RAM_NEW` segments and the images of durable D0 segments. Limit: `max(1, ram_segs × NEW_AREA_PCT / 100)` segments (integer division).
- **Hot region:** a FIFO queue of closed `RAM_HOT` segments, with an indexed min-heap of live bytes for fit-mode reclamation (section 8.6). Limit: the remainder.
- **Open buffers:** one `RAM_NEW`, one `RAM_HOT`, one D0, and, in the later stages, one for each active SSD stream.

How to count (INV-15):

- `ram_segs` counts: the `RAM_NEW` and `RAM_HOT` segments (open and in the queue), the images of D0 segments (open and not yet evicted), the open buffers of the C, D1, D2 streams. The image of a closed C, D1, D2 stream segment whose write has not finished is still counted until the image is dropped.
- Not counted in `ram_segs` and INV-15 (a fixed part outside the budget, at most one of each kind per shard): the buffer that builds a CKPT segment, the read buffer for cache segment reclamation, the cleaner's read buffer, the read buffer used at startup.
- An SSD stream that opens a new segment needs both a free SSD segment (section 7.2) and a free RAM segment for the image, except the CKPT stream. Missing either one means it cannot be given a segment.

Eviction follows section 8.6 for fitting cache data in both store modes:

- When the number of free RAM segments falls below `RAM_FREE_MIN`, eviction runs: take the head of the new region's queue if the new region exceeds its limit, otherwise take the head of the hot region's queue. If the queue chosen for eviction is empty, take the other queue.
- If no destination space can be given in RAM, the record is handled as if it had `freq = 0`: a cache record is admitted to the SSD if it qualifies, otherwise it is dropped; a hot copy has its slot point back to `home`; a cold GET does not create a copy in RAM.
- No free RAM segment is available outside the compaction reserve (`ram_available == 0`, section 8.6), no C-stream write is in flight, and no segment can be released by urgent eviction: close and write early the C stream buffer with the largest `fill` (if equal, the stream with the smaller ID). The `Write` covers `[0, round_up(fill, BLOCK))`; the segment becomes `Sealed` with the `fill` it has, and the image is dropped when `WriteDone` returns, as in section 11.1 step 4.
- In stage 3 (no SSD read path yet), the evictor skips D0 images in the new region's queue.
- Urgent eviction: when a command cannot be given a RAM segment, the core plans and runs a bounded multi-segment urgent eviction (section 8.6) right inside `handle` and then tries once more. If eviction by `tick` is in the middle of a segment, urgent eviction continues with that same segment to the end before considering the next segment in the queue. A segment that still has records whose lock is held is skipped, and urgent eviction tries the next segment in the queue. If no segment can be released, the command gets `ERR_FULL`.

### 8.2 Read counter

- A newly written record has `freq = 0`. If the hash of the key is in the "recently dropped" filter, then `freq = 1`.
- Each GET hit increases `freq` by 1, up to `FREQ_MAX`.
- A record copied elsewhere gets `freq` according to the tables in 8.3 and 8.4.
- `replace` keeps the slot's old `freq`, so the write must set it again: a cache class PUT sets it according to the first bullet (section 9.2); the install step of a durable command sets `freq` to 0 (section 9.3).

### 8.3 Evicting a segment from the new region

Walk the records under `formats.md` section 7.4. For each record, look up the index. A record is live when a slot points at exactly its address.

On RAM-only segments (`RAM_NEW` and `RAM_HOT`, written directly by this shard),
the walk decodes framing, header, and key first, checks index liveness, and
skips dead records without computing CRC32C. For a live record, it verifies the
record CRC once before copying, spilling, or unlinking it; an invalid CRC or
short walk (including `rec_live > left.len()` at the end of the segment, which
catches a corrupted key on a live record) triggers the segment sweep of section
7.4. Live RAM records copied unchanged into `RAM_HOT` copy the validated raw
record bytes directly without re-encoding or recomputing CRC32C. D0 images and
all SSD segment walks still verify every record under `formats.md` section 6.

**`RAM_NEW` segment** (cache records, not yet on the SSD):

| Condition, checked from top to bottom | Handling |
|---|---|
| Live and its lock is held | Leave it; the segment is not released yet, consider it again on the next tick |
| Not live | Skip |
| Expired | Remove the slot |
| `freq = 0` | Remove the slot, write the hash into the "recently dropped" filter |
| `freq >= 2` | Copy to the hot region, new `freq` is 1 |
| `freq = 1`, store has SSD, remaining expiry at least `MIN_SSD_TTL` or no expiry | Admit to the cache stream by TTL class, new `freq` is 0 (section 11) |
| `freq = 1`, all other cases | Remove the slot, write the hash into the filter |

A record with `freq >= 2` for which no `RAM_HOT` segment can be given is handled under the last two rows of the table in section 8.4.

**Image of a D0 segment** (durable records, already on the SSD):

| Condition, checked from top to bottom | Handling |
|---|---|
| Live and its lock is held | Leave it; the segment is not released yet, consider it again on the next tick |
| Live and `freq >= 2` | Copy to the hot region as a hot copy: set the copy flag, `home` is the current address, new `freq` is 1. The slot points to the copy |
| Otherwise | Do nothing |

After that, drop the image. The D0 segment stays on the SSD; the slots pointing into it are now cold slots. The image of a D0 segment may contain a torn remainder left after a crash; the walk jumps over it as in section 7.4.

In stage 3 the D0 image is not evicted (section 8.1). When RAM is full, a durable PUT gets `ERR_FULL`.

### 8.4 Evicting a segment from the hot region

| Condition, checked from top to bottom | Handling |
|---|---|
| Live and its lock is held | Leave it; the segment is not released yet, consider it again on the next tick |
| Not live | Skip |
| Expired | Remove the slot |
| `freq >= 1` | Copy to the open `RAM_HOT` segment, `freq` decreases by 1, keep `home` unchanged |
| `freq = 0`, is a hot copy | Point the slot back to `home`, `freq` becomes 0. `span` is recomputed for the original: `span_of(offset of home, total_len of the copy − 8)`. Write nothing |
| `freq = 0`, cache record, store has SSD, remaining expiry at least `MIN_SSD_TTL` or no expiry | Admit to the cache stream by TTL class (section 11) |
| `freq = 0`, otherwise | Remove the slot, write the hash into the filter |

- The row "`freq = 0`, is a hot copy" occurs only in the durable class: the cache class has no hot copies (section 9.1 step 8).
- When an expired hot copy has its slot removed, the original at its `home` is no longer live either.
- Because `freq` decreases on every pass, a record that is not read is copied back at most three times; it leaves the hot region at the fourth eviction pass at the latest.

Counters for sections 8.3 and 8.4: removing a slot because of expiry increases `ram_drop_expired`; removing a slot because of low `freq` or because the store has no SSD increases `ram_drop_cold`; removing a slot because the remaining expiry is below `MIN_SSD_TTL` increases `ram_drop_short_ttl`; failing to give a segment to the C stream increases `ram_drop_no_space`; copying a record from the new region to the hot region increases `ram_to_hot`; admitting to the C stream increases `ram_to_ssd`.

### 8.5 The "recently dropped" filter

An array of `GHOST_SLOTS` values of type `u32`. Position: `hm % GHOST_SLOTS`. Stored value: `(tag << 16) | (hs)`, and 0 means empty (if the computed value is 0, store 1). Overwrite on position collision. A hit is when the values are equal. The filter affects only performance, not correctness.

### 8.6 Reclaiming RAM when cache data fits (D-43, D-44)

Overwrites and DELETEs leave garbage in append-only segments. Each shard counts
the bytes referenced by slots in RAM_NEW and RAM_HOT, including any durable
hot copies. A file-backed shard uses the fit rule when it has cache slots in
these segments. An SSD segment image uses a whole segment of the shared RAM
budget. The live data **fits** when

`ram_live_bytes * 100 <= (ram_segs - RAM_FIT_SPARE_SEGS - parked - ssd_images) * SEG_SIZE * RAM_FIT_PCT`

While it fits:

- Take the RAM_NEW or RAM_HOT segment with the fewest live bytes across the
  two queues. Break ties by the oldest segment sequence. Preallocated indexed
  heaps provide this order alongside FIFO. A slot removal updates its queued
  segment's rank. When no ranked segment is available, an eligible D0 image
  can still be evicted. D0 images and durable hot copies follow sections 8.3
  and 8.4.
- Copy each live, unexpired cache record to RAM_HOT and preserve its frequency.
  A copy from the new region counts in `ram_to_hot`. Expired records are
  removed. The choice to compact stays in effect if the walk pauses or parks.
  A record blocked by a key lock stays in its segment until the lock is
  released. If no destination space is available for a compaction copy (for
  example when `ram_free == 0`), the record falls back to the normal policy in
  sections 8.3 and 8.4 (spill to SSD if eligible, otherwise drop) so walks and
  ticks always make progress.
- Keep one free segment available for compaction. Opening a new RAM_NEW, D0,
  C, D1 or D2 segment, or opening RAM_HOT for a non-compaction copy, leaves
  this reserve intact while data fits or a compaction is in progress.

A tick still visits at most `TICK_BUDGET` records. The urgent allocation path
plans unblocked walks read-only before changing the index, for both cache PUT
and durable PUT/DELETE when a new RAM segment is needed. It plans at most 16
walks, including space consumed by compaction copies and unusable tails of
destination segments; during urgent eviction replay, non-compaction copies and
SSD cache spills do not open new RAM segments so the preview equals the
execution. In a file-backed shard, if fit-mode compaction cannot free enough
room (for example because too many candidates are locked), urgent planning
falls back to non-compacting eviction (sections 8.1 to 8.5) so no write returns
`ERR_FULL` while an evictable segment exists. If the plan cannot free enough
room, the command (cache PUT, or durable PUT/DELETE when D0 needs a new
segment) returns `ERR_FULL` before changing the shard. Allocation rechecks the
reserve when opening RAM_NEW, D0, C, D1, D2, or non-compaction RAM_HOT
segments.

Outside the fit rule, sections 8.1 to 8.5 apply. The partial RAM_HOT destination
of a prior compaction can be closed and reclaimed before the queued segments.
When this happens, its records follow the hot-region policy in section 8.4.

## 9. The path of each operation

Every operation starts with: check the length limits, compute the hash, check the shard, check the per-key lock.

Expiry: the `expire_at` of a PUT is computed from the store time at which the request reached the shard (sections 4.1, 6.3): `wall + ttl_s` with saturating addition when `ttl_s > 0`, otherwise 0. A record has expired when `expire_at` is not 0 and `expire_at <= wall` at the moment it is checked. GET checks expiry in the same `handle` call that emits `Reply`.

### 9.1 GET (stage 2; cold part in stage 4)

1. Get the candidate slots.
2. For each candidate whose record is in RAM: validate the record and CRC, then compare the key and class. On a match: if it has expired, remove the slot and return `NOT_FOUND`; otherwise increase `freq` and return the value from the same decode.
3. No candidate in RAM matches, and no cold candidate remains: return `NOT_FOUND`.
4. A cold candidate remains: hold the lock, emit `Read` for the first cold candidate in walk order and remember its address (`cur`). The read length is `(span + 1) * BLOCK`, starting at the block that holds the record.
5. When `ReadDone` returns, the candidate slot is certain to be unchanged (section 6.3).
6. Check the record under `formats.md` section 6. A corrupt record or a `ReadDone` that carries an error: read that candidate again exactly once (section 18). If the second read is still bad: for the cache class, remove the slot and treat it as no match; for the durable class, leave the slot unchanged, treat it as no match, and remember that the operation has met a bad candidate.
7. Compare the key (section 6.2). If it does not match, go to the next cold candidate, that is, the first cold candidate after the slot with address `cur` in walk order, and emit `Read` for it as in step 4. In the slot-removal branch of step 6, the next candidate is determined before the removal. Out of candidates: a durable class GET that met a bad candidate returns `ERR_CORRUPT`, otherwise it returns `NOT_FOUND`; release the lock.
8. On a match: check expiry as in step 2. Increase `freq`. If `freq` after the increase is 2 or more, the record is copied into the hot region:
   - A durable record is copied as a hot copy: set the copy flag, `home` is the address on the SSD. The slot points to the copy, `freq` is 1.
   - A cache record is copied as an ordinary cache record (no copy flag, no `home`). The slot points to the new copy with `freq` 1. The version on the SSD becomes garbage.
   - If no `RAM_HOT` segment can be given, do not copy; the slot keeps its address (section 8.1).
9. Return the value, release the lock.

### 9.2 Cache class PUT (stage 2)

A rejected PUT leaves no trace (D-22), so everything that can reject it runs before any state changes.

1. Read only: find the old slot of the key itself among the candidates; on a file-backed store, if the key has no slot yet and inserting it would place a slot in an overflow bucket that raises `N` (section 7.2, computed conservatively with all `ssd_segs` in use) so that free segments would not exceed `RESERVE_CKPT` or counted free segments would not exceed `RESERVE_CACHE`, return `ERR_FULL`; see whether the open `RAM_NEW` segment has room or a free RAM segment is available outside the compaction reserve (`ram_available > 0`, section 8.6). If not, plan urgent RAM eviction read-only (section 8.6); if no plan suffices, return `ERR_FULL`.
2. If the key has no slot yet, insert a slot with a placeholder address (an address at which no record starts). `IndexFull`: return `ERR_FULL`.
3. Run urgent eviction if step 1 needs it. Append the record to the open `RAM_NEW` segment. If it is full, close it, put it in the new region's queue, and open a new segment.
4. Walk the candidates by the table in 6.2. The old slot of the key itself (if found in RAM) is replaced by the new address. When no eviction ran, no cold cache slots exist, and no duplicate slot exists, update the slot location captured in step 1 directly in a single chain pass; otherwise find the matching slot again after eviction and remove every cold cache slot with the same tag. For a RAM-only candidate being overwritten or deleted (section 9.4), key and class are compared without computing CRC32C over the discarded value; SSD-backed images still run full record validation. The placeholder slot receives the new address. If urgent eviction has just removed the old slot of the key itself, insert the new slot; that removal has left room in the chain. Set the slot's `freq` according to section 8.2 (0, or 1 on a filter hit).
5. Return `OK`.

No I/O.

### 9.3 Durable class PUT (stage 3; verification read in stage 4)

1. Check the admission threshold (section 7.2; the command may wait there). When D0 needs a new segment and `ram_available == 0`, plan urgent RAM eviction read-only (section 8.6) before checking index room and acquiring the lock; if no plan suffices, return `ERR_FULL`. Check that the index has room if no matching slot is in RAM (D-22). Run the planned RAM eviction if any, hold the lock, and append the record to the D0 tail (section 10); an LSN is assigned only when the append succeeds. If it cannot be appended, return `ERR_FULL` and release the lock.
2. Verify: walk the durable class candidates. For a candidate in RAM, compare the key immediately. For a cold candidate, emit `Read` for each one. The result is either "old version at address X" or "no old version".
3. Wait for both: the commit covering the record's LSN, and the verification finished.
4. Install: if there is an old version, `replace` its slot with the new address; if not, `insert` (if `insert` returns `IndexFull` here, emit `Fatal` with no reply, D-22). The slot's `freq` is 0. The slot of the old version is certain to still point at the verified address (section 6.3). If the old version is a hot copy, the original at its `home` dies with it, and the `rec_live` of the segment holding the original decreases.
5. Record the LSN in the installed set (section 12.2; install mark: from stage 6). Return `OK`. Release the lock.

A durable class slot is created only in step 4, that is, after the record has become durable (INV-18).

A bad verification read (an invalid record or a `ReadDone` that carries an error) is read again exactly once (section 18). If the second read is still bad, that candidate is damaged: its key is not known. The command still returns `OK`. The operation remembers the candidate that matches the key (`found`) and the addresses of the damaged candidates (`damaged`), and decides only when its last verification read is back, under three rules (D-27):

- A candidate that matches the key is always `found`.
- If there is a match, no damaged candidate loses its slot: a key has one slot (INV-8), so each of them is a different key.
- If there is no match, each damaged candidate may be the old version of the key, so none of them may survive: the one with the smallest address becomes the old version, which the install step replaces or removes, and the others have their slots removed. The operation holds the lock, so it is allowed to remove slots that belong to the lock (section 6.3).

The result does not depend on the order in which the reads finish. `damaged` holds at most one address per candidate. A match in RAM ends the verification without any `Read`, and the damaged candidates keep their slots in that case too.

### 9.4 DELETE

**Cache class (stage 2):** remove the key's slot if found in RAM, and remove every cold cache slot with the same tag. Return `OK`. Write nothing.

**Durable class (stages 3, 4):** the same as a durable PUT, with a delete record (`flags` bit 1, no value). The admission threshold in step 1 is `RESERVE_DELETE` (section 7.2). In the install step: if there is an old version, `remove`; otherwise do nothing. Apart from the `ERR_FULL` case in step 1, a durable DELETE returns `OK` whether or not the key exists.

### 9.5 Pending operation table

Implemented in: stage 3 (`GetCold`, and the reads from stage 4).

```rust
enum Pending {
    Queued   { conn, req_id, op, arrived: Time },                       // queued behind a lock or waiting for SSD space
    GetCold  { conn, req_id, probe, key, cur: Addr, reread: bool, bad_seen: bool, arrived: Time },
    WriteDur { conn, req_id, probe, key, is_delete, lsn, new_addr, verify: Verify, committed: bool, arrived: Time },
    Replay   { probe, key, is_delete, lsn, new_addr, verify: Verify },  // only during recovery
}
enum Verify { Pending { waiting: u32, found: Option<Addr>, damaged: Vec<Addr> }, Done { old: Option<Addr> } }
```

- The table is a slab: a `Vec<Option<Pending>>` with a list of free indexes. `OpId` is a 32-bit index plus a 32-bit generation number.
- `arrived` is the `Time` at which the request reached the shard. The expiry of a PUT is computed from it (section 6.3).
- `GetCold`: `cur` is the address of the cold candidate being read. The next candidate is the first cold candidate after the slot with address `cur` in walk order. `reread` records that one reread has been done for the current candidate. `bad_seen` records that the operation has met a candidate that was still bad after the reread (section 9.1 steps 6, 7).
- `Verify`: `waiting` is the number of verification `Read`s that have not returned; `found` is the address of the candidate that matched the key, if one has been seen; `damaged` are the addresses of the candidates that are still bad after the reread (section 9.3); `old` is the final result, used in the install step.
- `Replay` goes through the same verification and install steps, with no commit step, and replies to nobody. An expired record is applied as a delete record (section 13.2).
- The verification results and `cur` stay correct until the operation resumes, thanks to the rule in section 6.3 (INV-24).
- The pending I/O table (`IoTable`, module `io`) is also a slab. Each entry records the purpose (`IoPurpose`): commit write, commit sync, read at startup, superblock write and sync, read for GET, verification read, segment write, read for a background task, checkpoint write and sync.
- The I/O entry of a verification read records the candidate's address and whether it is a reread.
- When `ConnClosed` arrives, the pending operations of that connection still run to the end. Only the `Reply` is dropped.

## 10. D0 commit log

Implemented in: stage 3.

### 10.1 Appending a record

- The open D0 segment has a `Mutable` image. The segment header is written into the image when it is opened: the reserved `next_seg`, `chain_seq` equal to the `chain_seq` of the previous D0 segment plus 1 (the first D0 segment of the store is 1), and the current `epoch`.
- The header of every D0 segment, including the first segment of the store, goes to disk together with the first commit into that segment.
- A record is appended at `fill` and carries the current `epoch`. An LSN is assigned only when the append succeeds.
- If `fill + total_len > SEG_SIZE`, close the current segment, switch to the reserved segment, reserve the next segment after it, and then append at offset 64.
- If, when opening the reserved segment, the next segment cannot be reserved, do not open it: the current segment stays as it is, the record is not appended, and the command gets `ERR_FULL`.
- When D0 has no open segment (the store has just been created, or after a store open in which the segment holding the tail has no valid header, section 13.2), the segment that will receive the next record is in state `Reserved`. The first append opens it under the rules above.
- Epoch of a record: a new durable record carries the `epoch` of the current run. A cache record writes the current `epoch`. A copy made by the cleaner keeps the original `epoch`.

### 10.2 One commit

Each shard has only one commit running at a time.

1. Start condition: no commit is running, and there is at least one record not yet submitted.
2. For each segment with bytes not yet submitted: copy the range `[flushed, round_up(fill, BLOCK))` into a new buffer and emit `Write`. Set `flushed` to the upper end of the range. For the open segment, also set `fill = flushed`, so the next record starts in a new block.
3. Remember the last LSN of the batch.
4. When every `WriteDone` of the batch has returned: emit `Sync`.
5. When `SyncDone` returns: `durable_lsn` becomes the last LSN of the batch; `durable` of the segments becomes the `flushed` at submission. Mark "committed" for every operation whose LSN is not greater than `durable_lsn`. If records not yet submitted remain, start the next commit immediately.

Any error in step 4 or 5: emit `Fatal`.

Three things follow from steps 1 and 2:

- Within one run, a submitted block is never submitted again (INV-10). The padding at the end of a batch is 0 bytes, and the segment walker jumps over it.
- The first record of each batch lies at the start of a block, or at offset 64 of a freshly opened segment. The replay rule in `formats.md` section 7.6 relies on this.
- Batches grow with load: records arriving while a commit is running go into the next batch.

### 10.3 After a D0 segment is fully durable

The image changes to `Frozen` and goes to the end of the new region's queue. In stage 3 the image sits in the queue but is not evicted (section 8.1).

## 11. Cache stream on the SSD

Implemented in: stage 5.

### 11.1 Admission

Evicting from RAM (sections 8.3, 8.4) decides which records are admitted. On admission:

1. Compute the remaining expiry, and choose the stream by `formats.md` section 7.3.
2. Append the record to the buffer of that stream's open segment. If there is none, allocate a segment (sections 7.2, 8.1). If it cannot be allocated, drop the record: remove the slot and write the hash into the "recently dropped" filter, like the last row of the table in section 8.3; `ram_drop_no_space` increases.
3. Update the slot to the new address, `freq` is 0. Update the segment's `max_expire`.
4. The buffer is full: close the segment, change the image to `Frozen`, and emit one `Write` for the whole segment. No fsync. The image stays in RAM until `WriteDone` returns, and is dropped after that.

A record in a buffer that has not been written can still be read from RAM. Losing it in a crash is allowed.

### 11.2 Expiry

A closed segment of C0 to C6 whose `max_expire <= wall` has expired. It is handled right inside `tick`, without waiting for SSD space to run short (section 15).

- A C stream segment is considered for expiry or eviction only after its `WriteDone` has returned. By then the image has been dropped, so the walk always starts with a `Read` of the whole segment.
- Handling: read the segment, walk the records, remove every slot still pointing into it, then put the segment back to `Free` and emit `Trim` (section 7.3). Write no bytes. `cseg_freed_expired` increases.
- A live record whose lock is held is skipped and considered again later. The segment goes to `Free` only after every such record has been handled (section 6.3).
- When the walk is sufficient, and what follows when it is not, is in section 7.4.

### 11.3 Eviction when space is short

When the number of free segments is not greater than `LOW_WATER`:

1. Handle all the expired segments.
2. Still short: take the closed cache segment with the smallest `seg_seq` across all C streams. Read it. A record that is live, not expired, and has `freq >= 1` is copied to the open segment of the stream matching its current remaining expiry, `freq` decreases by 1. Remaining expiry below `MIN_SSD_TTL`: do not copy, remove the slot. A record that would take the copied bytes above `REINSERT_MAX_PCT` percent of the segment is not copied; a shorter one behind it may be. Every remaining slot pointing into the segment is removed. The segment goes to `Free`, with `Trim`. `cseg_freed_evicted` increases; `cseg_reinsert_bytes` increases by the number of bytes copied.
3. Repeat until the number of free segments exceeds `LOW_WATER + LOW_WATER_SLACK`, or no closed cache segment remains.

- The number of free segments in this section does not count `PendingFree` segments: they can be reused only after the next checkpoint.
- If the target stream cannot be given a segment (section 7.2), the record is not copied and its slot is removed.
- The rules about locks and about the number of records visited in section 11.2 apply unchanged to step 2.

## 12. Checkpoint

Implemented in: stage 6. Step 1 of section 12.3, the returned set, and the fourth condition of section 12.1 take effect from stage 7. Format: `formats.md` section 9.

### 12.1 When

A checkpoint is triggered when one of the following four conditions holds:

1. D0 has written another `ckpt_d0_bytes` since the previous checkpoint.
2. More than `ckpt_max_interval_s` has passed since the previous checkpoint and D0 has changed. The condition is looked at in `tick`; an idle shard is not woken for it.
3. Clean shutdown.
4. From stage 7, space is short. Let `r` be the number of free segments (counted as in section 7.2), `p` the number of `PendingFree` segments, `d` the margin (section 7.2). Any of the following rows can trigger this condition.

| Row | Free count | Other condition |
|---|---|---|
| a | Any | `p >= d` |
| b | `r <= RESERVE_PUT + d / CKPT_FREE_DIV` | `p >= d / CKPT_YIELD_DIV` |
| c | `r <= RESERVE_PUT` | `p >= d / CKPT_URGENT_DIV` |
| d | `r <= RESERVE_PUT + d / CKPT_FREE_DIV` | The cleaner cannot make progress, and either `p >= 1`, or a durable `Sealed` segment waits only for a checkpoint |
| d2 | `r <= LOW_WATER` | `p = 0`, the last cleaner attempt could not make progress, and a durable `Sealed` segment waits only for a checkpoint (D-42) |
| e | Any | A durable command is still at or below its reserve and within its wait bound, neither the cleaner nor cache reclamation can make progress first, and a checkpoint could return or unlock a segment (D-42) |

- `ckpt_d0_bytes` and `ckpt_max_interval_s` are taken from `ShardConfig`; the defaults are `CKPT_D0_BYTES` and `CKPT_MAX_INTERVAL_S`.
- Row d2 lets the first checkpoint after a fill start with enough headroom for the cleaner (BUG-7).
- The divisions in condition 4 are integer divisions. "The cleaner cannot make progress" means that in its latest attempt (step 5 of section 15) it could not choose any segment to sweep (sections 14.1, 14.2), or had to stop in the middle of a segment because the target stream could not be given a segment. In rows d and d2 a segment "waits only for a checkpoint" when it meets the other conditions in section 14.2 and its `last_lsn` is greater than `ckpt_lsn` and at most `install_mark`.
- Row e can use the same LSN test or return a `PendingFree` segment. It can also move the replay point off a sealed segment with zero live records if the next checkpoint would cover it and the cleaner could then sweep it. The replay segment still needs a sweep and another checkpoint before it can be reused.
- Rows b and c require a minimum number of `PendingFree` segments, because each checkpoint rewrites the whole index (D-12). Running a checkpoint just to return one or two segments multiplies the amount written several times. Row a is needed for when both classes are running: evicting cache segments keeps the free count around `LOW_WATER`, so rows b and c do not hold, while `PendingFree` keeps accumulating.
- If there are only cache class commands, there is no periodic checkpoint.
- Conditions 1 and 2 defer while `ssd_free <= RESERVE_CKPT`, `p = 0`, and D1 or D2 took a segment that the checkpoint in effect does not have, so a periodic checkpoint plus crash does not seal the last segment above `RESERVE_CKPT` before the sweep finishes.
- `Shutdown` arriving while a periodic checkpoint is running: let it finish, and only then run the clean shutdown checkpoint.

### 12.2 Install mark

Durable operations install out of LSN order, because a verification read can return at any moment.

- `installed`: a `BTreeSet<Lsn>` of the installed LSNs that are greater than the mark.
- `install_mark`: the largest LSN such that every LSN not greater than it has been installed. After each install, advance the mark as long as the next LSN is in `installed`.
- The core keeps one more `BTreeMap<Lsn, Addr>` of the LSNs that have been assigned but not yet installed, each LSN with the address of its record. The smallest element of the table, if any, is always LSN `install_mark + 1`.
- Always `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` (INV-11).

### 12.3 Steps

A checkpoint runs spread over many `tick`s. While it runs, the cleaner rests.

1. Wait for D1 and D2 to finish writing and fsyncing every byte appended to them (from stage 7). The `Sync` of this step is emitted only when every `WriteDone` of D1 and D2 has returned.
2. Record `ckpt_lsn = install_mark`. Record the replay point: the address of the smallest element in the table of uninstalled LSNs (section 12.2), that is, the record whose LSN equals `ckpt_lsn + 1`. If the table is empty, the replay point is the D0 tail: the `fill` of the open D0 segment; or offset 64 of the `Reserved` segment that will receive the next record when `fill` equals `SEG_SIZE` or when D0 has no open segment (section 10.1). Record `replay_chain_seq`: the `chain_seq` of the segment that holds the replay point.
3. Use the list of segments that were `PendingFree` when this checkpoint began, before waiting for copies in step 1. Call it the returned set. A segment that becomes `PendingFree` during the checkpoint waits for a later checkpoint.
4. Copy the index by main page, in increasing page number, at most `ckpt_pages_per_tick` main pages per `tick`. A main page together with all the overflow slots of the 64 bucket chains belonging to that page is copied in one uninterrupted step (within one `tick`), with `export_page`. Apply the three slot writing rules of `formats.md` section 9.2 to both main slots and overflow slots, then append the type 1 entry and the type 2 entries of the page to the CKPT buffer.
5. Append the segment table chunks (each chunk at most `CKPT_SEGTAB_MAX` entries), the state entry, the end entry.
6. Each CKPT segment is written by exactly one `Write` covering `[0, min(SEG_SIZE, round_up(fill + 16, BLOCK)))` from a zeroed image: when it is full, or after step 5 for the last segment. `Sync` is emitted only when every `WriteDone` of the CKPT segments has returned.
7. When `SyncDone` returns: write a new superblock pointing at this checkpoint, with `clean = 0` (or 1 if shutting down cleanly). `Sync` is emitted only when the `WriteDone` of the superblock has returned.
8. When `SyncDone` returns: write the same superblock again with `sb_seq` increased by 1, so that it goes to the other copy, and `Sync` it in the same way (D-38, for the human to confirm). When that `SyncDone` returns: both copies name the new checkpoint and it takes effect. The CKPT segments of the previous checkpoint and every segment in the returned set go back to `Free`, with `Trim` (section 7.3).

In a periodic checkpoint, `has_cache = 0`. In a clean shutdown checkpoint, `has_cache = 1`.

Details of each step:

- Step 4 uses two index functions, declared from stage 2. `n_main_pages = ceil(nbuckets / 64)`.

```rust
pub fn export_page(&self, page: u32, primary: &mut [u64; 512], overflow: &mut Vec<u64>);
pub fn import_page(&mut self, page: u32, primary: &[u64; 512], overflow: &[u64]);
```

- Step 5, segment table: write only SSD segments that are not `Free`. Do not write: the CKPT segments of this checkpoint itself; the CKPT segments of the previous checkpoint; segments in the returned set (they are free when the checkpoint takes effect).
- Step 5, state entry: `next_lsn` and `next_seg_seq` are taken when this entry is written; `epoch` is the epoch of the run; `wall_floor` is the current value.
- Step 6: CKPT segments are linked through `next_seg`, with `chain_seq` 1, 2, 3… within one checkpoint. The next segment is reserved (`Reserved`) before the current segment is written, so that `next_seg` in its header is already correct when written. There is only one buffer that builds a CKPT segment (section 8.1): when it is full it is written, and page copying pauses until the `WriteDone` of that write returns. The `+ 16` part of the write range guarantees that the 16 bytes of 0 right after the last entry of the segment lie inside the written range (the read rule in `formats.md` section 9.1).
- Step 7: the new superblock carries `sb_seq` increased by 1, `ckpt_first_seg`, `ckpt_lsn`, the current `epoch` and `wall_floor`.
- Step 8 (D-38): the second write differs from the first in `sb_seq` only. Both numbers must fit before step 7 writes anything. Until the second `SyncDone`, `ckpt_lsn`, the replay segment the cleaner leaves alone and the segment lists are those of the previous checkpoint, and nothing is released. Each write leaves the other copy durable, valid and with the largest `sb_seq` (INV-19).
- Cancel: if a CKPT segment cannot be given, the checkpoint is cancelled. `ckpt_aborted` increases, the CKPT segments already taken for it go back to `Free` (with `Trim`, per section 7.3), the store keeps running with the old checkpoint and the superblock is unchanged. The next attempt starts on a later `tick`, when a condition in section 12.1 still holds. After a cancel, a periodic checkpoint starts again only when more segments are free than the cancelled one left, or at least `N`; without this, a full store would cancel in every `tick`. For the checkpoint of a clean shutdown see section 13.3 (D-31).

This checkpoint is "fuzzy": the pages are copied at different moments while write commands keep running. It is still correct for two reasons. One, every bucket chain is copied after step 2 and each chain is copied whole in one step, so every chain is consistent and already contains the effect of every LSN not greater than `ckpt_lsn`; each key belongs to exactly one chain. Two, recovery replays **every** record with an LSN greater than `ckpt_lsn` in order, and reapplying a sequence of writes in order always brings each key to its correct final state, whether or not the chain already contained part of those commands.

### 12.4 Why a durable segment must wait before it is returned

The index in the latest durable checkpoint may still point into a durable segment in which every record has since died. If a crash happens, recovery loads that checkpoint and then replays D0, and during the replay it must read those same old records to compare keys. So a durable segment can be reused only after a durable checkpoint that began after the segment went to `PendingFree` (INV-12). Durable here means that both superblock copies name it (D-38): recovery falls back to the older copy when the newer one is damaged, so no copy may name an earlier checkpoint once a segment has been released.

A cache segment does not need to wait: after a crash every cache class slot is dropped. The CKPT segment of the previous checkpoint does not need to wait any longer either: it goes to `Free` as soon as the new checkpoint takes effect (step 8).

## 13. Startup, recovery, clean shutdown

Implemented in: stage 3 (no checkpoint), stage 4 (verification reads during replay), stage 6 (complete).

### 13.1 Startup

1. Read the two superblocks. Choose the valid copy with the largest `sb_seq`. If there is none, `Fatal`.
2. If `ckpt_first_seg` is not `NONE_U32`: read the chain of CKPT segments, load the index pages with `import_page`, the segment table, and the state entry. If the checkpoint is not valid, `Fatal`; in the first version there is no fallback to an older checkpoint.
3. If there is no checkpoint: the index is empty, `ckpt_lsn` is 0, the replay point is offset 64 of `d0_first_seg`, and the expected `chain_seq` is 1.
4. If `clean = 1` and the state entry has `has_cache = 1`: take the warm startup path (13.4). Otherwise take the crash recovery path (13.2).

- Every read at startup follows the rule of one reread in section 18.
- `wall_floor` at open is the larger of the `wall_floor` of the chosen superblock and that of the state entry (section 4.1).
- Epoch: the epoch of the new run equals `max(epoch in the chosen superblock, largest epoch met during replay) + 1`. It is written into the last superblock of the open process, in both copies (D-38), and fsynced before `Ready`. Every record of this run carries that epoch (section 10.1).

### 13.2 Crash recovery

1. Remove every cache class slot from the loaded index, with `remove_where`.
2. Replay D0 from the replay point, under the rule in `formats.md` section 7.6. Each segment is read with one 1 MiB `Read`.
3. For each accepted record: apply it as the verification and install steps of a durable PUT or DELETE (sections 9.3, 9.4), with no commit step and no reply to anyone. An expired record only needs to remove the old version if there is one. If the key's slot already points at exactly the address of the record being applied, change nothing.
4. The records are applied through the pending operation table with per-key locks, so the order per key is kept. The number of verification reads running at the same time is at most `REPLAY_READS_MAX`.
5. When the chain ends, determine the D0 tail:
   - At least one record was accepted: the tail is the next multiple of `BLOCK` after the last accepted record (if the record ends exactly at a multiple of `BLOCK`, that very position), in the segment `S` that holds that record. `S` becomes `Open` with `fill = flushed = durable = tail`. The reserved segment is the `next_seg` in the header of `S`; the content currently on disk in that segment is ignored and will be overwritten.
   - The computed tail equals exactly `SEG_SIZE`: `S` becomes `Sealed`, and the tail is offset 64 of the reserved segment, which is `Reserved`, with `chain_seq` equal to that of `S` plus 1. D0 opens it at the first append (section 10.1).
   - No record was accepted: the tail is the replay point. If the header of that segment is valid (the expected `chain_seq`), keep the header and its `next_seg` unchanged: the segment becomes `Open` with `fill` equal to the tail, and `flushed` and `durable` equal to the largest multiple of `BLOCK` not exceeding the tail. If it is not valid and the replay point is at an offset greater than 64, the open ends with `Fatal`: that segment held durable records when the checkpoint was made (D-33). If it is not valid and the replay point is at offset 64, the segment is opened fresh with the expected `chain_seq`, and its header will go to disk with the first commit: it is in state `Reserved` until the first append (section 10.1). With a checkpoint and the replay point at offset 64, a valid header does not count without an accepted record: the segment is opened fresh. A replay point that is not a multiple of `BLOCK` follows a record of the same commit, so if its record is not accepted after the reread, the open ends with `Fatal`.
   - The image of the segment holding the tail comes from the read done during replay, and every byte of the image from the end of the last accepted record (or from the tail, when no record was accepted) to the end of the segment is set to 0. Without this, the padding of later commits would carry old bytes left on the disk.
   - When the segment holding the tail is also the replay segment, the part before the replay point does not go through the replay rule, while GET reads straight from the image. So that part is walked from offset 64 to the replay point in the lenient way of section 7.4 before the buffer is kept as the image. On meeting an invalid region, read the segment again (still within the limit of one reread per segment) and use the new buffer. A region that is still invalid after the reread is usually the leftover tear of an earlier crash: leave it as it is, no `Fatal`, no increase of `err_corrupt`. If a slot points right into it, apply the row "image built from the SSD" in section 18.
   - After a crash, the blocks from the D0 tail onward may be written again. INV-10 is checked within each run.
6. Rebuild the segment table per section 13.5.
7. `next_lsn` equals the LSN of the last accepted record plus 1, and `install_mark` equals that LSN (install mark: from stage 6). If no record was accepted: `next_lsn = ckpt_lsn + 1` and `install_mark = ckpt_lsn`. `next_seg_seq` is the larger of `next_seg_seq` in the state entry (or 1) and the largest `seg_seq` met in all segment headers read, plus 1.
8. When every accepted record has been installed: write a superblock with `sb_seq` increased by 1, `clean = 0`, the new `epoch` (section 13.1) and the current `wall_floor`. `Sync` is emitted only when the `WriteDone` of the superblock has returned. After that `SyncDone`, write the same superblock again with `sb_seq` increased by 1, over the other copy, and `Sync` it (D-38, for the human to confirm). Only after the second `SyncDone` does the shard go to `Ready` and `Trim`.

Reapplying a record that is already in the index is harmless: if the slot already points at that address, nothing changes. Recovery writes nothing before step 8, so a crash during recovery followed by another recovery gives the same result.

Read errors when replaying D0:

- A D0 read is bad if `ReadDone` carries an error, a nonzero header fails to decode, the replay segment header fails any check in `formats.md` section 7.6 when opening from a checkpoint (even an all-zero header), or a record fails section 6 and the bytes from its position to the end of the block are not all 0.
- A bad read is read again exactly once; the walk continues from that position with the new buffer. Each segment is reread at most once.
- `ReadDone` still carries an error after the reread: `Fatal`. Data still invalid after the reread: handle it under the rule in `formats.md` section 7.6, as a record not accepted or a header that fails the check. A tear in the last batch is normal, so this case does not increase `err_corrupt`.
- A sign of missing durable data (`formats.md` section 7.6, D-25): reread the segment that carries the sign if it has not been reread, and continue the walk from the end of its last accepted record. If the sign is still there, `Fatal`. At that point nothing has been written and there has been no `Trim`, so the rest of the log is intact on the disk.
- A verification read during replay follows exactly the rule of a durable command (section 9.3).

Images during replay: the read buffer of the replay does not count toward `ram_segs` (section 8.1), and there is only one such buffer at any time. The segment holding the tail takes its buffer as the image. In stage 3, every replayed D0 segment is also kept as an image, so the verification step always compares keys in RAM.

### 13.3 Clean shutdown

1. Reject new requests with `ERR_SHUTTING_DOWN`. Complete and answer requests that arrived before `Shutdown`, including queued requests. A parked durable command runs immediately in key order and gets `ERR_FULL` if space is still at or below its reserve (section 7.2). Wait for every pending operation to finish.
2. Do a last commit. If a periodic checkpoint is running, wait for it to finish.
3. Write every open buffer of the C streams to the SSD, including segments that are not full: one `Write` per buffer covering `[0, round_up(fill, BLOCK))`. Wait for every `WriteDone` of the C streams before going to step 5. From this step on, evicting from RAM admits no more records to the C streams, and expiry and eviction of cache segments no longer run.
4. A cache record that is only in RAM is dropped. The slot writing rule of the checkpoint takes care of this.
5. Run the checkpoint with `has_cache = 1` and `clean = 1`. If it is cancelled for lack of a segment, or skipped because `ssd_free <= RESERVE_CKPT` with `PendingFree = 0` and a D1 or D2 segment that the checkpoint in effect does not have (which would leave no free segment above `RESERVE_CKPT` on reopen), `ckpt_aborted` increases and the shard goes on to step 6: the superblock is unchanged (`clean = 0`), so the next open is a crash recovery with complete durable data and an empty cache class (D-31).
6. Emit `Stopped`.

- `Shutdown` arriving while the shard is `Booting`: it is remembered, and the shard moves to `Draining` as soon as it reaches `Ready`.
- The `Sync` of the checkpoint in step 5 also covers the `Write`s of the C streams from step 3, because they already had `WriteDone` before it (section 4.1).
- Expiry and eviction of cache segments must rest from step 3: if a cache segment were returned after the bucket chain pointing into it had been copied, the checkpoint with `has_cache = 1` would keep a slot that points into a returned segment.
- By stage: in stages 3 to 5 there are only steps 1, 2 and 6 (section 4.2).

### 13.4 Warm startup

A start is warm only when both superblock copies are valid, the chosen one has `clean = 1`, its state entry has `has_cache = 1`, and the replay under `formats.md` section 7.6, `next_seg` included, accepts no record. Otherwise it is a crash recovery (D-32).

A crash can leave this warm-start disk state after the clean superblock reaches the disk during shutdown, or before the dirty superblock reaches the disk during startup (D-36).

1. Use the index in the checkpoint as it is. Do not remove cache class slots. The segment table is rebuilt per section 13.5.
2. Read the D0 segment that holds the replay point to build the image of the open segment. Replay nothing: after a clean shutdown, the replay point coincides with the D0 tail, and the tail is set as in the case "no record was accepted" in section 13.2 step 5, including setting to 0 the part of the image from the tail onward and checking the part of the image before the replay point. If a record is accepted under `formats.md` section 7.6, at the replay point or at offset 64 of `next_seg`, then this superblock is not the latest: the shard abandons the warm path and takes the crash recovery path (section 13.2).
3. Write a superblock with `clean = 0` and the new `epoch` (section 13.1) to both copies, one after the other as in section 13.2 step 8, and fsync them **before** moving to `Ready` (INV-20). This way a later crash is not mistaken for a clean shutdown.

### 13.5 Rebuilding the segment table

When the store is opened, the state of each SSD segment is rebuilt in the following order of priority, where an earlier item wins over a later one:

1. The segments of the CKPT chain being loaded: `Sealed`, CKPT stream.
2. The D0 chain found during replay, from the replay segment onward: the segments passed are `Sealed`; the segment holding the tail is `Open` (its image is kept from the read done during replay); the `next_seg` of the segment holding the tail is `Reserved` for D0. The entries of these segments in the checkpoint's table are ignored.
3. From the checkpoint's segment table: D0 segments located before the replay segment, D1 and D2 segments, and `PendingFree` segments. D1, D2 segments that are `Open` in the table become `Sealed` (the blocks after `fill` may have been written by the previous run).
4. Every C stream entry in the table: goes to `Free` on crash recovery; kept unchanged on warm startup, except that a segment that is `Open` becomes `Sealed`.
5. Every remaining segment: `Free`, with `Trim` (adjacent ranges merged).

Details:

- `rec_live` of every SSD segment is counted again from the slots of the index at the end of the replay; the value in the table is not used.
- A `PendingFree` entry restored under item 3 stays `PendingFree` only if the rebuilt index has no slot pointing into it. If a slot still points into it, the segment is `Sealed` and must be swept again before a checkpoint can return it.
- Item 2, when the segment holding the tail has no valid header yet: it is `Reserved` for D0, has no image and has no reserved segment yet (section 13.2 step 5).
- Item 3, "located before the replay segment": a D0 segment in the table with a `seg_seq` smaller than the `seg_seq` of the replay segment. The `seg_seq` of the replay segment is taken from its entry in the table when that entry is not `Reserved`, never from its header: a later run may have opened it anew with a larger number. Otherwise every D0 segment opened in the table lies before it. Another D0 entry in the table that the chain does not reach falls under item 5.
- A segment that goes to `Free` under item 4 also gets `Trim`, merged together with item 5.
- Values loaded from the table: `flushed = durable = fill`. A D0 segment located before the replay segment, and every D1, D2 segment, has `last_lsn = ckpt_lsn` and `first_lsn = 0`.
- A D0 segment from the replay segment onward takes `first_lsn`, `last_lsn`, `fill` from the walk during replay: the chain found during replay wins over the segment table. Their `rec_total` is the number of records of the log from offset 64 to `fill`. For the replay segment, the part before the replay point is also counted, but not applied again: there a valid record counts only when it is durable, its `lsn` is greater than that of the record counted before it and at most `ckpt_lsn`, and its `epoch` is not lower. Any other valid record is left over from an earlier torn write and is passed over like an invalid region.
- Every segment rebuilt when the store is opened has `bad = false`, `reserve_at_alloc = 0`, `free_at_alloc = NONE_U32`. This way the INV-16 check (`free_at_alloc > reserve_at_alloc`) does not report falsely after a reopen.
- Warm startup goes through the same list. The D0 chain in item 2 then consists only of the segment holding the tail and its reserved segment.

## 14. Durable class cleaner

Implemented in: stage 7.

### 14.1 When it runs

The cleaner starts sweeping a segment when no checkpoint is running, and one of the following two conditions holds:

1. **Space is short.** The number of free segments plus the number of `PendingFree` segments is not greater than `LOW_WATER`.
2. **Make room for the cache.** The number of free segments is not greater than `LOW_WATER + LOW_WATER_SLACK`, there are closed cache segments on the SSD, and the garbage of the durable class exceeds `DURABLE_GARBAGE_PCT` percent.

- `PendingFree` segments are counted in condition 1 because the next checkpoint will return them. If they were not counted, the free count would not rise during sweeping, and the cleaner would keep copying until the margin is used up, and then durable PUT would get `ERR_FULL`.
- Condition 2 is needed because evicting cache segments gives space back at once, so when both classes run, the free count is kept around `LOW_WATER` and condition 1 rarely holds. Without condition 2, the garbage of the durable class would grow until the cache's space on the SSD runs out.
- The garbage of the durable class is `(T - L) / T`, where `T` and `L` are the sum of `rec_total` and the sum of `rec_live` over every D0, D1, D2 segment in state `Sealed` with `bad = false`. Condition 2 also triggers when the byte-space garbage `(C - B) / C` over those same segments exceeds `DURABLE_GARBAGE_PCT` percent, where `C` sums `SEG_SIZE` and `B` sums `eff_fill * min(rec_live, rec_total) / rec_total` (counting unused tails past `SEG_SIZE - 4 * BLOCK` as garbage, with `eff_fill = SEG_SIZE` for segments within `4 * BLOCK` of `SEG_SIZE`). `SegTab` keeps both pairs of sums ready and updates them when a segment changes state or `rec_live` changes; it does not scan the segment table on every `tick`.
- The two conditions are examined only when choosing a segment. A segment that has started is swept to the end. If a checkpoint starts midway, the cleaner rests at the position it is walking and continues when the checkpoint finishes or is cancelled.

`SegTab` maintains the count of sealed cache segments, including those being
written or reclaimed. It also indexes score-bearing durable segments by their
last LSN and, for each destination, by the whole bytes required to hold their
estimated live data, rounded up. The cleaner uses these indexes to skip
segments outside the checkpoint LSN and, when no destination segment can be
allocated, those that cannot fit. Checkpoint rows d and d2 use the same LSN
index to find candidates between the checkpoint LSN and the install mark.
The table updates these values as segment metadata changes and rebuilds them
through the same updates during recovery.

The cleaner does not start sweeping a segment when the space remaining at the target (the open segment of the target stream plus the number of segments D1, D2 can still be given under section 7.2) is smaller than its estimated live amount. When the highest-scoring candidate does not fit its target, the cleaner considers the remaining eligible candidates that do fit.

- The estimated live amount of a segment is `fill × rec_live / rec_total` bytes.
- The space remaining at the target, in bytes: the unused part of the open segment of the target stream, plus `SEG_SIZE` for each segment that D1, D2 can still be given (the free count minus `RESERVE_CKPT`, when that difference is positive).

### 14.2 Choosing a segment

Candidates: D0, D1, D2 segments in state `Sealed`, with `bad = false`, with `last_lsn <= ckpt_lsn` of the latest durable checkpoint, and not the segment that holds the replay point of that checkpoint. The LSN condition guarantees that every delete record in the segment has ceased to matter, and that every record of the segment has passed the install step. It does not exclude the replay segment: one sealed without a new record after the checkpoint has `last_lsn = ckpt_lsn`, and it must stay in the D0 chain (INV-11). After an opening, the replay segment of that opening counts until the next checkpoint takes effect.

Score: `(1 - u) * age / u`, where age is the current `seg_seq` minus the `seg_seq` of the segment. For a full segment (`fill > SEG_SIZE - 4 * BLOCK`, larger than a maximum-size record plus one block of alignment padding), `u = rec_live / rec_total`, so a full segment with `rec_live >= rec_total` (`u = 1`, score 0) is never chosen. For a partially filled segment (`fill <= SEG_SIZE - 4 * BLOCK`), unused tail bytes count as garbage: `u = (fill * min(rec_live, rec_total)) / (SEG_SIZE * rec_total)`, so nearly empty all-live segments can be merged. To avoid self-copying a lone all-live partially filled D2 segment for no gain, such a D2 segment is eligible only when D2 has an open segment or at least one other eligible D1 or D2 candidate can merge into D2 with it. If `rec_live = 0` or `rec_total = 0` (`u = 0`) the score is infinite. Choose the highest score; on a tie, choose the smaller `seg_id`.

If the segment read still fails after one reread, the cleaner counts one `err_read` and skips that segment in selection until the next checkpoint takes effect, which gives it one more try. It keeps the segment `Sealed` and leaves its data and remaining slots alone. Any records already copied keep their new locations. Other eligible segments can still be swept.

### 14.3 Sweeping one segment

1. Read the whole segment (one 1 MiB `Read`), unless the image is still in RAM.
2. Walk the records leniently as in section 7.4, at most `TICK_BUDGET` records per `tick`.
3. A delete record: drop it.
4. Any other record: it is live when a slot points at exactly its address, or a slot points to a hot copy whose `home` is its address. If not live, drop it.
5. A live record whose lock is held: skip it, and come back after the lock is released (section 6.3). A live record that has expired: remove its slot, whether the slot points straight at it or at its hot copy.
6. Any other live record: append a copy to the colder stream (D0 to D1, D1 to D2, D2 stays in D2), keeping `lsn`, `expire_at`, `flags`, `epoch` unchanged. Then either `replace` the slot with the new address, with `span` computed for the new position, or fix the `home` field in the RAM image of the hot copy.
7. End of the segment, and every record skipped because of a lock has been handled: if the walk met no invalid region, move the segment to `PendingFree`. If it did, continue under section 7.4 (sweep the references, rescue records, and quarantine only when a reference points at an invalid record).

If the target stream cannot be given a segment midway: the cleaner records the segment as stalled on lack of room and checks whether another eligible sealed segment can be swept with the space available (for example one with `rec_live = 0`, which needs no destination space, or one targeting the other copy stream). If so, it sets the stuck sweep aside (dropping its read buffer, leaving the segment `Sealed`, and keeping records already copied at their new places) and starts sweeping the other segment; the segment set aside becomes eligible again once free space improves, records in it die, or a checkpoint takes effect. If no other segment can move, the cleaner pauses the sweep in place without emitting `WakeAt`, leaving the segment `Sealed` and counting as unable to make progress for row d of section 12.1; it resumes or yields on a later `tick` once space, live counts, or time change.

A durable segment leaves state `Sealed` only through this procedure. Never rely on `rec_live` to return a segment (INV-12).

D1 and D2 write like D0 as far as blocks are concerned: each write starts at a new block and does not rewrite a block that has been written. They do not need an fsync per write; step 1 of section 12.3 takes care of the fsync before each checkpoint. The slot is pointed at the copy before the copy is fsynced; this is safe because the source record stays intact in the old segment until a later checkpoint takes effect (section 12.4, INV-18).

## 15. Background task schedule

Implemented in: stage 2 (steps 2 and 6), stage 3 (step 1), stage 5 (step 3), stage 6 (step 4), stage 7 (step 5).

Each `tick` works in the following fixed order, each item with its own budget:

1. Commit pump: start a commit if the conditions are met (section 10.2).
2. Evict from RAM if the number of free RAM segments is below `RAM_FREE_MIN` (section 8.1): at most `TICK_BUDGET` records.
3. Handle expired cache segments; and evict cache segments if the number of free SSD segments is not greater than `LOW_WATER`: at most `TICK_BUDGET` records.
4. One checkpoint step if one is running or a condition in section 12.1 holds.
5. One sweeping step if the conditions in 14.1 are met: at most `TICK_BUDGET` records.
6. If a background task is unfinished: emit `WakeAt` after `TICK_WAKE_NS`.

- Before step 1, commands that wait for space and whose turn has come are started (section 7.2), so step 1 can commit their records. Step 6 emits a wake for the queue when another tick can start or refuse its head or start or resume a sweep. When the queue can only progress after I/O, it relies on the completion event.
- Background tasks skip records whose lock is held (section 6.3). A segment that still has such records counts as unfinished work at step 6.
- One checkpoint step copies at most `ckpt_pages_per_tick` main pages (section 12.3 step 4).
- While the shard is `Booting`, `tick` does no background task. While `Draining`, the limits in section 13.3 also apply.
- The order and the budgets are part of the deterministic behavior. Changing them needs a `D-n`.

## 16. The real I/O layer

Implemented in: stage 2 (network), stage 4 (file).

- One thread and one ring per shard. Ring open flags: `SINGLE_ISSUER` and `DEFER_TASKRUN`; if the kernel does not accept them, reopen without these two flags and log a warning.
- `Driver::new` and `Driver::run` must be called on the same thread (a constraint of the `SINGLE_ISSUER` flag).
- Network: each shard listens on `127.0.0.1`, port `port_base + shard_id`, with a socket that has `SO_REUSEADDR` (`std::net::TcpListener::bind` sets this flag already). Without that flag, after the server is killed while connections exist, the port is refused for a whole minute. Accept connections, read into the connection's buffer, cut frames with `emberkv-proto`, create `Event::Request`. The driver feeds ready events into `Machine::handle_batch` in bounded chunks (32 events) and drains actions per chunk so pipelined value allocations stay small, and keeps per-connection send buffers warm up to 256 KiB (`SEND_BUF_KEEP`, shrinking larger bursts back to 256 KiB rather than freeing to zero) to avoid mmap/munmap page-zeroing churn under pipelined GET traffic.
- `HELLO` is answered by this layer from the `Hello` that `emberkv-server` passes in; the core does not take part.
- Each connection has at most `CONN_PENDING_MAX` unanswered requests. An "unanswered" request of a connection is a request that has been put into the machine and whose last response byte has not been written to the socket. A frame that the driver answers itself (`HELLO`, a frame rejected at the framing layer) also counts as unanswered until the last byte of the response is written (D-23). When the limit is exceeded, stop reading that connection until it drains.
- Clock: this layer puts the raw clock into `Time` (`CLOCK_MONOTONIC` for `mono_ns`, `CLOCK_REALTIME` for `wall_s`). Clamping by `wall_floor` is done by the core (section 4.1).
- File: opened with `O_RDWR | O_DIRECT`. A file system that does not support `O_DIRECT` returns `EINVAL` at open: in that case, reopen without this flag if `--allow-buffered` is given, otherwise report an error.
- `Read` allocates an `AlignedBuf` of exactly the right length and returns it in `ReadDone`. A short read is the error `IoError::ShortRead`; an error from the operating system is `IoError::Os`.
- `Write` succeeds only when the kernel reports that exactly the requested length was written. A short write, including 0 bytes, is returned as a `WriteDone` carrying `IoError::Os` with code `EIO`, and the core emits `Fatal` (D-15). If a positive result smaller than the length were treated as success, a durable command would be acknowledged while part of the record has not reached the disk.
- The ring's wait call returns the error `EINTR` when a signal arrives during the wait. That is not an error: the loop checks the stop flag and then continues as if no event had arrived.
- Buffer lifetime: every buffer handed to the kernel (file reads and writes; socket receives and sends) must stay alive and must not be moved until its command completes. This holds also when `run` returns early because of an error and when the `Driver` is dropped: the `Driver` cancels the commands still running and then waits for them to complete, or deliberately does not free those buffers. If freed early, the kernel writes into memory that already belongs to something else.
- `Sync` uses `fdatasync`.
- `Trim` uses `fallocate` with `ZERO_RANGE | KEEP_SIZE`: the range reads back as 0 bytes while the file keeps the space already allocated. Do not use `PUNCH_HOLE`: it returns the space to the file system, and a later write could meet a full file system, which is `Fatal`. An error from `Trim` is ignored. The core must not rely on a range that has been `Trim`med reading back as 0 bytes.
- Order between `Trim` and `Write`: `Trim` runs asynchronously and has no event back to the machine, while the core is given the segment again and writes into it right after emitting `Trim`. io_uring does not keep order between two submitted commands, so a `fallocate` that runs late would erase data just written. Therefore the control layer keeps a list of `Trim`s that have not completed, and submits a `Write` whose range touches such a `Trim` only after that `Trim` has completed, whether with success or an error. A `Trim` longer than 64 MiB is split into several `fallocate` commands, each at most 64 MiB, so that a `Write` has to wait only for the piece it touches: on reopen after a crash, a merged `Trim` can cover almost the whole drive. The simulator cannot see this bug, because there `Trim` takes effect immediately.
- `Action::Fatal`: `Driver::run` returns `Err` with the reason; `emberkv-server` prints it to stderr and exits with a code other than 0.
- The `user_data` of each command packs the command kind and the connection ID, or, for a file command, a sequence number issued by the `Driver` for that command alone; the `Driver` looks up `IoId` from this number in a table. `IoId` uses all 64 bits, so it cannot be packed together with the command kind.
- This layer holds no store logic. It only translates actions into io_uring commands and results into events. The only exception is `HELLO`.
- Every `libc` call is in the module `emberkv_uring::sys` (section 3).

## 17. Server, client, configuration

Implemented in: stage 2 (RAM-only, one shard), stage 3 (`format` in the core), stage 4 (`format` and `run` on files), stage 8 (multiple shards).

```
emberkv-server format --dir <directory> --shards <n> --shard-gb <g> --max-keys <k per shard> [--force]
emberkv-server run    --dir <directory> --port <base port> --ram-gb <total RAM for record images> [--pin] [--allow-buffered] [--wall-scale <k>] [--no-ttl-classes] [--ckpt-d0-mb <n>] [--ckpt-interval-s <n>]
emberkv-server run    --ram-only --port <base port> --ram-gb <g> --max-keys <k> [--hash-seed <s>] [--wall-scale <k>]
emberkv-bench  <subcommand> --host <host, default 127.0.0.1> --port <base port> ...
```

Creating a store:

- `emberkv-server format` creates the file of each shard and allocates space. The file is always created completely new (with `--force`, delete the old file, create it again, `fallocate`), so the segment area of a freshly created store is all 0 bytes. If the directory already holds a store and there is no `--force`, `format` refuses.
- The content is written by the `format` function of the core (module `superblock`): only the two superblocks, then `Sync`; nothing is written into the segment area. Copy A has `sb_seq = 1`, copy B has `sb_seq = 2`; the two copies are identical in every other field: `epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`.
- Before reporting done, `emberkv-server format` calls `sync_all` on each file and then on the directory that holds them. Without the second step, the file names may be lost after a power loss, taking the whole store with them.
- `format` refuses an `ssd_segs` larger than `MAX_SSD_SEGS`. `nbuckets = ceil(max_keys / 7)` (`formats.md` section 5).
- The header of the first D0 segment is not written when the store is created. It goes to disk with the first commit (section 10.1).

Running:

- `emberkv-server run` binds to `127.0.0.1` (shard `i` on port `port_base + i`).
- `emberkv-server run` on files: at startup, reads the superblock of each file with `std::fs` to check the store (correct `store_id`, `nshards`, `shard_id`, `seg_size`, `block`) and to build the `Hello` for each shard, and only then spawns the shard threads.
- `run` takes an exclusive lock on the file of each shard with `std::fs::File::try_lock` before reading the superblock, and holds the lock until exit. `format --force` must also obtain the lock of the old file before deleting it. If the lock cannot be obtained, retry for at most 5 seconds, and only then report that the store is in use and exit with a code other than 0. The retry is needed because after `kill -9`, the kernel may keep the file a little longer for the in-flight io_uring commands of the old process. A listening port that is still busy is also retried within the same period. Two processes writing the same file would corrupt the store.
- `--ram-only` runs without files: cache class only, no SSD. It always runs exactly one shard (`nshards = 1`); `--hash-seed` defaults to 0; `nbuckets` is computed from `--max-keys`.
- `ShardConfig`: section 4.1. `--ram-gb` is converted into a number of 1 MiB segments and then divided evenly among the shards as `ram_segs`. Each shard must receive at least `RAM_SEGS_MIN_SSD` segments (`RAM_SEGS_MIN` with `--ram-only`); if not enough, `run` reports an error.
- `HELLO` is answered by the control layer (`emberkv-uring`) from the `Hello` that `emberkv-server` passes in; the core does not take part.
- `Action::Fatal` in the real control layer: `Driver::run` returns `Err` with the reason; `emberkv-server` prints it to stderr and exits with a code other than 0.
- `SIGINT` and `SIGTERM` set the stop flag; the control layer feeds `Event::Shutdown` into the machine and runs until it receives `Action::Stopped`. A second `SIGINT` or `SIGTERM` exits immediately with a non-zero code (stage 8).

Two measurement-only flags of `emberkv-server run` (stage 5), used only on a store created specially for the measurement:

- `--wall-scale <k>`: accepted on both `--dir` and `--ram-only`; the `wall_s` fed into the core advances `k` times as fast from the moment of startup.
- `--no-ttl-classes`: `--dir` only; every cache record is admitted to C7. Stage 5 adds a field `no_ttl_classes: bool` to `ShardConfig` for this flag; the default is `false`.

Two more flags of `emberkv-server run --dir`, from stage 6 (D-34), for tests and measurements; the defaults do not change:

- `--ckpt-d0-mb <n>` sets `ckpt_d0_bytes`.
- `--ckpt-interval-s <n>` sets `ckpt_max_interval_s`.

Load generator: `emberkv-bench trace --file <path> [--speed <k>]` replays a trace, `k` times as fast according to the timestamp column. H2 and H3 are measured with the same `k` at the server and at the generator, and `k` is recorded in the report.

Client: a synchronous library. `Client::connect(host, port_base)` calls `HELLO` on the base port to get `nshards` and `hash_seed`, then opens one connection to each shard. Each command computes the hash and is sent to the correct shard. The client supports sending many requests in a burst before reading the replies.

## 18. Errors

Request errors:

| Situation | Handling |
|---|---|
| Request is malformed, wrong length | `ERR_BAD_REQUEST`, keep the connection |
| Key or value over the limit | `ERR_TOO_LARGE` |
| Key does not belong to the shard | `ERR_WRONG_SHARD` |
| Out of RAM or SSD space for a write command (a durable command waits instead while SSD space can still be reclaimed, section 7.2) | `ERR_FULL` |
| Request arrives while the shard is `Booting` | `ERR_NOT_READY` |
| Request arrives while the shard is `Draining` | `ERR_SHUTTING_DOWN` |

Read errors. General rule: every SSD read whose result is bad (an invalid record, segment header, superblock or checkpoint entry) or whose `ReadDone` carries an error is **read again exactly once** (`read_retries` increases). Only if the second attempt is still bad does the table below apply.

| Situation after the reread | Handling |
|---|---|
| Durable class GET | The slot stays; continue with the remaining candidates. If a candidate matches the key, return it; if no candidate matches, return `ERR_CORRUPT` (section 9.1) |
| Cache class GET | Remove the slot; treat as absent |
| A durable class candidate inside an image built from the SSD at store open (section 13.2 step 5) whose record is invalid | Like a cold candidate that is still bad after the reread: for GET, follow the first row of this table; for a verification read, follow the row below. Emit no extra `Read` |
| Verification read for a durable PUT, DELETE, or when replaying D0 | If another candidate matches the key, the slot stays unchanged. If none does, treat the candidate as an old version of the key: it will be replaced or removed (section 9.3, D-27). The command still returns `OK` |
| The cleaner reads a durable segment | Walk leniently, rescue records by reference, and only then quarantine (section 7.4) |
| Expiry or eviction of a cache segment | Scan the whole index with `remove_where` (section 7.4) |
| Superblock | Use the other copy; if both are bad, `Fatal` |
| Checkpoint | `Fatal` |
| D0 segment during replay | `ReadDone` carries an error: `Fatal`. Invalid data: follow the rule in `formats.md` section 7.6 (section 13.2); a sign of missing durable data is `Fatal` (D-25) |
| `Write` or `Sync` fails | `Fatal` (no reread, no retry) |

- Counters: a `ReadDone` that still carries an error after the reread increases `err_read`; a record that is still invalid after the reread increases `err_corrupt`, except for a D0 segment read when the store is opened (section 13.2). The two counters do not both increase for one incident.
- In simulation, an injected read error is transient (`sim.md` section 4), so the reread always succeeds and `ERR_CORRUPT` is never a valid reply there. The branch "still bad after the reread" is covered by tests with a hand-built fake disk.

## 19. Counters

`Stats` is a struct with the following `pub u64` fields. The `STATS` command returns one line per field, `name=value`, in exactly the order of the table. Adding a new counter does not need a `D-n`; renaming one does.

| Name | Meaning | From stage |
|---|---|---|
| `get_cache`, `get_durable` | Number of GET commands by class | 2, 3 |
| `put_cache`, `put_durable` | Number of PUT commands accepted | 2, 3 |
| `delete_cache`, `delete_durable` | Number of DELETE commands accepted | 2, 3 |
| `hit_ram_cache`, `hit_ram_durable` | GET returned a value from RAM | 2, 3 |
| `hit_ssd_cache`, `hit_ssd_durable` | GET returned a value after reading the SSD | 5, 4 |
| `miss_cache`, `miss_durable` | GET returned `NOT_FOUND` | 2, 3 |
| `client_bytes_cache`, `client_bytes_durable` | Total key plus value bytes of the PUTs accepted | 2, 3 |
| `ssd_bytes_d0`, `ssd_bytes_d1`, `ssd_bytes_d2` | Bytes submitted for writing to each durable stream, including padding | 3, 7, 7 |
| `ssd_bytes_c` | Bytes submitted for writing to the C streams | 5 |
| `ssd_bytes_ckpt` | Bytes submitted for writing for checkpoints and superblocks | 3 |
| `segs_opened`, `segs_freed` | Number of SSD segments opened, returned | 3 |
| `segs_free`, `ram_segs_used` | Current values: free SSD segments, RAM segments in use | 3, 2 |
| `full_ssd` | Durable commands refused with `ERR_FULL` at the SSD reserve, including parked writes refused on shutdown (section 7.2) | 3 |
| `segs_pending` | Current value: `PendingFree` segments | 7 |
| `ram_drop_cold`, `ram_drop_expired`, `ram_drop_short_ttl`, `ram_drop_no_space` | Cache records that leave RAM without going to the SSD, by reason | 2, 2, 5, 5 |
| `ram_to_hot`, `ram_to_ssd` | Records copied to the hot region; admitted to a C stream | 2, 5 |
| `cseg_freed_expired`, `cseg_freed_evicted` | Cache segments returned because of expiry; because of eviction | 5 |
| `cseg_reinsert_bytes` | Bytes copied again when evicting cache segments | 5 |
| `clean_segs`, `clean_read_bytes`, `clean_copy_bytes`, `clean_quarantined` | Cleaner: segments swept, bytes read, bytes copied, segments quarantined | 7 |
| `commits`, `commit_records`, `commit_pad_bytes` | D0 commits: count, records, padding bytes | 3 |
| `ssd_reads_get`, `ssd_reads_verify`, `ssd_reads_bg` | SSD reads for GET, for verification reads, for background tasks | 4 |
| `read_retries` | Rereads after a bad read | 4 |
| `err_corrupt`, `err_read` | Corrupt records after the reread; `ReadDone` errors after the reread | 4 |
| `index_used_slots`, `index_overflow_buckets`, `index_bytes` | Index: slots in use, overflow buckets in use, total bytes of the main table and overflow area | 2 |
| `ckpt_count`, `ckpt_aborted` | Checkpoints completed; cancelled | 6 |
| `recover_replayed`, `recover_verify_reads` | Latest recovery: D0 records replayed, verification reads | 3, 4 |
| `recover_ckpt_us`, `recover_replay_us`, `recover_total_us` | Latest opening: time to load the checkpoint, time to replay D0, time from `open` to `Ready`, in microseconds of `mono_ns` (D-35) | 6 |
| `space_waits` | Durable commands that waited for a free SSD segment (D-42) | 7 |

Formulas of the hypotheses: H1 = `index_bytes / index_used_slots`; H2 = `ssd_bytes_c / client_bytes_cache`; H3 = `cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)`; H4 = `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable`, computed on the counter differences over the measurement period.

# Stage 1: Deterministic foundation

Spec status: APPROVED

## Goal

The shared building blocks (aligned buffer, hash, checksum, base types, the core's interface) and a complete simulator. The simulator must prove its worth before the real store exists: it runs a toy store, and catches the five bugs planted in that store.

## Scope

- In: `emberkv-buf`; `emberkv-hash` (hash, checksum, `Class`, `KeyHash`, key and value limits); the modules `consts`, `types`, `api` of `emberkv-core`; the whole skeleton of `emberkv-sim`; the full version of `scripts/sim.sh`.
- Out: the index, segments, any storage logic in `emberkv-core`.

## Tasks

Ten tasks, done in numeric order. Two conventions common to the "Contract" blocks of this stage:

- Small value types (a type that wraps a number, an enum that carries no data, `Time`, `Stream`) have `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`. `IoId`, `SegId`, `Addr` also have `PartialOrd`, `Ord`. `Op`, `Response`, `IoError`, `Violation` have `Debug`, `Clone`, `PartialEq`.
- Unit tests live in the task's own source file. Integration tests live in the file under `tests/` that the task lists in "Files touched".

### T-1.1 A 4096-byte aligned buffer

- **Goal:** A buffer type usable with `O_DIRECT`, with all `unsafe` sealed inside it.
- **Read first:** `architecture.md` sections 3, 4.1; `formats.md` section 1.
- **Files touched:** `crates/emberkv-buf/src/lib.rs`.
- **Contract:**

```rust
pub const ALIGN: usize = 4096;
pub struct AlignedBuf { /* private */ }
impl AlignedBuf {
    /// len must be greater than 0 and a multiple of ALIGN, otherwise returns None.
    pub fn zeroed(len: usize) -> Option<AlignedBuf>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;        // always false; accompanies len
    pub fn as_slice(&self) -> &[u8];
    pub fn as_mut_slice(&mut self) -> &mut [u8];
    pub fn as_ptr(&self) -> *const u8;
    pub fn as_mut_ptr(&mut self) -> *mut u8;
}
impl Clone for AlignedBuf;                 // copies the content into a new memory region
impl std::fmt::Debug for AlignedBuf;       // prints the length and the first 16 bytes
```

  `ALIGN` is declared only here. The core defines `BLOCK` from it (T-1.3). Allocation uses `std::alloc::alloc_zeroed` with a `Layout` aligned to `ALIGN`. It is freed in `Drop`. Every `unsafe` block has a `// SAFETY:` comment that states the reason.
- **Acceptance:**
  1. The returned pointer is divisible by 4096, for lengths 4096, 8192, 1,048,576.
  2. The initial content is all 0 bytes.
  3. `zeroed(0)` and `zeroed(100)` return `None`.
  4. `clone` gives equal content at different addresses.
  5. Writing then reading back a whole 1 MiB buffer gives the right data.
  6. The `Debug` string of a 1 MiB buffer has the length and the first 16 bytes, and is shorter than 200 characters.
- **Invariants:** none.
- **Review:** required (has `unsafe`).
- **Depends on:** stage 0.

### T-1.2 Hash, checksum, `Class`, `KeyHash`, key and value limits

- **Goal:** XXH64 and CRC32C written in the project, checked against the standard libraries in tests; plus the types and constants that the core, the protocol and the client all need.
- **Read first:** `formats.md` sections 1, 2; `architecture.md` sections 2, 3.
- **Files touched:** `crates/emberkv-hash/src/lib.rs`, `crates/emberkv-hash/Cargo.toml`.
- **Contract:**

```rust
pub const KEY_MIN: usize = 1;
pub const KEY_MAX: usize = 255;
pub const VAL_MAX: usize = 8192;

pub fn xxh64(seed: u64, data: &[u8]) -> u64;
/// The hash of [class_byte] ++ key without allocating.
pub fn key_hash(seed: u64, class_byte: u8, key: &[u8]) -> u64;
pub fn crc32c(data: &[u8]) -> u32;
pub struct Crc32c { /* private */ }
impl Crc32c { pub fn new() -> Self; pub fn update(&mut self, data: &[u8]); pub fn finish(&self) -> u32; }
impl Default for Crc32c;

pub enum Class { Cache = 0, Durable = 1 }
impl Class {
    pub fn code(self) -> u8;                       // 0 or 1: the class_byte of the hash, the class bit of the slot and of the record, the class field of the protocol
    pub fn from_code(code: u8) -> Option<Class>;   // None for any code other than 0 and 1
}

pub struct KeyHash(pub u64);
impl KeyHash {
    pub fn shard(self, nshards: u16) -> u16;
    pub fn bucket(self, nbuckets: u32) -> u32;
    pub fn tag(self) -> u16;
    pub fn hm(self) -> u32;
    pub fn hs(self) -> u16;
}
```

  - CRC32C uses the Castagnoli polynomial, implemented with a slicing-by-16 lookup table (16 tables of 256 entries, 16 bytes processed per round; by 8 until T-4.4), without `unsafe`. The simulator computes a great deal of CRC; a byte-at-a-time lookup is about three times slower. The way `KeyHash` splits the bits follows `formats.md` section 2.
  - Every name above is exported at the crate root.
  - `KEY_MIN`, `KEY_MAX`, `VAL_MAX` are declared only here. `emberkv-core` re-exports them in `consts`; `emberkv-proto` and `emberkv-client` take them directly from this crate. The same holds for `Class` and `KeyHash`, which the core re-exports in `types`.
  - The two reference libraries are only in the `[dev-dependencies]` of `emberkv-hash`: `xxhash-rust = { version = "0.8", features = ["xxh64"] }` and `crc32c = "0.6"`.
- **Acceptance:**
  1. `crc32c(b"123456789") == 0xE3069283`.
  2. With 10,000 inputs produced by a fixed number generator, lengths 0 to 4096: `xxh64` equals the result of `xxhash-rust`, and `crc32c` equals the result of the crate `crc32c`.
  3. `key_hash(seed, c, key) == xxh64(seed, [c] ++ key)` for every key length from 1 to 255.
  4. `Crc32c` with the input split into arbitrary chunks still gives the same result as `crc32c`.
  5. Fixed values of XXH64, so that the hash does not depend on the reference library: `xxh64(0, b"") == 0xEF46DB3751D8E999`; `xxh64(0, b"abc") == 0x44BC2CF5AD770999`; `xxh64(1, &[0, 1, …, 99]) == 0x3D19A3A2098A7023` (the input is 100 bytes with values 0 to 99).
  6. `key_hash(0x1234, 0, b"k1") == 0x40638800237B57CA` and `key_hash(0x1234, 1, b"k1") == 0x60CD9CF8282E3A30`.
  7. `KeyHash::shard` is always less than `nshards`, `bucket` is always less than `nbuckets`, tested with `nshards` from 1 to 64 and an `nbuckets` that is not a power of 2.
  8. With `KeyHash(0x40638800237B57CA)`: `hs() == 0x4063`, `hm() == 0x8800237B`, `tag() == 0x57CA`, `shard(8) == 2`, `shard(1) == 0`, `bucket(1000) == 531`.
  9. `Class::from_code` of 0 and 1 gives back the right `code`; `from_code(2)` returns `None`.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** stage 0.

### T-1.3 Constants and base types

- **Goal:** A single place in the core for constants and for packing and unpacking addresses and index slots.
- **Read first:** `formats.md` sections 1 to 4, 7.2, 7.3.
- **Files touched:** `crates/emberkv-core/src/consts.rs`, `crates/emberkv-core/src/types.rs`.
- **Contract:**
  - `consts.rs` declares every constant in the table in `formats.md` section 1, except four that live in the bottom crates: `ALIGN` (in `emberkv-buf`), and `KEY_MIN`, `KEY_MAX`, `VAL_MAX` (in `emberkv-hash`). `BLOCK` is defined from `ALIGN`. The three limits are re-exported. The types of the remaining constants are chosen by this task according to where they are used: lengths and offsets inside a segment are `u32`, offsets inside a file are `u64`.

```rust
// consts.rs
pub const BLOCK: u32 = emberkv_buf::ALIGN as u32;
pub use emberkv_hash::{KEY_MAX, KEY_MIN, VAL_MAX};
```

  - `types.rs` re-exports `Class` and `KeyHash`, and declares the following types:

```rust
// types.rs
pub use emberkv_hash::{Class, KeyHash};

pub struct SegId(pub u32);
impl SegId { pub fn is_ram_only(self) -> bool; }

pub struct Addr(u64);                      // 40 bits; 0 = none
impl Addr {
    pub const NONE: Addr;
    pub fn new(seg: SegId, offset: u32) -> Option<Addr>;   // offset a multiple of 8, from 64 to SEG_SIZE - 8
    pub fn seg(self) -> SegId;
    pub fn offset(self) -> u32;
    pub fn is_none(self) -> bool;
    pub fn raw(self) -> u64;
    pub fn from_raw(raw: u64) -> Option<Addr>;
}

pub struct Slot(u64);                      // 0 = empty
impl Slot {
    pub const EMPTY: Slot;
    pub fn new(addr: Addr, tag: u16, class: Class, freq: u8, span: u8) -> Slot;   // freq and span in 0..=3
    pub fn addr(self) -> Addr; pub fn tag(self) -> u16; pub fn class(self) -> Class;
    pub fn freq(self) -> u8;   pub fn span(self) -> u8; pub fn is_empty(self) -> bool;
    pub fn with_addr(self, addr: Addr, span: u8) -> Slot;
    pub fn with_freq(self, freq: u8) -> Slot;
}

pub enum Stream { D0, D1, D2, C(u8), Ckpt, RamNew, RamHot }   // codes as in formats.md section 7.2
impl Stream {
    pub fn code(self) -> u8;
    pub fn from_code(code: u8) -> Option<Stream>;
}
pub fn ttl_class(remaining_s: Option<u32>) -> Option<u8>;      // None if below MIN_SSD_TTL
pub fn span_of(offset: u32, total_len: u32) -> u8;
pub type Lsn = u64;
pub struct Time { pub mono_ns: u64, pub wall_s: u32 }
```

  - `Stream::C(n)` is valid only for `n` from 0 to 7. `Slot::new` accepts `freq` and `span` in 0..=3. A larger value in either place is a programming error (`debug_assert!`).
  - `ttl_class` takes the remaining lifetime in seconds; the argument `None` means no expiry.
- **Acceptance:**
  1. Packing then unpacking an `Addr` gives back the right (segment, offset) at the boundaries: segment 0, `RAM_SEG_BASE - 1`, `RAM_SEG_BASE`, the largest; offset 64 and `SEG_SIZE - 8`.
  2. `Addr::new` returns `None` for an odd offset, an offset less than 64, an offset of `SEG_SIZE` or more.
  3. Packing then unpacking a `Slot` gives back exactly the five fields at every boundary value; the three reserved bits are always 0.
  4. `ttl_class`: 599 gives `None`; 600 gives 0; 1799 gives 0; 1800 gives 1; 1,382,400 gives 6; no expiry gives 7.
  5. `span_of(4088, 8488) == 3`; `span_of(64, 40) == 0`; `span_of(4088, 16) == 1`; `span_of(4088, 8) == 0`.
  6. `Stream::code` and `Stream::from_code` match `formats.md` section 7.2 for every stream; `from_code` returns `None` for unknown codes (3, 7, 17, 31, 34, 255).
  7. Every constant in the table in `formats.md` section 1 is usable through `consts` with the right value (a test lists each one). `BLOCK == emberkv_buf::ALIGN as u32`.
- **Invariants:** INV-14.
- **Review:** not needed.
- **Depends on:** T-1.1, T-1.2.

### T-1.4 The core's interface types

- **Goal:** Fix the types that the control layer and the core exchange, before writing either side.
- **Read first:** `architecture.md` section 4; `protocol.md` section 3.
- **Files touched:** `crates/emberkv-core/src/api.rs`.
- **Contract:** `Op`, `Event`, `Action`, `IoBuf` exactly as in the code block in `architecture.md` section 4.1. `Time` and `Class` in that block are the types of T-1.3 and T-1.2: `api.rs` reuses them and does not declare them a second time. `Shard` belongs to stage 2. The remaining types:

```rust
pub struct IoId(pub u64);
pub enum IoError { Os(i32), ShortRead }          // errno of the operating system; a read that returned too few bytes
pub enum Phase { Booting, Ready, Draining, Stopped }

pub struct ShardConfig {
    pub shard_id: u16,
    pub ram_segs: u32,
    pub ram_only: bool,
    // Used only when ram_only = true. A store with a file takes these three values from the superblock:
    pub nshards: u16,
    pub hash_seed: u64,
    pub nbuckets: u32,
    // Checkpoint tuning knobs (stage 6). Defaults: CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S:
    pub ckpt_d0_bytes: u64,
    pub ckpt_max_interval_s: u32,
    pub ckpt_pages_per_tick: u32,   // default CKPT_PAGES_PER_TICK
}

pub trait DiskView {
    fn read_at(&self, offset: u64, len: usize) -> Vec<u8>;
    fn is_stable(&self, offset: u64, len: usize) -> bool;
}

/// What the control layer runs. The real shard and the toy store both implement this trait.
pub trait Machine {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>);
    fn tick(&mut self, now: Time, out: &mut Vec<Action>);
    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String>;
    /// A light version of check_invariants: does not read values, does not compute the CRC of records (sim.md section 6.4).
    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> { self.check_invariants(disk) }
    fn phase(&self) -> Phase;
}

pub enum Response {
    Ok, Value(Vec<u8>), NotFound, Stats(String),
    ErrFull, ErrTooLarge, ErrBadRequest, ErrWrongShard, ErrCorrupt, ErrShuttingDown, ErrNotReady,
}
```

  - `Response` corresponds to the status table in `protocol.md` section 3, except that `OK` is split into `Ok`, `Value(Vec<u8>)`, `Stats(String)`.
  - `DiskView`: `read_at` returns the durable part covered by completed writes; `is_stable` says whether the whole area has been fsynced. `check_invariants` uses `is_stable` for INV-17 and INV-18.
  - The error string of `check_invariants` starts with the invariant ID, for example `INV-7: …`.
  - `check_quick` has a default version that calls `check_invariants`. Only `Shard` writes its own version (T-2.6).
  - `phase` returns the current phase in the life cycle in `architecture.md` section 4.2. The simulator uses it to know the machine is `Ready`.
  - `ShardConfig` in this task is only a type declaration.
  - `Event` and `Action` implement `Debug`. The `Debug` of `Op` and `Response` is written by hand: a key and a value print the length and at most the first 16 bytes in hex, the text of `Stats` prints only the length, so that the string of any `Event` or `Action` is always shorter than 300 characters. A derived version prints each byte as a number: the last 50 events of a failed seed would be longer than 1 MB and nobody could read them. There is a function `Action::digest(&self, h: &mut Crc32c)` that feeds every field of the action, including the buffer content, into a checksum. The simulator uses it to check determinism.
- **Acceptance:**
  1. Two identical actions give the same `digest`; a difference of one byte in the buffer gives a different `digest`.
  2. `IoBuf::Shared` feeds only the range `[start, start + len)` into `digest`.
  3. Every public type has a one-line doc comment.
  4. A fake type that implements `Machine` and a fake type that implements `DiskView` can be used through `&dyn Machine` and `&dyn DiskView`.
  5. The `Debug` string of an `Event::Request` that carries a PUT with a 255-byte key and an 8,192-byte value is shorter than 300 characters, and has the first 8 bytes of the value. So does an `Action::Reply` that carries an 8,192-byte `Value`.
- **Invariants:** INV-13, INV-14.
- **Review:** not needed.
- **Depends on:** T-1.1, T-1.3.

### T-1.5 `Rng`, `Clock`, `EventQueue`

- **Goal:** Three basic components of the simulator.
- **Read first:** `sim.md` sections 1, 2.
- **Files touched:** `crates/emberkv-sim/src/rng.rs`, `crates/emberkv-sim/src/clock.rs`, `crates/emberkv-sim/src/queue.rs`.
- **Contract:**

```rust
pub struct Rng { /* private */ }      // xoshiro256**, initialized with splitmix64 from the seed
impl Rng {
    pub fn new(seed: u64) -> Rng;
    pub fn next_u64(&mut self) -> u64;
    pub fn below(&mut self, n: u64) -> u64;                 // uniform on [0, n), n > 0
    pub fn chance(&mut self, num: u32, den: u32) -> bool;   // true with probability num/den
    pub fn fill(&mut self, buf: &mut [u8]);
    pub fn fork(&mut self) -> Rng;                          // an independent child stream
}
pub struct Clock { pub mono_ns: u64, pub wall_s: u32 }
pub struct EventQueue<T> { /* private */ }   // BTreeMap<(u64 time, u64 sequence number), T>
impl<T> EventQueue<T> {
    pub fn new() -> Self;
    pub fn push(&mut self, at_ns: u64, item: T);
    pub fn pop(&mut self) -> Option<(u64, T)>;
    pub fn clear(&mut self);
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
impl<T> Default for EventQueue<T>;
```

  - `Rng::new(seed)`: the four state words are four consecutive splitmix64 numbers computed from `seed`.
  - `Rng::below(0)` is a programming error (panic).
  - `Rng::fork(&mut self) -> Rng`: takes `next_u64()` as the seed for a new `Rng`.
- **Acceptance:**
  1. The same seed gives the same sequence of numbers; two different seeds give different sequences within the first 4 numbers.
  2. The initial state of `Rng::new(0)` is the four consecutive splitmix64 numbers `0xE220A8397B1DCDAF`, `0x6E789E6AA1B965F4`, `0x06C45D188009454F`, `0xF88BB8A8724C81EC`; the first four output numbers are `0x99EC5F36CB75F2B4`, `0xBF6E1F784956452A`, `0x1A5F849D4933E6E0`, `0x6AA594F1262D2D2C`. With `Rng::new(42)` the first output number is `0x15780B2E0C2EC716`.
  3. `below(n)` never returns a value of `n` or more, tested with `n` equal to 1, 2, 3, 1000 and 2^63.
  4. Two `Rng`s with the same seed, each `fork`ed once: the two child streams give the same sequence, and that sequence differs from the parent's sequence.
  5. Two events at the same time leave the queue in the order they were pushed.
  6. Events leave the queue at non-decreasing times, tested with 10,000 random events.
- **Invariants:** INV-13.
- **Review:** not needed.
- **Depends on:** stage 0.

### T-1.6 `SimDisk`

- **Goal:** A fake disk exactly as described in `sim.md` section 3, including the four fates of a write that is not yet durable when a crash happens.
- **Read first:** `sim.md` sections 3, 4; `invariants.md` INV-10; `formats.md` sections 1, 8.
- **Files touched:** `crates/emberkv-sim/src/disk.rs`.
- **Contract:**

```rust
pub struct WriteToken(u64);       // opaque type
pub struct SyncToken(u64);        // opaque type
pub struct CrashProfile { pub lose_pct: u8, pub torn_pct: u8, pub holes_pct: u8 }   // the sum is at most 100; the remainder: applied in full

pub struct SimDisk { /* private */ }
impl SimDisk {
    pub fn new(size: u64) -> SimDisk;                                                          // size is a multiple of BLOCK; the disk is all 0 bytes
    pub fn size(&self) -> u64;
    pub fn check_range(&self, offset: u64, len: u64) -> Result<(), String>;                    // BLOCK alignment and file bounds; used for Read and Trim
    pub fn submit_write(&mut self, offset: u64, data: &[u8]) -> Result<WriteToken, String>;   // checks alignment, file bounds, and INV-10; marks the area at once
    pub fn complete_write(&mut self, token: WriteToken);                                       // from here Read sees the data
    pub fn submit_sync(&mut self) -> SyncToken;
    pub fn complete_sync(&mut self, token: SyncToken);                                         // makes durable every write that completed before submit_sync
    pub fn read(&self, offset: u64, len: u32) -> Vec<u8>;                                      // stable covered by completed writes
    pub fn trim(&mut self, offset: u64, len: u64);                                             // the area reads as 0 bytes and is durable at once; clears the INV-10 mark of the area; makes nothing else durable
    pub fn crash(&mut self, rng: &mut Rng, profile: &CrashProfile);                            // see below
    pub fn poke(&mut self, offset: u64, data: &[u8]);                                          // writes straight into stable, checks nothing; only for tests to build a corrupt disk
}
impl DiskView for SimDisk;
```

  - `SyncToken` and `WriteToken` are opaque types defined by this task.
  - `submit_write`: `offset` and `data.len()` are multiples of `BLOCK`, `data` is non-empty, the area is inside the file. If any of these is wrong: it returns an error whose string starts with `IO:`. If the area touches a block that carries an INV-10 mark: it returns an error whose string starts with `INV-10:`. When it returns an error, the disk does not change. When it accepts, every block of the area with an offset from `SEG_BASE` on is marked at once; an area below `SEG_BASE` is never marked.
  - `check_range` returns an error whose string starts with `IO:` when `offset` or `len` is not a multiple of `BLOCK`, `len` is 0, or the area exceeds the file size. The caller checks every `Read` and every `Trim` with this function before calling `read` or `trim`.
  - `read` and `DiskView::read_at` return `stable` covered by completed writes, in submission order. `read_at` accepts any area in the file and does not require alignment. Both panic when the area exceeds the file size.
  - `DiskView::is_stable` returns `true` when no write that is not yet durable (submitted or completed) touches the area.
  - `trim`: the part of every not-yet-durable write that lies inside the area is dropped. An area that is misaligned or outside the file is a programming error (panic).
  - `complete_write` and `complete_sync` with an unknown token, a token already used, or a token issued before the most recent `crash` are programming errors (panic).
  - `crash`: walks the not-yet-durable writes in submission order. Each write independently receives one fate according to `rng` and `profile`: lost entirely (`lose_pct`), torn at the head (`torn_pct`), torn in patches (`holes_pct`), and otherwise applied in full. A head tear applies a prefix whose length is a multiple of 512 bytes, at least 512 bytes long and shorter than the write. A patch tear considers each 512-byte chunk, and each chunk is applied with probability one half. After that the list of not-yet-durable writes is empty, every pending `Sync` is dropped, and every INV-10 mark is cleared.
  - `poke` writes straight into `stable`: no alignment check, no check and no setting of an INV-10 mark, and it does not go through the list of not-yet-durable writes. Only tests use it, to build a disk that has corrupt bytes. An area exceeding the file size is a programming error (panic).
  - The disk is stored sparsely by block with a `BTreeMap`: an area never written reads as 0 bytes and costs no memory. Completed writes may be merged into one overlay per block, as `sim.md` section 3 allows.
- **Acceptance:**
  1. A write that is submitted but not completed: `read` sees the old data. After `complete_write`: it sees the new data.
  2. A write that is completed but not synced, then `crash` with `lose_pct = 100`: it sees the old data.
  3. Write, `submit_sync`, a second write, `complete_sync`, then `crash` with `lose_pct = 100`: the first write remains, the second is lost.
  4. `crash` with `torn_pct = 100`: the part applied is a prefix whose length is a multiple of 512, at least 512 bytes, shorter than the write.
  5. `crash` with `holes_pct = 100`: each 512-byte chunk either carries all the new data or keeps all the old data. Over 100 seeds there is at least one result that is not a prefix.
  6. A write that is submitted but not completed also receives a fate: `crash` with all three numbers equal to 0, after which `read` sees the new data.
  7. `submit_write` that is misaligned or exceeds the file size returns an error that starts with `IO:`. So does `check_range`.
  8. INV-10: submitting a second write into a block that was already submitted, at an offset from `SEG_BASE` on, returns an error that starts with `INV-10:`. The same action at an offset below `SEG_BASE` is accepted. After `trim` of that area it can be written again. After `crash` it can be written again.
  9. `trim`: the area reads as 0 bytes at once; after `crash` with `lose_pct = 100` it is still 0 bytes. Another write that is completed but not synced, outside the area, is still lost at that `crash`.
  10. `is_stable` returns `false` for an area that a not-yet-durable write touches, `true` after a `complete_sync` that covers that write, and `true` for an area just `trim`med.
  11. The same seed and the same sequence of operations give the same disk content after a crash.
  12. `poke` on a block that is already durable, at an offset from `SEG_BASE` on: `read` sees the new bytes at once, `is_stable` is still `true`, and a `crash` after that does not change them.
- **Invariants:** INV-10, INV-13.
- **Review:** required.
- **Depends on:** T-1.1, T-1.4, T-1.5.

### T-1.7 `Model` and `Checker`

- **Goal:** The reference model and the checking rules in `sim.md` section 6.
- **Read first:** `sim.md` sections 5, 6; `invariants.md` group A.
- **Files touched:** `crates/emberkv-sim/src/model.rs`, `crates/emberkv-sim/src/checker.rs`.
- **Contract:**

```rust
// model.rs
pub struct ModelConfig { pub read_faults: bool }
pub struct Violation { pub inv: &'static str, pub detail: String }       // inv for example "INV-3"

pub struct Model { /* private */ }
impl Model {
    pub fn new(cfg: ModelConfig) -> Model;
    pub fn on_send(&mut self, req_no: u64, op: &Op, now: Time, phase: Phase, bad: bool);   // in order of arrival at the machine
    pub fn on_reply(&mut self, req_no: u64, resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn on_no_reply(&mut self, req_no: u64);                          // the request's connection has closed: there will be no reply
    pub fn on_crash(&mut self);                                          // the cache class goes back to empty; a write in state "sent" becomes "unknown"; stop waiting for any reply
    pub fn on_clean_restart(&mut self);
    pub fn observe_after_restart(&mut self, class: Class, key: &[u8], resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn unanswered(&self) -> Vec<u64>;
}

// checker.rs
pub const CHECK_EVERY: u32 = 64;
pub const CHECK_FULL_EVERY: u32 = 4096;
pub struct Checker { /* private */ }
impl Checker {
    pub fn new(model: Model, check_every: u32) -> Checker;
    pub fn on_request(&mut self, conn: u64, req_id: u32, op: &Op, now: Time, phase: Phase, bad: bool);
    pub fn on_reply(&mut self, conn: u64, req_id: u32, resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn on_conn_closed(&mut self, conn: u64);
    pub fn on_crash(&mut self);
    pub fn on_clean_restart(&mut self);
    pub fn observe_after_restart(&mut self, class: Class, key: &[u8], resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn unanswered(&self) -> Vec<(u64, u32)>;                         // (conn, req_id)
    pub fn after_step(&mut self, m: &dyn Machine, disk: &dyn DiskView) -> Result<(), Violation>;
    pub fn check_now(&mut self, m: &dyn Machine, disk: &dyn DiskView) -> Result<(), Violation>;
}
```

  - `Model` implements exactly `sim.md` sections 6, 6.1, 6.2, 6.3, 6.6 and 6.7: the three states of a write, the set of candidates, the table of values considered in order, the way of settling by observation, the table of error codes.
  - A value produced by the workload carries the sequence number of the PUT command in its first 8 bytes. `Model` uses that number to know which write a reply corresponds to, and then compares the whole value. `Model` keeps the length and the CRC32C of the value, not the whole value: one long seed writes hundreds of MB, and many processes run at the same time.
  - `on_send`: `req_no` increases in the order of arrival at the machine. `now` is the time the request arrived, used to compute expiry. `phase` is `Machine::phase()` read just before the request is fed into the machine. `bad` is true when the workload deliberately sent a wrong command.
  - `on_reply`: `now` is the time the `Reply` was emitted, used to judge expiry.
  - `ModelConfig::read_faults` records whether the scenario injects read faults. It changes no rule: `ERR_CORRUPT` is always a violation.
  - `observe_after_restart` checks by `sim.md` section 6.2 if the most recent call was `on_crash`, and by section 6.3 if it was `on_clean_restart`.
  - `Checker` holds the `Model` and the mapping from (`conn`, `req_id`) to `req_no`. `on_conn_closed` calls `Model::on_no_reply` for every request of that connection that has no reply yet. `on_reply` for a (`conn`, `req_id`) pair that is not pending on a connection that is still open returns `INV-22`; for a request of a connection that has closed it is ignored. `on_crash` and `on_clean_restart` treat every connection as closed and then call the function of the same name in `Model`.
  - `after_step` counts steps. At a step that is a multiple of `CHECK_FULL_EVERY` it calls `m.check_invariants(disk)`; otherwise, at a step that is a multiple of `check_every` it calls `m.check_quick(disk)` (`sim.md` section 6.4). `check_now` calls `m.check_invariants(disk)` at once. Both skip when `m.phase()` is `Booting` or `Stopped`. An error string `INV-n: …` becomes a `Violation` whose `inv` is that ID (looked up in the table of 24 IDs); a string that does not start with a known ID becomes `inv = "INV-?"`.
- **Acceptance:** each line is a unit test that feeds `Model` or `Checker` a hand-written sequence of events.
  1. GET after PUT returns the right value: no violation.
  2. GET returns the value of an older PUT command: `INV-3`.
  3. GET returns a value that has the signature of another key: `INV-2`. A value with the right signature but the rest wrong by one byte: `INV-2`.
  4. A PUT with `ttl_s = 10` sent at `wall_s = 1000`. A GET that returns the value at 1009: no violation. At 1010: `INV-5`.
  5. The cache class returns `NOT_FOUND` for a key just PUT: no violation. The durable class does so: `INV-3`.
  6. After a crash, a durable key goes back to a version older than the acknowledged one: `INV-1`. Goes back to a version that was sent but not acknowledged: no violation, and the model accepts that version as current.
  7. After a crash, a cache key returns a value: `INV-4`. After the observation is finished, a GET returns the value of a cache-class PUT command that arrived before that crash: `INV-4`.
  8. After a graceful shutdown, a durable key that differs from the model: `INV-1`. A cache key that returns an old version: `INV-3`.
  9. A request with two replies: `INV-22`. `unanswered` lists exactly the requests that have no reply.
  10. `ERR_CORRUPT` for any command: `INV-23`, even when `read_faults = true`.
  11. A PUT gets `ERR_FULL`, then a GET returns the value of the PUT command before it: no violation. A GET that returns the value of the rejected command itself: `INV-6`.
  12. A GET returns the value of a PUT command that arrived after it: `INV-6`.
  13. After a crash, a durable key carries the value of a command that received an error code: `INV-6`.
  14. A write has no reply because its connection closed: the next GET may return its value or that of the command before it. Having seen the value of the earlier command and then seeing its value: `INV-6`. Having seen its value and then seeing the value of the earlier command: `INV-3`.
  15. `ERR_NOT_READY` for a request sent when `phase` is `Booting`: no violation; when it is `Ready`: `INV-23`. `ERR_SHUTTING_DOWN` for a request sent when `Draining`: no violation; when `Ready`: `INV-23`.
  16. `ERR_FULL` for PUT and for durable-class DELETE: no violation. For GET or for cache-class DELETE: `INV-23`.
  17. `ERR_BAD_REQUEST`, `ERR_TOO_LARGE`, `ERR_WRONG_SHARD` for a command with `bad = true`: no violation. For a command with `bad = false`: `INV-23`.
  18. `NOT_FOUND` for a PUT command: `INV-23`.
  19. `Checker::after_step` with a fake machine that counts how many times it is called: with the default version of `check_quick`, `check_invariants` is called exactly once after every `check_every` steps, and is not called when the fake machine is `Booting`. A fake machine that has its own `check_quick`, running 8,192 steps with `check_every = 64`: `check_quick` is called 126 times, `check_invariants` 2 times. A fake machine that returns `Err("INV-7: x")` becomes a `Violation` with `inv == "INV-7"`.
  20. `Checker::on_reply` for a (`conn`, `req_id`) that was never sent: `INV-22`. After `on_conn_closed`, the requests of that connection that have no reply are no longer in `unanswered`.
- **Invariants:** INV-1 to INV-6, INV-22, INV-23.
- **Review:** required.
- **Depends on:** T-1.4.

### T-1.8 `Workload`, scenarios, `Runner` without crashes, `Harness`, determinism check

- **Goal:** The simulator loop runs with a machine that has no faults, and gives the same result on two runs with the same seed.
- **Read first:** `sim.md` sections 1, 2, 5, 6 (the opening paragraph), 6.4 to 6.6, 8.
- **Files touched:** `crates/emberkv-sim/src/workload.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/harness.rs`, `crates/emberkv-sim/src/toy.rs`, `crates/emberkv-sim/tests/toy.rs`.
- **Contract:**

```rust
// scenario.rs
pub const DEFAULT_SCENARIO: &str = "toy";
pub struct Scenario {
    pub name: &'static str,
    pub steps: u32,              // number of steps of one seed
    /* parameters of the workload, of the disk and of the injected faults: set by this task, later tasks add to them */
}
pub fn scenario(name: &str) -> Option<Scenario>;
pub fn scenario_names() -> Vec<&'static str>;

// workload.rs
pub enum WorkItem {
    Request { conn: u64, req_id: u32, op: Op, bad: bool },   // bad: a deliberately wrong command (sim.md section 6.7)
    CloseConn { conn: u64 },
}
pub struct Workload { /* private */ }
impl Workload {
    pub fn new(sc: &Scenario, rng: Rng) -> Workload;
    pub fn next_item(&mut self) -> (u64, WorkItem);       // the wait (virtual nanoseconds) since the previous item, and the next item
    pub fn keys(&self, class: Class) -> Vec<Vec<u8>>;     // every key of one class
    pub fn reset_conns(&mut self);                        // after a crash or graceful shutdown: every old connection counts as closed
}

// runner.rs
pub struct Failure { pub seed: u64, pub scenario: String, pub step: u64, pub violation: Violation, pub trace: Vec<String> }
pub struct Runner<M: Machine> { /* private */ }
impl<M: Machine> Runner<M> {
    pub fn new(sc: &Scenario, seed: u64, open: impl FnMut(Time, &mut Vec<Action>) -> M + 'static) -> Self;
    pub fn run(&mut self) -> Result<u32, Failure>;        // runs all the steps of the scenario; returns the digest
}
pub fn run_seed(sc: &Scenario, seed: u64) -> Result<u32, Failure>;     // builds the machine according to the scenario, then runs once
pub fn check_seed(sc: &Scenario, seed: u64) -> Result<(), Failure>;    // runs twice; different digests are a Failure with INV-13

// toy.rs
pub enum ToyBug { None, StaleRead, WrongKey, AckBeforeSync, IgnoreTtl, NonDeterministic }
pub struct ToyConfig { pub bug: ToyBug, pub seed: u64, pub disk_bytes: u64 }
pub struct ToyStore { /* private */ }
impl ToyStore { pub fn open(cfg: ToyConfig, now: Time, out: &mut Vec<Action>) -> ToyStore; }
impl Machine for ToyStore;
```

  `Harness` (in `crates/emberkv-sim/src/harness.rs`):

```rust
/// Runs a machine with a fake disk, with no workload. Used for tests in crates/emberkv-sim/tests/.
pub struct Harness<M: Machine> { pub machine: M, pub disk: SimDisk, pub clock: Clock /* and a private part */ }
impl<M: Machine> Harness<M> {
    pub fn new(disk: SimDisk, clock: Clock, open: impl FnOnce(Time, &mut Vec<Action>) -> M) -> Self;
    pub fn request(&mut self, conn: u64, req_id: u32, op: Op);       // feeds it into the machine, then performs the actions it emits
    pub fn step(&mut self) -> bool;                                  // completes the longest-pending I/O, then calls tick; false if no I/O is left
    pub fn run_until_idle(&mut self);                                // repeats step until no I/O and no WakeAt is left
    pub fn take_replies(&mut self) -> Vec<(u64, u32, Response)>;
    pub fn action_log(&self) -> &[String];                           // the Debug of every action, in the order emitted
    pub fn crash(self, rng: &mut Rng, profile: &CrashProfile) -> SimDisk;   // drops the machine, returns the disk after the crash
}
```

  - **Scenarios.** `scenario` looks up by name. This task creates the scenario `toy` and sets `DEFAULT_SCENARIO` to `toy`. In this task `toy` has both key classes, closes and opens connections, and has no crash yet.
  - **`Workload`** follows `sim.md` section 5: a small set of keys, many virtual connections, values that carry a signature, `req_id` increasing on each connection, connections closed and opened with the scenario's probability. It also carries the table of keys for the forced tag-collision mode: a fixed `hash_seed`, `nbuckets = 64`, for both key classes, generated by a test marked `#[ignore]` and then copied into `workload.rs` as a constant. If a scenario uses a different `nbuckets`, the task that creates that scenario generates an extra table in the same way.
  - **`Runner`** implements the loop in `sim.md` section 2, except the part that causes a crash at step 6 (T-1.9). It creates the `SimDisk` itself according to the scenario's disk size, a `Checker` with the scenario's `check_every` (default `CHECK_EVERY`), and a `Workload`. From `Rng::new(seed)` it `fork`s child streams in a fixed order (workload, disk latency, injected faults). The machine is opened with the function `open`; requests are fed in only after `phase()` returns `Phase::Ready`.
  - The clock of `Runner`: `mono_ns` starts at 0 and equals the time of the event being processed. `wall_s` equals a fixed starting mark (chosen by this task) plus the whole seconds of `mono_ns` plus the sum of the jumps.
  - If `SimDisk` rejects a command, the run fails: an error string that starts with `INV-10:` gives `inv` equal to `INV-10`; a string that starts with `IO:` gives the label `IO`.
  - Each action is fed into a `Crc32c` with `Action::digest`, in the order emitted. The final value is the `digest` of the run.
  - At the end of the run, `Runner` checks that all replies arrived, by `sim.md` section 6.6.
  - `Failure::violation.inv` is an invariant ID, or one of the three labels in `sim.md` section 7: `FATAL` (the machine emitted `Fatal` outside a reopen), `IO`, `PANIC`. `trace` is the `Debug` of the last 50 events. `Runner` converts events to strings only when the run fails; while running it keeps the last 50 events in compact form (kind, connection, request number, class, key, length and the first 16 bytes of the value).
  - `run_seed` builds the machine according to the scenario name: every scenario `toy` and `toy-*` uses `ToyStore`, with `ToyConfig::seed` equal to the seed of the run and `disk_bytes` equal to the scenario's disk size.
  - **`Harness`.** `request` and `step` are each one round of `handle`, `tick`, perform actions, like steps 2 to 5 in `sim.md` section 2. I/O completes in exactly the order submitted, with no random latency and no injected faults. When `run_until_idle` runs out of I/O but a `WakeAt` remains, it moves `clock` to the earliest mark and then calls `tick`. `Harness` panics with the message of `SimDisk` when an I/O command is rejected. `Fatal` and `Stopped` are only written to `action_log`.
  - **`ToyStore`** is the machine used to run the loop before the real shard exists:
    - Two in-memory `BTreeMap`s, one for each key class.
    - Requests are processed one at a time in order of arrival. While one durable command waits for the disk, every request that arrives later is queued. As a result there is at most one `Write` that is not yet durable at any moment.
    - GET and cache-class commands are answered as soon as their turn comes.
    - Durable PUT and DELETE: encode one log record in the toy store's own format (with CRC32C), pad with 0 bytes up to a multiple of `BLOCK`, and emit one `Write` at the log tail. When `WriteDone` arrives, emit `Sync`. Only when `SyncDone` arrives does it change the `BTreeMap`, reply `OK`, and move the log tail.
    - The log starts at offset `SEG_BASE`. The log tail is always a multiple of `BLOCK`, so no block is submitted for writing twice in one run (INV-10). When there is no room left in `disk_bytes`, a durable command gets `ERR_FULL`.
    - The expiry of a PUT is the `wall_s` when the request arrived plus `ttl_s` (saturating addition); `ttl_s` equal to 0 means no expiry. GET treats a record as expired when its expiry is not greater than `wall_s` at the time of the reply (`sim.md` section 6).
    - `ConnClosed`: the queued requests of that connection are still processed; only their `Reply`s are dropped.
    - `phase()` follows `architecture.md` section 4.2. `Shutdown`: reject new requests with `ERR_SHUTTING_DOWN`, finish the queue that is waiting, then emit `Stopped`.
    - `check_invariants` always returns `Ok(())`.
    - In this task `open` treats the disk as empty and goes to `Ready` at once, and every value of `ToyBug` runs like `None`. T-1.9 adds the log re-read and the five bugs.
- **Acceptance:**
  1. `Workload`: the same scenario and the same seed give the same sequence of items. The value of each PUT is at least 8 bytes long and carries its own sequence number in the first 8 bytes. `req_id` does not repeat on a connection. No request uses a connection that has closed.
  2. The table of keys that force a tag collision: there are at least 8 groups for each key class; each group has 3 different keys, with the same `bucket` and the same `tag` when computed with `key_hash` with the fixed `hash_seed` and `nbuckets = 64`.
  3. An integration test calls `run_seed` of `toy` with seeds 0 to 19: all return `Ok`.
  4. Two `run_seed` runs with the same seed give the same `digest`. Seed 0 and seed 1 give different `digest`s. `check_seed` returns `Ok`.
  5. Three fake machines written in the test: a machine that never replies makes `run` fail with `INV-22`; a machine that emits `Fatal` makes it fail with `FATAL`; a machine that emits a `Write` with an odd `offset` makes it fail with `IO`. `Failure` carries the right seed, scenario name and failing step; `trace` has no more than 50 lines.
  6. `Harness` with `ToyStore`: after `request` of a durable PUT there is no reply yet. After `run_until_idle`, `take_replies` returns exactly one `Ok`, and `action_log` has one `Write` and then one `Sync`.
  7. `Harness::crash` with `lose_pct = 100` after a durable PUT that has not reached `SyncDone`: the returned disk reads 0 bytes in the area of that write.
  8. `scenario("toy")` returns the scenario named `toy`. `scenario("no-such-scenario")` returns `None`. `DEFAULT_SCENARIO == "toy"`.
  9. `ToyStore` receives `Shutdown` while a durable PUT waits for the disk: `phase()` returns `Draining`, and a GET that arrives then gets `ERR_SHUTTING_DOWN`. When the I/O completes: the PUT gets `OK`, then the machine emits `Stopped` and `phase()` returns `Stopped`.
- **Invariants:** INV-10, INV-13, INV-22.
- **Review:** required.
- **Depends on:** T-1.5, T-1.6, T-1.7.

### T-1.9 Crash and reopen; the toy store with five planted bugs

- **Goal:** The simulator causes crashes, reopens the machine, and proves it catches the five bugs planted in the toy store.
- **Read first:** `sim.md` sections 3, 4, 6.1, 6.2, 8, 10.
- **Files touched:** `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/toy.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/tests/toy.rs`.
- **Contract:**
  - **Crash in `Runner`** (`sim.md` section 2 step 6, section 4, section 6.2). With the scenario's probability, after any step:
    1. Call `Checker::check_now`.
    2. Call `SimDisk::crash` with the scenario's `CrashProfile`. Drop the machine and every event in the queue.
    3. Call `Checker::on_crash` and `Workload::reset_conns`.
    4. Open a new machine with the function that opens the machine. Process I/O events and `WakeAt` until `phase()` returns `Phase::Ready`. During this time the workload generates no request. If the machine emits `Fatal` at this step, or the event queue is empty while the machine is not yet `Ready`: the run fails with ID `INV-19` (the store cannot reopen).
    5. Call `Checker::check_now` as soon as the machine goes to `Ready`.
    6. GET every key of both classes (`Workload::keys`) on a dedicated connection. Wait for all the replies. Hand each reply to `Checker::observe_after_restart`. If the event queue is empty but not all replies have arrived: an INV-22 violation.
    7. Let the workload continue.

    A crash may also fall in step 4, 5 or 6; in that case start again from step 1.
  - **`ToyStore` re-reads the log.** `open` sets `phase()` to `Booting` and emits `Read`s one after another from `SEG_BASE`. A valid record is applied to the durable-class `BTreeMap`, and then it reads on. On meeting a block that holds no valid record, or at the end of the disk: the log tail is the offset of that block. Still in `Booting`, the store writes 0 bytes over up to `RECORD_MAX` bytes (the largest length of a record) counted from the tail, fewer if near the end of the disk, `Sync`s, then `Trim`s that area so it can be written again (INV-10); only then does the machine go to `Ready`. The reason: after the tail there may be leftovers of a last write that was torn; a shorter record written later covers only the beginning, and after the next crash the rest may be read as a valid record, losing data that was acknowledged. A crash in the middle of the erase leaves the same tail, so the next open erases again. The cache class starts empty. A request that arrives while `Booting` gets `ERR_NOT_READY`.
  - **Five bugs.** `ToyConfig::bug` selects the bug. The word "sometimes" uses a separate `Rng` of the store, initialized from `ToyConfig::seed`, with a probability chosen by this task so that acceptance item 4 is met.

| `ToyBug` | Behavior | Invariant that must be reported |
|---|---|---|
| `StaleRead` | Sometimes GET returns the previous value of the key, if the key has been overwritten since the most recent store open. The previous value is not rebuilt from the log at store open | INV-3 |
| `WrongKey` | Sometimes GET returns the unexpired value of a different key of the same class | INV-2 |
| `AckBeforeSync` | A durable command changes the `BTreeMap` and replies `OK` as soon as it emits `Write`, without waiting for `SyncDone`. Everything else stays the same | INV-1 |
| `IgnoreTtl` | GET does not consider expiry | INV-5 |
| `NonDeterministic` | The `Reply`s emitted in the same `handle` call go through a standard `HashMap` and come out in its iteration order. This is the only place in the simulator where the standard `HashMap` may be used | INV-13 |

  - **Scenarios.** `toy` enables crashes with all four fates, 20% of PUT commands have a TTL of 1 to 60 seconds, and the clock jumps. Add five scenarios `toy-StaleRead`, `toy-WrongKey`, `toy-AckBeforeSync`, `toy-IgnoreTtl`, `toy-NonDeterministic`: the same parameters as `toy`, except two things. One: `ToyBug`. Two: no closing of connections midway, so that the first violation of each bug always carries exactly the invariant in the table above. The two conditions in the table (since the most recent store open, and unexpired) are there for the same reason: without them, a few seeds of `toy-StaleRead` report INV-1, and of `toy-WrongKey` report INV-3. The scenarios `toy` and `toy-*` send no deliberately wrong commands.
  - The bugs of the toy store are flags in the code, not patch files. Seeds of the `toy-*` scenarios must not be put into `crates/emberkv-sim/regressions.txt`.
- **Acceptance:** the tests are in `crates/emberkv-sim/tests/toy.rs`.
  1. `ToyStore` through `Harness`: durable PUT, `run_until_idle`, `crash` with `lose_pct = 100`, reopen: GET returns the right value. A durable PUT that has not reached `SyncDone`, `crash` with `lose_pct = 100`, reopen: GET returns the state before that command.
  2. The last write torn at the head, then torn in patches (two tests): reopening does not panic; write more, crash, reopen again: the acknowledged data of both runs is all still there.
  3. A test calls `check_seed` of `toy` with seeds 0 to 49: all return `Ok`.
  4. For each of the scenarios `toy-StaleRead`, `toy-WrongKey`, `toy-AckBeforeSync`, `toy-IgnoreTtl`, `toy-NonDeterministic`: running `check_seed` from seed 0, the first failing seed is less than 200, and `violation.inv` is `INV-3`, `INV-2`, `INV-1`, `INV-5`, `INV-13` respectively.
  5. Rerunning a failing seed gives exactly the same failing step and the same message, except `toy-NonDeterministic`.
  6. A fake machine that emits `Fatal` at the reopen after a crash: the run fails with `INV-19`. A fake machine that counts how many times it is called: `check_invariants` is called once as soon as it goes to `Ready` after each reopen, before the first GET request.
- **Invariants:** INV-1, 2, 3, 4, 5, 13, 19.
- **Review:** required.
- **Depends on:** T-1.8.

### T-1.10 Command line, `--jobs`, `scripts/sim.sh`

- **Goal:** Run the simulator from the command line and from the gate script.
- **Read first:** `sim.md` section 7; `process/PROCESS.md` section 3.
- **Files touched:** `crates/emberkv-sim/src/cli.rs`, `crates/emberkv-sim/src/main.rs`, `crates/emberkv-sim/src/lib.rs`, `crates/emberkv-sim/tests/cli.rs`, `scripts/sim.sh`.
- **Contract:**
  - The command line, the output and the exit codes are exactly as in `sim.md` section 7.
  - `cli.rs` has `pub fn run(args: &[String]) -> i32`: parse the arguments, run, return the exit code. `main.rs` only collects the process's arguments, calls `emberkv_sim::cli::run`, then exits with that code. The argument parsing that has been in `main.rs` since stage 0 and the reading of `regressions.txt` that has been in `lib.rs` since stage 0 are both moved into `cli.rs`, so that tests can call them without running the program.
  - `--seed` and `--regressions` call `check_seed` for each seed. `--seeds` calls `check_seed` for the first 1,000 seeds of the range and `run_seed` for the remaining seeds.
  - `--jobs <n>`, default 1: the parent process splits the range of seeds, spawns `n` child processes of the program itself (`std::env::current_exe()`), each child runs one part of the range; the parent gathers the results. The failing seed reported is always the smallest failing seed of the whole range, so the result does not depend on `--jobs`. How the parent and the children communicate is chosen by this task.
  - A machine that panics during a run is caught with `std::panic::catch_unwind` and reported as a failing seed with the label `PANIC`.
  - `scripts/sim.sh` is exactly as in `sim.md` section 7, replacing the version from stage 0. It still starts with `set -euo pipefail`, runs from any directory in the repo, and calls `cargo run --release -p emberkv-sim -- ...`.
- **Acceptance:** the following criteria are run as commands; the last line of the command is pasted into the task report.
  1. `emberkv-sim --seeds 0..2000 --scenario toy` prints the last line `PASS 2000`, exit code 0.
  2. For each of the five bugs: `emberkv-sim --seeds 0..200 --scenario toy-<bug name>` exits with code 1, and the `inv=` of the `FAIL` line is INV-3, INV-2, INV-1, INV-5, INV-13 respectively.
  3. When it fails, the program prints a `FAIL` line that has the seed, scenario, step, invariant, and then the last 50 events. `emberkv-sim --seed <that seed> --scenario <that scenario>` prints exactly that `FAIL` line again (except `toy-NonDeterministic`).
  4. `--seeds 0..2000 --jobs 4` gives the same last line and the same exit code as `--jobs 1`. With `toy-StaleRead`, the two ways give the same `FAIL` line.
  5. A wrong argument and a scenario name that does not exist: print the usage, exit code 2.
  6. `emberkv-sim --regressions` prints `PASS` with exactly the number of seed lines in `regressions.txt`.
  7. `scripts/sim.sh quick` prints the last line `SIM OK` with 200 plus the number of seeds in `regressions.txt`.
  8. When `docs/STATE.md` records the open stage as 1: `scripts/sim.sh full` runs exactly the `sim-full` line in the section "Stage gates" of this file, writes `target/sim-full.log`, and prints the last line `SIM OK` with 2,000 plus the number of seeds in `regressions.txt`.
  9. `SIM_FULL_SEEDS=50 SIM_SCENARIO=toy scripts/sim.sh full` prints `SIM OK` with 50 plus the number of seeds in `regressions.txt`. Setting only one of the two variables: exit with code 2.
  10. `SIM_FULL_SEEDS=200 SIM_SCENARIO=toy-StaleRead scripts/sim.sh full` exits non-zero and does not print `SIM OK`.
- **Invariants:** INV-13.
- **Review:** not needed.
- **Depends on:** T-1.9.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` runs every `sim-full` line below and prints `SIM OK` with the total number of seeds.
- sim-full: 2000 toy
- For each of the five bugs of the toy store, `emberkv-sim --seeds 0..200 --scenario toy-<bug name>` exits with code 1 and the `FAIL` line names exactly the invariant in the table of T-1.9.
- Reviews of T-1.1, T-1.6, T-1.7, T-1.8, T-1.9 are PASS.

## Risks and decisions for the human

- **If the model is wrong, everything after it is meaningless.** This is why T-1.7, T-1.8 and T-1.9 need review, and why there are five planted bugs. When closing the stage, the human should read `model.rs` and `checker.rs`.
- **`AckBeforeSync` is hard to catch.** It shows up only when a crash falls exactly between the reply and the sync. If 200 seeds do not catch it, raise the crash probability in the scenario; do not raise the number of seeds.
- **`NonDeterministic` needs two replies in one `handle` call.** That happens when a request is queued behind a durable command that is waiting for the disk. If 200 seeds do not catch it, make requests arrive more densely relative to the disk latency in the scenario; do not raise the number of seeds.

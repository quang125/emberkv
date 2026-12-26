# Stage 6: Checkpoint, fast recovery, graceful shutdown

Spec status: contracts written, not yet reviewed.

## Goal

Recovery time is no longer proportional to the whole history of D0: the index is snapshotted to the SSD periodically, and recovery replays only the part of D0 from the checkpoint's replay point. A graceful shutdown keeps the part of the cache that is already on the SSD.

## Scope

- In: the install mark, writing a checkpoint, starting from a checkpoint, graceful shutdown, warm start, crashes at each checkpoint step in the simulation, the H8 measurement.
- Out: the cleaner (the "returned" set in step 3 of the checkpoint is always empty in this stage, and the fourth trigger condition in `architecture.md` section 12.1 has no effect yet), a checkpoint that writes only changed pages.

The counters marked "From stage 6" in the table in `architecture.md` section 19 are added in this stage, in the first task that uses them.

Configuration changes in this stage: the three fields `ckpt_d0_bytes`, `ckpt_max_interval_s` and `ckpt_pages_per_tick` of `ShardConfig` (`architecture.md` section 4.1) take effect, with defaults `CKPT_D0_BYTES`, `CKPT_MAX_INTERVAL_S` and `CKPT_PAGES_PER_TICK`. The simulator sets them very small. The number of segments a checkpoint needs (`N` in `architecture.md` section 7.2) is, from this stage on, a real number, computed with the formula in that section.

Tests that need a fake disk live in `crates/emberkv-sim/tests/` and use `Harness`. "Hand-built fake disk" means the same as in `stage-4.md`: the test writes bytes straight into the fake disk with `SimDisk::poke`, or feeds a `ReadDone` carrying an error into the machine itself.

## Tasks

Six tasks, four of them split into parts so that two people can work at the same time. The stage starts from `stage/5`.

| Task | Class | Depends on | Can run in parallel with |
|---|---|---|---|
| T-6.1 | routine (coded on branch `task/T-6.1`) | T-5.4 | T-6.2 A, T-6.5 A, T-6.6 A |
| T-6.2 A, codec | routine | T-5.4 | T-6.1, T-6.5 A, T-6.6 A |
| T-6.2 B, writer | hard (order of `Sync`s, reuse of segments) | T-6.1, T-6.2 A | T-6.3 A, T-6.5 A, T-6.6 A |
| T-6.3 A, reader | routine, with care (its input is untrusted) | T-6.2 A | T-6.2 B, T-6.5 A, T-6.6 A |
| T-6.3 B, recovery | hard (data loss when wrong) | T-6.2 B, T-6.3 A | T-6.5 A, T-6.6 A |
| T-6.4 | hard (warm start onto reused segments) | T-6.3 B | T-6.5 A, T-6.6 A |
| T-6.5 A, runner | routine | T-5.5 | everything up to T-6.4, and T-6.6 A |
| T-6.5 B, scenario and planted bugs | hard | T-6.4, T-6.5 A | T-6.6 A |
| T-6.6 A, script and kill test | routine | code: T-5.6; its runs: T-6.4 | everything but T-6.6 B |
| T-6.6 B, measurement | routine | T-6.5 B, T-6.6 A | nothing |

T-6.2 B, T-6.3 B and T-6.4 change the same core files (`shard.rs`, `segtab.rs`, `recover.rs`, `check.rs`) and are done one after the other; that chain cannot be split honestly. Next to it there is work in files the chain does not touch: `ckpt_format.rs` and `ckpt_load.rs` (new, no `Shard`), `crates/emberkv-sim/src`, `scripts/bench.sh` and the server. The parts of one task are separate commits (`T-6.2: part A, ...`). The review of a task covers all its parts, and `docs/STATE.md` marks the task `DONE` after the last one.

Conventions of this stage:

- The rules on `pub`, on derives and on criteria that are commands are those of stage 4 (`docs/stages/stage-4.md`, start of the tasks section). A function used only inside the core is `pub(crate)`.
- Unit tests of the core use `D0Rig` (`shard.rs`, module `testkit`) and live in the source file. Tests with a fake disk live in `crates/emberkv-sim/tests/stage6_*.rs` and use `Harness`, or a small driver on `SimDisk` as in `stage4_verify.rs` when the test has to inject a `ReadDone` or reorder I/O.
- A task that adds a counter changes `stats_fields!`, the `NAMES` array and the text test in `stats.rs`, and the test in `ops.rs` that lists the names. T-6.2 B adds `ckpt_count` and `ckpt_aborted`, in this order, between `index_bytes` and `recover_replayed` (`architecture.md` section 19). T-6.3 B adds the three time counters of D-35, after `recover_verify_reads`.
- An error of a `Write` or a `Sync` of a checkpoint or of a superblock is `Fatal`, with no retry (`architecture.md` section 18, D-15). `Shard::io_done` does this today for every purpose.
- An unknown `IoId` is ignored. A `ReadDone` whose buffer does not have the requested length is invalid data: never read past its end, never panic.
- "Merged `Trim`s" always means: collect the freed `seg_id`s, sort them, emit one `Trim` per run of consecutive ids, in increasing order. One helper does it for all callers (`SegTab::ranges_of`, T-6.2 B).
- Every collection that decides an order of actions is a `Vec`, a `VecDeque` or a B-tree (INV-13). Work limits are counted in pages and segments, never in time.
- Each core part ends with `emberkv-sim --seeds 0..1000 --scenario <s>` printing `PASS 1000` for `durable-basic`, `cold-read`, `cache-ssd` and `cache-ram`. These scenarios keep the default checkpoint parameters, so no periodic checkpoint may run in them (check that `ckpt_count` stays 0). The reserve levels change in T-6.2 B, and with them the digests of the scenarios that have a file.
- A patch of an older planted bug that no longer applies is refreshed with the same meaning (`sim.md` section 10).
- An existing test that asserts the opposite of this stage (a checkpoint is refused at open, `Stopped` comes at once, `N = 0`) is rewritten in the part that lifts the limit, and named in the task report. No other test is deleted or weakened.
- Text marked "(D-31)" to "(D-35)" follows a recommendation of the section "Risks and decisions for the human" and is valid once that decision is confirmed.

### Life of a checkpoint

| Step | In flight | Leaves the step by |
|---|---|---|
| idle | nothing | a trigger in `tick` (periodic), or the drain sequence (T-6.4) |
| `Fill` | nothing | the open CKPT segment is full, or the end entry is in it |
| `Wait` | one CKPT `Write` | its `WriteDone`; back to `Fill` on the next segment |
| `LastWrite` | the last CKPT `Write` | its `WriteDone`, which emits the CKPT `Sync` in the same `handle` |
| `Sync` | the CKPT `Sync` | its `SyncDone`, which emits the superblock `Write` |
| `SbWrite` | the superblock `Write` | its `WriteDone`, which emits the superblock `Sync` |
| `SbSync` | the superblock `Sync` | its `SyncDone`: the checkpoint takes effect |

At most one I/O of the checkpoint is in flight at any time. Answers for what can happen meanwhile, valid for all tasks:

- **Commits (`Sync`).** A commit and a checkpoint run side by side, and both may have a `Sync` in flight. Each `Sync` has its own `IoId` and purpose. `durable_lsn` moves only in `D0Log::on_sync_done`, for the `IoId` of its own batch (`IoPurpose::CommitSync`). A `SyncDone` of `CkptSync` or `SbSync` never touches `D0Log`, even when its `Sync` happened to cover the writes of a commit, and a `CommitSync` never advances the checkpoint. Covering more than asked is harmless; relying on it is a bug.
- **Superblock.** Only two things write it: the opening (`Booting`) and the checkpoint (`Ready`, `Draining`). The opening is over before `Ready`, and there is one checkpoint at a time, so two superblock writes are never in flight. The copy being overwritten is the older one; the newer one was synced before (INV-19). Commits never write a superblock.
- **Durable commands** change chains already copied and chains not yet copied. Both are right, because every record with an LSN above `ckpt_lsn` is replayed. A slot points only at an installed record, and installing comes after the `SyncDone` of its commit, so no slot of a checkpoint points at a record that is not durable.
- **The commit of the record at the replay point may never become durable.** After a crash the replay then accepts nothing, and the tail is the replay point. That record was the first of its batch, so the tail is a multiple of `BLOCK` or offset 64.
- **Cache commands, eviction from RAM, C writes** go on. A slot into a C segment that is open or being written is copied as it is.
- **C segments reclaimed, trimmed and reused during a periodic checkpoint** may leave dangling slots and stale table entries in it. That is allowed because `has_cache = 0`: opening from it removes every cache slot before anything reads one, and turns every C entry into `Free`.
- **C segments during the shutdown checkpoint** never change: from step 3 of `architecture.md` section 13.3 on, nothing reclaims, trims, opens or writes a C segment. Only this checkpoint has `has_cache = 1`. This is the whole argument why a warm start cannot reach a freed or reused segment, so the rule is enforced in one place (`Shard::cache_is_quiet`, T-6.4).
- **`Shutdown`** lets a running checkpoint finish; then the drain sequence runs its own (T-6.4). **`WakeAt`**: `tick` asks for one while the step is `Fill`; in every other step a completion event drives the next one. **`ConnClosed`** changes nothing.
- **Crash at any step before the effect**: the superblock on disk points at the old checkpoint, whose segments are untouched until the effect. If the new superblock reached the disk without its `SyncDone`, the store opens from the new checkpoint, whose data was synced before that `Write` was emitted.

### T-6.1 Install mark

- **Goal:** The core always knows the largest LSN such that every durable command with an LSN not greater than it has entered the index.
- **Read first:** `architecture.md` sections 9.3, 12.2, 12.3 (step 2), 13.2; `invariants.md` INV-11.
- **Files touched:** in `crates/emberkv-core/src/`: `commit.rs`, `shard.rs`, `ops.rs`, `recover.rs`, `check.rs`. No file outside `emberkv-core`, no new dependency, no new `Action`, no new counter (`ckpt_count` and `ckpt_aborted` belong to T-6.2).
- **Contract:** coded on branch `task/T-6.1`, which was started from stage 4 and has since merged `stage/5`.

```rust
// commit.rs
/// Tracks durable LSNs from issue to install (`architecture.md` section 12.2).
///
/// Invariants:
/// - `installed` holds only LSNs strictly greater than `mark`.
/// - `uninstalled` holds every issued LSN not yet installed, mapped to its D0 address.
/// - When `uninstalled` is non-empty, its smallest key equals `mark + 1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallMark {
    mark: Lsn,
    installed: BTreeSet<Lsn>,
    uninstalled: BTreeMap<Lsn, Addr>,
}
impl InstallMark {
    pub fn new(mark: Lsn) -> InstallMark;
    pub(crate) fn issue(&mut self, lsn: Lsn, addr: Addr);
    pub(crate) fn mark_installed(&mut self, lsn: Lsn);
    pub(crate) fn reset(&mut self, mark: Lsn);
    pub fn mark(&self) -> Lsn;
    pub fn installed(&self) -> &BTreeSet<Lsn>;
    pub fn uninstalled(&self) -> &BTreeMap<Lsn, Addr>;
    /// Smallest entry of `uninstalled` (always `mark + 1`), or `None` when empty.
    pub fn replay_point(&self) -> Option<(Lsn, Addr)>;
}

// shard.rs
pub struct Shard {
    /* as before, plus */
    /// `ckpt_lsn` of the checkpoint in effect; 0 while there is none.
    pub(crate) ckpt_lsn: Lsn,
    /// Install mark and uninstalled D0 LSNs (`architecture.md` section 12.2).
    pub(crate) install: InstallMark,
}
impl Shard {
    pub fn install_mark(&self) -> Lsn;
    pub fn uninstalled_lsns(&self) -> &BTreeMap<Lsn, Addr>;
    pub fn ckpt_lsn(&self) -> Lsn;
}
```

  - **Issue paths.** Every place that assigns or accepts a D0 LSN calls `self.install.issue(lsn, addr)` with the D0 address where the record was written, never the address of a `RAM_HOT` copy:
    - `append_d0` in `ops.rs` (durable PUT and DELETE), only after `D0Log::append` returns `Some((lsn, addr))`. A refusal before that (`ERR_BAD_REQUEST`, `ERR_TOO_LARGE`, `ERR_WRONG_SHARD`, `ERR_NOT_READY`, `ERR_SHUTTING_DOWN`, `ERR_FULL` from the reserve, the RAM, the index or `D0Log::append`) issues no LSN and leaves no gap.
    - `Shard::apply` in `recover.rs` (the replay of one record), only after the checks of the lock and of `REPLAY_READS_MAX` pass and `Addr::new(r.seg, r.at)` returns `Some(addr)`.
  - **Install paths.** Every issued LSN calls `self.install.mark_installed(lsn)` when its install step succeeds:
    - `finish_durable` in `ops.rs`: durable PUT, durable DELETE (key present or absent), and operations whose connection has closed (`ConnClosed` only clears `write.conn`). Not on `IndexFull`, which is `Fatal`.
    - `Shard::apply`, the synchronous `Verify::Done` branch: valid, expired, delete and already installed (`old == Some(addr)`) records, once `install_replayed` returns `Ok(())`.
    - `finish_replayed` in `ops.rs`, the `Verify::Pending` branch, once `install_replayed` returns `Ok(())`.
  - **Recovery** (`recover.rs`):
    - `start_replay` sets `self.ckpt_lsn = sb.ckpt_lsn` and calls `self.install.reset(sb.ckpt_lsn)`. A superblock with a checkpoint is still refused there until T-6.3 B, so the value is 0 until then.
    - `Replay::new` starts `want` at `sb.ckpt_lsn + 1`. When no record is accepted, `install_mark == ckpt_lsn` and `next_lsn == ckpt_lsn + 1`.
    - `end_replay` verifies that `uninstalled` and `installed` are empty and `install.mark() == r.want - 1`, and is `Fatal` (INV-11) if a path of the replay dropped an LSN.
  - **Hot copies:** `copy_to_hot` runs only after the install and never changes `install`.
  - **Checks** (`check.rs`): `check_invariants` and `check_quick` both call `check_install_mark`, after `check_waiting_writes`, so the order of the INV-17 checks does not change. It checks:
    - `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` (`INV-11: ...`);
    - entries of `installed` are in `(mark, durable_lsn]`;
    - entries of `uninstalled` are in `(mark, next_lsn)`, not in `installed`, and at SSD addresses; when there is one, the smallest is `mark + 1`;
    - `uninstalled` equals the `(lsn, new_addr)` pairs of all `Pending::WriteDur` in `shard.ops`;
    - with no `Pending::WriteDur` or `Pending::Replay` in `shard.ops`, both sets are empty and `mark == next_lsn - 1` (catches a frozen mark).
  - Pure and deterministic. No action changes, so the digests of `cache-ram`, `durable-basic`, `cold-read`, `cache-ssd`, `burst` and `burst-fast` must be the same as on `stage/5`; compare them after the merge.
  - **Tests:** next to the code they test, in the files above. The one for acceptance 3 uses `D0Rig::with(c, 12)`; T-6.2 B gives it more segments.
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
- **Files touched:**
  - Part A: new `crates/emberkv-core/src/ckpt_format.rs` (`mod ckpt_format;` in `lib.rs`), `index.rs`.
  - Part B: new `crates/emberkv-core/src/ckpt.rs`; in the same directory `lib.rs`, `shard.rs` (including `testkit`), `segtab.rs`, `io.rs`, `sched.rs`, `commit.rs`, `ops.rs`, `cstream.rs`, `recover.rs` (keeps the superblock), `check.rs`, `stats.rs`; new `crates/emberkv-sim/tests/stage6_ckpt.rs`; the tests named under "Existing tests that change".
- **Contract, part A (codec):** pure functions, no `Shard`, no I/O.

```rust
// ckpt_format.rs: formats.md sections 9.1 to 9.4
pub(crate) const ENTRY_HDR: u32 = 16;
pub(crate) const SEG_ENTRY_LEN: usize = 32;
pub(crate) const STATE_LEN: usize = 64;

/// One entry of the segment table (formats.md section 9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegEntry {
    pub seg: SegId, pub state: SegState, pub stream: Stream, pub fill: u32,
    pub rec_total: u32, pub rec_live: u32, pub max_expire: u32, pub seg_seq: u64,
}
/// The state entry (formats.md section 9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CkptState {
    pub ckpt_lsn: Lsn, pub next_lsn: Lsn, pub next_seg_seq: u64,
    pub replay_seg: SegId, pub replay_off: u32, pub replay_chain_seq: u64,
    pub wall_floor: u32, pub n_main_pages: u32, pub n_overflow_slots: u32,
    pub n_seg_entries: u32, pub has_cache: bool, pub epoch: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CkptEntry<'a> {
    MainPage { page: u32, body: &'a [u8] },      // 4096 bytes
    Overflow { page: u32, body: &'a [u8] },      // 8 to CKPT_OVF_SLOTS_MAX * 8 bytes, a multiple of 8
    SegTable { chunk: u32, body: &'a [u8] },     // 32 to CKPT_SEGTAB_MAX * 32 bytes, a multiple of 32
    State(CkptState),
    End,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryError { TooShort, BadKind, BadReserved, BadLength, BadCrc, BadValue }

/// Each function appends whole entries, padding included; one `Vec<u8>` per entry.
pub(crate) fn encode_main_page(page: u32, words: &[u64; PAGE_WORDS], out: &mut VecDeque<Vec<u8>>);
/// One entry per CKPT_OVF_SLOTS_MAX slots; nothing for an empty slice.
pub(crate) fn encode_overflow(page: u32, slots: &[u64], out: &mut VecDeque<Vec<u8>>);
/// One entry per CKPT_SEGTAB_MAX table entries, ids 0, 1, 2, ...
pub(crate) fn encode_seg_table(entries: &[SegEntry], out: &mut VecDeque<Vec<u8>>);
pub(crate) fn encode_state(state: &CkptState, out: &mut VecDeque<Vec<u8>>);
pub(crate) fn encode_end(out: &mut VecDeque<Vec<u8>>);

/// The entry at `at` of a segment image and the offset after it, padding included.
/// `Ok(None)`: go to the next segment (fewer than 16 bytes left, or 16 bytes of 0).
/// Any content of `image` and any `at` is valid input.
pub(crate) fn decode_entry(image: &[u8], at: u32) -> Result<Option<(CkptEntry<'_>, u32)>, EntryError>;
/// Entry `i` of the body of a `SegTable`.
pub(crate) fn seg_entry_at(body: &[u8], i: usize) -> Result<SegEntry, EntryError>;
/// The words of a `MainPage` or `Overflow` body.
pub(crate) fn slot_words(body: &[u8]) -> impl Iterator<Item = u64> + '_;

// index.rs
impl Index {
    /// ceil(nbuckets / 64).
    pub fn main_pages(&self) -> u32;
    /// Non-empty slots in overflow buckets. O(1): a counter kept by every change.
    pub fn overflow_slots(&self) -> u64;
}
```

  - `PAGE_WORDS` of `index.rs` becomes `pub(crate)`. `ckpt_format.rs` works on the `u64` words that `export_page` and `import_page` use; it knows nothing of slots.
  - The CRC is CRC32C of header bytes 0 to 11 and the body, without `store_id` (`formats.md` section 9.1). It does not cover the padding. `decode_entry` checks in this order: kind, reserved bytes, body length of that kind and room in the image, CRC, values (state and stream codes of a table entry; `replay_off` a multiple of 8 and at least 64; `has_cache` 0 or 1). Reserved bytes that are not 0 are an error. The padding is not checked.
  - The counter behind `overflow_slots` changes in `insert`, `remove`, `remove_where`, `import_page` and `release_chain`. The unit test compares it with a full scan over a random sequence of operations.
  - **Tests, part A** (`ckpt_format.rs`): acceptance 1, with literal byte arrays written by hand from `formats.md`, not produced by the encoder; the padding, id and split rules of acceptance 10 for kinds 2 and 3; every single-bit flip in the header or the body of an encoded entry gives an error; `decode_entry` on random bytes never panics.

- **Contract, part B (writer):**

```rust
// ckpt.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CkptStep { Fill, Wait, LastWrite, Sync, SbWrite, SbSync }

/// The checkpoint being written.
#[derive(Debug)]
pub(crate) struct CkptRun {
    pub(crate) step: CkptStep,
    /// The one of a clean shutdown: `clean = 1`, `has_cache = 1`.
    pub(crate) clean: bool,
    /// Fixed at the start: `ckpt_lsn`, `replay_*`, `epoch`. The rest is set when the entry is written.
    state: CkptState,
    /// Next main page to export; `main_pages()` when all are.
    next_page: u32,
    /// Table, state and end entries are staged.
    tail_staged: bool,
    /// Encoded entries not yet in a segment, in order. Outside `ram_segs`.
    staged: VecDeque<Vec<u8>>,
    /// Segments taken so far, in chain order; the last one may still be `Reserved`.
    pub(crate) segs: Vec<SegId>,
    /// `Checkpointer::d0_bytes` when it started.
    d0_bytes_at_start: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Checkpointer {
    /// The CKPT chain the durable superblock points at, in chain order.
    pub(crate) live: Vec<SegId>,
    pub(crate) run: Option<CkptRun>,
    /// Bytes submitted to D0 since the checkpoint in effect began.
    pub(crate) d0_bytes: u64,
    /// `now.mono_ns` of the last effect, or of the opening.
    pub(crate) last_ns: u64,
    /// After a cancel: the number of free segments it left.
    retry_above: Option<u32>,
}

impl Shard {
    /// Step 4 of `run_background`.
    pub(crate) fn ckpt_tick(&mut self, now: Time, out: &mut Vec<Action>);
    /// True in step `Fill`: `ckpt_tick` can go on without waiting for an I/O.
    pub(crate) fn ckpt_pending(&self) -> bool;
    /// Starts a checkpoint; false (and counted as cancelled) when no segment can be had.
    pub(crate) fn start_ckpt(&mut self, clean: bool, now: Time, out: &mut Vec<Action>) -> bool;
    pub(crate) fn ckpt_write_done(&mut self, seg: SegId, seg_seq: u64, now: Time, out: &mut Vec<Action>);
    pub(crate) fn ckpt_synced(&mut self, now: Time, out: &mut Vec<Action>);
    pub(crate) fn ckpt_sb_written(&mut self, out: &mut Vec<Action>);
    /// The checkpoint takes effect.
    pub(crate) fn ckpt_sb_synced(&mut self, now: Time, out: &mut Vec<Action>);
    /// Writes `sb` to the place of its `sb_seq` and counts it. Used by the opening too.
    pub(crate) fn write_superblock(&mut self, sb: &Superblock, out: &mut Vec<Action>);
    /// Tells `segs` the size of the index, for `N`. O(1).
    pub(crate) fn note_index_size(&mut self);
}

// io.rs
pub enum IoPurpose { /* as before, plus */
    /// The one `Write` of CKPT segment `seg`, in its use `seg_seq`.
    CkptWrite { seg: SegId, seg_seq: u64 },
    /// The `Sync` after the last `CkptWrite`.
    CkptSync,
}

// shard.rs
pub struct Shard { /* as before, plus */
    /// The superblock in effect. None in a RAM-only shard and while Booting.
    pub(crate) sb: Option<Superblock>,
    pub(crate) ckpt: Checkpointer,
}

// commit.rs
impl D0Log {
    /// `chain_seq` the reserved segment will get.
    pub(crate) fn next_chain_seq(&self) -> u64;
}

// segtab.rs
pub struct SegMeta { /* as before, plus */
    /// `chain_seq` in its header; 0 for a segment without chain, and for one loaded from a table.
    pub chain_seq: u64,
}
impl SegTab {
    /// `N` of architecture.md section 7.2, from the size given last and the segments in use now.
    pub fn ckpt_segs_needed(&self) -> u32;
    pub(crate) fn set_index_size(&mut self, main_pages: u32, overflow_slots: u64);
    /// Number of segments the running checkpoint has taken.
    pub(crate) fn set_ckpt_held(&mut self, n: u32);
    /// `ssd_free()` plus that number: what every level from RESERVE_CLEAN up is compared with.
    pub fn ssd_free_counted(&self) -> u32;
    pub(crate) fn next_seg_seq(&self) -> u64;
    /// Copies `entry` to `fill` of an `Open` CKPT segment. False, nothing changed, when it does not fit.
    pub(crate) fn append_ckpt(&mut self, seg: SegId, entry: &[u8]) -> bool;
    /// Rewrites `next_seg` in the header of an `Open` CKPT segment whose image is `Mutable`.
    pub(crate) fn link_ckpt(&mut self, seg: SegId, next: SegId);
    /// Makes a CKPT segment `Free` from any state and drops its image. No `Write` of it is in flight.
    pub(crate) fn release_ckpt(&mut self, seg: SegId) -> bool;
    /// For a `RamHot` record with a `home`: that address and the `total_len` of the copy,
    /// from the record header, without the CRC. None for any other address.
    pub(crate) fn hot_header(&self, addr: Addr) -> Option<(Addr, u32)>;
    /// Runs of consecutive ids, in increasing order. `ids` may be in any order.
    pub(crate) fn ranges_of(ids: &[SegId]) -> Vec<(SegId, u32)>;
}
```

  - **Trigger** (in `ckpt_tick`, only in `Phase::Ready` with no run): `d0_bytes >= cfg.ckpt_d0_bytes`, or `d0_bytes > 0` and at least `ckpt_max_interval_s` seconds of `now.mono_ns` since `last_ns`. `pump_commit` adds the bytes it submits to `d0_bytes` (the same number as for `ssd_bytes_d0`). At the effect, `d0_bytes -= d0_bytes_at_start` and `last_ns = now.mono_ns`; a cancel changes neither. An idle shard asks for no `WakeAt` for the interval: the condition is looked at in the next `tick` that something else causes, as with expiry in T-5.3. Condition 4 of section 12.1 belongs to stage 7.
  - **`start_ckpt`**, in one step:
    1. Reserve the first segment (`reserve_ssd(Stream::Ckpt)`) and open it with `open_reserved(seg, 0, None, 1, now)`. If either fails: cancel.
    2. `ckpt_lsn = install.mark()`.
    3. Replay point: `install.replay_point()` if there is one. Otherwise the D0 tail: `fill` of the open segment; or offset 64 of `D0Log::reserved_seg()` when that `fill` is `SEG_SIZE` or no segment is open.
    4. `replay_chain_seq`: `SegMeta::chain_seq` of that segment, or `D0Log::next_chain_seq()` when it is the reserved one. The header in the image is no source: the image may have been evicted while the record waits for its verification read.
    5. Step `Fill`. When the trigger started it, pages are copied from the same `tick` on.
  - **`Fill`** in `ckpt_tick`, repeated until something ends it:
    1. `staged` has a front entry: `append_ckpt`. If it does not fit, close the segment (below) with more to come, and stop.
    2. Nothing staged and `next_page < main_pages()`: if this `tick` has already exported `max(1, cfg.ckpt_pages_per_tick)` pages, stop. Otherwise export one page with `export_page`, apply the three slot rules to the main slots and to the overflow slots, and stage the kind 1 entry and the kind 2 entries.
    3. Nothing staged, all pages done, `!tail_staged`: take the table snapshot, `next_lsn`, `next_seg_seq` and `wall_floor`, and stage the kind 3, 4 and 5 entries, all in this `tick`.
    4. Nothing staged and `tail_staged`: close the segment as the last one, and stop.
  - **Slot rules**, on each non-zero slot word: an SSD address: the same slot with `freq = 0`. A RAM address with `hot_header() == Some((home, len))`: `Slot::new(home, tag, class, 0, span_of(home.offset(), len - 8))`. Any other RAM address: 0. Word 7 of a bucket is not a slot and stays as `export_page` made it, so it also counts overflow slots that became 0.
  - **Table snapshot:** all SSD segments in increasing `seg_id` except `Free` ones and those of `Stream::Ckpt`. The latter are exactly `live` and `run.segs`. C entries are written with the values of that moment; with `has_cache = 0` nobody reads them.
  - **Closing a segment:** with more to come, first reserve the next one; on failure cancel; then `link_ckpt`. Always: `seal`, image from `Mutable` to `Frozen`, `len = min(SEG_SIZE, round_up(fill + 16, BLOCK))`, `flushed = len`, one `Write` of `[0, len)` as `IoBuf::Shared`, `ssd_bytes_ckpt += len`; step `Wait` or `LastWrite`.
  - **`ckpt_write_done`:** ignore a wrong `seg_seq`; `drop_image`. In `Wait`: open the reserved segment with the next `chain_seq`, step `Fill`; the entries follow in the next `tick`, so a `handle` never copies pages. In `LastWrite`: emit `Sync` (`CkptSync`), step `Sync`.
  - **`ckpt_synced`:** the new superblock is `self.sb` with `sb_seq + 1`, `clean`, `ckpt_first_seg = run.segs[0]`, `ckpt_lsn`, `epoch` and the current `wall_floor`; `write_superblock`; step `SbWrite`. **`ckpt_sb_written`:** emit `Sync` (`SbSync`); step `SbSync`.
  - **`ckpt_sb_synced`**, in this order: `self.sb` = the new superblock; `self.ckpt_lsn = state.ckpt_lsn`; release every segment of the old `live`; `live = run.segs`; `set_ckpt_held(0)`; `ckpt_count += 1` and `segs_freed`; the merged `Trim`s; `run = None`. Nothing of the old checkpoint changes before this.
  - `Shard::io_done` routes `SbWrite` and `SbSync` by `self.boot.is_some()`: to `superblock_written` and `superblock_synced` while opening, to the checkpoint otherwise.
  - **Cancel** happens only at the two reservations above, when no `Write` of this checkpoint is in flight. Release all `run.segs`, `set_ckpt_held(0)`, `ckpt_aborted += 1`, `segs_freed`, merged `Trim`s, `retry_above = Some(ssd_free())`, `run = None`. A new periodic attempt needs a trigger and either `ssd_free() > retry_above` or `ssd_free() >= ckpt_segs_needed()`; without this rule a full store would cancel and trim in every `tick`. The next start clears `retry_above`.
  - **Reserves.** `N = ceil((main_pages * 4128 + overflow_slots * 8 + in_use * 32 + 4096) / (SEG_SIZE - 64)) + 1`, computed in `u64`, with `in_use = ssd_segs() - ssd_free()`. `reserve_ckpt()` uses it in place of `CKPT_SEGS_NEEDED`, which goes away. `note_index_size` is called right before every decision that uses a level: in `start_durable`, `append_d0`, `append_cache`, `next_reclaim` and `start_ckpt`. `ssd_free_counted()` replaces `ssd_free()` in `start_durable`, in `next_reclaim`, and in `pick_ssd` for every stream but CKPT, D1 and D2; the same number goes into `free_at_alloc`. `set_ckpt_held` follows `run.segs.len()`. The gauge `segs_free` stays `ssd_free()`.
  - `N` is at least 2 now, so the levels are at least CKPT 6, CLEAN 10, DELETE 12, PUT 14, CACHE 18, `LOW_WATER` 30.
  - **INV-16 check** (`check_reserves`): comparing a C segment with the `reserve_cache()` of now would report falsely, because `N` moves. Compare with the lowest value `reserve_cache()` can have in this store (`N` with 0 overflow slots and 0 segments in use), and skip segments with `free_at_alloc == NONE_U32`. In `cache-ssd`, `N` is always 2, so the planted bug T-5.5-d is still caught.
  - `drop_image` treats CKPT like C: `flushed` counts, not `durable`. CKPT images stay outside `ram_segs` (`architecture.md` section 8.1), so the checks of RAM places skip them.
  - Between this part and T-6.3 B, a store that has written a checkpoint cannot be opened again (`start_replay` refuses it). The tests of this part do not reopen a store, and the stage branch is not used for anything else until T-6.3 B is in.
  - `testkit`: `ready_with_d0` sets `sb`. `D0Rig` looks up the purpose of a `Sync` by its `IoId` and requires "no `Write` in flight" among writes of the same kind only. `D0Rig::check` also asserts that every segment of `Stream::Ckpt` is in exactly one of `live` and `run.segs`.
  - **Existing tests that change** (more segments or new numbers, same meaning): `segtab.rs`: `reserve_levels_match_the_stage_3_values`, `low_water_is_a_part_of_the_ssd_but_at_least_a_number_of_segments`, `reserve_in_spec`; `commit.rs`: the test that ends at `reserve_clean()`; `cstream.rs`: the rigs with 15 and 16 segments and the constant `LOW`; the T-6.1 test with 12 segments; `stage3_commit.rs` (`SSD_SEGS = 16`); `stage5_admit.rs`: `ac5_small_ssd_at_reserve_cache_drops_with_no_space`. The seeds with `small_ssd_segs = 24` stay; the comment in `scenario.rs` that names `RESERVE_PUT` (10) gets the new number.
  - **Tests, part B.** `ckpt.rs` with `D0Rig`: acceptance 2 (each trigger alone, just below and at the limit; cache commands only), 3, 4, 5, 9 (replay point in an evicted segment, in the open one, at the tail, in the reserved one), 11, 12, and the rule on commits: with the `Sync` of a commit and that of a checkpoint in flight, complete them in both orders; only the commit's own `SyncDone` answers the PUT. `stage6_ckpt.rs`: 6, 7, 8 and 10, by decoding what is on the fake disk; INV-10 is checked by the disk itself. A checkpoint with two segments needs `nbuckets` of about 16 384.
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
- **Files touched:**
  - Part A: new `crates/emberkv-core/src/ckpt_load.rs` (`mod ckpt_load;` in `lib.rs`).
  - Part B: in `crates/emberkv-core/src/`: `recover.rs`, `io.rs`, `segtab.rs`, `shard.rs`, `check.rs`, `stats.rs`, `ops.rs` (names test); new `crates/emberkv-sim/tests/stage6_recover.rs`.
- **Contract, part A (reader):** pure; takes segment images, knows no `Shard` and no `Action`.

```rust
// ckpt_load.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadStep { More(SegId), Done }

/// Reads one checkpoint, segment by segment.
#[derive(Debug)]
pub(crate) struct CkptLoad { /* private */ }
impl CkptLoad {
    /// None when `sb` has no checkpoint.
    pub(crate) fn new(sb: &Superblock) -> Option<CkptLoad>;
    /// The segment to read next.
    pub(crate) fn seg(&self) -> SegId;
    /// Takes the whole image of `seg()`. On `Err`, which carries a reason, nothing has changed,
    /// and the same segment can be given again. Any content is valid input.
    pub(crate) fn add(&mut self, image: &[u8]) -> Result<LoadStep, String>;
    /// After `Done`.
    pub(crate) fn finish(self) -> Loaded;
}
#[derive(Debug)]
pub(crate) struct Loaded {
    pub index: Index,
    pub table: Vec<SegEntry>,
    pub state: CkptState,
    pub chain: Vec<SegId>,
    /// Largest `seg_seq` in the headers of the chain.
    pub max_seg_seq: u64,
}
```

  - `add` validates the whole segment first and applies it second. Header: `stream == Ckpt`, `seg_id == seg()`, `store_id` (the short one of segment headers), `chain_seq` one more than the last. Entries, with `decode_entry` from offset 64: kind 1 with pages 0, 1, 2, ... without a gap; kind 2 only after its own page, the slots of a page adding up to the sum of its eighth words; kind 3 with chunks 0, 1, 2, ... only after the last page, `seg_id` strictly increasing over all chunks and below `ssd_segs`, no `Free` entry and none of `Ckpt`, `RamNew`, `RamHot`; kind 4 once; kind 5 once, last. Every non-zero slot has an SSD address below `ssd_segs`.
  - At the end entry: the three counts equal those of the state entry, `n_main_pages == ceil(nbuckets / 64)`, `state.ckpt_lsn == sb.ckpt_lsn`, `replay_seg` is below `ssd_segs`. A segment without the end entry must name a `next_seg` below `ssd_segs`. A chain that loops fails on `chain_seq`.
  - The kind 2 entries of a page may continue in the next segment. The page is kept aside and imported when the first entry of another kind or page follows. After the last page, `index.used_slots()` must equal the number of non-zero slots read: `import_page` drops slots silently when the overflow area is at its limit, and a dropped durable slot is lost data.
  - **Tests, part A** (`ckpt_load.rs`), on images built with part A of T-6.2: acceptance 12 and 15; the list of invalid cases of 7; a page whose kind 2 entries span two segments; a small checkpoint with one bit flipped, at every position that a CRC covers, is refused, and the reader then takes the right image; random images never panic.

- **Contract, part B (recovery):**

```rust
// io.rs
pub enum BootItem { /* as before, plus */
    /// A whole CKPT segment.
    Ckpt(SegId),
}

// recover.rs
pub(crate) enum Boot { /* as before, plus */
    /// Reading the CKPT chain, one segment at a time.
    Ckpt { sb: Superblock, load: Box<CkptLoad> },
}
/// Where a replay starts (formats.md section 7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayStart { seg: SegId, off: u32, chain_seq: u64, ckpt_lsn: Lsn, epoch: u32 }
pub(crate) struct Replay { /* as before, plus */
    start: ReplayStart,
    /// Of the checkpoint; empty without one.
    table: Vec<SegEntry>,
    /// Of the state entry, or 1.
    next_seg_seq: u64,
    /// Nothing accepted yet on the warm path. Always false until T-6.4.
    warm: bool,
}

// segtab.rs
impl SegTab {
    /// Puts a segment of the checkpoint's table back: `Sealed`, no image, `flushed = durable = fill`,
    /// `first_lsn = 0`, `last_lsn` as given, the allocation fields of architecture.md section 13.5.
    /// False, nothing changed, when it is not `Free`.
    pub(crate) fn restore_entry(&mut self, e: &SegEntry, last_lsn: Lsn) -> bool;
    /// `Sealed`, stream CKPT, no image. False when it is not `Free`.
    pub(crate) fn restore_ckpt(&mut self, seg: SegId) -> bool;
}

// shard.rs
pub struct Shard { /* as before, plus */
    /// Where `check_chain` starts to count LSNs: a D0 segment, and the LSN before its first record.
    /// `(d0_first, 0)` without a checkpoint.
    pub(crate) d0_base: (SegId, Lsn),
}
```

  - **Order of the opening:** superblocks; `start_replay` checks the superblock and builds `segs`; with a checkpoint, `Boot::Ckpt` reads its chain with one 1 MiB `Read` at a time and handles one segment per `ReadDone` (this is the work limit while `Booting`); then `Boot::Replay`; then the superblock. The refusal "the store has a checkpoint, which this version cannot read" goes away.
  - **Read rule for a CKPT segment:** an error, a wrong length, or `Err` from `add`: read again once (`read_retries += 1`). Second failure: `err_read` or `err_corrupt` rises by 1, then `Fatal` with the segment id and the reason. The limit is per segment.
  - **After `Done`:** `index = loaded.index`; `wall_floor = max(wall_floor, state.wall_floor)`; `ckpt_lsn` and `install.reset(ckpt_lsn)`; `ckpt.live = chain`, each segment put into the table with `restore_ckpt`; on the crash path `index.remove_where` takes out every slot of `Class::Cache`, before the first record is replayed. The other table entries wait in `Replay::table`.
  - **Start of the replay:** without a checkpoint `ReplayStart { seg: d0_first_seg, off: 64, chain_seq: 1, ckpt_lsn: 0, epoch: 0 }`; with one, the values of the state entry. `want = ckpt_lsn + 1`, `prev_epoch = epoch`, `max_epoch` starts at the larger epoch of superblock and state entry.
  - **The replay segment.** Its header must pass `formats.md` section 7.6 with `start.chain_seq`. If it does not, even after the second read:
    - `off == 64`: legal, nothing in it ever became durable. The chain is empty (acceptance 11).
    - `off > 64`: `Fatal` (D-33).
  - **The part before `off`** (acceptance 17): walk from 64 to `off`. An invalid region is a record that does not decode, or `total_len = 0` with bytes that are not all 0 up to the end of the block (`architecture.md` section 7.4); go on at the next block. The first invalid region uses the one second read of the segment, and the walk starts again on the new buffer. What is still invalid stays as it is: no `Fatal`, no `err_corrupt`. Valid records count in `rec_total` and `max_expire` and are not applied.
  - The walk then goes on at `off`. The search of D-25 in this segment starts at the end of the last accepted record, or at `off`.
  - "No record accepted" is `want == ckpt_lsn + 1`. `settle_tail` uses `rec_total == 0` for it today, which is wrong once the part before `off` counts.
  - **Cold segments.** Slots of the checkpoint may point into D0 segments that are not in the table yet, before or after the replay segment. `Shard::candidate` already treats a segment without a table entry as cold and reads it from the disk, so verification works. `raise_live` and `lower_live` ignore such segments; the recount below makes up for it.
  - **`end_replay`:**
    1. Tail, as in `architecture.md` section 13.2 step 5. No record accepted, valid replay segment: `fill = off`, `flushed = durable = off` rounded down to `BLOCK` (0 for `off == 64`: the header block goes to disk again with the first commit); zero the image from `off`; `Open`, or `Sealed` when `off == SEG_SIZE`. Empty chain: the replay segment is `Reserved`, and the log is `D0Log::resume(<seg, 64>, None, want, start.chain_seq, epoch)`, not `D0Log::new`, which would start at LSN 1 and `chain_seq` 1.
    2. Table, in the order of section 13.5: the CKPT chain (already there); the D0 chain and its reserved segment; the D0 entries of `table` with a `seg_seq` below that of the replay segment, with `last_lsn = ckpt_lsn`; C entries only when `warm`; the rest stays `Free`. The `seg_seq` of the replay segment comes from its header, else from its table entry if that is not `Reserved`; with neither, every opened D0 entry counts as before it. Two claims on one segment: `Fatal`.
    3. One pass over the index (`for_each_slot`) counts the slots per SSD segment and sets `rec_live` of every segment in the table. A durable slot into a segment that is not a D0 segment in use: `Fatal` (INV-7); nothing has been written yet.
    4. `next_seg_seq` = the larger of the one in the state entry and the largest `seg_seq` in any header read, CKPT chain included, plus 1.
    5. `ckpt.d0_bytes` = the bytes from the replay point to the tail along the chain, so that a store that crashes often still gets its checkpoint; `ckpt.last_ns = now.mono_ns`.
    6. The superblock of the new run keeps `ckpt_first_seg` and `ckpt_lsn`. After its `Sync`: merged `Trim`s of all free segments, as today.
  - `check_chain` starts at `d0_first` as before. For the segments before `d0_base.0` it checks state, stream, header, `chain_seq`, `next_seg` and `check_synced`, not the LSNs. At `d0_base.0` the last LSN is `d0_base.1`: `first_lsn - 1` of its header, or `ckpt_lsn` when it has no valid header yet. If `d0_base.0` is the reserved segment, the end LSN is `d0_base.1`.
  - **Time counters** (D-35), from `now.mono_ns`: `recover_ckpt_us` (from `open` to the last CKPT `ReadDone`), `recover_replay_us` (from there to the start of `end_replay`), `recover_total_us` (from `open` to `Ready`).
  - **What can arrive meanwhile:** a `Request` gets `ERR_NOT_READY`; `Shutdown` is remembered; `tick` does nothing while `Booting`. There is no `Write` and no `Trim` before the superblock of `end_replay`, so a `Fatal` leaves the file as it is.
  - **Existing tests that change:** those that build a `Shard`, a `Replay` or a `SegMeta` by hand (new fields). No test asserts the refusal that goes away.
  - **Tests, part B** (`stage6_recover.rs`, on a store that made its checkpoint itself with a small `ckpt_d0_bytes`): acceptance 1 to 11, 13, 14, 16, 17 and D-33. 8 and 14 look at the segment table after the opening; 10, 11 and the third test of 17 use `SimDisk::poke`; 7 injects a bad `ReadDone` once and twice, and its list of invalid cases is in part A; 13 uses `ckpt_pages_per_tick = 1` and keys chosen by hash so that the overflow bucket moves to a later page.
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
  10. A record after the replay point is accepted only per `formats.md` section 7.6, with the initial expected LSN `ckpt_lsn + 1` and the initial `epoch` floor equal to the `epoch` in the checkpoint's state entry. Test (hand-built fake disk): at the replay point there is a record that is valid by CRC and has the right LSN, but its `epoch` is smaller than the `epoch` in the state entry; it is not accepted and not applied.
  11. The replay point points into a D0 segment that has no valid header on the disk yet (the commit containing its block 0 was lost in the crash): the chain is empty, no `Fatal`; the D0 tail is the replay point; the segment is opened anew with `chain_seq` equal to `replay_chain_seq`, and its header goes to disk with the first commit.
  12. Loading the checkpoint rebuilds the overflow area with `import_page` (declared in T-2.2): the main bucket comes from the type 1 entry with word 7 reset to 0; the overflow slots of the type 2 entries are inserted again into newly allocated overflow buckets, linked into the right chain according to the count in word 7; a slot equal to 0 in the overflow run is skipped. After loading, the overflow area has no half-finished free bucket, and `candidates` of every key gives exactly the slots that were snapshotted.
  13. A checkpoint taken while a bucket chain was changing still loads correctly. Test with `ckpt_pages_per_tick = 1`: main bucket B has the chain B, O0, O1, and durable key K is in O1; after the page of B has been copied, the only slot of O0 is removed and O0 is given to the chain of a bucket that belongs to a page not yet copied; the checkpoint takes effect, crash, reopen: GET K returns the correct value and `check_invariants` passes.
  14. When loading the segment table: `flushed = durable = fill`. A D0 segment before the replay segment (and, from stage 7, every D1 and D2 segment) has `last_lsn = ckpt_lsn` and `first_lsn = 0`. D0 segments from the replay segment onward take `first_lsn`, `last_lsn` and `fill` from the walk during replay.
  15. When reading the CKPT chain: if the number of bytes left in the segment is smaller than 16, or the next 16 bytes are all 0, move to the next segment in the chain.
  16. `next_seg_seq` after recovery is the largest of `next_seg_seq` in the state entry and the largest `seg_seq` seen in all segment headers read, plus 1.
  17. The part of the replay segment that lies before the replay point is checked before the buffer is kept as an image (`architecture.md` section 13.2 step 5). Test: the replay segment is also the segment containing the tail; its first read has one bit flipped in the value of a record that lies before the replay point and that the slot in the checkpoint still points to. The segment is read again exactly once (`read_retries` equals 1), GET of that key returns the correct value, and `check_invariants` passes. Second test: there is a real tear left over from the previous crash there; the store opens, no `Fatal`, `err_corrupt` does not increase. Third test (hand-built fake disk): that record is really corrupt on the disk; GET of that key returns `ERR_CORRUPT`, a PUT overwriting it returns `OK` and a GET after that returns the new value.
- **Invariants:** INV-1, INV-4, INV-6, INV-7, INV-8, INV-11, INV-19.
- **Review:** required.
- **Depends on:** T-6.2.

### T-6.4 Graceful shutdown and warm start

- **Goal:** `Shutdown` ends with a checkpoint that can be used for the cache class too; the next open replays nothing.
- **Read first:** `architecture.md` sections 4.2, 13.3, 13.4, 13.5; `formats.md` section 7.6; `protocol.md` section 3 (`ERR_SHUTTING_DOWN`).
- **Files touched:** new `crates/emberkv-core/src/drain.rs`; in the same directory `lib.rs`, `shard.rs`, `sched.rs`, `cstream.rs`, `recover.rs`, `segtab.rs`, `ops.rs` (tests); new `crates/emberkv-sim/tests/stage6_shutdown.rs`; `crates/emberkv-server/tests/store.rs`.
- **Contract:**

```rust
// drain.rs
/// Steps of a clean shutdown (`architecture.md` section 13.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drain {
    /// Steps 1 and 2: waiting operations, then a periodic checkpoint that is still running.
    Ops,
    /// Step 3: the open C buffers are submitted, all C `WriteDone`s are awaited.
    Cache,
    /// Step 5: the checkpoint with `clean = 1`.
    Ckpt,
}
impl Shard {
    /// Goes as far as it can without waiting. Called at the end of `handle` and of `tick`.
    pub(crate) fn drain_step(&mut self, now: Time, out: &mut Vec<Action>);
    /// True from `Drain::Cache` on: nothing evicts from RAM, reclaims, frees, trims or opens a C segment.
    pub(crate) fn cache_is_quiet(&self) -> bool;
}

// shard.rs
pub struct Shard { /* as before, plus */
    /// Some only while `Draining` in a shard with a file.
    pub(crate) drain: Option<Drain>,
}

// cstream.rs
impl Shard {
    /// Puts a `Sealed` C segment without image into `closed` and, for C0 to C6 with an expiry, into `expiry`.
    pub(crate) fn close_cache_seg(&mut self, seg: SegId);
    /// Drops a running reclaim: its segment goes back with `close_cache_seg`. Records already handled stay handled.
    pub(crate) fn abandon_reclaim(&mut self);
}
```

  - `drain_step` replaces `stop_if_drained`. A RAM-only shard stops as today: `ops.is_empty()`, then `Stopped` in the same `handle`. With a file:

| Step | Waits for | Then |
|---|---|---|
| `Ops` | `ops.is_empty()` and no `ckpt.run` | `abandon_reclaim`; `flush_cache_seg(class, false, out)` for the classes 0 to 7 that have an open buffer; go to `Cache` |
| `Cache` | `cstreams.writing.is_empty()` | `start_ckpt(true, now, out)`; go to `Ckpt`, or emit `Stopped` if it was cancelled (D-31) |
| `Ckpt` | no `ckpt.run` | `Stopped`, after the `Trim`s of the effect or of the cancel, in the same `handle` or `tick` |

  - `ops.is_empty()` means that every durable record is durable and installed (each has its operation in `ops`). New requests are refused, so no commit is in flight from then on and none starts. The replay point of the last checkpoint is therefore the D0 tail.
  - In `Ops`, steps 1 to 4 of `run_background` go on; no new periodic checkpoint starts, because its trigger needs `Phase::Ready`. From `Cache` on, `run_background` runs only step 4: `cache_is_quiet` turns off `evict_tick` and `cache_reclaim_tick`, and the `WakeAt` they ask for.
  - `abandon_reclaim`: the segment is `Sealed` and has no image, exactly what `closed` holds. The late `ReadDone` of its read finds no reclaim and is ignored, as `cache_read_done` does today. Records that eviction had copied back to RAM are only in RAM now, and slot rule 2 of the checkpoint writes them as 0, like every cache record that is only in RAM.
  - The `CkptSync` of the last checkpoint is emitted after the `WriteDone` of every C segment, so it makes them all durable (`architecture.md` section 4.1).
  - **Cancelled** (D-31): no segment for the last checkpoint, at its start or later. `Stopped` comes without a clean superblock, and the next open takes the crash path.
  - **`Shutdown` while `Booting`:** `superblock_synced` sets `Draining` and `drain = Some(Ops)`, and the `drain_step` at the end of the same `handle` goes on. A second `Shutdown` is ignored. An I/O error in any step is `Fatal`; then `Stopped` is not emitted.
  - **Warm path.** `Replay::warm` starts as: `sb.clean`, `state.has_cache`, and both superblock copies valid (D-32). While `warm`, cache slots stay. The replay runs unchanged, with the full chain rule, `next_seg` included (D-32). The first accepted record ends the warm path **before** it is applied, in one place in `walk`: `warm = false`, and `remove_where` takes out all cache slots. `end_replay` then drops the C entries, because it puts them back only when `warm`.
  - **`end_replay` when still `warm`:** `restore_entry` for every C entry (an `Open` one becomes `Sealed` like the others), then `close_cache_seg` for each.
    - `rec_live` comes from the recount of T-6.3 B, never from the entry.
    - `rec_total` comes from the entry. Reclaim needs it exact, and it is: the snapshot was taken when C was quiet.
    - A cache slot whose segment is not a restored C segment is removed. A correct shutdown leaves none; the rule is a safety net, and it runs before the recount.
    - `closed` is ordered by `seg_seq`, `expiry` by `(max_expire, seg_seq, seg)`, both rebuilt from the entries, so eviction and expiry go on in the order of the run before.
  - **`wall_floor`:** `max_expire` is absolute store time, and `wall_floor` is at least that of the state entry, so store time never runs back over an expiry. A segment that expired while the store was down is the first in `expiry` and is reclaimed in the first ticks after `Ready`. Until then GET hides its records by their own `expire_at`. No reclaim runs before `Ready`.
  - The superblock with `clean = 0` and the new epoch is the same write as after a crash (`end_replay`), synced before `Ready`. It keeps `ckpt_first_seg`, so a crash right after it takes the crash path from the same checkpoint: `clean = 0` decides, not `has_cache`.
  - `ghost`, `new_area`, `hot_area` and the open C buffers start empty, so new records go into new segments (acceptance 10).
  - `emberkv-server`: no change in the code. `sys::stop_flag` already turns `SIGTERM` into `Event::Shutdown`, and the driver runs until `Action::Stopped`. `Trim`s still waiting in the driver at `Stopped` may be lost; the next open trims all free segments again.
  - **Existing tests that change**, because `Stopped` now comes after a checkpoint on a store with a file: in `ops.rs` and `cstream.rs`, those that send `Event::Shutdown` to a `D0Rig`. They settle the I/O and then expect `Stopped`. The same holds for `stage3_recover.rs` and `stage4_verify.rs` where they send `Shutdown` to a store with a file. The RAM-only tests in `shard.rs` stay.
  - **Tests.** `drain.rs` with `D0Rig`: acceptance 1, 2 (also with a reclaim read in flight, and with a full C buffer already in `writing`), 3, 5, 11 and D-31. `stage6_shutdown.rs`: 4, 6, 7 (a crash in each `Drain` step), 9, 10, 12. Two more for 9: the first record of the second run lies in `next_seg`; and the latest copy is replaced with a valid older one, so that the rule on records is tested and not only the rule on copies. `crates/emberkv-server/tests/store.rs`: 8, next to the `SIGTERM` tests, with a cache key that has left RAM for the SSD.
- **Acceptance:**
  1. After `Shutdown`: a new request gets `ERR_SHUTTING_DOWN`; every waiting operation gets a reply before `Stopped`.
  2. Before the final checkpoint, every open buffer of stream C has been written and every `WriteDone` of theirs has arrived. From step 3 of `architecture.md` section 13.3 onward, eviction from RAM accepts no more records into stream C.
  3. The final superblock has `clean = 1`; the state entry has `has_cache = 1`.
  4. Reopen: no D0 record is replayed (`recover_replayed = 0`); a cache key that was on the SSD at shutdown returns the correct value on GET; a cache key that was only in RAM at shutdown gets `NOT_FOUND`.
  5. On the warm start path, a superblock with `clean = 0` and `epoch` increased by 1 is written and fsynced before the shard answers any request with a code other than `ERR_NOT_READY`.
  6. Graceful shutdown, reopen, then crash at once: the next open takes the crash recovery path, and every cache key is `NOT_FOUND`.
  7. A crash in the middle of a graceful shutdown (before the final superblock): the next open takes the crash recovery path, and no acknowledged durable key is lost.
  8. When `emberkv-server` receives `SIGTERM`, it shuts down gracefully and exits with code 0; an integration test checks that a cache key survives a restart.
  9. The warm start still reads the D0 segment at the replay point to build the image of the open segment. If there is a record there that is accepted under `formats.md` section 7.6, then this superblock is not the latest: the shard abandons the warm path and takes the crash recovery path. Test (hand-built fake disk): graceful shutdown, reopen, write more durable commands that are acknowledged, stop abruptly, then corrupt the latest copy of the superblock so that the store falls back to the copy with `clean = 1`; the next open must take the recovery path, and every acknowledged durable command of the second run is still present.
  10. After a warm start, the segment table matches `architecture.md` section 13.5: the stream C entries are kept as they are, and only the stream C segment that was `Open` at shutdown becomes `Sealed`. Cache records accepted afterwards go into a new segment.
  11. `Shutdown` arrives while the shard is `Booting`: it is remembered, and the shard moves to `Draining` as soon as it reaches `Ready`. `Shutdown` arrives while a periodic checkpoint is running: that checkpoint finishes, and then the graceful shutdown checkpoint runs.
  12. The warm start checks the part of the image that lies before the replay point as in T-6.3 acceptance 17. Test: flip one bit on the first read of that D0 segment; the segment is read again exactly once and GET returns the correct value.
- **Invariants:** INV-4, INV-10, INV-19, INV-20.
- **Review:** required.
- **Depends on:** T-6.3.

### T-6.5 Simulation scenarios

- **Goal:** Crash at every step of the checkpoint and of the graceful shutdown, on an index large enough that the checkpoint really copies across many `tick`s.
- **Read first:** `sim.md` sections 3, 4, 6.2, 6.3, 6.4, 6.7, 8, 10; `architecture.md` section 12.3.
- **Files touched:**
  - Part A: `crates/emberkv-sim/src/runner.rs`, `scenario.rs`; new `crates/emberkv-sim/tests/stage6_runner.rs`.
  - Part B: `crates/emberkv-core/src/check.rs`, `shard.rs` (`testkit`); `crates/emberkv-sim/src/scenario.rs`, `runner.rs`; `crates/emberkv-sim/tests/stage6_runner.rs`, `cli.rs`; new `crates/emberkv-sim/mutants/T-6.5-a.patch` to `T-6.5-g.patch`.
- **Contract, part A (runner):** works on the core of `stage/5`, where no checkpoint is ever written and `Stopped` comes without a clean superblock. There every graceful reopen loses the cache, which `sim.md` section 6.3 allows.

```rust
// scenario.rs
/// Checkpoint and shutdown modes of a scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CkptModes {
    /// `ckpt_d0_bytes`, `ckpt_max_interval_s`, `ckpt_pages_per_tick` of the shard.
    pub d0_bytes: u64, pub max_interval_s: u32, pub pages_per_tick: u32,
    /// Percent of the seeds that run with `wide_nbuckets`, so that a checkpoint has several segments.
    pub wide_pct: u8, pub wide_nbuckets: u32,
    /// Percent of the planned crashes that wait, up to `aim_wait` steps, for a `CkptPoint`.
    pub aim_pct: u8, pub aim_wait: u32,
    /// Graceful shutdowns of a seed.
    pub shutdowns_min: u32, pub shutdowns_max: u32,
    /// Percent of the shutdowns that a crash interrupts.
    pub shutdown_crash_pct: u8,
    /// Percent of the graceful reopens followed by a crash within `warm_crash_window` steps.
    pub warm_crash_pct: u8, pub warm_crash_window: u32,
}
pub struct Scenario { /* as before, plus */
    /// None in every scenario before `ckpt`: default parameters, no graceful shutdown.
    pub ckpt: Option<CkptModes>,
}

// runner.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind { Superblock, Commit, Cache, Ckpt }
/// Replaces `is_cache_write`.
fn write_kind(offset: u64, bytes: &[u8]) -> WriteKind;
/// Where an aimed crash strikes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CkptPoint { BetweenWrites, BeforeSync, SyncInFlight, AfterSync, SbWriteInFlight, SbSyncInFlight, AfterEffect }
enum Mode { /* as before, plus */
    /// `Shutdown` is sent; waiting for `Stopped`.
    Stopping,
}
```

  - `write_kind`: an offset below `SEG_BASE` is `Superblock`; at the start of a segment with a valid header the stream decides; anything else is `Commit`. Only `Commit` writes count in `batch_segs`: a CKPT write counted there looks like a commit over two segments and breaks the straddling mode. `writes_in_flight` keeps commits and superblocks, as today; CKPT writes get their own counter.
  - A `CkptPoint` is derived from what the runner sees outside `Mode::Opening`: actions and completions of kind `Ckpt` and `Superblock`. A `Sync` belongs to the checkpoint when it is emitted in the `handle` of a `WriteDone` of one of these kinds.
  - A planned crash draws, from the random stream of the crashes, whether it is aimed and at which point; after `aim_wait` steps it strikes anyway. A scenario with `ckpt: None` draws nothing new, so its digests do not change in part A.
  - **Graceful shutdown:** the runner sends no new requests, delivers `Event::Shutdown`, goes to `Stopping` and runs until `Action::Stopped`, with a bound as in `settle`. Every request must have its answer (`check_all_answered`, INV-22). Then `SimDisk::crash` drops what no `Sync` covers: everything the next run needs is durable by then, and this proves it. Then `checker.on_clean_restart()`, a new machine, `Mode::Opening { reopen: true }`, and the observation of all keys under `sim.md` section 6.3. A crash in `Stopping` is an ordinary crash with `on_crash()`.
  - A machine that stops without a clean superblock (D-31) needs no special case: section 6.3 lets a cache key be `NOT_FOUND`.
  - New fields of `RunStats`: checkpoints, checkpoints with more than one segment, shutdowns, clean reopens, crashes per `CkptPoint`, crashes in `Stopping`, crashes in the window after a clean reopen, cache keys found after a clean reopen.
  - **Tests, part A:** `write_kind` on each kind; a `Fake` machine that goes through a shutdown and a reopen; a `Fake` that never stops fails; the digests of the older scenarios over a few seeds are the same as before.
- **Contract, part B (scenario):**
  - `ckpt()`, first values, to be tuned by measurement: `..cache_ssd()` for faults, latencies and the C streams; `ram_segs = 32`, `ssd_segs = 128`, `nbuckets = 1024`, `ttl_min_s = 600`, `durable_pct = 25`, `delete_pct = 10`, 8 192 keys per class (about 16 keys a bucket, so most chains have an overflow bucket); `d0_bytes = 48 KiB`, `max_interval_s = 1`, `pages_per_tick = 1`; 1 to 4 crashes, 1 or 2 shutdowns; `wide_pct = 10`, `wide_nbuckets = 16_384`.
  - **Why `wide_nbuckets`:** with 1 024 buckets a whole checkpoint is about 150 KiB, one CKPT segment, and there is no "between the `Write`s of CKPT" to crash in. Two segments need more than 1 MiB of entries, about 254 pages. With that many buckets the keys give few overflow chains, so both kinds of seeds are needed.
  - The set of colliding tags only collides with `COLLIDE_NBUCKETS`, so `collide_tags` is off here; the older scenarios keep covering it.
  - `measure_ckpt_rates` in `stage6_runner.rs` (`#[ignore]`) prints the `RunStats` over seeds 0 to 23. A test in `cargo test` asserts over a fixed range of seeds that none of the counters above is 0, every `CkptPoint` included. The average must stay below 2 seconds a seed (`sim.md` section 7).
  - `DEFAULT_SCENARIO = "ckpt"` in the same commit. Tests that assert `cache-ssd` as the default change with it (`cache_ssd_parameters` in `scenario.rs`, `cli.rs` if it names one).
  - **INV-20** in `check.rs`, in `check_invariants` and `check_quick`: in `Phase::Ready` with a file, `shard.sb` has `clean == false` and `epoch == shard.epoch`; and among the superblock copies on disk that are valid and stable (`DiskView::is_stable`), the one with the largest `sb_seq` has the same. For this `D0Rig` puts the superblock of `ready_with_d0` on its `MemDisk`.
  - **Planted bugs**, one small change each:

| Letter | Change | `# expect:` |
|---|---|---|
| a | `ckpt_write_done` in `LastWrite` writes the superblock at once, without `CkptSync` | INV-19 |
| b | `start_ckpt` takes the `durable_lsn` of `D0Log` for `install.mark()` | INV-1, INV-11 |
| c | `end_replay` goes to `Ready` without the superblock write when `warm` | INV-20, INV-4 |
| d | `ckpt_synced` releases and trims the old `live` | INV-19 |
| e | slot rule 1 keeps the RAM address | INV-7, INV-1 |
| f | the crash path does not remove the cache slots | INV-7, INV-4 |
| g | the overflow slots of a page are exported in the `tick` after the page | INV-1, INV-7, INV-8, INV-19 |

  - `ckpt_load` refuses a slot with a RAM address, so bug e may first show as `Fatal` during a reopen, which is INV-19. `sim.md` section 10 says how to add an ID to the `# expect:` line, with an explanation in the task report.
  - **Test map:** 1: a parameters test in `scenario.rs` and the counters test; 2 and 3: the commands; 4: `check.rs` (a rig in `Ready` with `clean = 1` is INV-20) and `stage6_runner.rs` (`Fatal` after a graceful shutdown is reported as `inv=INV-19`).
- **Acceptance:**
  1. Scenario `ckpt`: `ram_segs = 32`, RAM smaller than the data; an index of 16 pages or more (`nbuckets` from 1024), a key set large enough that many buckets have an overflow chain; `ckpt_pages_per_tick = 1`; a checkpoint after every few tens of KiB of D0; slow reads, to get commands that are durable but not yet installed; bit flips on read and read errors, including during `Booting`; the cache stream on the SSD turned on with remaining lifetime from 600 seconds; a workload with DELETE and repeated PUT on the cache class, so that overflow buckets are removed and reused while a checkpoint runs; crashes aimed at each step of `architecture.md` section 12.3 (between the `Write`s of CKPT, before and after each `Sync`, in the middle of writing the superblock); graceful shutdown then reopen; a crash right after a warm start. This changes `DEFAULT_SCENARIO` to `ckpt` in the same commit (`sim.md` section 7).
  2. `emberkv-sim --seeds 0..5000 --scenario ckpt` prints `PASS 5000`.
  3. Planted bugs (`sim.md` section 10): each bug below is a patch file `crates/emberkv-sim/mutants/T-6.5-<letter>.patch` with `# scenario: ckpt` and `# seeds: 1000`; the invariants in parentheses are its `# expect:` line. `scripts/mutants.sh T-6.5` prints `MUTANTS OK 7/7`. (a) write the superblock before the checkpoint data is fsynced (INV-19); (b) take `ckpt_lsn` equal to `durable_lsn` instead of the install mark (INV-1 or INV-11); (c) the warm start does not write `clean = 0` before accepting requests (INV-20 or INV-4); (d) return the old CKPT segments before the new superblock is durable (INV-19); (e) write the slot of a hot copy with the RAM address instead of `home` (INV-7 or INV-1); (f) recovery does not remove cache-class slots when `clean = 0` (INV-7 or INV-4); (g) copy a main page and its overflow slots in two different `tick`s (INV-1, INV-7, INV-8 or INV-19).
  4. `check_invariants` adds INV-20. At each reopen (after a crash or after a graceful shutdown) `Runner` still does the two things it has done since stage 1, and the `ckpt` scenario must go through both. One: call `check_invariants` as soon as the shard reaches `Ready`, before GET of every key. Two: if the shard emits `Fatal` during the reopen, the `FAIL` line carries `inv=INV-19` in place of `inv=FATAL`, because the store must be reopenable from what is already durable (`sim.md` section 6.4 and section 7). The superblock check of INV-19 on the fake disk (`sim.md` section 3) exists since stage 3 and still runs.
- **Invariants:** INV-1, 4, 6, 7, 8, 10, 11, 13, 19, 20.
- **Review:** required.
- **Depends on:** T-6.4.

### T-6.6 H8 measurement

- **Goal:** The time from start to `Ready` after a `kill -9`.
- **Read first:** `design.md` section 6; `architecture.md` section 19.
- **Files touched:**
  - Part A: `scripts/bench.sh`; `crates/emberkv-server/src/lib.rs`, `src/store.rs` (two flags, D-34); `crates/emberkv-server/tests/store.rs`.
  - Part B: no code; the numbers go into the stage close report.
- **Contract:**

```rust
// crates/emberkv-server/src/lib.rs
pub struct StoreArgs { /* as before, plus */
    /// `--ckpt-d0-mb <n>`, 1 or more. None: CKPT_D0_BYTES.
    pub ckpt_d0_mb: Option<u64>,
    /// `--ckpt-interval-s <n>`, 1 or more. None: CKPT_MAX_INTERVAL_S.
    pub ckpt_interval_s: Option<u32>,
}
```

  - The flags belong to the `--dir` form only, like `--no-ttl-classes`. They end in `ckpt_d0_bytes` and `ckpt_max_interval_s` of `ShardConfig` and nowhere else. A product that does not fit in `u64` is a usage error.
  - **Why the flags are needed:** with the defaults (2 GiB, 600 s) the kill rounds of T-4.6, about 2 MiB and well under a second each, would never run a checkpoint, and acceptance 4 would prove nothing. The rounds run with `--ckpt-d0-mb 1 --ckpt-interval-s 1`. The test reads `ckpt_count` from `STATS` before each kill and requires that the sum over all rounds is not 0. The short version (5 rounds) in `cargo test` uses the same flags; the 200 rounds stay `#[ignore]`.
  - `scripts/bench.sh h8`. Variables: `H8_GB` (data, default 80), `H8_ROUNDS` (10), `H8_RAM_GB`, `H8_DIR` (where the temporary store goes), `H8_SEED` (printed; the random moments of the kills come from it).
    1. `format`, `run`, then `emberkv-bench fill --class durable --value-size 1024` with the number of keys that gives `H8_GB`.
    2. Load: `emberkv-bench mix --class durable --get-pct 50 --zipf 0.99 --conns 64 --value-size 1024`, closed loop, over the same keys.
    3. `kill -9` of the server's own PID at a random moment of the load; wait until it is gone.
    4. Start the server again. The clock runs from just before its start until `HELLO` is answered and a GET gets something else than `ERR_NOT_READY`.
    5. Read `STATS`: `recover_ckpt_us`, `recover_replay_us`, `recover_total_us` (D-35), `recover_replayed`, `recover_verify_reads`.
  - Output: one line a round, then `H8_MEDIAN_S=`, `H8_MAX_S=` and `CKPT_PER_D0=` (`ssd_bytes_ckpt / ssd_bytes_d0` over the load phase). "The rest" of acceptance 3 is the time measured outside minus the first two parts. The script prints no verdict. No checkpoint during the load, or a disk that is too small: `H8=INCONCLUSIVE reason=...` and exit code 3, as with `h2`.
  - Without a cleaner D0 only grows: the store must hold the data plus every overwrite of every round. The script computes this first and does not start when the disk is too small.
  - `h8` uses the `cleanup` that the script has: it stops only its own PID and removes only its own directory.
  - **Test map:** 1, 2 and 3: the script and the report; 4: `crates/emberkv-server/tests/store.rs`.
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
- **D-31 (proposed): a clean shutdown whose checkpoint finds no segment.** `architecture.md` section 13.3 does not say what happens. Recommendation: count it, stop, lose only the cache. Waiting would hang the process, because nothing frees a segment at that point. Text: "D-31: If the checkpoint of a clean shutdown is cancelled for lack of a segment, `ckpt_aborted` increases and the shard emits `Stopped`. The superblock is unchanged (`clean = 0`), so the next open recovers as after a crash: durable data is complete, the cache class is empty."
- **D-32 (proposed): when a start may be warm.** `architecture.md` section 13.4 step 2 looks for a newer record only at the replay point. If the first record of a later run did not fit into the rest of that segment, it lies at offset 64 of `next_seg`; the warm path would miss it, reuse that segment and lose acknowledged data. And a later run with cache commands only leaves no D0 record at all, but has reused C segments. Both cases need a damaged latest superblock. Recommendation: apply the whole chain rule, at the price of one more 1 MiB read, and require two valid copies. Text: "D-32: A start is warm only when both superblock copies are valid, the chosen one has `clean = 1`, its state entry has `has_cache = 1`, and the replay under `formats.md` section 7.6, `next_seg` included, accepts no record. Otherwise it is a crash recovery."
- **D-33 (proposed): the replay segment has no valid header.** `formats.md` section 7.6 ends the chain, and `architecture.md` section 13.2 step 5 then opens the segment anew. That is right for `replay_off = 64`. For a larger offset the segment held durable records when the checkpoint was made; opening it anew destroys them and hides everything after them. Recommendation: `Fatal`, as in D-25. Text: "D-33: If the header of the replay segment is still invalid after the second read and `replay_off > 64`, the open ends with `Fatal`. Only a replay point at offset 64 may have no header on disk."
- **D-34 (proposed): two flags of `emberkv-server run` for tests and measurements.** Without them T-6.6 acceptance 4 passes without a single checkpoint. Text: "D-34: `emberkv-server run --dir` takes `--ckpt-d0-mb <n>` and `--ckpt-interval-s <n>`, which set `ckpt_d0_bytes` and `ckpt_max_interval_s`. They are for tests and measurements; the defaults do not change." The list of measurement-only flags in `architecture.md` section 17 gets both.
- **D-35 (proposed): three counters for the parts of the opening time.** T-6.6 acceptance 3 asks for a split that only the core can measure. Text: "D-35: From stage 6, `architecture.md` section 19 has `recover_ckpt_us`, `recover_replay_us` and `recover_total_us` after `recover_verify_reads`: for the latest opening, the time to load the checkpoint, to replay D0, and from `open` to `Ready`, in microseconds of `mono_ns`."
- **Texts of `architecture.md` that the contracts above change or make precise.** They need the human's agreement, and the documents an edit before the task that uses them:
  - Section 7.1, `SegMeta`: add "`pub chain_seq: u64, // chain_seq in the header; 0 without a chain`". Step 2 of section 12.3 needs it when the image of the replay segment has been evicted.
  - Section 7.1, `free_at_alloc` and `reserve_at_alloc`: add "`N` changes during a run, so the checker compares a cache segment with the lowest `RESERVE_CACHE` this store can have." This only replaces a comparison that was right while `N` was 0; INV-16 itself does not change.
  - Section 12.1, condition 2: add "The condition is looked at in `tick`; an idle shard is not woken for it."
  - Section 12.3, "Cancel": add "After a cancel, a periodic checkpoint starts again only when more segments are free than the cancelled one left, or at least `N`." Without it a full store cancels in every `tick`.
  - Section 13.5, the detail on `rec_live`: replace the estimate for D0 segments with "`rec_live` of every SSD segment is counted again from the slots of the index at the end of the replay." One pass, exact, and simpler than the rule by segment.
- **Larger reserves.** `N` is at least 2 from this stage on, so `RESERVE_PUT` rises from 10 to 14 segments and the smallest `LOW_WATER` from 26 to 30. A store that was nearly full under stage 5 refuses durable PUTs earlier.
- **Long steps.** While `Booting`, the removal of cache slots, the recount and the import of one CKPT segment each run in one `handle`. While `Ready`, the snapshot of the segment table (32 bytes a segment, about 2.6 MB at 80 GB) is one `tick`. T-6.6 shows whether this matters; splitting these steps later needs no change of format.
- **A checkpoint is not read back after it is written.** Silent corruption of a CKPT segment shows only at the next open, where it is `Fatal`; see "No fallback to an older checkpoint" below.
- **No fallback to an older checkpoint.** If the latest checkpoint is corrupt, the store cannot be opened. This was accepted for the first version; to change it, open a `D-n`.

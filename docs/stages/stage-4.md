# Stage 4: The SSD read path and a real disk

Spec status: APPROVED

## Goal

Durable-class data is allowed to be larger than RAM, and the store runs on a real file. The image of a D0 segment is evicted from RAM; a GET of a cold key costs exactly one SSD read when the read is not corrupt; a durable record that is read often gets a hot copy in RAM.

## Scope

- In: cold GET, verification reads for durable commands and for D0 replay, the read-again-once rule when a read is corrupt, eviction of D0 images, the hot copy (durable class only), the rule that background work avoids locked slots, file I/O in `emberkv-uring`, `emberkv-server format` and `run` on a file, read fault injection in the simulation.
- Out: the cache stream on the SSD (cache records are still dropped when they leave RAM), checkpoint, the cleaner, multiple shards.

The counters marked "From stage 4" in the table in `architecture.md` section 19 are added in this stage, in the first task that uses them.

Two temporary limits of stage 3 are lifted in this stage.

Tests that need a fake disk live in `crates/emberkv-sim/tests/` and use `Harness`. In the acceptance items below, "hand-built fake disk" means the test writes bytes straight into the fake disk with `SimDisk::poke` (`sim.md` section 3), or feeds a `ReadDone` carrying an error into the machine itself. This is necessary because read errors injected by the simulator are transient and cannot produce two corrupt reads in a row.

Tests that loop many rounds on a real file or a real process (T-4.5 acceptance 6 and 8, T-4.6 acceptance 3) come in two versions. The short version, at most 5 rounds, runs in `cargo test`. The full-round version is a test marked `#[ignore]`, run with `cargo test --release -p <crate> -- --ignored <test name>`; its result line is pasted into the task report. `scripts/check.sh` runs before every commit, so it must not lose minutes to these loops. Later stages follow the same way.

## Tasks

Seven tasks. T-4.1, T-4.2, T-4.3, T-4.4 are done in order; T-4.5, T-4.6, T-4.7 are done in order and can run in parallel with the first group. Conventions common to this stage:

- The conventions on `pub`, on derive and on command-run criteria are the same as stage 2 (`docs/stages/stage-2.md`, the head of the section "Tasks"). A function used only inside the core is `pub(crate)`; the contract says where.
- Unit tests of the core use `D0Rig` (`shard.rs`, module `testkit`) and live in the source file. Tests that need a fake disk live in `crates/emberkv-sim/tests/stage4_*.rs` and use `Harness`.
- A task that adds a counter edits all three places in `stats.rs`: the `stats_fields!` list, the `NAMES` array of the test, the test that prints text; and the test that lists names in `ops.rs`. The order is the table order in `architecture.md` section 19. A counter is incremented in exactly one place: where `Read` is issued or where a conclusion is reached about a read.
- The counters `ssd_reads_get`, `ssd_reads_verify` and `recover_verify_reads` count every `Read` issued, including re-reads. `read_retries` counts re-reads separately. `ssd_reads_bg` is added in T-4.2 and equals 0 until stage 5.
- The core does not limit the number of `Read`s in flight: `OpTable` and `IoTable` are growing slabs. The real limits are `CONN_PENDING_MAX` per connection, `REPLAY_READS_MAX` during replay, and the queue of `Driver` (T-4.5). There is no error code for "table full".
- Two rules of `ReadDone` apply to every kind of read: an unknown `IoId` is ignored (as now); a buffer whose length differs from the requested length is treated as a corrupt record, with no read past the end of the buffer and no panic.
- After `Fatal` (`Phase::Stopped`) every event is ignored, including `ReadDone`s still in flight. During `Draining`, an operation waiting for a `Read` is still in `ops`, so `Stopped` is emitted only after they finish.
- Two temporary limits of stage 3 are lifted, so tests asserting those limits must be rewritten in the very task that lifts them. Their names are given in each task. No other test is deleted.
- Patch files of `T-2.6-*` and `T-3.5-*` that can no longer be applied after the code changes are refreshed, keeping the intent of the planted bug (`sim.md` section 10).

### T-4.1 Cold GET

- **Goal:** GET a key whose record exists only on the SSD.
- **Read first:** `architecture.md` sections 6.3, 9.1 (steps 4 to 9), 9.5, 18.
- **Files touched:** `crates/emberkv-core/src/ops.rs`, `shard.rs` (including `testkit`), `io.rs`, `segtab.rs`, `check.rs`, `stats.rs`, and `ram.rs` if the function that removes a slot is split out (all in `crates/emberkv-core/src/`); `crates/emberkv-sim/tests/stage4_get.rs`.
- **Contract:**

```rust
// io.rs
pub enum IoPurpose { /* as before */ GetRead { op: OpId } }              // the candidate and "already re-read" live in Pending::GetCold

// segtab.rs
/// The file region to read for one record: (offset, length) = (ssd_offset(seg, off / BLOCK * BLOCK), (span + 1) * BLOCK).
pub(crate) fn cold_range(addr: Addr, span: u8) -> (u64, u32);
/// The record at `addr` in a read buffer taken with `cold_range`. Any length and any content of `buf` is valid input.
pub(crate) fn decode_cold<'a>(buf: &'a [u8], addr: Addr, crc: &RecordCrc) -> Result<RecordRef<'a>, RecordError>;
impl SegTab {
    /// Drop the image of an SSD segment: `ram_used` decreases by 1, the buffer goes back to the spare pool, every other field is kept.
    /// `false`, with no change, when the segment is not on the SSD, has no image, or is not `Sealed` with `durable >= fill`.
    pub(crate) fn drop_image(&mut self, seg: SegId) -> bool;
}

// ops.rs
enum Candidate { Same { expire_at: u32 }, Other, Cold, Damaged }
impl Shard {
    fn get(&mut self, h: KeyHash, req: Request, now: Time, out: &mut Vec<Action>);  // reply at once, or leave GetCold behind
    pub(crate) fn get_read_done(&mut self, op: OpId, result: Result<AlignedBuf, IoError>, now: Time, out: &mut Vec<Action>);
}
```

  - `decode_cold` calls `record::decode` from byte `off % BLOCK` of the buffer, with `max_len = min(SEG_SIZE - off, buf.len() - off % BLOCK)`. A buffer shorter than `off % BLOCK` is `TooShort`.
  - `Candidate::Cold`: the shard has a file and the segment has no image. `Candidate::Damaged`: a **durable-class** record in the image of an SSD segment cannot be decoded. Per `architecture.md` section 18 (the row "image built from the SSD"), it is like a cold candidate that is still corrupt after being re-read, and no `Read` is issued. A `RAM_NEW` or `RAM_HOT` image that cannot be decoded is still `Other`.
  - First run (in `submit_request` or when its turn comes in the lock's queue): increment `get_durable` or `get_cache` exactly once, here. Walk all candidates in RAM first (`architecture.md` section 9.1 step 2). On a match, reply at once as in stage 3, without holding the lock. On meeting `Damaged`, increment `err_corrupt` and remember `bad_seen`. No match and no cold candidate: `ERR_CORRUPT` if `bad_seen`, otherwise `NOT_FOUND`.
  - If a cold candidate remains: hold the lock, add `Pending::GetCold { cur, reread: false, bad_seen, … }`, allocate an `IoId` with `GetRead { op }`, issue a `Read` for the **first** cold candidate in walk order, and increment `ssd_reads_get`. Each GET has at most one `Read` in flight. The length comes from the `span` of the slot.
  - `get_read_done`, in order:
    1. Error or invalid record, `reread = false`: set `reread = true`, issue the very same `Read` again, increment `read_retries` and `ssd_reads_get`. Done.
    2. Still corrupt when `reread = true`: increment `err_read` (the result is an error) or `err_corrupt` (the data is invalid), never both. Leave the slot as it is, set `bad_seen`. Go to step 4.
    3. Valid and matching both class and key: check expiry against the store clock **at this moment**. If expired, remove the slot, decrease `rec_live`, return `NOT_FOUND` (`miss_durable`). If not expired, `bump_freq`, increment `hit_ssd_durable`, return the value. End. Valid but not matching: go to step 4.
    4. Next candidate: the first cold candidate after the slot with address `cur`. If there is one, set `cur`, `reread = false`, issue a `Read`. If not, end with `ERR_CORRUPT` if `bad_seen` (no `miss_durable` increment, no hit counter increment), otherwise `NOT_FOUND` (`miss_durable`).
  - Ending: remove the operation from `ops`, emit `Reply`, **then** `release_lock`, which is the function that runs the queue. A failure of the operation never becomes `Fatal`.
  - The lock is held by the GET from the first `Read` until after `Reply`. This keeps the slot with address `cur` intact (INV-24): background work that meets a live record whose lock is held leaves it alone (`ram.rs` already does so).
  - Connection closed: `forget_conn` has set `conn = None`; the operation runs to the end, still increments `freq` and the counters, and only drops `Reply`. `Shutdown`: runs to the end and replies.
  - The hot copy (`architecture.md` section 9.1 step 8) belongs to T-4.3. In this task a cold GET only increments `freq`.
  - A cache-class GET never has a cold candidate in this stage. The code is written by `class` so that stage 5 only adds the slot-removal branch; if one is met, treat it as `Other`.
  - **`check.rs`** must be able to read segments with no image from this task on, because `D0Rig` and `Harness` check after every event:
    - `Found` owns its key (or a `Cow`), because the key may come from `DiskView::read_at`.
    - `check_slot`: for a slot of a shard that has a file, with a `Sealed` segment with no image, read `cold_range` through `DiskView`. The fast version checks the record header, `home` and the key; the full version calls `decode_cold`. A `ram_only` store, or an `Open` segment, with no image is still an INV-7 error. The `span` of the slot must equal `span_of(offset, total_len)`; a mismatch is INV-7.
    - `check_chain`: for a segment with no image, read the first 64 bytes through `DiskView` to check `seg_id`, `chain_seq`, `next_seg`; LSN continuity is taken from `SegMeta` (`first_lsn` follows the previous segment, `rec_total = last_lsn - first_lsn + 1`). A cold segment is not walked again: its content no longer changes, and all its live records have been checked through their slots. Walking again would make every seed of `cold-read` many times slower.
  - **`D0Rig`** adds `Io::Read { io, offset, len }`, completed with data from `MemDisk`; adds a way to complete a chosen I/O, and a way to feed a hand-built `ReadDone`. The condition of `Sync` changes from "no I/O in flight" to "no `Write` in flight".
  - Tests that build a cold slot: write a few durable records until the segment is closed and durable, then call `drop_image` and remove the segment from the new region queue. Acceptance 6: add by hand a durable-class hot copy, with a different key but the same (bucket, tag), to a `RAM_HOT` segment at the head of the queue, because the lock includes the class, so a cache record cannot be used.
  - Counters added in this task: `hit_ssd_durable`, `ssd_reads_get`, `read_retries`, `err_corrupt`, `err_read`.
- **Acceptance:**
  1. GET of a cold key issues exactly one `Read`, of length `(span + 1) × BLOCK`, starting at the block containing the record. `ssd_reads_get` and `hit_ssd_durable` increase by 1.
  2. A record spanning two, three or four blocks still costs one `Read`.
  3. GET of a key that does not exist but has the same tag as a cold slot: one `Read`, then `NOT_FOUND`.
  4. Two different keys with the same (bucket, tag), both cold: GET of each key returns its own value.
  5. A command on the same lock that arrives while the `Read` is pending is queued and runs in the correct order.
  6. Build the situation where background work (eviction from RAM) runs while the `Read` of a cold GET is pending, on a record with the same lock: the slot does not change until the GET replies; the segment is held back and then released at the next tick. The test places the cold slot and the record with the same lock by hand, because in this task D0 images are not yet evicted.
  7. The record read back is corrupt: the `Read` is issued again exactly once and `read_retries` increases by 1. If the re-read is sound, GET returns the correct value and `err_corrupt` does not increase. If the re-read is still corrupt (hand-built fake disk): `err_corrupt` increases by 1, the slot of that candidate is left as it is, and GET goes on to the remaining candidates; if a candidate matches the key, its value is returned; if no candidate matches, `ERR_CORRUPT` is returned. The shard keeps running.
  8. `ReadDone` carrying an error: re-read exactly once as in acceptance 7. If the re-read still fails (hand-built fake disk): `err_read` increases by 1, and GET goes on as with a corrupt record (try the remaining candidates; if none matches, `ERR_CORRUPT`).
- **Invariants:** INV-2, INV-3, INV-5, INV-22, INV-23, INV-24.
- **Review:** required.

### T-4.2 Verification reads for durable commands and for replay

- **Goal:** Durable PUT and DELETE on a cold key find the correct old version without slowing down the acknowledgement.
- **Read first:** `architecture.md` sections 6.2, 9.3, 9.4, 13.2 (steps 3, 4), 18; `formats.md` section 7.6.
- **Files touched:** `crates/emberkv-core/src/ops.rs`, `recover.rs`, `shard.rs`, `io.rs`, `segtab.rs`, `check.rs`, `stats.rs`; `crates/emberkv-sim/tests/stage4_verify.rs`, `crates/emberkv-sim/tests/stage3_recover.rs`.
- **Contract:**

```rust
// io.rs
pub enum IoPurpose { /* … */ VerifyRead { op: OpId, addr: Addr, span: u8, reread: bool } }   // architecture.md section 9.5

// ops.rs
pub enum Pending { /* … */
    Replay { probe: Probe, key: Vec<u8>, is_delete: bool, lsn: Lsn, new_addr: Addr, span: u8, verify: Verify },  // adds span
}
impl Shard {
    /// Examine the candidates of `probe` right now. Return the verification state and the cold candidates that must be read, in walk order.
    /// Immediately remove corrupt slots that must not become `found`. Emits no action.
    fn begin_verify(&mut self, probe: Probe, key: &[u8]) -> (Verify, Vec<(Addr, u8)>);
    fn submit_verify(&mut self, op: OpId, reads: &[(Addr, u8)], out: &mut Vec<Action>);
    pub(crate) fn verify_read_done(&mut self, op: OpId, addr: Addr, span: u8, reread: bool,
                                   result: Result<AlignedBuf, IoError>, now: Time, out: &mut Vec<Action>);
}
```

  - **The new order of `start_durable`** (`architecture.md` section 9.3): (1) the SSD threshold; (2) for PUT where no candidate in RAM matches, check `index_has_room`; (3) urgent eviction if a RAM segment is needed; (4) take the lock; (5) append to D0, and if that fails release the lock and return `ERR_FULL`; (6) `begin_verify`; (7) add `WriteDur`, add to `committing`; (8) `submit_verify`. Step 6 must come after step 3: from T-4.3, urgent eviction changes the addresses of slots, and an `old` found earlier would be stale. Step 2 is a cautious check: if the index is full and the old version is cold, the command still gets `ERR_FULL`, because we do not yet know whether the old version really exists.
  - The verification `Read` is issued in the same `handle` call as the append, that is, before or at the same time as the `Write` of the commit (acceptance 1).
  - `begin_verify`: if a candidate in RAM matches the key, then `Verify::Done { old }` and **no `Read` is issued** (INV-8: each key has at most one slot, so a cold candidate cannot be this key). If none matches: `found` is the first `Damaged` candidate (if any), and each `Damaged` increments `err_corrupt`; `waiting` is the number of cold candidates, and if it is 0 then `Done { old: found }`.
  - `verify_read_done`:
    1. Corrupt and `reread = false`: issue `Read` again with `reread = true`, increment `read_retries` and the read counter. `waiting` does not change. Done.
    2. Valid, matches the key: if `found` is empty then `found = addr`. If `found` is already set, it is certainly a corrupt candidate (by INV-8): remove its slot at once, then `found = addr`.
    3. Still corrupt after the re-read: increment `err_read` or `err_corrupt`. If `found` is empty then `found = addr`; otherwise remove the slot `addr` at once (`architecture.md` section 9.3, the last three rules).
    4. Valid, no match: do nothing.
    5. Decrease `waiting`. At 0, `verify = Done { old: found }`, then call `finish_durable` (command) or the finishing part of `Replay`.
  - Removing slots here is allowed because the operation holds the lock (`architecture.md` section 6.3). Every removal decreases `rec_live`.
  - `finish_durable` keeps the two conditions `committed` and `Done`; whichever arrives later calls it. A command waiting for a `Read` does not block the commands after it in `committing`: `complete_durable` takes it out, sets `committed` and moves on. A command on a different key can therefore be answered before a command with a smaller LSN; that is valid.
  - The lock is held from step 4 until after `Reply`. Connection closed and `Shutdown`: as in T-4.1. A read error never makes a command fail: the command still returns `OK`. A failed `Write` or `Sync` is `Fatal` as before, even when a `Read` is still in flight.
  - **D0 replay** (`recover.rs`, `architecture.md` section 13.2 steps 3, 4):
    - For each accepted record: update the counters, `replayed`, `want` as now, then compute the lock. If the lock is held, the walk **stops before that record**, and continues when the lock is released. The record is not put in the lock's queue.
    - Lock free: `begin_verify`. If `Done`, install at once, without holding the lock. If something must still be read, hold the lock, add `Pending::Replay`, issue the `Read`s.
    - Before issuing: if the number of verification `Read`s in flight plus the number needed is greater than `REPLAY_READS_MAX`, also stop before that record. The number needed is the number of cold candidates, or 0 when a candidate in RAM matches the key. This must be examined **before** updating the counters and before calling `begin_verify`, because that function may remove slots. When no `Read` is in flight, it is always issued, so that a very long bucket chain does not hang recovery.
    - Stopping means putting `Replay` back into `self.boot` with the flag `paused`; `at` points to the record not yet applied. Each `verify_read_done` on a `Pending::Replay`: update, install if done, release the lock, then if `paused` call the walk loop again. The `Read` of the next segment and the verification `Read` may be in flight together; whichever `ReadDone` arrives first is fine.
    - `Replay::reread` is only about the segment being walked, not about verification reads.
    - A delete record or an expired record: `new` is absent, only the old version is removed. If `old` equals the new address exactly, nothing changes.
    - `IndexFull` at install is `Fatal` as now (D-22).
    - End of chain: **wait for every `Pending::Replay` to finish and only then** run `end_replay` (step 8: "when every accepted record has been installed"). A sign of data loss (D-25) is `Fatal` at once, without waiting: nothing has been written yet.
  - **Images during replay:** the segment accepted last keeps its image and counts toward `ram_segs`. When the next segment is accepted into the chain: call `drop_image` for the previous segment **and then** `restore_d0` for the new segment; if either returns `false` it is a programming error and calls `fail`. The buffer being read (`held`) is outside the budget; there is never more than one image plus one buffer. After opening, only the segment containing the tail still has an image. A cold segment of the chain does not enter `d0_closing` and does not enter the new region queue; `d0_closing` at this point holds only the last segment, and only when it is already `Sealed` (the tail falls exactly at `SEG_SIZE`).
  - The `Fatal` "ram_segs … is too small" is gone. Rewrite `too_little_ram_is_fatal` of `stage3_recover.rs`: a store whose D0 chain is longer than `ram_segs` still opens and GET returns every key. Other tests in that file that assume every segment has an image are fixed in the image-checking part, keeping the data-checking part.
  - Counters at start-up (`architecture.md` sections 13.2, 18): each re-read of the superblock or of a D0 segment increments `read_retries`. A superblock that is still corrupt after the re-read increments `err_read` or `err_corrupt`. A D0 segment never increments `err_corrupt`. A verification `Read` during replay increments only `recover_verify_reads`, not `ssd_reads_verify`.
  - `check_waiting_writes` accepts `Verify::Pending`. Counters added: `ssd_reads_verify`, `ssd_reads_bg`, `recover_verify_reads`.
  - Tests required beyond the acceptance: the three `ReadDone`s of one PUT arrive in every order, with one corrupt candidate and one matching; two consecutive records of the same key during replay where the `Read` of the first arrives very late; a crash while the verification `Read` of a replay is still pending, then reopen.
- **Acceptance:**
  1. A durable PUT overwriting a cold key: the verification `Read` is issued before the commit finishes; `Reply` arrives after both `SyncDone` and `ReadDone`. `ssd_reads_verify` increases by 1.
  2. After that command only one slot remains for the key, pointing to the new record.
  3. A durable PUT of a new key that has the same tag as another cold durable key: after the command, both keys can be fetched with GET.
  4. A durable DELETE of a cold key: its slot is removed; the key with the same tag is not affected.
  5. D0 replay on a store whose images have been dropped: the number of simultaneous verification `Read`s does not exceed `REPLAY_READS_MAX`; the result is the same as when everything is in RAM; `recover_verify_reads` equals the number of verification reads issued.
  6. A verification read yields a corrupt record or a `ReadDone` carrying an error: re-read exactly once, `read_retries` increases by 1. If the re-read is sound, verification goes on as usual. If the re-read is still corrupt (hand-built fake disk): `err_corrupt` increases by 1 and the command still returns `OK`. If no candidate matches the key, that candidate is treated as the old version of the key: after the command no slot points to it. If another candidate matches, its slot stays unchanged (D-27). Either way the key has exactly one slot (PUT) or no slot (DELETE). The same rule applies to verification reads during D0 replay.
  7. Every read at start-up (superblock, D0 segment) follows the read-again-once rule. Test: the first read of a D0 segment in the middle of the chain returns a buffer with one bit flipped; after opening finishes, every acknowledged command is still present and `read_retries` equals 1. A `ReadDone` of a D0 segment that still carries an error after the re-read: `Fatal`. A record that is still invalid after the re-read is handled per `formats.md` section 7.6. A superblock that is still corrupt after the re-read: use the other one; if both are corrupt, `Fatal`.
- **Invariants:** INV-1, INV-6, INV-8, INV-18, INV-24.
- **Review:** required.
- **Depends on:** T-4.1.

### T-4.3 Evicting D0 images and the hot copy

- **Goal:** RAM keeps only recent D0 images and the records that are being read.
- **Read first:** `architecture.md` sections 6.3, 8.1, 8.3 (D0 image table), 8.4, 9.1 (step 8), 9.3 (step 4), 10.3; `formats.md` section 6 (`home`); `sim.md` section 6.4; `invariants.md` INV-7, INV-8, INV-9, INV-24.
- **Files touched:** `crates/emberkv-core/src/ram.rs`, `ops.rs`, `segtab.rs`, `check.rs`, `record.rs` (if the tolerant walk function is added there), `recover.rs` (only if `install` changes its signature), `shard.rs`; `crates/emberkv-sim/tests/stage4_evict.rs`.
- **Contract:**

```rust
// ops.rs: the only place that removes or changes the address of a slot whose old record goes away
impl Shard {
    /// The `home` address when the record at `addr` is a hot copy in RAM.
    pub(crate) fn home_of(&self, addr: Addr) -> Option<Addr>;
    /// Remove the slot of `probe` at `addr`; decrease rec_live of the segment containing `addr`, and of the segment containing `home` if it is a hot copy.
    pub(crate) fn unlink(&mut self, probe: Probe, addr: Addr);
}

// ram.rs
/// The fields of a record, copied out of an image or a read buffer before `segs` is modified. `data` is the key and then the value.
pub(crate) struct OwnedRec { pub lsn: Lsn, pub epoch: u32, pub expire_at: u32, pub class: Class, pub home: Option<Addr>,
                             pub key_len: usize, pub data: Vec<u8> }   // `data` is taken from and returned to `copy_buf`
impl Shard {
    /// Copy `rec`, which has the slot of `probe` at `addr`, into the hot region. The `home` of the destination record is set in `rec` by the caller.
    /// `false`, with no slot changed, when there is no `RAM_HOT` segment.
    pub(crate) fn copy_to_hot(&mut self, probe: Probe, addr: Addr, rec: &OwnedRec, freq: u8, now: Time) -> bool;
    /// Drop the image of a segment whose walk is finished: `free_ram` for a RAM segment, `drop_image` for a D0 segment.
    fn release_image(&mut self, seg: SegId);
}
```

  - **`rec_live` of a D0 segment** (`architecture.md` section 7.1) counts records that a slot points to directly, or whose hot copy a slot points to. Consequences:

| Step | Source segment | Destination segment |
|---|---|---|
| D0 or cold read to a hot copy | D0: unchanged | `RAM_HOT`: increases by 1 |
| Hot copy to another `RAM_HOT` | old `RAM_HOT`: decreases by 1 | new `RAM_HOT`: increases by 1; D0 unchanged |
| Hot copy back to `home` | `RAM_HOT`: decreases by 1 | D0: unchanged |
| Slot removed, or overwritten by a durable PUT, when the slot points to a hot copy | `RAM_HOT`: decreases by 1 | D0 containing `home`: decreases by 1 |

  - Every place that removes a slot by calling `index.remove` plus `lower_live` (expired GET, `drop_slot`, `install`, T-4.2) moves to `unlink`; the branch of `install` that replaces a slot also decreases the segment of `home`. `home` must be read before the slot or the image changes.
  - **New region queue:** `evictable` no longer filters out D0, and `next_area` uses the real lengths of the two queues. The quota and `pick_area` do not change.
  - **Evicting a D0 image** (`architecture.md` section 8.3, the second table):
    - Tolerant walk: from offset 64 to `fill`; on an invalid record, padding or a torn region, jump to the next multiple of `BLOCK`. Each jump also costs one unit of budget.
    - Never call `sweep_segment` or `clear_addr` for a D0 segment, even if the number of records visited differs from `rec_total`. A slot that points to an unreadable record is kept as it is: after the image is dropped it is a cold slot, and GET handles it per `architecture.md` section 18.
    - Live, lock held: leave it, the segment goes into `parked`. Live and `freq >= HOT_ENTRY_FREQ`: copy it as a hot copy, `ram_to_hot` increases by 1. Otherwise: do nothing, even if it has expired; `ram_drop_expired` and `ram_drop_cold` do not increase.
    - When no record is left behind: `drop_image`. Do not call `free_ram`, do not issue a `Write`, the segment stays `Sealed`. Every place that currently calls `free_ram` at the end of a walk (`settle`, `recheck_one`) goes through `release_image`.
    - Only a segment that is `Sealed` and fully durable enters the queue (`queue_durable_d0` guarantees this), so dropping the image loses no data (INV-18).
  - **`copy_to_hot`** takes its source from an image or a read buffer. The destination record has the same `lsn`, `epoch`, `expire_at` as the source. The `home` of the destination: if the source is already a hot copy, keep its `home`; if the source is in an SSD segment, it is the source address; a cache record has none. The `span` of the slot is computed from the new `total_len` (8 bytes longer when there is a `home`). No `RAM_HOT` segment: return `false`, change nothing.
  - **Evicting the hot region** (`architecture.md` section 8.4), for a hot copy that is still live with a free lock, in order: if expired, `unlink` and `ram_drop_expired`; if `freq >= HOT_KEEP_FREQ` and it can be copied, `freq` decreases by 1; otherwise go back to `home`: `index.replace(probe, addr, home, span_of(home.offset(), total_len - 8))`, `set_freq` 0, decrease `rec_live` of `RAM_HOT`. Going back to `home` writes nothing into the filter and increments no counter.
  - A cache record with `freq = 1`, or leaving the hot region, is still dropped as in stage 2, even if the store has an SSD: stream C belongs to stage 5.
  - **Cold GET step 8:** after `bump_freq`, if `freq >= HOT_ENTRY_FREQ`, copy from the read buffer with `home = cur`, `freq` equal to 1. The value in the reply is taken from the read buffer, whether or not the copy succeeded. Do not increment `ram_to_hot` (that counter is only for records leaving the new region). Do not evict urgently to make room. Do this before `release_lock`.
  - **Urgent eviction** (`urgent_victim`, `evict_urgent`) now also chooses D0 images. A segment with a locked record is skipped, and the next segment is tried; `walk_blocked` uses the same tolerant walk for D0 and does not treat "missing records" as a reason to scan. No segment available: `ERR_FULL`, leaving no trace.
  - Collisions with background work on the same slot, considered by lock: a cold GET and a durable command hold the lock, so background work leaves the record alone; the lock's queue runs only after the slot has been changed within the same `handle`. Background work never holds a lock across two calls, because in this stage it issues no `Read`.
  - `tick` does not run background work during `Booting` (already correct). While a `parked` segment remains, `WakeAt` is still emitted as in stage 2.
  - **`check.rs`** adds:
    - INV-9: a slot that points to a hot copy has its `home` in an SSD segment that is in use, not `Free`, `Reserved` or `PendingFree`; the record there is valid, with the same class, key and LSN, and has no copy flag.
    - INV-18 for a slot that points to a hot copy is checked at `home`, with length `total_len - 8`.
    - INV-24: for each operation holding a lock, `cur` of `GetCold`, and `found` and `old` of `Verify` (both `WriteDur` and `Replay`) must still have a slot pointing exactly at them, belonging to that very lock.
    - `rec_live` is not checked by `check`: `invariants.md` allows it to be an estimate. The table above is covered by unit tests.
    - The list of allowed streams for the walk pointer, `parked` and the new region queue (`EVICTED`, `ram_places`) gains `D0`.
  - Rewrite the three stage 3 tests that assert the old limit: `durable_d0_images_wait_in_the_new_area_and_are_never_evicted`, `a_new_area_of_d0_images_only_is_empty_for_eviction`, `ram_full_of_d0_images_refuses_only_writes_that_need_a_segment` (now an `ERR_FULL` due to RAM happens only when every segment has a locked record or is not yet durable).
  - Acceptance 6 runs with `Harness` on a store large enough not to touch `RESERVE_PUT`; the test also has a version that does not call `tick` between commands, to force urgent eviction.
- **Acceptance:**
  1. A fully durable D0 segment enters the new region queue; when evicted, its image is dropped and no `Write` is issued.
  2. A live record in an evicted image with `freq >= 2` is copied as a hot copy with the correct `home`; the slot points to the copy, `freq` equals 1.
  3. A cold durable key with `freq = 0` is fetched with GET twice: the second time creates a hot copy; the third time issues no `Read`.
  4. A hot copy that is no longer read is evicted: the slot points back to `home`; the next GET issues one `Read` and returns the correct value.
  5. A durable PUT overwriting a key that has a hot copy: the slot points to the new record; `rec_live` of the original segment decreases.
  6. Write durable data 10 times the size of RAM: no `ERR_FULL` due to RAM; `check_invariants` passes throughout.
  7. When a slot is pointed back to `home`, the `span` of the slot is recomputed for the original: `span_of(offset of home, total_len of the hot copy − 8)`. Two tests. An original at offset 8,096 of length 96 bytes has a hot copy of length 104 bytes: after the copy is evicted, the slot has `span` 0 and GET issues a `Read` of 4,096 bytes. An original at offset 4,000 of length 200 bytes has a hot copy at offset 64: after the copy is evicted, the slot has `span` 1.
  8. When eviction from RAM meets a live record whose lock is held, it leaves the record behind; the segment is not released and is examined again at the next tick. Test: a durable DELETE waiting for its commit on a key that has a hot copy with `freq = 0` at the head of the hot region queue; `tick` does not point the slot back to `home`; after `SyncDone` the slot is removed and GET returns `NOT_FOUND`; the segment is released at the tick after that. Urgent eviction inside `handle` skips a segment that still has a locked record and tries the next segment in the queue; if no segment can be released, the command gets `ERR_FULL`.
  9. When no RAM segment can be allocated for the hot region, the record is handled as if it had `freq = 0`: an evicted D0 image creates no hot copy; a hot copy being evicted sends its slot back to `home`; a cold GET creates no hot copy and still returns the correct value.
  10. `check_invariants` adds INV-9 and INV-24; INV-7 and INV-8 read cold records through `DiskView`.
- **Invariants:** INV-7, INV-8, INV-9, INV-15, INV-18, INV-24.
- **Review:** required.
- **Depends on:** T-4.2.

### T-4.4 Read faults in the simulator

- **Goal:** The simulation covers the cold read path and its faults.
- **Read first:** `sim.md` sections 3, 4, 6.7, 8, 10.
- **Files touched:** `crates/emberkv-sim/src/scenario.rs`, `runner.rs`, `cli.rs` (tests that use the default scenario), `workload.rs` (only if a new way to pick keys is needed); `crates/emberkv-sim/tests/stage4_runner.rs`; the tests that assert `DEFAULT_SCENARIO` is `durable-basic`: `tests/stage2_check.rs`, `tests/stage3_runner.rs`, the unit tests of `scenario.rs`; `crates/emberkv-sim/mutants/T-4.4-a.patch` to `T-4.4-e.patch`.
- **Contract:**

```rust
// scenario.rs
pub struct Scenario { /* … */
    pub read_flip: Chance,             // flip one bit of the returned buffer
    pub read_err: Chance,              // ReadDone carries IoError::Os(EIO)
    pub read_slow: Chance,             // latency is drawn from the range below instead of the normal range
    pub slow_lat_min_ns: u64,
    pub slow_lat_max_ns: u64,
}

// runner.rs (private)
enum ReadFault { None, Flip { bit: u64 }, Err }
// Ev::ReadDone { io, offset, len, fault: ReadFault }
// Runner: read_rng: Rng, read_blocks: BTreeSet<u64>
```

  - Every existing scenario sets the three probabilities to `Chance::NEVER`. `read_rng` is a new branch of the root random stream, taken **after** `fault_rng`, and is drawn from only when the corresponding probability is not 0. This way the digests of the seeds of old scenarios do not change because of this task.
  - The fate of a `Read` is chosen **at submission** (`sim.md` section 4): if no block of the read region is in `read_blocks`, draw a fault (try `read_err` first, then `read_flip`), then add every block of the region to `read_blocks`, whether or not there was a fault. A slow read is drawn independently and applies to every `Read`. Data is taken from the fake disk at completion, and only then is the bit flipped.
  - A block leaves `read_blocks` when: a `Write` covering it completes; a `Trim` covering it, including `trim_noop`; a crash (the whole set is cleared). A read through `DiskView` does not touch this set.
  - Faults are injected on every `Read` of the machine, including during `Booting` and during observation after a reopen. The trace records the `offset`, `len` and fault of the `Read` that was corrupted.
  - Replay reads whole D0 segments, so after a crash those blocks have already been "read"; faults on GET and on verification reads fall only on segments written since the most recent open. The probability must therefore be fairly high.
  - **Starting parameters of `cold-read`** (adjust according to measurements, record the measurements in a comment as for `durable-basic`):

| Parameter | Starting value |
|---|---|
| `ram_segs`, `ssd_segs`, `nbuckets` | 32, 256, `COLLIDE_NBUCKETS` |
| `steps`, `check_every` | 60,000, 256 |
| `durable_pct`, `get_pct`, `put_pct`, `delete_pct` | 60, 45, 45, 8 |
| value | 2 to 8 KiB, 10% short |
| keys per class | at most 2,048; `collide_tags = true` |
| `hot` | `Some`, about 50% of seeds, `recent` smaller than the number of keys |
| `read_flip`, `read_err`, `read_slow` | 1/20, 1/40, 1/20; slow from 1 to 5 ms |
| `durable` | 1 to 3 crashes; `small_ssd_pct = 0`, `heavy_pct = 0`; other fields as in `durable-basic` |
| `trim_noop`, `crash` | 1/2, `NEVER` |

  - A measurement test in `stage4_runner.rs`, in the way `stage3_runner.rs` does it, runs 100 seeds and asserts that each of the following is present in most seeds: total bytes written into RAM images (D0 plus cache) at least three times `ram_segs` segments; `ssd_reads_get`, `ssd_reads_verify`, `recover_verify_reads`, `read_retries` greater than 0; a hot copy is created; a hot copy goes back to `home`; there are read faults during `Booting` and during `Ready`; the durable class does not touch `RESERVE_PUT`. The number of steps is increased until the RAM wrap-around condition is met.
  - Time target: no more than 1 second for a seed in the release build, counting the doubled run. (Measured: about 1.6 seconds for one run, so the target is missed; three RAM wrap-arounds need 200,000 steps. It is below the 2 seconds of `sim.md` section 10, so the seed counts of the gate stay.) If exceeded, reduce the work in `check` first, and only then reduce the value size; do not reduce the number of RAM wrap-arounds.
  - `DEFAULT_SCENARIO` changes to `cold-read` in the same commit, together with the `SCENARIOS` list and the tests named under "Files touched".
  - **Planted bugs.** The first three lines of each file: `# scenario: cold-read`, `# seeds: 1000`, and the `# expect:` line below.

| File | What it changes | `# expect:` |
|---|---|---|
| `T-4.4-a` | `get_read_done` treats every valid record as matching the key | `INV-2` |
| `T-4.4-b` | `get_read_done` decodes without checking the CRC, and does not re-read because of a wrong CRC | `INV-2, INV-3, INV-5` |
| `T-4.4-c` | evicting a hot copy with `freq = 0` drops the segment without changing the slot | `INV-7, INV-3, INV-6` |
| `T-4.4-d` | `inspect` does not return `Held`: a record whose lock is held is handled as usual | `INV-24, INV-7, INV-8, INV-3, INV-6` |
| `T-4.4-e` | every kind of read: a first corrupt read is treated as already re-read | `INV-23, INV-3, INV-1, INV-6, INV-19` |

  - A planted bug not caught in 1,000 seeds: adjust the scenario parameters, do not loosen the `# expect:` line. Caught with a different ID or with `PANIC`: stop and report.
- **Acceptance:**
  1. Scenario `cold-read`: `ram_segs = 32`, durable data larger than RAM (values mostly 2 to 8 KiB, enough steps per seed for RAM to wrap around at least three times), bit flips on read, read errors, slow reads, crashes, with a mode that forces tag collisions. Read faults are transient (`sim.md` section 4) and are injected on every read, including while the shard is `Booting`. This changes `DEFAULT_SCENARIO` to `cold-read` in the same commit (`sim.md` section 7).
  2. `emberkv-sim --seeds 0..5000 --scenario cold-read` prints `PASS 5000`.
  3. Planted bugs (`sim.md` section 10): each bug below is a patch file `crates/emberkv-sim/mutants/T-4.4-<letter>.patch` with `# scenario: cold-read` and `# seeds: 1000`; the invariants in parentheses are its `# expect:` line. `scripts/mutants.sh T-4.4` prints `MUTANTS OK 5/5`. (a) cold GET does not compare the key (INV-2); (b) drop the CRC check of the record in the read of a cold GET (INV-2, INV-3 or INV-5); (c) evict a hot copy without pointing the slot back to `home` (INV-7, INV-3 or INV-6); (d) eviction from RAM does not skip a record whose lock is held (INV-24, INV-7, INV-8, INV-3 or INV-6); (e) no re-read after a corrupt read (INV-23, INV-3, INV-1, INV-6 or INV-19).
  4. The shard never returns `ERR_CORRUPT` in the simulation, even in seeds with bit flips and read errors: the re-read always succeeds, and the model reports INV-23 if it meets this code (`sim.md` section 6.7). The branch "still corrupt after the re-read" is covered by the tests with a hand-built fake disk in T-4.1 and T-4.2.
- **Invariants:** INV-1, 2, 3, 7, 8, 9, 13, 23, 24.
- **Review:** required.
- **Depends on:** T-4.3.

### T-4.5 File I/O in the io_uring layer

- **Goal:** `Read`, `Write`, `Sync`, `Trim` run on a real file with `O_DIRECT`.
- **Read first:** `architecture.md` sections 3 (the `unsafe` boundary, module `emberkv_uring::sys`), 4.1 (the conventions of `Read`, `Write`, `Sync`), 16.
- **Files touched:** `crates/emberkv-uring/src/driver.rs`, `sys.rs`, `lib.rs`, new file `src/file.rs`; `crates/emberkv-uring/tests/file.rs`; `conn.rs` and `tests/flow.rs` for the connection-close test. Do not change `tests/net.rs` and `tests/signal.rs`.
- **Contract:**

```rust
// driver.rs
impl<M: Machine> Driver<M> {
    pub fn new(machine: M, listen: SocketAddr, hello: Hello) -> io::Result<Self>;       // as before: no file
    /// `open` is called exactly once, on this thread, after the ring and the file are ready; the actions it emits
    /// are performed at once. A `Fatal` inside it becomes `Err`.
    pub fn with_file(listener: TcpListener, hello: Hello, file: File,
                     open: impl FnOnce(Time, &mut Vec<Action>) -> M) -> io::Result<Self>;
}

// file.rs: pure functions and bookkeeping, submits no commands
pub(crate) fn read_result(res: i32, want: u32) -> Result<(), IoError>;    // < 0: Os(-res); not want: ShortRead
pub(crate) fn write_result(res: i32, want: u32) -> Result<(), IoError>;   // < 0: Os(-res); not want, including 0: Os(EIO)
pub(crate) fn sync_result(res: i32) -> Result<(), IoError>;               // < 0: Os(-res)
pub(crate) enum FileOp { Read { io: IoId, offset: u64, buf: AlignedBuf }, Write { io: IoId, offset: u64, buf: IoBuf },
                         Sync { io: IoId }, Trim { offset: u64, len: u64 } }
pub(crate) const FILE_OPS_MAX: usize = 512;             // Read, Write, Sync in the kernel
pub(crate) const TRIM_OPS_MAX: usize = 4;               // Trim chunks in the kernel
pub(crate) const TRIM_CHUNK: u64 = 64 << 20;

// sys.rs
/// O_RDWR | O_DIRECT | O_CLOEXEC. EINVAL: reopen without O_DIRECT if `allow_buffered`, otherwise an error that mentions "O_DIRECT".
pub fn open_shard_file(path: &Path, allow_buffered: bool) -> io::Result<File>;
fn open_direct_or<F>(allow_buffered: bool, open: impl FnMut(i32) -> io::Result<F>) -> io::Result<F>;  // argument: extra flags
pub fn allocate(file: &File, len: u64) -> io::Result<()>;                 // fallocate mode 0; on EINTR call again
```

  - **`user_data`:** `IoId` uses all 64 bits, so it does not fit in the 56 bits that remain. `Driver` issues its own sequence number for each file command (increasing, below 2^56), packs it with a new `Kind` (`Read = 5`, `Write = 6`, `Sync = 7`, `Trim = 8`), and keeps a table `sequence number → FileOp`. `IoId` lives in the table.
  - **Buffer lifetime** (`architecture.md` section 16): `FileOp` owns the buffer (`AlignedBuf`, or `IoBuf` with its `Rc`) from before submission until its completion has been taken off the ring. An entry leaves the table only in `complete`. `AlignedBuf` lives on the heap, so moving an entry in the table does not move the buffer. Do not borrow, read or modify the buffer while the command is in the kernel. Each submission site has a `// SAFETY:` comment stating all these points, following the pattern of `arm_recv`.
  - **Alignment:** before submission, `offset`, the length and (for `Write`) the start address of the window must be divisible by `BLOCK`, the length must be greater than 0, and a `Shared` window must lie inside the buffer. A violation is a core error: `run` returns `Err`. A read buffer is allocated with `AlignedBuf::zeroed`; if it cannot be allocated, `Err`.
  - **Submission:** `Read`, `Write`, `Sync` go into one FIFO queue in action order, and are submitted in that order while the number of commands in the kernel is below `FILE_OPS_MAX`. The queue has no length limit: with 10,000 `Read`s the excess waits in the queue. When the ring's submission queue is full and `submit` returns a transient error (`EBUSY`, `EAGAIN`, `EINTR`), leave the rest for the next round; do not return `Err`, do not spin in place. The main loop calls submission after `perform_actions` and after each `reap`.
  - **`Trim`:** cut into chunks of at most `TRIM_CHUNK` in a separate queue, with at most `TRIM_OPS_MAX` chunks in the kernel, so that one large `Trim` at store open does not take the place of `Read`s. The command is `Fallocate` with `FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE`. The result is ignored and produces no event.
  - **A `Write` that touches a `Trim`:** a `Write` whose region intersects a `Trim` chunk issued **before** it that has not completed (in the kernel or still in the queue) is set aside, and is submitted when the last chunk it intersects is done, whether it succeeded or failed. The chunk it waits for is moved ahead of every chunk that has no `Write` waiting, but behind chunks that already had a `Write` waiting earlier: the chunk waited for longest is submitted first, so new `Write`s do not keep overtaking an old `Write`. Later commands may overtake it: the core issues `Sync` only after it has every `WriteDone`, so no command depends on that order. A `Read` does not have to wait for a `Trim`. This layer does not hold a `Trim` back: the machine must not issue a `Trim` on a region that still has its own incomplete I/O.
  - **Results:** through the three pure functions above. `Driver` does not retry any file command: re-reading is the core's job; if a `Write` or `Sync` fails, the core emits `Fatal` and `run` returns `Err` (D-15). `Sync` is `Fsync` with the flag `DATASYNC`. A `Sync` that completes after the machine is `Stopped` produces no event.
  - **No file** (`Driver::new`): the four actions still give `Err` "not supported", naming the action.
  - **Stopping and cancelling:** after `Stopped`, `run` does not wait for the remaining `Trim` chunks. `Drop`: discard every command not yet submitted to the ring, cancel running commands, wait as now; when `DROP_DRAIN_WAIT` expires and commands remain, deliberately release neither `conns` nor the file command table. A command already pushed into the submission queue counts as running. The test's `Ledger` and `DropRecord` also record file commands.
  - **A client closes fully while its command waits for the SSD** (`docs/reports/stage-2-close.md`, "Carried to the next stage"): when `recv` returns 0, `Driver` cannot tell a full close from a half-close, and a client that half-closes must still receive all its replies. So keep the current behavior and add no probing mechanism: the connection stays until every command of it has been answered; then it closes because it has sent everything (`close_if_drained`), or earlier because a send returned `EPIPE` or `ECONNRESET`. Both paths put exactly one `ConnClosed` into the machine. The resources held are bounded: at most `CONN_PENDING_MAX` commands, for the duration of the reads in flight. If `recv` fails (`ECONNRESET`) the connection closes at once as before. Test: a client sends 100 GETs that the fake machine holds without replying, then closes fully; after the machine replies, the connection disappears, the machine receives exactly one `ConnClosed`, and other connections are not affected.
  - The listening socket is opened before `open` runs, so a client can connect during `Booting` and get `ERR_NOT_READY`. `HELLO` is still answered.
  - `libc` and the `unsafe` of `fallocate` live in `sys.rs`; submitting commands lives in `driver.rs`. `file.rs` has no `unsafe`.
  - Tests on a real file use the directory `CARGO_TARGET_TMPDIR` (ext4 in WSL), not `/tmp`. Tests on tmpfs use `/dev/shm`, and are skipped with a message when it is not writable. Acceptance 6 and 8 have a short version of at most 5 rounds and a full version marked `#[ignore]`.
- **Acceptance:**
  1. Write then read back a 1 MiB region and get the right data.
  2. The control layer does not reorder: it submits commands in exactly the action order. `Sync` is submitted after the core has received every `WriteDone` it needs; the core takes care of that. Test: the fake machine issues three `Write`s, waits for all three `WriteDone`s, then issues `Sync`; when `SyncDone` arrives, reading the file back with `std::fs` shows all the data of the three writes.
  3. A short read is returned as a `ReadDone` carrying `IoError::ShortRead`; an operating system error becomes `IoError::Os`. No panic. A short write becomes a `WriteDone` carrying an error, and never a success: the part that turns the kernel result into an event is a separate function, and its unit test feeds in the results `len`, `len - 4096`, `0` and a negative number.
  4. A file system that does not support `O_DIRECT`: opening the file returns an error that mentions `O_DIRECT`; with `--allow-buffered` it opens. Do not use tmpfs to try this, because from kernel 6.6 tmpfs accepts `O_DIRECT`. The part that decides to reopen is a function that takes the open function as an argument; the unit test feeds in a fake open function that returns `EINVAL` when the flag `O_DIRECT` is present. Acceptance 1 still passes with a file opened without `O_DIRECT`.
  5. 10,000 simultaneous `Read`s all complete, with the right `io`.
  6. `Trim` uses `ZERO_RANGE | KEEP_SIZE` (`architecture.md` section 16). On a file system that supports it: after a `Trim` of a region that was written, reading it back shows all 0 bytes, and the number of blocks allocated to the file (`std::os::unix::fs::MetadataExt::blocks`) does not decrease. A `Trim` failure is ignored: no event goes to the machine, and the loop keeps running (test on tmpfs, where `ZERO_RANGE` is not supported in current kernels; if the test machine gives a different result, test with a fake `fallocate` function that returns an error). After a failed `Trim`, a `Write` to that very region is still submitted and completes. A `Write` that touches the region of an incomplete `Trim` is submitted only after that `Trim` completes. Test: the fake machine issues a `Trim` of a whole 64 MiB region and then at once a `Write` into the middle of that region, repeated 1,000 times at different positions; after each `WriteDone`, reading back always shows the data just written.
  7. `emberkv_uring::sys` adds a safe function that allocates space for a file (wrapping `fallocate`), for `emberkv-server format` to use. Test: create an 8 MiB file with this function, and `std::fs::metadata` returns the right size. The `unsafe` and every `libc` call of this task live only in `emberkv-uring`; `emberkv-server` still has `#![forbid(unsafe_code)]`.
  8. `run` returns `Err` (the fake machine emits `Fatal`) or `Driver` is dropped while 64 `Read`s and 1 MiB `Write`s are still running: no buffer is released before its command completes (`architecture.md` section 16). Repeat 100 times, no hang.
- **Invariants:** none.
- **Review:** required (it has `unsafe`).

### T-4.6 Server on a file and the process-kill test

- **Goal:** `format` and then `run` on a real file; durable data survives `kill -9`.
- **Read first:** `architecture.md` sections 4.1 (`wall_floor`), 16, 17; `formats.md` section 8.
- **Files touched:** `crates/emberkv-server/src/lib.rs`, `src/main.rs`, new file `src/store.rs`; `crates/emberkv-server/Cargo.toml` (only dependencies within the workspace); `crates/emberkv-server/tests/store.rs`, `tests/ram_only.rs` (when `parse_args` changes its return type); `crates/emberkv-sim/tests/stage4_wall.rs`.
- **Contract:**

```rust
// lib.rs
pub enum Command { RunRam(RunArgs), RunStore(StoreArgs), Format(FormatArgs) }
pub struct StoreArgs { pub dir: PathBuf, pub port: u16, pub ram_gb: f64, pub allow_buffered: bool }
pub struct FormatArgs { pub dir: PathBuf, pub shards: u16, pub shard_gb: f64, pub max_keys: u64, pub force: bool }
pub fn parse_args(args: &[String]) -> Result<Command, UsageError>;
pub fn execute(cmd: &Command) -> i32;                                   // exit code 0, 1; main.rs only calls these two functions

// store.rs
pub const RETRY_FOR: Duration = Duration::from_secs(5);
pub fn shard_path(dir: &Path, shard_id: u16) -> PathBuf;                // shard-000.dat
pub fn format_store(args: &FormatArgs) -> Result<(), String>;
pub fn open_store(args: &StoreArgs) -> Result<OpenedStore, String>;     // already locked, already checked
pub struct OpenedStore { pub file: File, pub cfg: ShardConfig, pub hello: Hello }
```

  - **Command line** per `architecture.md` section 17. `run` with `--ram-only` does not accept `--dir` and `--allow-buffered`; `run --dir` does not accept `--max-keys` and `--hash-seed` (taken from the superblock). `--shards` other than 1 and `--pin` are usage errors, code 2, saying plainly "not yet supported" (stage 8).
  - **`format`, in order:**
    1. Compute `ssd_segs = floor(shard_gb × GiB / SEG_SIZE)` and `nbuckets = ceil(max_keys / SLOTS_PER_BUCKET)`. If `ssd_segs` is 0 or greater than `MAX_SSD_SEGS`, or `nbuckets` is 0 or exceeds `u32`: report an error. This step finishes before any file is touched.
    2. Create the directory if it does not exist. If any `shard-*.dat` exists and `--force` is missing: code 1, nothing changed.
    3. `--force`: open and `try_lock` each old file, retrying up to `RETRY_FOR`; once the lock is held, compare `(dev, ino)` of the open file with that of the path, and if they differ, open and lock again within the same deadline. When the deadline passes, report that the store is in use, code 1, delete nothing. Only when every file has been locked and checked, delete all the old files, then close them to give back the disk blocks before creating the new store.
    4. Delete a leftover temporary file from a `format` that was killed, if it can be locked (skip it if it cannot be locked). Create the temporary file in the same directory with a name that does not match `shard-*.dat`, using `create_new` (permissions `0600`), `try_lock` it, and `sys::allocate` exactly `SEG_BASE + ssd_segs × SEG_SIZE` bytes. The file is opened the ordinary way, without `O_DIRECT`.
    5. Call `superblock::format`, perform each action with `write_all_at` and `sync_all`, in order.
    6. `sync_all` the temporary file, attach the real name with `std::fs::hard_link` (it fails if the name already exists and never replaces; the lock is tied to the inode so it is still held), remove the temporary name, then `sync_all` the directory. Only after that print "done" and return code 0.
    - An error from step 4 on: delete the temporary file before releasing the lock, code 1. `run` ignores a leftover temporary file; a later `format` will delete it if it can be locked.
  - **`store_id` and `hash_seed`** (D-24): 16 bytes and 8 bytes, read with **two separate reads** from `/dev/urandom` through `std::fs::File` (no new dependency, R5). Neither is derived from the other, from the clock or from a generator of the process: `hash_seed` is sent to the client in `HELLO`. A short or failed read makes `format` fail, with no fallback. `store_id` is never printed, logged, put into an error message, `HELLO` or `STATS`. Test: two runs of `format` give two different `store_id`s and two different `hash_seed`s; the output of `format`, `run` and `STATS` does not contain `store_id` in hex form.
  - **`run --dir`, in order** (one shared `RETRY_FOR` deadline for steps 2 and 5):
    1. List `shard-*.dat`. No file: report that `format` has not been run.
    2. `sys::open_shard_file`, then `try_lock` on the very `File` that will be given to `Driver`; if it is locked, retry every 50 ms. Once the lock is held, compare `(dev, ino)` of the open file with that of the path: if they differ, `format --force` has just replaced the file, so reopen from the start within the same deadline.
    3. Read the first 8,192 bytes with another read-only `File` opened with `std::fs`: reading through a file with `O_DIRECT` needs an aligned buffer, and this crate forbids `unsafe`. The lock is on the first file, so closing the second file does not release the lock.
    4. Check: `pick_superblock` yields one copy (if none, give the error of each copy; `BadLimits` means `seg_size` or `block` differs); `shard_id` matches the file name; `nshards` equals the number of files; the file length is exactly `SEG_BASE + ssd_segs × SEG_SIZE`; `ram_segs = floor(ram_gb × GiB / SEG_SIZE)` is not below `RAM_SEGS_MIN_SSD`. `nshards` other than 1: report not yet supported.
    5. `TcpListener::bind`; on `AddrInUse`, retry within the deadline. `RunRam` keeps the old behavior.
    6. `Driver::with_file(listener, hello, file, |now, out| Shard::open(cfg, now, out))`, then `run(stop)`, on the same thread. `Hello` and `ShardConfig` take `nshards`, `hash_seed`, `nbuckets` from the superblock.
  - The lock is held by the `File` inside `Driver`, so it lasts until the process exits. The io_uring commands in flight of a killed process also hold the file, so a late `Trim` or `Write` of the old process cannot touch the store after the new process has the lock.
  - `SIGTERM` while there is a write load: exit code 0. There is a test, because `Driver` does not retry a `Write` interrupted by a signal; if this test shows the kernel returning `EINTR` or `ECANCELED` for a `Write`, stop and report, and do not add a retry yourself (D-15).
  - **The process-kill test:** the test may kill the server only with `Child::kill()` of the very `Child` it spawned, then `wait()`. No `pkill`, no `killall`, no finding a process by name or by port. The `Server` helper holds the `Child` and kills it in `Drop`, so a test that panics leaves no process behind.
    - Each round: one thread sends PUT and DELETE piled up in batches, values at most 1 KiB carrying a version number; kill after a random interval of 5 to 200 ms (the seed is printed on failure); reopen; wait until ready; read every key.
    - For each key, the valid result is the last acknowledged version, or any version **sent after** it that has no reply yet. The version read becomes the acknowledged version for the next round.
    - Waiting until ready: loop GET until `ERR_NOT_READY` and connection errors stop, at most 10 seconds.
    - D0 does not return space in this stage: a 1 GiB store, at most about 2 MiB written per round, `--ram-gb 0.0625`, and `format --force` again after every 50 rounds.
  - The test's directory is in `CARGO_TARGET_TMPDIR`, one separate directory per test, deleted when done. Tests that have a real process share the `SPAWN` lock like `ram_only.rs`.
  - Acceptance 6 mainly checks existing code; if a bug is found, fix it in `shard.rs` or `recover.rs` and state it in the report.
- **Acceptance:**
  1. `emberkv-server format --dir <directory> --shards 1 --shard-gb <g> --max-keys <k>` always creates a completely new file `shard-000.dat` and allocates enough space with the function of `emberkv_uring::sys`, so the segment area is all 0 bytes. The file is exactly `SEG_BASE + ssd_segs × SEG_SIZE` long. Two valid superblocks: copy A has `sb_seq = 1`, copy B has `sb_seq = 2`; the two copies are identical in every other field (`epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`). `format` writes nothing into the segment area, calls `sync_all` for the file and then for the directory containing it before reporting done, and refuses an `ssd_segs` greater than `MAX_SSD_SEGS`. In this stage there is only one shard.
  2. `format` on a directory that already has a store refuses: exits with a nonzero code, the old file unchanged. With `--force`: deletes the old file, creates it again and allocates space again; reading any block in the segment area shows all 0 bytes.
  3. Integration test: write durable keys through a client, `kill -9` the server at a random moment, restart, check every acknowledged key. Repeat 200 rounds, no key lost.
  4. `run` locks the shard's file exclusively with `std::fs::File::try_lock` and holds the lock until exit. Test: run a second `run`, on another port, on the same directory, and then `format --force` on that directory: both report that the store is in use and exit with a nonzero code after about 5 seconds of retrying (`architecture.md` section 17), and the first server is not affected. A second test: `kill -9` the server in the middle of a write load and then run `run` at once: the new server opens the store without the caller having to retry.
  5. `run` reads the file's superblock with `std::fs` before spawning the shard thread, to check the store and build `Hello`. It refuses to start (prints the reason to stderr, exits with a nonzero code) when: there is no valid superblock; `seg_size` differs from `SEG_SIZE`; `block` differs from `BLOCK`; `shard_id` does not match the file name; `nshards` differs from the number of `shard-*.dat` files in the directory; or `--ram-gb` gives fewer than `RAM_SEGS_MIN_SSD` RAM segments. A `HELLO` sent to a running server returns exactly the `nshards` and `hash_seed` recorded in the superblock.
  6. `wall_floor`: the control layer feeds the raw clock into `Time`, and the core clamps it itself. Test with `Harness`: open the store at `wall_s = 5,000` and stop; reopen with the clock moved back to 4,000. The superblock written at open has `wall_floor = 5,000`; a durable PUT with `ttl_s = 50` gets `expire_at = 5,050`; a GET when the clock shows 4,900 returns the value; a GET when the clock shows 5,051 returns `NOT_FOUND`.
- **Invariants:** INV-1, INV-5.
- **Review:** not needed.
- **Depends on:** T-4.5.

### T-4.7 Measuring the cold read path

- **Goal:** Confirm with numbers: one cold GET is one SSD read.
- **Read first:** `architecture.md` section 19.
- **Files touched:** `scripts/bench.sh`, `crates/emberkv-bench/src/lib.rs` (only adding `--class` to `mix`).
- **Contract:**
  - `emberkv-bench mix` accepts `--class cache|durable`, default `cache`, using `class_of` like `fill`; GET and PUT of `mix` follow that class. The usage line is updated.
  - `scripts/bench.sh cold`, following the pattern of `bench_h1`:
    1. Build release. Create a separate temporary directory with `mktemp -d` under the repo's `target/` (ext4, not tmpfs).
    2. `emberkv-server format --shards 1 --shard-gb 2 --max-keys <number of keys>`, then `run --ram-gb 0.0625` (64 segments).
    3. Wait until ready with a successful `emberkv-bench stats`. An open port is not enough: the shard may still be `Booting`.
    4. `fill --class durable` with 4,096-byte values and 16-byte keys; the number of keys is such that keys plus values total 10 times RAM (default 160,000; can be changed with `COLD_KEYS`, `COLD_SECONDS`).
    5. Run `mix --class durable --get-pct 100 --zipf 0.99` for a short pass to warm up the hot region, take `STATS`, run the measurement pass (default 30 seconds), take `STATS` again.
    6. Print one line: `cold: ram_hit=<Δhit_ram_durable/Δget_durable> reads_per_cold_get=<Δssd_reads_get/Δhit_ssd_durable> gets=<…> cold_gets=<…> read_retries=<…>`.
  - Exit with a nonzero code when: a subcommand fails, `Δhit_ssd_durable` equals 0, or `Δmiss_durable`, `Δerr_corrupt`, `Δerr_read` are nonzero. The script only prints numbers; comparing against the threshold is the report's job.
  - `cleanup` stops the server with `TERM` sent to exactly the PID the script spawned, waits for it to exit, and then deletes only the temporary directory the script itself created.
  - A ratio above 1.00 is due to candidates with the same tag and re-reads. Above 1.01 is a bug whose cause must be found, not a parameter to adjust.
- **Acceptance:**
  1. `scripts/bench.sh cold`: load durable data 10 times the size of RAM, run GETs with Zipf 0.99, then print two ratios computed on the difference of counters over the GET phase: the RAM hit rate `hit_ram_durable / get_durable`, and the number of reads per cold GET `ssd_reads_get / hit_ssd_durable`.
  2. The second ratio is in the range 1.00 to 1.01.
  3. The command's result line is pasted into the task report, with the machine configuration and a clear note of whether it ran on WSL2 or on Linux directly on the machine.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-4.6.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below.
- sim-full: 100000 cold-read
- sim-full: 20000 durable-basic
- sim-full: 20000 cache-ram
- sim-full: 20000 burst
- sim-full: 20000 burst-fast
- `scripts/mutants.sh T-4.4` prints `MUTANTS OK 5/5`.
- 200 rounds of `kill -9` (T-4.6 acceptance 3) lose no acknowledged key.
- The result of `scripts/bench.sh cold` is in the stage close report, with the machine configuration.
- Review of T-4.1 to T-4.5 passes.

## Risks and decisions for the human

- **`kill -9` cannot test power loss.** It only tests a process crash; data in the kernel's buffers and the drive's buffers is still there. Real power loss is covered only by the simulation, until a machine is available to test it.
- **WSL2.** `O_DIRECT` and `fdatasync` work, but go through a virtual disk. Every latency figure here is for reference only.
- **Space allocated but not yet written.** After `fallocate` or `ZERO_RANGE`, the first write into a region makes the file system update metadata, so the `fdatasync` of a D0 commit may be slower than overwriting a region that was already written. The first version accepts this; T-9.4 measures both cases.
- **Cold reads of the same key queue up.** Many simultaneous GETs on one cold key will read the SSD one after another. This is recorded in the section "Deferred work" of `roadmap.md`; not fixed in this stage.

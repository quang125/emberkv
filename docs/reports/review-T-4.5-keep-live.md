# Review T-4.5 keep-live (D-43)

- Base commit: `1de7400ec174537d0bd08cb235facd41b4783822` (uncommitted working tree on `task/T-4.5-keep-live`).
- Cloud test log (`VMTEST.txt`): `cargo-test-exit 0`, `passed 1792 failed 0`.
- Initial verdict (before fixes in this session): **BLOCK** (2 BLOCKERs, 5 SHOULD FIXes, 4 NOTEs).
- Verdict after fixes: **PASS** (pending cloud verification: `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, simulator seeds, and `scripts/mutants.sh`).

## Summary

The core idea of D-43 (`docs/architecture.md` section 8.6) is sound for lock-free RAM-only shards: `live_bytes` per RAM segment and `ram_live_bytes` are tracked accurately across cache PUT, overwrite, DELETE, expired GET, copy-to-hot, sweep, and `free_ram`; SSD and durable paths are untouched (`live_data_fits()` requires `self.cfg.ram_only`); `emptiest_queued()` is deterministic (INV-13, total order by `(live_bytes, seg_seq)`); record boundaries and `record_len` are safe against short slices; and the `keep-live` scenario and burst test properly exercise lossless compaction.

However, the urgent compaction path (`compacts_urgently` / `compact_until_room`) bypassed the read-only lock checks (`walk_blocked` / `parked_blocked`), ignored `evict.parked`, bounded its loop by `self.cfg.ram_segs` instead of a constant, and could livelock in a compaction ping-pong when parked segments shrink the available queued count below `ram_segs - 6`. Several smaller correctness, defensive-arithmetic, allocation, and test-coverage gaps were also found.

## Findings

### BLOCKER 1: `compacts_urgently` and `compact_until_room` ignore held key locks and `evict.parked`

- **Location:** `crates/emberkv-core/src/ops.rs:922-966`, `crates/emberkv-core/src/ram.rs:295-324`, `crates/emberkv-core/src/ram.rs:384-409`.
- **Rule broken:** D-22 ("a refused PUT leaves no trace"), `docs/architecture.md` section 8.1 ("A segment that still has records whose lock is held is skipped, and urgent eviction tries the next segment in the queue"), INV-23 (`urgent_evict_failed`).
- **Concrete scenario:**
  1. On a RAM-only shard (`ram_segs = 8`, `live_data_fits() == true`), place one locked record in every queued segment and fill `open_new` with `ram_free == 0` (or `ram_free == 1` with `open_hot == None` and unlocked records in queued segments). Send a cache PUT that does not fit in `open_new`.
  2. `has_room(len)` is `false`. `compacts_urgently()` checks only `self.keeps_live() && (self.evict.cursor.is_some() || self.next_area().is_some())`, ignoring `walk_blocked`, and returns `true`.
  3. `evict_urgent(Urgent::Compact { len })` walks every queued segment, copies unlocked records into `RAM_HOT` (consuming the 1 reserved free segment when `ram_free == 1`), and parks every queued segment in `evict.parked`.
  4. `append_new` then returns `None` (`ram_free == 0`), so `put_cache` sets `urgent_evict_failed` (INV-23) and returns `ErrFull` AFTER mutating queues, `parked`, `open_hot`, `index`, `stats`, and `live_bytes` (violating D-22).
  5. Similarly, if the only unlocked segment is in `evict.parked` while queued segments hold locks, `compact_until_room` never inspects `evict.parked`, parks the queued segments, and fails with a false `ErrFull` / INV-23.
  6. If only the emptiest queued segment is locked while other queued segments are unlocked, `start_next_segment()` still picks and parks the locked segment instead of skipping it.
- **Root-cause fix:** Require `self.has_evictable_segment()` in `compacts_urgently()`. Add an O(1) `if self.locks.queues.is_empty() { return false; }` fast path in `walk_blocked()` and `parked_blocked()` so lock-free shards pay zero record-decode overhead. In `compact_until_room()`, handle in order: unblocked cursor -> unblocked parked segment -> unblocked queued segment (`emptiest_unblocked_queued()` when `live_data_fits()`, else `next_unblocked_queued()`), preserving any blocked cursor untouched just as `Urgent::Queued` does.

### BLOCKER 2: Unbounded `0..self.cfg.ram_segs` compaction loop in one `handle` call and compaction ping-pong with parked segments

- **Location:** `crates/emberkv-core/src/ram.rs:280-287`, `crates/emberkv-core/src/ram.rs:299-313`.
- **Rule broken:** Bounded work inside `handle` (`docs/architecture.md` section 8.6: "at most about 7 walked segments") and termination of background/urgent compaction.
- **Concrete scenario:**
  1. On a RAM-only shard with `ram_segs = 8`, `live_data_fits() == true` (`<= 1.70 MiB`), suppose 4 queued segments are locked/parked (holding ~0 bytes live), `open_new` is full, `open_hot` holds `0.90 MiB` live, 1 unlocked queued segment `S` holds `0.30 MiB` live (total `1.20 MiB <= 1.70 MiB`), and `ram_free == 1`.
  2. `compact_until_room` walks `S` (`0.30 MiB`), sealing `open_hot` (`1.00 MiB`, unlocked) into `hot_area` and opening a new `open_hot` (`0.20 MiB`), freeing `S` (`ram_free` stays `1`).
  3. On every subsequent iteration, the only unlocked queued segment is the freshly sealed `1.00 MiB` `RAM_HOT` segment, which copies back into `open_hot` and seals another `1.00 MiB` segment, leaving `ram_free == 1`.
  4. On a large shard (e.g., `ram_segs = 768` or higher), `for _ in 0..self.cfg.ram_segs` loops up to `ram_segs` times inside one `handle` call copying 1 MiB per iteration; and in `evict_tick` with `ram_free < RAM_FREE_MIN`, the same ping-pong livelocks forever across ticks.
  5. By contrast, when `live_data_fits()` excludes parked segments (`spare = RAM_FIT_SPARE_SEGS + parked.len()`), the emptiest unparked queued segment holds strictly less than `0.85 * SEG_SIZE` while a sealed `RAM_HOT` segment packs at least `SEG_SIZE - SEG_HDR - (8480 - 8) = 1,040,040` bytes (`99.186%`). Since `7 * 891,289 = 6,239,023 < 6 * 1,040,040 + 40 = 6,240,280`, freeing one net segment requires at most 7 queued walks (at most 9 including finishing a cursor or recovering from `ram_free == 0`).
- **Root-cause fix:** Subtract `self.evict.parked.len()` from the fitting room in `live_data_fits()` (zero effect when `parked` is empty) so `evict_tick` cannot livelock, and cap `compact_until_room()` with a fixed constant `COMPACT_URGENT_MAX = 16` regardless of `ram_segs`.

### SHOULD FIX 1: `recheck_one` recomputes `live_data_fits()` instead of preserving the walk's `compact` flag

- **Location:** `crates/emberkv-core/src/ram.rs:111-118`, `crates/emberkv-core/src/ram.rs:604-612`, `crates/emberkv-core/src/ram.rs:659-665`.
- **Concrete scenario:** A segment walk begins with `compact = true`, hits a locked record, and parks the segment. Before the lock is released, PUTs raise `ram_live_bytes` past 85%. When `recheck_one` revisits the parked offset, it reads `self.live_data_fits() == false` and drops the live record cold, violating `docs/architecture.md` section 8.6 ("The rule is fixed when the walk starts and holds to the end of that segment"). The reverse also happens when a non-compact walk is parked above 85% and re-checked below 85%.
- **Root-cause fix:** Store `pub compact: bool` on `Parked`, pass `cur.compact` in `finish_cursor`/`settle`, read `parked.compact` in `recheck_one`, and include `self.evict.parked.iter().any(|p| p.compact)` in `keeps_live()`.

### SHOULD FIX 2: Defensive guards against SSD segment misuse, underflow, and overflow in live-byte accounting

- **Location:** `crates/emberkv-core/src/segtab.rs:617-635`, `crates/emberkv-core/src/segtab.rs:985`, `crates/emberkv-core/src/ram.rs:286`.
- **Concrete scenario:**
  1. `SegTab::raise_live_bytes` and `lower_live_bytes` accept any `Addr` and update `self.ram_live_bytes` even for SSD segment IDs; because SSD segments never pass through `free_ram`, any future SSD caller would permanently desynchronize `ram_live_bytes` from `sum(ram[i].live_bytes)`.
  2. `free_ram` performs unchecked `self.ram_live_bytes -= u64::from(meta.live_bytes)`.
  3. `live_data_fits` performs `self.segs.ram_live_bytes() * PERCENT` in `u64` (safe today only because `ram_segs < 2^23`).
- **Root-cause fix:** Return early in `raise_live_bytes` / `lower_live_bytes` when `!addr.seg().is_ram_only()`; use `debug_assert!` + `saturating_sub` in `free_ram`; compute the `live_data_fits` cross-multiplication in `u128`.

### SHOULD FIX 3: Redundant second `copy_from_image` attempt and misleading comment in `evict_record`

- **Location:** `crates/emberkv-core/src/ram.rs:831-863`.
- **Concrete scenario:** When `compact == true` and `copy_from_image` returns `false` because `ram_free == 0` and `open_hot` is full or `None`, control falls into `if from_hot` / `else` and invokes `copy_from_image` a second time for records with `freq >= 1` (`RAM_HOT`) or `freq >= 2` (`RAM_NEW`), decoding and copying the record twice only to fail `append_hot` twice. Additionally, the comment at lines 831-832 says "the shard stopped fitting in the middle of the walk", which cannot starve copies because `keeps_live()` keeps the free segment while `cursor.compact == true`; lack of room during `compact` only occurs when `ram_free` was already 0 before the walk started (e.g., re-entering `live_data_fits()` from above 85%).
- **Root-cause fix:** Change `if compact && ...` + `if from_hot` to `if compact { if self.copy_from_image(...) { ... return true; } } else if from_hot { ... } else { ... }`, which falls directly through to the single `unlink` / `ghost.insert` / `ram_drop_cold` tail, and correct the comment.

### SHOULD FIX 4: `emptiest_queued` missing-meta fallback and repeated `Vec` allocations on every compaction

- **Location:** `crates/emberkv-core/src/ram.rs:316-324`, `crates/emberkv-core/src/ram.rs:425-432`, `crates/emberkv-core/src/segtab.rs:1405-1408`.
- **Concrete scenario:** `emptiest_queued` maps a missing `SegMeta` to `(0, 0)`, which would make a non-existent segment win `min_by_key` instead of losing; and every compaction allocates three `Vec<SegId>`s (two via `Fifo::ids()` in `emptiest_queued`, one in `unqueue` plus rebuilding the `VecDeque`).
- **Root-cause fix:** Map missing metadata to `(u32::MAX, u64::MAX)`, and add `Fifo::iter()` and `Fifo::remove(seg)` (`VecDeque::retain`) for zero-allocation iteration and removal.

### SHOULD FIX 5: Missing unit tests for D-43 invariants and edge cases

- **Location:** `crates/emberkv-core/src/ram.rs`, `crates/emberkv-core/src/segtab.rs`.
- **Concrete gaps:** No unit test covered: (a) `keeps_live()` holding the reserve while `cursor.compact == true` after `live_data_fits()` becomes `false` mid-walk; (b) `freq` preservation during compaction from both `RAM_NEW` and `RAM_HOT`, and `ram_to_hot` not incrementing from `RAM_HOT`; (c) `emptiest_queued()` selecting from `hot_area` and breaking ties by oldest `seg_seq`; (d) exact 85% boundary of `live_data_fits()` and `RAM_SEGS_MIN = 8`; (e) urgent compaction skipping locked segments, freeing an unlocked parked segment, and refusing cleanly without side effects (D-22) when all segments are locked; (f) `Parked::compact` surviving a `live_data_fits()` flip; (g) `SegTab` ignoring SSD addresses and clamping corrupted record lengths in `raise_live_bytes`/`lower_live_bytes`.
- **Root-cause fix:** Added unit tests for all seven cases in `ram.rs` and `segtab.rs`.

### NOTE 1: Re-entering `live_data_fits()` from above 85% while `ram_free == 0`

- **Location:** `crates/emberkv-core/src/ram.rs:280-292`, `crates/emberkv-core/src/ram.rs:834-868`.
- **Scenario:** Live data exceeds 85% during a burst without ticks (`ram_free` drops to 0, `open_hot` is `None` or full), then DELETEs reduce live bytes below 85% while `ram_free` is still 0. The first compacted segment has no free segment for copies that do not fit in `open_hot`, so those records fall back to sections 8.3/8.4 until that segment is freed (`ram_free` becomes 1), after which compaction drops nothing. This matches `docs/architecture.md` section 8.6 and is necessary to keep sections 8.1-8.5 unchanged when `!live_data_fits()`.

### NOTE 2: TTL-expired records count in `live_bytes` until walked

- **Location:** `crates/emberkv-core/src/segtab.rs:617-635`, `crates/emberkv-core/src/ram.rs:286`, `crates/emberkv-core/src/ram.rs:316-324`.
- **Scenario:** Expired records remain in `live_bytes` until GET, overwrite, DELETE, or segment walk removes their slot. If expired records push `ram_live_bytes` above 85%, FIFO eviction can drop unexpired `freq = 0` records from another segment. This trade-off is explicitly documented in `docs/decisions.md` D-43.

### NOTE 3: `check_ram_live_bytes` on non-RAM-only shards

- **Location:** `crates/emberkv-core/src/check.rs:993-1028`.
- **Detail:** Extended `check_ram_live_bytes` to also assert `shard.segs.ram_live_bytes() == 0` when `!shard.cfg.ram_only`, ensuring SSD shards never accumulate RAM live-byte counts.

### NOTE 4: Digest updates, test adjustments, and mutant patch verification

- **Golden digests (`stage4_runner.rs`, `stage6_runner.rs`):** `cache-ram` seeds 0, 2, and 42 fit in RAM for part of their run and now compact instead of dropping cold; seed 1 exceeds 85% before eviction and keeps `0x2a61_260c`; all SSD scenario digests are unchanged. All changes are directly explained by D-43.
- **Test adjustments (`stage2_check.rs`, `stage2_burst.rs`, `ops.rs`, `ram.rs`):** `seeds_with_drops >= 8` -> `>= 4` (5/24 seeds still exceed 85% and drop); `stage2_burst.rs` separates `OVER_RAM` (still testing 8.1-8.4 drops) from `UNDER_RAM` (testing lossless compaction with `cache_lossless = true`); `keep_off` isolates 3 unit tests that deliberately test sections 8.1-8.4 on tiny key sets.
- **Simulator mutant patches:** All 39 patches under `crates/emberkv-sim/mutants/` pass `git apply --check`. `T-2.6-a..d` (`cache-ram`) remain effective: `T-2.6-a` (INV-8), `T-2.6-b` (INV-2), `T-2.6-c` (INV-5) are independent of compaction, and `T-2.6-d` (INV-7) still fires on expired drops during compaction and cold drops on over-85% seeds. `T-4.4-b`, `T-4.4-c`, and `T-5.5-f` preserve their original planted bugs after rebase.

## Unit-Test Mutants Audit (`HANDOFF.md`)

Checked by reading each mutant against the unit tests in `crates/emberkv-core/src/ram.rs`:

| Mutant | Mutation | Killing test(s) |
|---|---|---|
| `never-fits` | `live_data_fits()` always returns `false` | `overwrites_of_data_that_fits_drop_no_live_record` (`ram_drop_cold == 0`, `compacted > 0`, key checks), `compaction_takes_the_segment_with_the_fewest_live_bytes`, `compaction_drops_expired_records` |
| `ignore-live-bytes` | `live_data_fits()` ignores `ram_live_bytes` (returns `self.cfg.ram_only`) | `data_larger_than_ram_is_evicted_as_before` (`compacted == 0`, state equality), `live_data_fits_boundary_and_min_ram_segs` (new) |
| `no-reserve` | `has_room()` uses `ram_free() > 0` instead of `> u32::from(self.keeps_live())` (or `keeps_live()` drops `cursor.compact`) | `overwrites_of_data_that_fits_drop_no_live_record` (`(7000, false)`: `ram_free` hits 0 with `open_hot == None` and non-empty segments, so `ram_drop_cold > 0`), `keeps_live_holds_reserve_until_compact_cursor_finishes` (new, kills dropping `cursor.compact`) |
| `fifo-victim` | `start_next_segment()` pops FIFO head instead of `emptiest_queued()` | `compaction_takes_the_segment_with_the_fewest_live_bytes`, `compaction_picks_emptiest_across_both_areas_and_oldest_on_tie` (new) |
| `copy-no-bytes` | `copy_to_hot()` omits `lower_live_bytes`/`raise_live_bytes` | `overwrites_of_data_that_fits_drop_no_live_record` (`assert_live_bytes`), `compaction_drops_expired_records` (`assert_live_bytes`) |
| `expired-copied` | `evict_record()` copies expired records when `compact == true` | `compaction_drops_expired_records` (`slot_of(b"short") == None`, `ram_drop_expired == 1`, `ram_to_hot == 1`) |

## After the Fixes

All BLOCKER (1-2) and SHOULD FIX (1-5) items plus NOTE 3 have been applied:
- `crates/emberkv-core/src/segtab.rs`: RAM-only guard in `raise_live_bytes`/`lower_live_bytes`, `debug_assert!` + `saturating_sub` in `free_ram`, `Fifo::iter` and `Fifo::remove`, unit test for byte-counter guards.
- `crates/emberkv-core/src/ram.rs`: `COMPACT_URGENT_MAX = 16`, `Parked::compact`, parked-aware `live_data_fits()` with `u128` arithmetic, lock-aware `compacts_urgently()` and `compact_until_room()`, O(1) `locks.queues.is_empty()` fast path in `walk_blocked`/`parked_blocked`, zero-allocation `emptiest_queued`/`unqueue` with `(u32::MAX, u64::MAX)` fallback, `if compact { ... } else if from_hot` in `evict_record`, and 6 new unit tests.
- `crates/emberkv-core/src/ops.rs`: updated `Parked` test literal (`compact: false`).
- `crates/emberkv-core/src/check.rs`: asserted `ram_live_bytes == 0` for non-RAM-only shards.
- `docs/architecture.md`: clarified section 8.6 on locked/parked segments and the bounded urgent compaction cap.
- Lock-free RAM-only and SSD execution paths are bit-for-bit unchanged, so existing golden digests remain valid.

## Follow-up review fixes

### BLOCKER: The open compaction destination survived the transition out of fit mode

A fit-mode walk could leave a small set of cold records in an open RAM_HOT
segment. Once new writes exceeded the fit limit, FIFO eviction only considered
sealed segments. The open destination kept a full segment of RAM budget out of
the eviction cycle.

Under pressure, the evictor can close that destination and walk it under the
normal hot-region policy before taking a queued segment. This applies to ticks
and urgent PUTs. The transition regression compares the hit count with the old
policy after a fitting cache grows past the limit, both with ticks and in a
burst.

### SHOULD FIX: Victim selection and removal scaled with queue length

RAM-only queues now pair FIFO links with a preallocated indexed min-heap. The
heap uses live bytes and segment sequence to rank victims, updates when a
queued record loses its slot, and removes a selected entry in logarithmic
time. Urgent selection examines a fixed prefix in victim order. The bounded
search regression pins the first candidates with injected locks. A separate
test checks rank updates after overwrite and DELETE and verifies FIFO order
after taking a middle segment.

### BLOCKER: Urgent compaction could consume the copy reserve

Freeing one victim can require allocating an entire RAM_HOT destination, so
eligibility to release one segment is insufficient. Before inserting a
placeholder or moving any record, the PUT previews complete unblocked walks,
accounts for the copies and segment tail space, and checks the projected free
count against the reserve. Opening RAM_NEW checks the reserve again. The
lock-injection test checks that one unlocked victim cannot pay for both uses,
that the refusal preserves shard state, and that two unlocked victims allow
the PUT while leaving one free segment.

### SHOULD FIX: The oversized simulator coverage could silently lose a case

The coverage test pins cache-ram seeds 0, 8, 14, 19, and 22 and independently
requires cold drops and copies into RAM_HOT for each seed. It still checks
aggregate expiry and eviction counters over the original seed range.

The exact cache-ram digest checks were refreshed for seeds 0 (`0x25f4_1e94`)
and 42 (`0xc3f0_b92f`) after reclaiming the partial destination. Seeds 1
and 2 reproduced their previous digests. Three existing mutant patches
needed context updates to continue applying to the intended code.

### Follow-up verification

- Workspace Clippy with all targets and `-D warnings` passed on the VM.
- Core passed 720 unit tests and one integration test. Simulator library,
  stage2_check, stage2_burst, stage4_runner, and stage6_runner passed 369
  tests. Three simulator tests marked ignored stayed skipped. The VM build
  ran out of disk space before the final test rerun. Cleaning generated
  artifacts in the test clone and disabling incremental compilation and
  debug symbols resolved it.
- keep-live and cache-ram both printed `PASS 200` for seeds 0 through 199.
- Core lint passed, and all 42 simulator mutant patches passed
  `git apply --check`. Long simulations and the full workspace test gate
  remain for GitHub.
- Negative controls failed at the intended assertions. Disabling destination
  reclamation dropped the transition to 381 hits versus 508 under the old
  policy. Removing the search bound, rank update, or reserve checks failed
  their RAM regressions. Suppressing hot copies for seed 22 failed its
  explicit assertion even though four oversized seeds still exercised both
  behaviors.

## Third review

- Commit reviewed: `c4256b19de77b73867b88ad26a2d945c3ffdac9e` (`git diff HEAD~1 HEAD`).
- Verdict: **PASS** (0 BLOCKER, 1 SHOULD FIX, 3 NOTEs).

### Checklist

- **Four prior findings:** All four are closed. `open_hot_victim` / `evict.compact_hot` reclaims a partial compaction destination on both ticks and urgent PUTs after leaving fit mode; `Fifo::for_ram` (`RamQueue`) maintains preallocated FIFO links + indexed min-heap with O(log Q) updates/removals and bounded prefix search (`COMPACT_URGENT_MAX = 16`); `plan_ram_eviction` / `preview_ram_victim` proves net room including copy tail space and reserve before mutating state and `append_new` re-checks the reserve; `cache_ram_exercises_the_shard` pins oversized seeds `[0, 8, 14, 19, 22]` individually.
- **Queue consistency & durable shards:** Consistent across all production RAM-only add/update/remove/park/free paths; production durable shards use `Fifo::new()` (`ram: None`), never set `compact_hot`, and bypass `plan_ram_eviction`/`debit_ram_bytes`. One test-only helper gap noted below (`ready_with_d0`).
- **Determinism & allocations:** `RamRank = (live_bytes, seg_seq, seg)` has a strict total order; `Fifo::ranked::<N>` frontier selection is exact for all `k <= N` with stack storage `[0; N]`; `plan_ram_eviction` uses `[Option<RamVictim>; 16]`; zero hot-path heap allocations.
- **Net-room proof at limits:** With `RAM_FIT_SPARE_SEGS = 6` and `RAM_FIT_PCT = 85`, `preview_ram_victim` matches execution in walk order (including `hot_left` tail waste, `ram_free == 0` copy fallbacks, cursor sweep skipping `cur.left`, `OpenHot` invalidation on copy, and conservative `parked.len() > 16` reserve accounting); lock-free compaction frees a net segment within at most 7 queued walks (<= 9 with cursor and `ram_free == 0`, under `16`).
- **Mutants & digests:** `T-4.4-b`, `T-4.4-f`, and `T-5.5-f` each refreshed one context line and still seed the exact same faults. Only `cache-ram` seeds 0 (`0x25f4_1e94`) and 42 (`0xc3f0_b92f`) changed digests (both transition out of fit mode and reclaim `open_hot`); `cache-ram` 1, 2, `toy`, and all SSD digests are unchanged.

### Findings

- **SHOULD FIX** — `crates/emberkv-core/src/shard.rs:228-237` (`Shard::ready_with_d0`, `#[cfg(test)]`): opens with `ram_only: true` (giving `new_area`/`hot_area` a `RamQueue`) then flips `cfg.ram_only = false` without resetting them to `Fifo::new()`. In a `D0Rig` test mixing cache and durable writes, `append_new` pushes `RAM_NEW` into `ram` while `queue_durable_d0` pushes `D0` into `q`; `pop_front`/`iter` then drain all `RAM_NEW` ahead of `D0`, breaking FIFO order. Reset both queues to `Fifo::new()` in `ready_with_d0`.
- **NOTE** — `crates/emberkv-core/src/segtab.rs:1540-1548` (`Fifo::update_rank`): unlike `Fifo::remove`, omits `if seg.is_ram_only()` before `RamQueue::index(seg)`. Safe today because `debit_ram_bytes` is gated on `self.cfg.ram_only`, but adding the guard prevents underflow if called on an SSD id in tests.
- **NOTE** — `crates/emberkv-core/src/ram.rs:170-182`, `ram.rs:441-448` (`RamRoom::copy` / `plan_ram_victim`): a full `open_hot` sealed into `hot_area` during preview is not visible to later iterations of the same plan. Strictly conservative (never over-promises room), only slightly looser under multi-step urgent plans with locks.
- **NOTE** — `crates/emberkv-core/src/ops.rs:965-968`: the unreachable INV-23 fallback message logs `urgent` (always `None` on the `ram_only` path). Cosmetic only.


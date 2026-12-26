# Review D-27

Commits: `daff70e`, `a26fd15`

- Verdict: PASS

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | NOTE | `crates/emberkv-core/src/ops.rs:5469` | `the_check_wants_the_slot_of_every_damaged_candidate` only covers `Pending::WriteDur` with `found: None`; it does not cover `found: Some` with non-empty `damaged`, nor `Pending::Replay` during `Phase::Booting`. | Plant Bug E in `check.rs:152` (skip `damaged` when `addr.is_some()`): `the_check_wants_the_slot_of_every_damaged_candidate` and all 14 tests in `stage4_verify` still pass. |
| 2 | NOTE | `crates/emberkv-core/src/ops.rs:5338` | Stale pre-D-27 comment says "the first one in traversal order is the old record"; under D-27 `end_verify` chooses the smallest `Addr`. The test passes only because records were written in ascending address order. | Code inspection of `ops.rs:1098-1110` (`damaged.sort_unstable()`) vs `ops.rs:5337-5338`. |
| 3 | NOTE | `crates/emberkv-core/src/check.rs:152` | `check_pending_slots` does not reject duplicate entries in `damaged` (if two identical addresses ever entered `damaged`, `end_verify` would unlink on `skip(1)` and `replace_record` would return `false`, losing the PUT), and does not check lock-held when both `found` and `damaged` are empty. Not reachable under current `old_record`/`verify_read_done` unless the index itself holds duplicate unreadable slots. | Code inspection of `check.rs:138-161` and `ops.rs:1098-1110`, `ops.rs:1404-1409`. |
| 4 | NOTE | `crates/emberkv-sim/tests/stage4_verify.rs:724` | `damaged_candidates_stay_exactly_when_the_key_is_found` does not assert which damaged candidate becomes `old` when none matches; order-dependence of `old` is caught by `ops::cold_tests::without_a_match_every_damaged_candidate_goes_after_the_last_read` instead. | Plant Bug B in `ops.rs:1102` (remove `damaged.sort_unstable()`): `stage4_verify` exits 0 while `emberkv-core` `cold_tests` exits 101. |

## What was checked

- Reviewed `git show daff70e a26fd15` against `target/D-27-docs.md` (D-27, architecture 9.3, 9.5, 18, INV-24, stage-4 T-4.2 acceptance 6) and invariants INV-1, INV-8, INV-16, INV-24.
- Verified `ops.rs`: `Verify::Pending`, `old_record`, `begin_verify`, `end_verify`, `verify_mut`, `verify_read_done`, `start_durable`, `finish_durable`, `install`, `unlink`, `replace_record`, `hot_home`, `raise_live`, `lower_live`.
  - No `unsafe`, no unchecked narrowing casts (`damaged.len() as u64` is lossless; `waiting: cold.len() as u32` matches existing bucket-chain limit; `waiting.saturating_sub(1)` cannot underflow).
  - `Verify::Pending.damaged` starts empty (`Vec::new()` from `old_record`), allocates only when a candidate is damaged, and holds at most one address per candidate.
  - Lock is held from `start_durable` (`append_d0`) / `apply` (`Pending::Replay`) through `install` and `release_lock`; eviction (`evict_record`, `walk_blocked`, `clear_addr`, `sweep_segment`) respects held locks for readable records and RAM-only unreadable records, and keeps D0 slots in place on `drop_image`.
  - `start_durable` runs SSD reserve, `urgent_victim`, and `index_has_room` before `begin_verify`, so `ERR_FULL` leaves `err_corrupt`, slots, `rec_live`, and locks untouched.
  - `rec_live` balances on every path (`unlink` / `replace_record` both debit `addr` and `home`, `install` raises `new_addr.seg()`).
  - `end_verify` ignores read completion order: with `found.is_some()` no damaged candidate is unlinked; without a match `damaged.sort_unstable()` selects the smallest `Addr` as `old` and unlinks the rest.
- Verified `recover.rs`: `walk`, `apply`, `replay_segment`, `replay_read_done`, `end_when_verified`, `end_replay`, `restore_d0`. Pausing at a held lock or `REPLAY_READS_MAX` preserves `r.reread` and happens before `recover_replayed` and `segs.replayed`.
- Verified `check.rs`: `check_pending_slots` checks `cur` (`GetCold`), `found` and `damaged` (`Verify::Pending`), and `old` (`Verify::Done`) in both `check_invariants` and `check_quick`, including during `Phase::Booting`. Bucket formula matches `index.rs::bucket_of` and `KeyHash::bucket`.
- Ran existing tests:
  - `cargo test -p emberkv-core --lib cold_tests` — 66 passed.
  - `cargo test -p emberkv-sim --test stage4_verify` — 14 passed.
- Added and ran `crates/emberkv-sim/tests/stage4_damaged.rs` (5 tests, all passed):
  - `exhaustive_1_2_3_cold_candidates_put_delete_replay`: all 1, 2, 3 colliding cold candidates, every damage mask, every target (good-match, self-damaged, absent), PUT and DELETE, live and replay, `IoError::Os(5)` and corrupt CRC, every read completion order, checking `index_used_slots`, total `rec_live`, `err_read`/`err_corrupt`/`read_retries`, `check_invariants`/`check_quick`, immediate GETs, and reopen.
  - `expired_replay_follows_d27`: replay of expired PUT with match vs no-match and mixed `Os(5)`/CRC damage.
  - `replay_pause_at_limit_with_damaged_candidates`: replay pausing at `REPLAY_READS_MAX` with damaged reads verifies `rec_total == last_lsn - first_lsn + 1`, `sum(rec_total) == recover_replayed`, and `rec_live`.
  - `replay_block_damage_after_pause_no_third_read`: segment reread followed by pause does not issue a third segment read.
  - `put_err_full_ssd_does_not_touch_candidates_or_counters`: SSD `ERR_FULL` leaves `err_corrupt`, `ssd_reads_verify`, `index_used_slots`, and `rec_live` unchanged.

## Planted bugs

All planted one at a time and restored immediately; final `git diff --stat` was empty.

| Bug | Mutation | Result |
|---|---|---|
| A | `ops.rs::end_verify`: remove early return on `found.is_some()` (unlink `damaged[1..]` even with a match) | **CAUGHT** — `ops::cold_tests::a_match_keeps_the_damaged_candidates_in_every_order` failed (exit 101: `left: 2, right: 3`). |
| B | `ops.rs::end_verify`: remove `damaged.sort_unstable()` | **CAUGHT** by `ops::cold_tests::without_a_match_every_damaged_candidate_goes_after_the_last_read` (exit 101: `[Addr(512), Addr(1024)]` vs `[Addr(8), Addr(1024)]`). **Survived** `stage4_verify::damaged_candidates_stay_exactly_when_the_key_is_found` (exit 0). |
| C | `ops.rs::end_verify`: remove `unlink` loop over `damaged.iter().skip(1)` | **CAUGHT** by both `without_a_match_every_damaged_candidate_goes_after_the_last_read` (exit 101) and `stage4_verify::damaged_candidates_stay_exactly_when_the_key_is_found` (exit 101: `130` vs `129`). |
| D | `check.rs::check_pending_slots`: drop `.chain(damaged)` | **CAUGHT** — `ops::cold_tests::the_check_wants_the_slot_of_every_damaged_candidate` failed (exit 101: `a slot is gone`). |
| E | `check.rs::check_pending_slots`: skip `damaged` when `addr.is_some()` | **SURVIVED** — `the_check_wants_the_slot_of_every_damaged_candidate` (exit 0) and all 14 `stage4_verify` tests (exit 0). |
| F | `recover.rs::replay_read_done`: reset `replay.reread = false` on resume | **CAUGHT** — `stage4_verify::a_pause_does_not_give_a_segment_a_third_read` failed (exit 101: `(2, 0, 0)` vs `(1, 0, 0)`). |
| G | `recover.rs::apply`: move `self.segs.replayed(...)` before the `REPLAY_READS_MAX` pause check | **CAUGHT** — `stage4_verify::a_record_that_waits_at_the_limit_is_counted_once` failed (exit 101: `1145` vs `701`). |

## Not checked

- Direct mutation of `shard.index` or `shard.segs` from `emberkv-sim/tests/rv_d27.rs` (both are `pub(crate)`): could not add an external integration test for `Pending::Replay` INV-24 mutation, `Verify::Pending { found: Some, damaged: [...] }` INV-24 mutation, or a damaged D0 image with a higher address than a cold damaged candidate (verified by code inspection and existing `ops.rs` unit tests instead).
- Full `emberkv-sim` randomized multi-seed runs (`cold-read`) and `emberkv-uring` / real-disk tests (not run for this focused review).
- Future stage 6/7 interactions (checkpointing or cleaner freeing segments while a `Verify::Pending` holds `damaged` or `Verify::Done` holds `old`).
- Index-full `ERR_FULL` combined with a damaged D0 image candidate in `rv_d27.rs` (covered by code inspection: `index_has_room` runs before `begin_verify`).

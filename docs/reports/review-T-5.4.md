# Review T-5.4

- Commit: `735c4eb` (`T-5.4: evict the oldest cache segment when space is short [INV-7, INV-16, INV-24]`)
- Reviewer: Gemini (the code was written by Opus)
- Verdict: PASS

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | NOTE | `crates/emberkv-core/src/cstream.rs:582` | No unit test covers `ram_free() == 0` during `reinsert` (only SSD reserve exhaustion is tested by `eviction_goes_on_when_no_stream_gets_a_segment`). Code behavior is sound: unlinks the record without touching `ghost` or `ram_drop_no_space`, frees and trims the evicted segment, and if an open buffer was flushed mid-walk its frozen image stays readable while `writing`. | Apply `target/proposed-tests.patch` and run `cargo test -p emberkv-core --lib ram_full_during_reinsert_unlinks_and_frees_segment`. |

## Planted bugs

All 9 planted bugs (restoring files after each run) were caught by unit tests in `cstream::reclaim_tests::evict`:

| # | Bug planted | File | Failing test(s) |
|---|---|---|---|
| 1 | `freq` not lowered (`slot.freq()` instead of `freq` in `set_freq`) | `cstream.rs:611` | `a_record_behind_a_held_lock_is_copied_after_the_reply`, `a_record_that_was_read_is_copied_with_its_freq_lowered`, `a_record_nobody_reads_is_copied_at_most_three_times`, `a_segment_that_stays_bad_keeps_what_was_copied` |
| 2 | Reinsertion limit ignored (`let _ = REINSERT_MAX_BYTES;`) | `cstream.rs:593` | `a_quarter_of_the_segment_is_copied_at_most`, `the_limit_holds_over_ticks_and_a_second_read` |
| 3 | Reclaim buffer not put back on `Progress::Wait` | `cstream.rs:339` | 15 tests in `cstream::reclaim_tests::evict` |
| 4 | `evicting` never cleared above `LOW_WATER + LOW_WATER_SLACK` | `cstream.rs:403` | `eviction_runs_from_low_water_until_the_slack_is_free` |
| 5 | `current.reinserted` reset to 0 on reread | `cstream.rs:632` | `the_limit_holds_over_ticks_and_a_second_read` |
| 6 | `check_reserves` skips the `Stream::C(_)` reserve check | `check.rs:185` | `a_c_segment_taken_with_a_lower_reserve_is_inv_16` |
| 7 | Eviction chosen before expired segments | `cstream.rs:407` | `expired_segments_go_first_then_the_oldest` |
| 8 | `pick_ssd` uses `reserve_put()` instead of `reserve_cache()` for C streams | `segtab.rs:460` | 16 tests in `cstream::reclaim_tests::evict` |
| 9 | `closed` empty does not clear `evicting` | `cstream.rs:415` | `with_nothing_to_evict_the_shard_sleeps`, `expired_segments_go_first_then_the_oldest` |

## What was checked

1. **`reinsert` (`cstream.rs:572-617`):**
   - `index.replace` moves the slot to `new` before the segment can become `Free` (only freed in `finish_reclaim` after `live_records(seg) == 0`).
   - `slot.freq().checked_sub(1)` skips `freq == 0` and lowers `freq >= 1` by exactly 1; `index.set_freq(probe, new, freq)` stores it.
   - `lower_live(old.seg())` and `raise_live(new.seg())` update both segments.
   - `reinserted` is stored on `CacheReclaim`, survives `reclaim_failed` reread, and `reinserted.saturating_add(total_len) > REINSERT_MAX_BYTES` enforces the 262 144-byte cap.
   - Target stream comes from `cache_ttl_class(rec.expire_at, now.wall_s)` (handles `no_ttl_classes`, no expiry, expired, and `< MIN_SSD_TTL`).
   - Does not increment `ram_to_ssd`, `ram_drop_no_space`, or insert into `ghost`.
   - When `append_cache` returns `None`, `reinsert` returns `false` and `reclaim_record` calls `unlink(probe, addr)`.
2. **Read buffer ownership and `append_cache` during walk:**
   - `cache_reclaim_tick` restores `self.cstreams.reclaim = Some(current)` on `Progress::Wait`, on reread in `reclaim_failed`, and on `Sweeping`; it drops `current` only in `finish_reclaim` when freeing the segment.
   - The `Walking -> Draining` `std::mem::replace` always moves `buf` and `left` into `Draining` and returns `Progress::Wait`, so `buf` is never lost on any return path.
   - If `append_cache` closes a full buffer or opens a new segment mid-walk, the flushed segment stays in `cstreams.writing` (counted in `ram_places`), and `alloc_ssd` reads from `ssd_free`, which never contains the `Sealed` segment being reclaimed.
3. **RAM running out during a copy (`ram_free() == 0`):**
   - Added and ran `ram_full_during_reinsert_unlinks_and_frees_segment` (Case A: no open C1 buffer; Case B: C1 buffer fits only the first of two records, second flushes it to `writing` and fails allocation with `ram_free() == 0` while `ssd_free() > reserve_cache()`). Both pass and verify `ram_free() == 0`, slot unlinking, no ghost entry, `ram_drop_no_space == 0`, evicted segment freed and trimmed, and copied record readable from the frozen image. Saved to `target/proposed-tests.patch`.
4. **`next_reclaim` and `evicting` (`cstream.rs:398-433`):**
   - Hysteresis exact: sets at `free <= low_water`, clears at `free > low_water + LOW_WATER_SLACK`, holds in between.
   - Expired segments (`expiry.first()` with `max_expire <= now.wall_s`) always take precedence over `evicting`.
   - Clears `evicting = false` when `closed` is empty so `cache_reclaim_pending()` is false and no wake-up loop occurs with only D0/open/writing C segments.
   - When every C stream is refused a segment, records are unlinked and eviction continues to completion.
5. **D-28 and existing checks/tests/patches:**
   - `reserve_cache()` (`reserve_put() + RESERVE_CACHE_SEGS`, 14) is used in `pick_ssd` for `Stream::C(_)` and nowhere else. Durable commands in `ops.rs:1006` still use `reserve_put()`/`reserve_delete()`, and `low_water()` (`segtab.rs:447`) still uses `reserve_put()` computed in `u64`.
   - `check_reserves` (`check.rs:185`) is strictly stronger (rejects `Stream::C(_)` with `reserve_at_alloc < reserve_cache()`).
   - `stage5_admit.rs`: only `ac5` adjusted from 11 to 15 SSD segments to match `RESERVE_CACHE = 14` (same meaning under D-28).
   - `T-4.4-b.patch`: diff against `735c4eb^` changes only hunk line numbers and import context lines; the CRC-bypass bug is unchanged. All 16 mutant patches pass `git apply --check`.
   - `./scripts/lint-core.sh`: `LINT OK`. Changed lines inspected for R4 purity: only `std::mem::replace` added (pure).
6. **Acceptance criteria 1–10:**
   - AC 1: `expired_segments_go_first_then_the_oldest`, `eviction_runs_from_low_water_until_the_slack_is_free`
   - AC 2: `a_record_that_was_read_is_copied_with_its_freq_lowered`, `a_record_nobody_reads_is_copied_at_most_three_times`, `a_quarter_of_the_segment_is_copied_at_most`, `the_limit_holds_over_ticks_and_a_second_read`
   - AC 3: `a_record_goes_to_the_stream_of_the_time_it_has_left`
   - AC 4: `stage5_evict::ten_times_the_ssd_in_cache_data`
   - AC 5: `durable_puts_have_segments_of_their_own_while_eviction_catches_up`
   - AC 6: `a_c_segment_taken_with_a_lower_reserve_is_inv_16`
   - AC 7: `a_record_behind_a_held_lock_is_copied_after_the_reply`
   - AC 8: `a_segment_that_stays_bad_keeps_what_was_copied`, `the_limit_holds_over_ticks_and_a_second_read`
   - AC 9: `the_old_place_of_a_promoted_record_is_not_copied`
   - AC 10: `with_nothing_to_evict_the_shard_sleeps`
7. **Held lock during eviction:**
   - `a_record_behind_a_held_lock_is_copied_after_the_reply` confirms the locked record stays in `Draining` untouched across ticks, the waiting GET replies with its value (`"2"`), and the next tick copies it with its updated `freq` (or leaves it promoted in RAM).
8. **Clean-tree test runs:**
   - `CARGO_BUILD_JOBS=4 cargo test -p emberkv-core`: 473 passed (lib), 1 passed (`index_panic`).
   - `CARGO_BUILD_JOBS=4 cargo test -p emberkv-sim --test stage5_evict --test stage5_expire --test stage5_admit`: 2 + 2 + 5 passed.

## Not checked

- Long simulator runs (excluded per review brief: existing scenarios do not reach this code).
- Re-running `stage4_runner.rs` with the two new `STATS` lines stripped to independently recompute the pre-T-5.4 digests (`puts` and `after_reopen` values in `stage4_runner.rs` are unchanged).

## Follow-up

- Finding 1: the proposed test is in `cstream.rs`.
- No simulator scenario reached this code at the time of the review; `cache-ssd` (T-5.5) does.

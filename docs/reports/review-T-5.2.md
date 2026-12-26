# Review T-5.2

- Commit: `815b828` (`T-5.2: write cache segments and read cache records from the SSD [INV-2, INV-3, INV-4, INV-7, INV-15, INV-23, INV-24]`)
- Reviewer: Gemini (the code was written by Opus)
- Verdict: PASS

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | `crates/emberkv-sim/src/runner.rs:573-575,980,1403,1537` | The T-5.2 contract says only that a cache write "is not put in `batch_segs`", but the implementation also excludes cache writes from `writes_in_flight`. As a result, `stats.crash_write_in_flight` no longer counts a crash while a cache write is in flight (line 980), even though T-5.5's measuring test requires observing one. It does not weaken any correctness/durability invariant and prevents `due_crash` (line 1059) from cutting short a commit-crash wait on a cache write, so either the contract/metric should be updated (e.g. a separate `crash_cache_write_in_flight` counter) or cache writes should be tracked separately. | Inspect `git diff HEAD~1 HEAD -- crates/emberkv-sim/src/runner.rs` lines 1403, 1537 and `runner.rs:980,1059`. |
| 2 | NOTE | `crates/emberkv-core/src/ops.rs:2374-2386` | `cold_cache_slots_with_the_tag_are_removed_by_writes` dropped two assertions (`GET` returns `NotFound` and leaves the cold slot) without being listed in the contract's "Stage-4 tests to rewrite". The removal is required because T-5.2 makes cache `GET` read cold slots (which RAM-only `Rig` cannot serve), and cold cache `GET` is tested in `ops::cold_tests::a_cache_slot_without_an_image_is_read`, `cstream::write_tests`, and `stage5_cwrite`. | Inspect `git diff HEAD~1 HEAD -- crates/emberkv-core/src/ops.rs` at `cold_cache_slots_with_the_tag_are_removed_by_writes`. |
| 3 | NOTE | `crates/emberkv-core/src/segtab.rs:529-550` | No dedicated unit test in `segtab.rs` directly tests `drop_image` on `Stream::C(_)` (e.g., refusing `flushed < fill` and `Open`, allowing `flushed >= fill` with `durable == 0`). It is covered indirectly via `cstream::write_tests`. | `grep -n drop_image crates/emberkv-core/src/segtab.rs`. |

## Planted bugs

| Bug | File & mutation | Unit tests (`emberkv-core --lib`) | `cold-read --seeds 0..100 --jobs 4` | Notes |
|---|---|---|---|---|
| PB-1 | `ops.rs` `next_cold`: move `if drop_cur { self.unlink(probe, cur); }` before the candidate search loop | **Caught** (`cstream::write_tests::the_candidates_after_a_dropped_one_are_still_read`: `NotFound` vs `Value`) | **Not caught** (`PASS 100`, binary rebuilt `06:24:26`→`06:32:21`, 22895608 B) | Transient faults in `cold-read` never fail twice in a row. |
| PB-2 | `ops.rs` `get_read_done`: set `bad_seen = true` for cache class too (remove `if durable`) | **Caught** (`a_cache_record_that_stays_bad_is_dropped_and_the_get_misses`, `requests_behind_a_cold_get_run_after_its_reply`, `the_candidates_after_a_dropped_one_are_still_read`: `ErrCorrupt` vs `NotFound`) | **Not caught** (`PASS 100`, binary rebuilt `06:32:21`→`06:38:44`, 22895936 B) | Transient faults in `cold-read` never fail twice in a row. |
| PB-3 | `ram.rs` `copy_to_hot`: revert `addr.seg().is_ram_only() \|\| rec.home.is_none()` to `addr.seg().is_ram_only()` | **Caught** (3 tests via `D0Rig::check_cstreams` `rec_live` assert: `requests_behind_a_cold_get_run_after_its_reply`, `the_image_lives_until_the_write_is_done`, `the_second_cold_get_promotes_the_record`) | **Not caught** (`PASS 100`, binary rebuilt `06:38:44`→`06:46:10`, 22894808 B) | `rec_live` is not checked by `check_invariants`. |
| PB-4 | `ram.rs` `evict_tick`: drop `&& self.cstreams.writing.is_empty()` from early flush | **Caught** (`cstream::write_tests::with_no_ram_to_free_the_fullest_buffer_is_written_early_one_at_a_time`: 3 segments closed instead of 1) | **Not caught** (`PASS 100`, binary rebuilt `06:46:10`→`06:53:06`, 22895056 B) | Early flush is a performance/resource policy, not checked by invariants. |
| PB-5 | `cstream.rs` `cache_write_done`: drop `.filter(\|m\| m.seg_seq == seg_seq)` | **Caught** (`cstream::write_tests::a_stale_write_done_changes_nothing`: `INV-7 ... BadLength`) | **Not caught** (`PASS 100`, binary rebuilt `06:53:06`→`07:00:26`, 22894384 B) | Simulator does not forge stale `WriteDone` events. |
| PB-6 | `cstream.rs` `flush_cache_seg`: call `self.segs.drop_image(seg)` immediately on flush | **Caught** (23 tests failed, `INV-15: the C segments being written holds segment 0x1, which has no image`) | **Caught** (`FAIL seed=44 step=73728 inv=INV-15`, binary rebuilt `07:00:26`→`07:07:46`, 22895056 B) | Proves `cold-read` fills and flushes C segments. |
| PB-7 | `ops.rs` `put_cache`: move `evict_urgent` before `index.insert(probe, held, 0, 0)` (violating D-22) | **Caught** (`cstream::write_tests::a_put_refused_by_the_index_emits_no_cache_write`, `ops::tests::index_full_put_skips_the_emergency_eviction_and_leaves_no_trace`: `Ok` vs `ErrFull`) | **Not caught** (`PASS 100`, binary rebuilt `07:07:46`→`07:11:40`, 22896672 B) | `cold-read` never exhausts index overflow space. |

## What was checked

- Inspected full `git diff HEAD~1 HEAD` across all 13 changed files.
- `cargo test -p emberkv-core`: 429 passed, 0 failed (`index_panic`: 1 passed).
- `cargo test -p emberkv-sim --test stage4_get --test stage4_runner --test stage5_cwrite`: all passed (3, 14 + 1 ignored, 4).
- Verified `next_cold(drop_cur)`: searches after `cur` before unlinking `cur`, handles `Option<Slot>` value without losing or duplicating slots, releases lock on every path in `finish_get`, `candidate` only emits `Candidate::Damaged` for `Class::Durable`, and `err_read`/`err_corrupt` are mutually exclusive in `get_read_done`.
- Verified `ram.rs::copy_to_hot`: `if addr.seg().is_ram_only() || rec.home.is_none()` lowers `rec_live` once for RAM segments and plain cache records from C segments, and leaves durable SSD originals untouched.
- Verified `ram.rs::evict_tick` early flush: checks `ram_free() == 0`, `writing.is_empty()`, `any_open()`, and `urgent_victim().is_none()`; cannot close a second buffer before `WriteDone`.
- Verified `segtab.rs::drop_image` and `cstream.rs::cache_write_done`: only `cache_write_done` drops C images after `WriteDone(Ok)`; checks `seg_seq` and `writing.remove(&seg)`.
- Verified `out` threading in `ops.rs`: `put_cache` and `start_durable` run all refusable checks (space/victim, reserve, index room) before `evict_urgent`; `D0Log::append` checked for post-eviction `None` paths.
- Verified `check.rs`: only added `C_WRITING` to `ram_places` (stricter INV-15); no check got weaker; `read_cold` accepts sealed C segments with no image.
- Verified `stage4_runner.rs` golden seeds: ran `durable-basic` (0, 1, 42) and `cache-ram` (0, 1, 42) with a `WatchShard` wrapper asserting `ssd_bytes_c == 0 && hit_ssd_cache == 0` on every `handle`/`tick`; all 6 passed.
- Verified crash recovery with both a `CacheWrite` and a D0 commit write in flight (`torn_pct=50, holes_pct=50`), followed by poking a valid C header into `Reserved` D0 and valid C records behind the open D0 tail; recovered all 5 durable keys, lost all cache keys, and wrote/read new durable keys cleanly (`check_invariants` Ok). (Temporary test removed.)
- Verified `AGENTS.md` R4/D-21 purity by eye on all `emberkv-core` edits.

## Not checked

- Baseline `cold-read --seeds 0..100 --jobs 4` timed out at 300s while running concurrently with debug tests (re-ran `0..4` in 23s, passed; PB-1 rebuilt binary passed all 100 seeds in 4m20s).
- Full author gates (`durable-basic`, `cache-ram`, `cold-read` 0..1000) not rerun per instructions.
- Real I/O / `emberkv-uring` path (unchanged by T-5.2).

## Follow-up

- Finding 1: fixed. Cache writes in flight have their own counter, `RunStats::crash_cache_write_in_flight`, with a test; the contract text of T-5.2 now says so.
- Finding 2: no change needed.
- Finding 3: fixed, `drop_image_of_a_cache_segment_asks_for_flushed_not_durable`.
- Carried to T-5.5: only one of the seven planted bugs is seen by the simulator, because no scenario reaches the SSD cache path often yet. `rec_live` is not compared by `check_invariants`.

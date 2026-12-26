# Review T-6.2, part B

Commit 4a06ef8 (parent 67fe58d), T-6.2 part B, writing a checkpoint. Independent review; the reviewer did not write the code. Tree restored to 4a06ef8 after every experiment (`git status` clean).

- Reviewer: claude-sonnet-5-5, with fresh context
- Verdict: PASS

`scripts/check.sh`: CHECK OK (fmt, clippy -D warnings, `cargo test --workspace`, lint-core), run once on this commit. The 1000-seed gates were not rerun.

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | crates/emberkv-sim/tests/stage6_ckpt.rs:680 (`a_crash_at_any_moment_loses_nothing_that_was_acknowledged`), crates/emberkv-sim/src/harness.rs:68 | Every crash test of the part completes I/O in submission order (`Harness::step` pops the oldest). The reorder case the task is about (commit Sync and checkpoint Sync, CkptWrite, SbWrite, SbSync, cache writes and reads completing in any order) was untested. I wrote it: the same crash model with a random pending I/O completed each round, 600 seeds, finds no loss on this commit and does find B8 and B9 (see Planted bugs). Keep it. | `git apply target/proposed-tests.patch` then `cargo test -p emberkv-sim --test stage6_ckpt any_order` (60 seeds, 2.6 s; 600 seeds, 30 s) |
| 2 | NOTE | crates/emberkv-core/src/ckpt.rs `Checkpointer::d0_bytes`; recover.rs `superblock_synced` | `d0_bytes` is 0 at every open, so bytes replayed from D0 after a crash do not count toward the next `ckpt_d0_bytes`; only the time trigger covers a log that grows over several crashes. Inside the contract ("bytes submitted since the checkpoint in effect began"); T-6.3 B / T-6.4 should decide. | read |
| 3 | NOTE | crates/emberkv-sim/tests/stage5_runner.rs:485 | `full_ssd_early` is read after the whole step, so a refusal above `RESERVE_PUT` can be hidden when later work in the same step lowers the counted free segments to the level. The relaxed `t.ssd_segs < 64 \|\| full_ssd == 0` is exactly what the coordinator accepted (small stores only, the 64-segment seeds still need `full_ssd == 0`) and the new `full_ssd_early == 0` is an extra check, not a weaker one. | read |
| 4 | NOTE | crates/emberkv-core/src/ckpt.rs:534 (`ckpt_word`) | A durable slot that points to RAM with no original is written as 0 under `debug_assert!`; in a release build a violation of INV-9 would silently drop a durable key whose LSN is already below `ckpt_lsn`, and nothing replays it. Unreachable by INV-9 and the checks, but `fail(...)` would be safer than a silent 0 for the durable class. | read |
| 5 | NOTE | crates/emberkv-core/src/ckpt.rs:354-361 (`close_ckpt_seg`) | The two "Not reached" early returns leave the run in `Fill` with no I/O in flight: it would wait forever (and block the drain). Fine while unreachable. | read |
| 6 | NOTE | crates/emberkv-core/src/ckpt.rs:242 | `open_ckpt_seg` counts CKPT segments in `segs_opened`; the stage 5 runner uses that counter to see D0/C segments opening. No scenario runs checkpoints yet; T-6.5 should know. | read |

No BLOCKER. No acceptance criterion without a test (see "What was checked").

## Planted bugs

One at a time, each restored with `git checkout`. Result = tests that fail (core lib tests = `cargo test -p emberkv-core --lib`, sim = `--test stage6_ckpt`). Script: `target/plant.sh`, raw output `target/plant-results.txt`.

| Id | File | Change | Noticed by |
|---|---|---|---|
| B1 | ckpt.rs `ckpt_due` | `elapsed < interval` to `<=` | `time_triggers_a_checkpoint_once_d0_has_changed`; sim: `checkpoints_of_several_segments_on_disk`, `a_page_with_many_overflow_slots...`, `a_checkpoint_that_finds_no_segment...`, `the_superblock_on_disk_always_points...` |
| B2 | ckpt.rs `replay_from` | open segment filter `fill < SEG_SIZE` to `<=` | `with_everything_installed_the_replay_point_is_the_tail` |
| B3 | ckpt.rs `replay_from` | `replay_chain_seq` of the reserved segment minus 1 | `the_replay_point_of_a_new_store_is_the_start_of_its_log`, `with_everything_installed...` |
| B4 | ckpt.rs `ckpt_word` | hot copy span from `len`, not `len - 8` | `slots_are_written_by_the_three_rules_in_kind_1_and_kind_2` |
| B5 | ckpt.rs `ckpt_word` | SSD slot keeps its `freq` | `a_ram_only_slot_of_the_main_bucket_is_written_as_0`; sim `a_crash_at_any_moment...` |
| B6 | ckpt.rs `stage_page` | the three slot rules not applied to overflow slots | `slots_are_written_by_the_three_rules...`; sim `a_page_with_many_overflow_slots...`, `a_crash_at_any_moment...` |
| B7 | ckpt.rs `close_ckpt_seg` | `link_ckpt` skipped (no `next_seg`) | 4 core tests (`a_ckpt_segment_goes_from_reserved...`, `writes_sync_superblock_sync...`, ...); sim `checkpoints_of_several_segments_on_disk`, `the_superblock_on_disk...` |
| B8 | ckpt.rs `ckpt_synced` | superblock `ckpt_lsn` = `install.mark()` now, not the one of the state entry | no core test; sim `a_crash_at_any_moment...` and my reorder test (a loss of acknowledged data: replay would start too late) |
| B9 | ckpt.rs `ckpt_sb_written` | the old chain is released and trimmed before the superblock `Sync` | core `writes_sync_superblock_sync_in_this_order...`; sim `checkpoints_of_several_segments_on_disk`, `a_crash_at_any_moment...`; my reorder test |
| B10 | ckpt.rs `ckpt_sb_synced` | `set_ckpt_held(0)` forgotten | 12 core tests (`D0Rig::check_ckpt_segs` "segments held") |
| B11 | segtab.rs `ranges_of` | ids not sorted | `the_old_chain_goes_back_with_one_trim_for_each_run`, `segtab::ranges_of_sorts_and_joins` |
| B12 | segtab.rs `pick_ssd` | D1/D2 compared with the counted free segments | `segments_of_the_running_checkpoint_count_as_free_for_d0_and_c` |
| B13 | segtab.rs `append_ckpt` | `end <= SEG_BYTES` to `<` | `append_ckpt_takes_what_fits_to_the_byte` |
| B14 | ckpt.rs `cancel_ckpt` | `retry_above` taken before the release | `a_checkpoint_without_a_segment_is_cancelled_and_tried_again_later`; sim `a_checkpoint_that_finds_no_segment...` |
| B15 | ckpt.rs `ckpt_sb_synced` | `d0_bytes = 0` instead of subtracting the bytes at start | `bytes_submitted_during_a_checkpoint_count_for_the_next_one` |
| B16 | ckpt.rs `ckpt_table` | CKPT segments in the table | `a_long_table_is_written_in_chunks`, `the_table_holds_every_segment...`, `a_segment_whose_entries_end_with_a_block...`; 3 sim tests |
| B17 | ckpt.rs `fill_ckpt` | one page more per tick | 5 core tests (`a_tick_copies_no_more_pages_than_it_may`, `a_page_and_its_overflow_slots_are_of_one_tick`, ...) |
| B18 | ckpt.rs `start_ckpt` | `has_cache = true` in a periodic checkpoint | 4 core tests; sim `a_crash_at_any_moment...` |
| B19 | segtab.rs `ckpt_segs` | divisor `SEG_SIZE` instead of `SEG_SIZE - SEG_HDR` | `a_checkpoint_needs_the_segments_of_the_formula` |
| B20 | segtab.rs `ssd_free_counted` | counts `ckpt_held - 1` | 12 core tests and sim `a_crash_at_any_moment...` |
| B21 | ckpt.rs `ckpt_synced` | superblock `epoch` from `old.epoch` | NOT noticed. Equivalent mutant in this part: `self.sb` is the superblock written at this run's opening, so `old.epoch == self.epoch`. It can become real if T-6.4 changes the epoch of a run. |
| B22 | ckpt.rs `ckpt_sb_synced` | `self.ckpt_lsn` not updated | 5 core tests |
| B24 | ckpt.rs `stage_tail` | `next_seg_seq` of the state entry minus 1 | `with_everything_installed...`, `the_replay_point_is_the_first_record_not_installed` |
| B25 | ckpt.rs `ckpt_due` | no `Phase::Ready` condition | `a_ram_only_or_draining_shard_starts_no_checkpoint` |
| B29 | ckpt.rs `close_ckpt_seg` | write length without the 16 bytes of 0 | `a_segment_whose_entries_end_with_a_block_is_written_with_one_more` |

24 planted, 23 caught, 1 equivalent (B21). B8 is caught only by the sim crash tests, not by a unit test: a unit test that the superblock's `ckpt_lsn` equals the state entry's while commits keep installing would make it cheap (`writes_sync_superblock_sync...` has the install mark stuck, so it cannot see it).

## What was checked

1. Order of the steps. `ckpt_synced` (superblock Write) is reached only from `IoPurpose::CkptSync`, which is emitted only in `ckpt_write_done` of the last segment. One CKPT Write is in flight at a time, so every earlier `WriteDone` is in before the `Sync`; `SimDisk::complete_sync` makes durable only writes completed before the Sync was submitted. `SbSync` is emitted from `ckpt_sb_written`. Old chain: released only in `ckpt_sb_synced`; `cancel_ckpt` releases `run.segs` only, never `live`. Commit and checkpoint `Sync`s have separate purposes and routes in `io_done`; `SbWrite`/`SbSync` go to the opening iff `boot.is_some()`, which is false in `Ready` and `Draining`. A stale or duplicate completion of the checkpoint finds `enter_ckpt` false and does nothing. New reorder crash test: 600 seeds, no loss; planted B8 and B9 are found by it.
2. `replay_from`: `ckpt_lsn = install.mark()`; replay point = address of the smallest uninstalled LSN, else the open D0 `fill` (< `SEG_SIZE`), else offset 64 of the reserved segment with `next_chain_seq()`. `chain_seq` comes from `SegMeta` (set by `opened`, by `restore_d0` from the header, and by `D0Log::resume`), not from the image. Records installed out of order above the mark are replayed again, which is idempotent. Installs happen only after the commit `SyncDone`, so no index slot points to a non-durable D0 record; a slot copied late contains only effects of records above `ckpt_lsn` or already installed. Durable segments are never freed in stage 6 (no cleaner, `PendingFree` is stage 7).
3. Index copy: `export_page` runs inside one `tick` for the main page and its overflow chains, so no slot is missed or seen twice; word 7 is left as exported and counts overflow slots written as 0; `n_overflow_slots` counts the words of the kind 2 sequence. Slot rules: SSD address with `freq 0`; hot copy to `home` and `span_of(home.offset(), len - 8)`; any other RAM address to 0. Cache-class slots to SSD cache segments are kept and dropped by recovery (`remove_where`), so a cache segment freed or reused meanwhile does no harm. The table is taken at the end (all SSD segments but `Free` and CKPT).
4. Reserves: `ssd_free_counted = ssd_free + ckpt_held` is used in `start_durable`, `next_reclaim`, and `pick_ssd` for D0 and C only (D1, D2, CKPT use `ssd_free`); `free_at_alloc` stores the number that was compared. `ckpt_held` follows `run.segs.len()` (`reserve_ckpt_seg`), is reset in `cancel_ckpt` and `ckpt_sb_synced`, and `D0Rig::check_ckpt_segs` asserts it after every step. With held at most N and `RESERVE_PUT - RESERVE_CLEAN` = 4, a running checkpoint is not starved by D0 while it holds at most N segments; if it needs more it is cancelled (by design). All other comparisons with a level in the core go through these functions (grep).
5. Cancel, Shutdown, drain, errors: cancel only at the two reservations, with no Write in flight; the segments go back with merged `Trim`s; `retry_above` rule as in the contract (B14 checks the order). `ckpt_due` needs `Phase::Ready`, so `Draining` starts none; a running one finishes, `stop_if_drained` also runs at the end of `tick`, so a cancel inside `tick` ends the drain. Any `Err` of any purpose is `Fatal` in `io_done`.
6. `stage5_runner.rs`: the new assertion is exactly "refusals allowed only when `ssd_segs < 64`" plus the extra `full_ssd_early == 0` check (note 3). `check_reserves` skips only `free_at_alloc == NONE_U32` (rebuilt entries, which cannot be compared) and uses the lowest `RESERVE_CACHE` (N with no overflow and nothing in use); the refreshed `T-5.5-d.patch` and all 23 other patches in `crates/emberkv-sim/mutants` still `git apply --check`.
7. Golden digests: with `ckpt_segs` forced to 0 (the stage 5 reserves) plus the two new STATS lines, `durable-basic` 0 and `cache-ram` 0, 1, 42 reproduce the new golden digests exactly, and `durable-basic` 1 and 42 give 2191 and 1919 durable PUTs, the old numbers; with N = 2 they drop to 1462 and 1273 because 4 more of 24 segments are reserved. The author's explanation (two STATS lines, N = 2 refuses sooner in the 24-segment stores) is consistent.
8. Acceptance 1 to 12 each have a test (names in the table of planted bugs and in `ckpt.rs` tests, `stage6_ckpt.rs`). `stats.rs`/`ops.rs` name test has `ckpt_count`, `ckpt_aborted` in the right place. The changes to existing tests (new reserve numbers, more segments, `D0Rig::Sync` rule per kind) are the ones the contract lists.

## Not checked

- The 1000-seed gates (`durable-basic`, `cold-read`, `cache-ssd`, `cache-ram`) and `ckpt_count == 0` in them, as ordered; only `scripts/check.sh` and the 100-seed `cache_ssd` gate test it contains.
- A real disk: only `SimDisk` ordering (Sync covers writes completed before its submission; a Trim is applied at once). The order between a `Trim` and a later `Write` of a reused segment in the uring runtime is not part of this commit.
- Recovery from a checkpoint (T-6.3 B): the review only checks what the writer puts on disk; the recovery in `stage6_ckpt.rs` is the author's test helper, which I reused unchanged.
- The usefulness of the table taken at the end of the copy (T-6.3 B has to rebuild counters from it and from the replay).
- Clean-shutdown checkpoint, `has_cache = 1`, and a Shutdown arriving during a periodic checkpoint followed by the clean one (T-6.4).
- Proposed test patch: `target/proposed-tests.patch` (adds `Harness::pending_len` and `Harness::step_at` in `emberkv-sim/src/harness.rs`, and the test `a_crash_with_io_completed_in_any_order_loses_nothing_acknowledged`). It applies to 4a06ef8; `harness.rs` is not under `emberkv-core`, so it needs a line in the task's "Files touched" if taken.

## Follow-up (coordinator)

- Finding 1: the test and the two methods of `Harness` are in the repository.
- Finding 2: goes to T-6.3, part B, which rebuilds the state after a crash.
- Finding 3: accepted as it is.
- Findings 4 and 5: both paths must report an error instead of staying silent; done together with T-6.3, part B.
- Finding 6: goes to T-6.5, part B.
- B8 gets a unit test together with findings 4 and 5.

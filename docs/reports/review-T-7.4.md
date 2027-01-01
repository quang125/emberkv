# Review of T-7.4

- **Commit reviewed:** `1084a9d` (range `940ec7c..1084a9d`, without T-7.3)
- **Verdict:** `BLOCK` (5 BLOCKER, 3 SHOULD FIX, 1 NOTE)

## Findings and resolution

Each finding was checked again on `stage/7`, where the sweep of T-7.3 is present.
Tests are in `emberkv-core` (`reclaim_tests`).

| ID | Level | Finding | On `stage/7` and resolution |
|---|---|---|---|
| F1 | BLOCKER | A `PendingFree` D0 segment keeps its RAM image, leaks, and starts checkpoints for ever. | Closed by T-7.3: the end of a sweep drops the image of a D0 segment before marking it. Test `a_segment_swept_from_its_image_is_returned`. |
| F2 | BLOCKER | An open D0 segment with `fill == SEG_SIZE` while the replay point is in the reserved segment made INV-11 fail. | Held. `check_chain` takes that segment as lying before the replay point and still checks its `next_seg`. Test `a_full_open_segment_lies_before_the_replay_point`. |
| F3 | BLOCKER | The replay segment of the checkpoint in effect could be swept, and the check hid it. | Closed by T-7.3 (the cleaner excludes the replay segment; `check_chain` allows nothing `PendingFree` from it on). Test `a_swept_replay_segment_is_inv_11`. |
| F4 | BLOCKER | `cleaner_select` set `cleaner_stuck` when section 14.1 gave no reason to start. | Held. Only a failed attempt sets it. Test `a_cleaner_with_no_reason_to_start_is_not_stuck`. |
| F5 | BLOCKER | Tests that pass without the production code; acceptance 6 without its second half. | The second half of acceptance 6 runs with the real cleaner (`deleting_half_of_a_full_store_makes_the_refused_put_succeed`, `a_put_is_refused_until_a_checkpoint_returns_segments`). The image test reopens the store; row d has negative cases; the reserve levels are compared with numbers worked out by hand (`the_levels_of_a_small_store_are_those_of_section_7_2`). |
| F6 | SHOULD FIX | Off the chain, `check_chain` accepted a D0 segment that was not whole on the disk. | A segment off the chain must have `durable == fill` and its header on the disk. Test `a_stray_segment_before_the_replay_point_is_inv_11`. |
| F7 | SHOULD FIX | Row d waited for a checkpoint that could not cover a segment not yet installed. | Held. `waits_for_a_checkpoint` asks for `last_lsn <= install_mark`. Test `row_d_a_segment_that_only_waits_for_its_lsn`. |
| F8 | SHOULD FIX | Guards without a test. | Added for the replay segment in the returned set and for admission during a checkpoint. The retry after a cancel has a test in `ckpt`. The chain guard of `restore_pending`, cache eviction at `LOW_WATER` and a copy with a `Write` in flight at the start of a checkpoint have no test of their own. |
| F9 | NOTE | `segs_pending` was not in `STATS`. | Closed by T-7.3. |

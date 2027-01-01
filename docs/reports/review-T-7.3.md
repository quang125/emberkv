# Review of T-7.3 (with the T-7.1 and T-7.2 review fixes)

- **Commit reviewed:** `ede9fca18b620005df79a2e1659ea5c09310920a` (range `940ec7c..ede9fca`)
- **Verdict:** `PASS` (no BLOCKER)

## Findings and resolution

The findings were resolved on top of the merges of T-7.4 and T-7.5. Each fix has a
regression test in `emberkv-core`.

| # | Level | Finding | Resolution |
|---|---|---|---|
| 1 | SHOULD FIX | The second read of a segment with an invalid record copied the same RAM image again instead of reading the SSD, so a good segment could be quarantined. | A reread always issues a `Read`. Test `a_bad_image_is_read_again_from_the_ssd`. |
| 2a | SHOULD FIX | INV-9 was not checked for a hot copy whose `home` is not synced: only the source of the copy was read. | `check_durable_slot` checks the record at `home` in its image (or on the disk) before INV-18 looks for a synced copy. Test `a_bad_record_at_an_unsynced_home_is_inv_9`. |
| 2b | SHOULD FIX | INV-18 did not compare the `seg_seq` of the source, so a reused segment could satisfy it. | The table of copy sources is gone. INV-18 searches for an fsynced record of the same key and LSN in the D0, D1 and D2 segments in use, the synced bytes of each, under a header of its own `seg_seq` (see review-T-7.5.md, P2-2); a returned segment is not searched. Tests `a_copy_of_a_copy_is_covered_by_any_synced_one`, `a_returned_segment_holds_no_copy`. |
| 3 | SHOULD FIX | INV-11 did not require the replay segment of the checkpoint in effect to be known and in the chain. | `check_chain` rejects a missing replay segment when `ckpt_lsn > 0`, and one outside the chain. Test `a_lost_or_stray_replay_segment_is_inv_11`. |
| 4 | SHOULD FIX | A sweep resting during a checkpoint still asked for a `WakeAt` on every tick. | `cleaner_pending` is false while a checkpoint runs. Test `a_resting_sweep_asks_for_no_wake_up`. |
| 5 | NOTE | Acceptance 9 of T-7.3 is tested with `D0Rig` and not with `Harness::action_log`. | Left as is: the order of the actions is checked exactly. |
| 6 | NOTE | No unit test for expiry of a record with a hot copy during a sweep, nor for a sweep resumed after a checkpoint. | Left as is; the scenarios `cleaner` and `all` run both paths. |

## Permanent read error

A segment whose read fails twice was selected again on the next tick and starved
every other segment. Two fixes were possible: skip it until the next open, or skip
it until the next checkpoint takes effect. Both lose no data. The second one is
kept: a transient error does not retire a segment for the whole run, and a
permanent one costs at most two reads per checkpoint. A checkpoint is not started
just to retry it. `docs/architecture.md` section 14.2 says so. Test
`a_segment_with_repeat_read_errors_does_not_starve_other_candidates`.

# Review T-6.2 A and T-6.3 A

Commits: `67fe58d` (T-6.2 A, codec) and `bbe5daa` (T-6.3 A, reader)

- Reviewer: gpt-6.3-astra (the code was written by Sonnet)
- Verdict: BLOCK. Fixed, see Follow-up.

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `ckpt_load.rs` (`walk`) | An older image of a middle segment of the same store was accepted: only the maximum `seg_seq` was kept, so a sequence that goes backwards passed and could erase a durable slot (INV-1). | `review_stale_middle_segment_cannot_erase_a_durable_slot` |
| 2 | BLOCKER | `ckpt_load.rs` (`add`) | A page that lost a slot to the overflow limit was already applied, and the loader was `broken` for good, so the one reread could not succeed. | `review_dropped_slot_allows_a_correct_reread` |
| 3 | BLOCKER | `ckpt_format.rs` (`decode_entry`) | A table chunk with a bad row (state, stream, reserved bytes) and a correct CRC decoded as valid. | `review_decode_checks_every_table_row` |
| 4 | SHOULD FIX | `ckpt_load.rs` (`new`) | `ckpt_first_seg` outside the file was not refused. `nbuckets` of a valid superblock sizes an allocation at once. | `review_out_of_file_first_segment_is_refused` |
| 5 | SHOULD FIX | `ckpt_format.rs` (`decode_entry`) | The padding was rounded on the absolute end, so an unaligned `at` gave an end outside the entry. | `review_entry_length_is_independent_of_prefix` |
| 6 | SHOULD FIX | `ckpt_load.rs` (`step`, `walk`) | The pending overflow run was copied for every segment, and an impossible count was kept until the flush. | `review_an_impossible_overflow_count_is_refused_at_the_page` |
| 7 | NOTE | `ckpt_load.rs` | `next_seg` of the last segment, `replay_off == SEG_SIZE`, `freq` bits on a slot. | `counts_that_differ_from_the_state_entry_are_refused` (new row) |
| 8 | NOTE | `ckpt_format.rs` (`write_len`) | The rounding overflowed for a fill near `u32::MAX`. | `review_write_len_is_total_over_u32` |

All eight claims were checked against the code and are correct.

## Follow-up

Each fix has a test that failed before it.

- Finding 1: fixed. `seg_seq` must be strictly larger than that of the segment before, not necessarily by 1. It is checked in `walk`, before anything of the segment is applied. Test `review_seg_seq_must_grow_along_the_chain` covers equal, smaller and a gap. The reviewer notes that this cannot authenticate every same-store substitution (a stale first segment, or an old page under a current header). Not changed.
- Finding 2: fixed. `add` counts the overflow buckets that the new pages need (7 slots per bucket, per chain, zero words skipped) before any import, and refuses with "overflow area full" if the total passes the limit. The loader is unchanged after that `Err`, also when the page spans two segments (`review_overflow_demand_is_checked_before_the_page_is_applied`). `broken` stays only as a guard for an import that disagrees with the count. The old test `a_dropped_slot_is_never_accepted` now asserts that the second `add` of the same image gives the same error, instead of a loader that stays failed.
- Finding 3: fixed. `decode_entry` checks every row of a kind 3 entry after the CRC. The loader names the bad row ("table entry 5: BadValue") with `entry_error`; `KIND_SEGTAB` became `pub(crate)` for that.
- Finding 4: fixed for the pointer. `CkptLoad::new` returns `Result<Option<CkptLoad>, String>` and refuses `ckpt_first_seg >= ssd_segs`. This changes the signature in `docs/stages/stage-6.md` T-6.3 (`-> Option<CkptLoad>`). Exact text for the doc: `pub(crate) fn new(sb: &Superblock) -> Result<Option<CkptLoad>, String>;` with the comment "`Ok(None)` when the superblock has no checkpoint; `Err` when `ckpt_first_seg` is outside the file." The caller of T-6.3 B must use it.
- Finding 5: fixed. The length of the entry is rounded, then `at` is added.
- Finding 6: fixed. `Progress` holds counts only (`Copy`); the words of the pending page live in `CkptLoad::pend`, and a segment stages only its own words (`Cur`). A count above `min(u32::MAX, ssd_segs * SEG_SIZE / 8)` is refused when the page is read.
- Finding 7: two parts done, one open.
  - `next_seg` of the last segment: not refused. `formats.md` section 7.1 says `NONE_U32` "if none", and `architecture.md` 12.3 step 6 reserves the next segment before the write, so no value is demanded for the last one.
  - `replay_off == SEG_SIZE`: refused. Step 2 of 12.3 moves a full tail to offset 64 of the next segment, so a writer never writes it. The check is now `replay_off >= SEG_SIZE`.
  - `freq` bits on an SSD slot: not changed. Section 9.2 says slots are written with `freq` 0, so a refusal is possible. It was not in the decision, so it is left to the coordinator.
- Finding 8: fixed. The fill is clamped to `SEG_SIZE` before the rounding.

## Open

- NOTE: `nbuckets` of a CRC-valid superblock (up to `u32::MAX`) makes `Index::new` allocate about 275 GB. The bound belongs to the superblock reader or to the recovery, outside this task.
- NOTE: the overflow limit is `OVF_BUCKETS_MAX` in `index.rs`, which is private; the loader keeps its own copy (`u32::MAX`). If the index changes the limit, `CkptLoad::ovf_limit` must follow.
- NOTE: `freq` bits (finding 7), see above.

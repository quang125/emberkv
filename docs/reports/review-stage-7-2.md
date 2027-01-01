# Stage 7 re-review: D-41 and the stricter checks (23d89c1..0940f2d)

## Verdict: BLOCK

Only because the branch does not compile. In the code, with that fixed, I found
no way to lose an acknowledged durable record or to bring an old value back.

## BLOCKER

### B1. HEAD 0940f2d does not build
crates/emberkv-core/src/cleaner.rs:659 and :661 call `Index::dropped()`. The
merge of task/T-7.8-checks replaced `dropped` in index.rs with `departed`.
`cargo build --release -p emberkv-sim` fails with two E0599. Each parent builds
on its own side of the change; the merge result does not. An uncommitted fix
(11 added lines in index.rs) sits in ~/code/wt/stage-7. It is not in the branch.
All runs below used that fix, applied temporarily.

## SHOULD FIX

### S1. The deferred/skipped checkpoint condition is wider than D-41 says
crates/emberkv-core/src/dstream.rs:46 `has_uncheckpointed()` is true for any
open D1/D2 segment, also when all of its bytes are synced and already in the
checkpoint in effect (a checkpoint does not close a copy segment that is not
full, dstream.rs sync_copies). Used by ckpt.rs:220 (periodic) and drain.rs:52
(shutdown).
Sequence: cleaner opens D1 as the last segment above RESERVE_CKPT; a checkpoint
records D1; the sweep ends with nothing pending (or there is no sweep); free <=
RESERVE_CKPT. From then on periodic checkpoints are off, and every normal
shutdown skips the clean checkpoint: next open is a recovery and the whole cache
is lost. Skipping gains nothing there, since D1 is already in the checkpoint and
recovery seals it the same way. Suggested condition: D1/D2 hold something the
checkpoint in effect does not have. From the code only; I did not reproduce the
idle state. No durable data is lost, and D0 growth stays bounded (D0 cannot get
a segment at free <= RESERVE_CKPT, reserve_clean is higher).

## NOTE

N1. A narrower form of F4 may remain. The space-short checkpoint (reclaim.rs:21,
row d via waits_for_a_checkpoint) is not gated by ckpt_would_wedge_cleaner.
Sequence: free == RESERVE_CKPT, pending 0, D1 open; row d takes a checkpoint
that records D1; crash before the cleaner finishes a segment; recovery seals D1,
no open copy segment, destination space 0, so only segments with rec_live == 0
can be swept. Not reproduced.

N2. cleaner.rs StallInfo / is_no_room_suppressed: after a NoRoom caused by a low
live estimate, the records already copied used up destination space. The segment
is set aside and retried later; if no other segment frees space this ends in a
resting cleaner (no busy loop, ERR_FULL to writers). Same as before D-41.

N3. ops.rs:1032-1046 cache_overflow_exceeds_reserve compares `next` (all SSD
segments assumed in use) with `now` (actual in use), so at an N boundary a new
cache key can get ERR_FULL although its bucket does not change N; the refusal
also comes before emergency eviction. Narrow; overwrites and RAM-only stores are
not affected. Durable PUT and replay can still grow the overflow area past the
reserve (unchanged).

N4. INV-24 in a release server: the detection only stores a string that nothing
reads outside the check functions (shard.rs:415), so it costs without acting.
Cost per cold GET/verify read: one extra candidates() (ops.rs expect_slot). Per
durable PUT: a BTreeMap insert/remove (holders) and a push to `departed`; per
departed slot of a held lock, a scan of the I/O table and one Vec (shard.rs:422).
Small next to the I/O, not measured.

N5. The shutdown skip branch (drain.rs:52-64) was hit 0 times in 200 seeds with
4..9 shutdowns, so the simulator does not cover it; only unit tests do.

N6. SegTab byte totals now depend on `fill`; recovery and the commit/copy
padding write `fill` outside SegTab::change. A temporary assert (maintained ==
scanned) in should_start_segs never fired in the runs below.

## Answers without a finding
- Sweep set aside: a segment with a read in flight is not selected or returned
  (reading count); a new sweep walks from the start, and liveness is asked of the
  index, so copied records are skipped and locked ones met again; the source
  becomes PendingFree only without references.
- Copy loops: I found none. Tail garbage merges converge; the lone all-live D2
  rule stops D2 into D2. Tombstone drop rule unchanged.
- WakeAt: the runtime ticks after every batch of events (driver.rs:823), so a
  stalled sweep is looked at again when anything happens; no hole found.

## Runs (release emberkv-sim, scenario cleaner, all PASS)
- as committed: seeds 0..200
- 54 SSD segments, 4..9 shutdowns, drift assert: seeds 0..200
- 54 segments, 0..1 shutdowns: 0..60 (133 durable ERR_FULL, no failure)
- 64 and 58 segments, 4..9 shutdowns: 0..60 each
With 4..9 shutdowns far fewer segments are swept (about 2-6 per seed), so those
runs test the cleaner weakly.

## Not checked
Unit tests, clippy, check.sh, mutants, scenario `all`, smaller reserve constants,
the new simulator INV-12/INV-19 code (inv12.rs, runner.rs) and the test bodies,
release cost measurements, formats of docs changes in architecture.md.

## Resolution (coordinator, 2027-01-01)

- B1: fixed in 3e8f37b, before this report was finished.
- S1: fixed. Only a copy segment that the checkpoint in effect does not have
  defers or skips a checkpoint (`CopyStreams::has_unrecorded`). Test:
  `a_checkpoint_waits_until_d1_and_d2_are_written_and_synced`.
- N1: open, a known limit. It needs a store with no space above `RESERVE_CKPT`,
  nothing pending, and a crash in one short window.
- N4: open. The cost is measured before H2 to H7.
- N2, N3, N5, N6: kept as they are.

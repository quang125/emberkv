# Review of T-7.5 (part 2 of the second review)

- **Commits reviewed:** `940ec7c..648971b`
- **Verdict:** `BLOCK`

## Findings and resolution

| ID | Level | Finding | Resolution on `stage/7` |
|---|---|---|---|
| P2-1 | BLOCKER | INV-18 accepted a copy in a `Free` segment. | Only D0, D1 and D2 segments in use are searched. |
| P2-2 | BLOCKER | INV-18 accepted the old bytes of a reused segment. | A segment is walked up to `durable`, and only under a header with its own `seg_seq`. Test `the_old_bytes_of_a_reused_segment_are_no_copy`. |
| P2-3 | BLOCKER | Leaving `Sealed` and reuse (clauses 1 and 4 of INV-12) were not checked. | The runner keeps the durable segments between steps (`inv12::Inv12Watch`), with unit tests. A `PendingFree` segment of another stream is rejected. |
| P2-4 | NOTE | `Originals::want` keys by LSN alone. | Left: an LSN belongs to one record. |
| P2-5 | BLOCKER | The `Sync` of the copies was lost or taken for a commit's. | The machine says when it is in flight; any `Sync` makes the written copies durable. Test `the_copy_points_follow_the_machine_and_any_sync`. |
| P2-6 | BLOCKER | Crashes meant to interrupt a shutdown waited for a step of the sweep. | They never aim at the sweep. Test `a_shutdown_crash_does_not_aim_at_the_sweep`. |
| P2-7 | SHOULD FIX | `read-done` and `copying` struck after the sweep was over. | Both hold only while the machine says the sweep is walking. |
| P2-8 | SHOULD FIX | A checkpoint was seen only from its first write. | The machine says when one is under way. |
| P2-9 | SHOULD FIX | A second read could force the crash that belongs before a sweep. | It does not. A sweep from RAM has no read and no such crash. |
| P2-10 | BLOCKER | `DEFAULT_SCENARIO` unchanged and no planted bugs. | The seven patches `T-7.5-a` to `-g` are added. `DEFAULT_SCENARIO` stays until the human decides. |
| P2-11 | NOTE | In `all`, a slow read could be faster than an ordinary one, and colliding keys were asked for with another bucket count. | Fixed in `draw_parameters` and `for_seed`. |
| P2-12 | NOTE | Limits of the model: no final read of every key; replies to closed connections are ignored. | Left as is. |

The summary line of `cleaner` and `all` counts the segments swept and returned, and how
often each point was reached and crashed at.

In `cleaner` and `all` the runner also asks for INV-24 after every step: the state it
forbids lasts only while a lock is held, and the planted bug `T-7.5-g` was otherwise
seen only later, as a lost write (INV-1).

## Results after the fixes (commit be62b8f)

- `scripts/check.sh`: `CHECK OK`.
- `scripts/mutants.sh T-7.5`: `MUTANTS OK 7/7` (a, c, d, e by INV-12, b by INV-11, f by INV-18,
  g by INV-24).
- `cleaner`, 1000 seeds, 4 jobs, 7151 s: `PASS 1000`. Segments swept 134799, returned 127866,
  durable puts `ERR_FULL` 0, `rec_live` forced 22148, crashes aimed 2778 (missed 2408).
  Reached/crashed: read-in-flight 103678/193, read-done 24495/82, copying 38137/91,
  copy-write 77131/170, copy-unsynced 59845/98, copy-sync 12587/35, sweep-end 109097/211,
  swept-before-ckpt 13808/360, ckpt-with-pending 12637/95.
- `all`, 1000 seeds: stopped early, no result; it did not pass.
- `ckpt`, `durable-basic`, `cold-read`, `cache-ssd` (300 seeds each): not run.

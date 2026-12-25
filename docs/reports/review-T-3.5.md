# Review D-24, D-25, T-3.5 (with T-3.6)

- **Commit:** `64f05c0` (BUG-1, D-24), `1a2906a` (D-25), `a482b05` (T-3.5), `9e3ee8f` (T-3.6). Scope `git diff stage/3..task/T-3.5`, branch head `9e3ee8f`.
- **Gates rerun:** not rerun, as requested (the author ran them; the 100,000-seed run was still going at the time of review).
- **Verdict:** D-24 PASS. D-25 PASS. T-3.5 PASS. T-3.6 has no findings (the spec says "review not needed", so it was only skimmed). No `BLOCK`.

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX (T-3.5) | [T-3.5-c.patch:3](crates/emberkv-sim/mutants/T-3.5-c.patch:3) | Since D-25 was added, planted bug `c` is mostly caught by `INV-19` (`Fatal` "the D0 log is damaged" on reopen), but `# expect:` lists only `INV-1, INV-6, INV-11`. The 6/6 gate passes because the first failing seed (59) happens to be `INV-1`. Changing anything that shifts the random sequence could make the gate fail even though the bug is still caught. `INV-19` is the correct consequence of this bug: replay skips over durable batches, and D-25 sees them later on. Following `sim.md` section 10: add `INV-19` to `expect` with a one-line explanation; no `D-n` needed. | Apply the patch file, run five seed ranges. `0..1000`: seed 59, `INV-1`. `1000..1100`, `2000..2100`, `3000..3100`, `4000..4100`: seeds 1019, 2026, 3011, 4008, all `INV-19`. Run. |
| 2 | SHOULD FIX (T-3.5, before stage 6) | [runner.rs:1387](crates/emberkv-sim/src/runner.rs:1387) | The simulator does not see two superblock errors: (a) the core overwrites the newest copy instead of the other one (against `formats.md` 8.1); (b) the shard goes to `Ready` before the superblock of the run has been synced. The INV-19 check requires only "one valid copy exists", and the copy written at `format` time always meets that. At stage 3 these two errors are nearly harmless, because the superblock carries only `epoch`. From stage 6 it points to the checkpoint, and falling back to the old copy loses data. The existing tests catch both, so this is a gap in the simulator, not in the core. Proposal for `Runner`: when a `Write` is submitted into the superblock area, the other copy must be durable, valid and have the largest `sb_seq` among durable copies; when the machine goes to `Ready`, the copy with the largest `sb_seq` must already be durable. | Mutant `superblock_offset(sb_seq + 1)` at `recover.rs:573`: `PASS 1000`; 9 tests fail. Mutant that calls `superblock_synced` as soon as `WriteDone` returns: `PASS 1000`; 2 tests fail. |
| 3 | SHOULD FIX (D-24, document) | [formats.md:290](docs/formats.md:290), [formats.md:66](docs/formats.md:66) | The safety of D-24 relies entirely on clients not being able to guess `store_id`, but the documents say only "generated randomly at creation". `hash_seed` is also "generated randomly at creation" and is sent to the client through `HELLO`. If the `format` command later takes both from a predictable seed generator, a client can derive `store_id` and BUG-1 returns. Sections 8.1 and D-24 should state: `store_id` comes from the operating system's random source, independent of `hash_seed`. No code generates `store_id` outside tests yet. | Read the documents; search `docs/` for "random", `getrandom`, `urandom`: no requirement on the source. |
| 4 | NOTE (T-3.5) | [model.rs:376](crates/emberkv-sim/src/model.rs:376) | A shard returning `ERR_FULL` for every durable command still passes `emberkv-sim --scenario durable-basic`, because `sim.md` 6.7 always allows this code. Only `cargo test` catches it, through `every_element_of_durable_basic_happens` (36 seeds). So a run of 5,000 or 100,000 seeds by itself does not prove that any durable command was confirmed. The CLI could print the total number of durable PUTs that returned `OK`, and require that number to be different from 0 after reopening. | Always `ERR_FULL`: `PASS 1000`. Only from the second open: `PASS 1000`. Both make the test above and `stage3_recover` fail. |
| 5 | NOTE (D-24) | [formats.md:127](docs/formats.md:127) | "The low 8 bytes of `store_id`" does not say which bytes of the 16-byte field in the superblock they are. The code takes the first 8 bytes, that is, offsets 16 to 23 of the superblock. The number should be stated directly. The rest of section 6 is precise enough to rewrite the code from it. | Rewrite the CRC in Python from `formats.md` alone: matches the byte pattern `GOLDEN_CACHE` (`0xEAA16A76`). |
| 6 | NOTE (D-24) | [decisions.md D-24](docs/decisions.md) | The limit "each blind guess succeeds with probability 2^-32" is correct, but the guesses add up: each block start in the log is one guess, so an 8 KiB value gives up to two guesses, and every block is tried on each store open (`note_epochs`). A 1 TiB log made entirely of the attacker's bytes gives about a 6% chance that the store cannot be opened. From stage 6, the log is cut short by checkpoints, so this number becomes much smaller. Only one sentence should be added to D-24. | Calculated by hand: 2^28 blocks divided by 2^32. |
| 7 | NOTE (process) | [STATE.md](docs/STATE.md) | T-3.5 and T-3.6 still say `TODO` although they have commits (it should be `REVIEW`). The T-3.4 line says "finding 1 became D-24", but it should be D-25. T-3.5 changes `cli.rs`, which is not in "Files touched" (it only adds one test). | Read the file. |

## Points checked closely

- **D-25 does not raise false alarms.** No valid history was found that breaks the argument:
  - Two records with the same `epoch` belong to one run. The new `epoch` becomes durable in the superblock before any record carries it, so a crash during opening does not give two runs records with the same `epoch`.
  - Each run leaves at most one unsynced batch. That batch's part in each segment is a contiguous range, so there is never an `L` ending in the middle of a block with `L + 1` at the start of the next block. This holds even for a batch spanning two segments and when the start of the batch is lost.
  - Old bytes in a reserved segment, in a segment where `Trim` had no effect, or in a reused segment: every real pair has `L` durable, and every later replay passes through `L`, so `L < want`.
  - A record that ends exactly at the end of a block is skipped, so the check can only miss data, not raise false alarms.
- **D-25 when it triggers:** reread exactly once, then continue from the end of the last record received (or from byte 0 when the segment is not yet in the chain). The first `Write` and `Trim` happen only in `end_replay` and `superblock_synced`, both after the check. The cases of missed data are as D-25 states; no other kind was found within its error scope.
- **D-24:** every `encode`, `decode` and `walk_segment` in the core takes a `RecordCrc` from `SegTab` or `Replay`, and both are built from the same `short_store_id(&sb)`. The RAM segments share `SegTab::append`. `set_home` checks and recomputes with the same value. `check_quick` does not compute the CRC, as `sim.md` 6.4 requires. The cost is copying 4 state bytes per record. `store_id` is not in `HELLO`, `STATS`, error replies or `Fatal` reasons. Keeping `ver = 1` goes against section 10 of `formats.md`, but D-24 states this and was approved.
- **SimDisk** matches `sim.md` section 3: `Sync` covers only writes that completed before submission; each unfinished write independently gets one of four fates, cut at 512 bytes; `trim_noop` only removes the INV-10 flag.
- **Runner and checker:** after each reopen, `check_invariants` runs and then GET runs on **every** key in both classes, compared as in 6.2. A store that cannot be opened, stops, or hangs on reopen is `INV-19`. Crashes that land during opening and during observation are also generated.
- **The author's planted bugs** (five seed ranges per bug): `a` gives `INV-17`, `b` gives `INV-10`, `d` gives `INV-18`, `e` gives `INV-11` in every range; `f` gives `INV-11` in four ranges and escapes in range `4000..4100` (100 seeds), so many seeds are needed, as the spec warned. All give the right cause. `c`: see finding 1.

## What was checked

16 self-written mutants, each up to 1,000 seeds of `durable-basic`:

| Mutant | Simulation result | Existing test |
|---|---|---|
| Returns `OK` for a durable DELETE after `WriteDone`, before `Sync` | `INV-1`, seed 9 | |
| Two-segment batch: `Sync` waits only for the last write | `INV-17`, seed 3 | |
| After reopen, keeps writing into the last durable block | `INV-17`, seed 0 | |
| `next_lsn` lower by 1 after a torn batch | `INV-11`, seed 1 | |
| An expired PUT during replay does not remove the old copy | `INV-1`, seed 0 | |
| A DELETE from an old run is skipped during replay | `INV-1`, seed 0 | |
| `prev_epoch` reset to 0 when moving to the next segment | `INV-11`, seed 17 | |
| `ERR_FULL` after a record was already appended | `INV-17`, seed 29 | |
| `Trim` of a reserved segment, issued late at the first `SyncDone` | `INV-18`, seed 1 | |
| D-25 reports every record with `lsn > want` | `INV-19`, seed 0 | |
| **Writes to the wrong superblock copy** | **survives, `PASS 1000`** | caught (9 tests) |
| **`Ready` before the superblock `Sync`** | **survives, `PASS 1000`** | caught (2 tests) |
| **`ERR_FULL` for every durable command** | **survives, `PASS 1000`** | caught |
| **`ERR_FULL` for durable commands from the second open** | **survives, `PASS 1000`** | caught |
| D-25 check turned off | survives, as expected (`sim.md` section 9: the fake disk does not corrupt durable data) | caught (3 tests in `stage3_recover`) |
| `Trim` of a reserved segment right at `Ready` | survives, equivalent: nothing has been written into it yet at that point | caught (1 test) |

Blank cells in the last column: not run, because the simulation already caught the bug.

## Not checked

- The random test for D-25 was not written separately. The conclusion "no false alarms" rests on the argument above and on `durable-basic` runs with no `Fatal`: 100 seeds on the original code, and the same 1,000 seeds on the three surviving superblock and `Trim` mutants, with the check still on.
- How D-25 interacts with checkpoints, the cleaner, and the D1 and D2 copies: reasoned from the documents only; there is no code yet. Must be reviewed again in stages 6 and 7.
- A newest superblock that is really corrupt, which makes `epoch` get reused (the limit of D-25 already noted): not tried.
- During the review, one test running on my `ERR_FULL` mutant used about 6 GB of RAM; for about ten minutes WSL accepted no new connections. I stopped that one process. The 100,000-seed simulation kept running afterward, but may be slower.

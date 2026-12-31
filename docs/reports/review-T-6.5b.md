# Review T-6.5, part B

- Commit: 38be6e01733803b48b6ace08522cb57e021a8f93 (stage/6...HEAD)
- Verdict: BLOCK

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | target/gate-T-6.5b.txt:2,10–11 | The supplied run reports a core unit failure and T-6.5-g escaping the all-mutant gate. The ckpt line is a trace fragment, with no PASS 5000. | Read the coordinator summary. R3 requires green gates. Independent checks follow. |
| 2 | BLOCKER | ckpt.rs:1489–1497, recover.rs:1496–1510,1569–1583 | Three existing fixtures violate INV-20. The first finishes a clean checkpoint while Ready. The others overwrite the rig's current disk copies with format writes and settle against the old Ready shard. D0Rig::check fails at shard.rs:731 before their intended assertions. | cargo test --release -p emberkv-core --lib gave 588 passed, 3 failed. Filter on the_replay_point_of_a_new_store or recovery_with_. Keep the invariant and put the fixtures in the correct phase or disk state. |
| 3 | BLOCKER | runner.rs:1343–1380, recover.rs:616–625 | The unmodified ckpt scenario violates INV-4 in acceptance 2. After a crash, GET Cache key-1757 returned 7716 bytes. | Release emberkv-sim --seeds 0..5000 --scenario ckpt --jobs 2 stopped at seed 45, step 29508, matching the supplied last step. |
| 4 | BLOCKER | T-6.5-g.patch:26–40,57–67 | The first failure is the same interrupted clean shutdown as #3. It does not establish detection of a mixed page. The reported invariant is outside the expected set. | Patched seed 14, step 61583, AfterSync in Stopping leaves dirty 39 and clean 40 (epoch 3). The reopen stays warm, INV-4 at 77985. Do not add INV-4 to the header on this evidence. |
| 5 | SHOULD FIX | scenario.rs:878–881,933–938, runner.rs:1893–1904 | The inherited slow-read draw is 1–5 ms inside the ordinary range ending at 6 ms. read_slows counts selecting that range even when it shortens the read. | Compare lat with at − now_ns at read_done_at. Use the measured install gap as direct evidence of the intended condition. |
| 6 | SHOULD FIX | check.rs:158–163, superblock.rs:170–173 | On a tie max_by_key picks B, while recover.rs:440 calls pick_superblock and takes A. The checker accepts a clean copy recovery would select. Correct alternating writes cannot produce this tie (formats.md §8.1). | In D0Rig::new encode the same epoch and sb_seq 3 twice, A clean at 0 and B dirty at 4096, both stable. Assert pick_superblock returns clean. A temporary assert_both(INV-20) failed with got Ok. See tie.log. |
| 7 | NOTE | scenario.rs:23,944 | Default and scenario landed in separate commits despite acceptance 1. | git log --oneline stage/6..HEAD and git show --stat d673e14. The final tree does use ckpt. |
| 8 | SHOULD FIX | runner.rs:1171–1175,1374–1376,1712–1726 | crash_after_warm is a window after a graceful reopen. It can increase with no warm recovery. clean_reopens also counts the attempt before Ready. | In a temporary copy force replay.warm false at recover.rs:616. Seed 0 passes with clean_reopens 2, crash_after_warm 1 and cache_found_after_clean 0 (cold.log). Track actual warm selection in the real-shard coverage probe. |

## Planted bugs
**g** failed with an unexpected INV-4 on seed 14, step 77985, key-1960 (7089 bytes). The unpatched binary passes --seed 14. The patch defers a nonempty overflow export to the next fill while keeping the main page counts. A changed schedule alone can also reach the baseline INV-4. The observed failure is not proof that split-page corruption was detected.

I applied each patch separately to a fresh copy of HEAD and ran release `--seeds 0..1000 --scenario ckpt --jobs 1` to first failure. All seven have the requested headers. Results for a–f follow.

| Patch | Seed / step | Result and causal check |
|---|---|---|
| a | 7 / 89256 | INV-19. LastWrite calls ckpt_synced directly. A visible pointer leads to segment 11, BadCrc at offset 64 after loss of unsynced data. |
| b | 10 / 27041 | INV-19. durable_lsn advances the state past the install mark without advancing replay_from. Replay cannot find LSN 2473 while segment 21 proves 2499 durable. |
| c | 0 / 72454 | INV-20. Warm end_replay calls superblock_synced with a new memory copy but no disk write. The stable copy fails at Ready epoch 4. |
| d | 2 / 24323 | INV-19. Taking and trimming live at ckpt_synced leaves the previous pointer targeting segment 5 with BadMagic. |
| e | 0 / 72453 | INV-19. The hot slot retains its RAM segment instead of home. The loader rejects page 0, segment outside disk. |
| f | 0 / 94185 | INV-19. Skipping cold drop_cache_slots leaves a cache slot at segment 16 offset 658624 with no record. Reopen Fatal wraps INV-7. |

The added INV-19 alternatives on b, e and f are justified by these specific traces under sim.md §10. Include those explanations in the task report.

**Additional independent changes.** Each isolated run starts at seed 0 with the same 1000-seed cap and stops on failure. Seed 0 passes on HEAD.

| Change | First evidence | Detected within 1000 |
|---|---|---|
| ckpt.rs:446 publish ckpt_lsn + 1 in the pointer only | 0 / 4148, INV-19, state 492 versus superblock 493 | Yes |
| ckpt.rs:301 zero the primary page before encoding | 0 / 4252, INV-1, missing durable key-0097 | Yes |
| ckpt.rs:302 zero just the overflow words, retaining counts | 0 / 72551, INV-1 after clean shutdown, missing durable key-0094 | Yes |
| recover.rs:1120 publish the previous epoch on warm start | 0 / 72456, INV-20, wrong in-memory epoch at Ready | Yes |

The existing core test `ckpt::tests::a_page_and_its_overflow_slots_are_of_one_tick` passed on HEAD and failed under g with zero overflow words instead of 13. This verifies the injected defect independently of the simulator. At T-6.5-g.patch:65 a page initially empty of overflow still skips deferral, so the injection covers pre-existing overflow only.

**g, direct detection.** Running the same patched CLI on `--seed 16 --scenario ckpt` fails at step 22284 with INV-19, segment 2 offset 33672, “more overflow slots of page 7 than its buckets count (13)”. HEAD passes seed 16. This is the intended effect, but the prescribed range stops at seed 14 first.


## What was checked

Read the T-6.5 contract, simulator rules, checkpoint ordering and supplied gate summary.
**INV-20 and reopen ordering.** check.rs:116–169 shares the same Ready and file guard for both depths. Missing memory, clean or wrong epoch fail. It filters each whole copy by stability and successful decode before maximizing sb_seq, then requires dirty and current epoch. Neither an older clean copy nor a newer invalid or unstable copy wins. No valid stable copy fails. This matches the stated predicate. A stale in-memory pointer or sb_seq with the right epoch and dirty bit can pass, as can a higher dirty disk sequence with a different checkpoint pointer. Equality of those fields is outside INV-20. Runner checks latest visible durability separately at runner.rs:1228–1244, then check_now before observation on either reopen. Fatal during reopening maps to INV-19 at 2471–2476. Pre-crash, post-SyncDone and write-side checks remain at 1349,2249,2385.

**Seed 45 trace.** At step 13104 an aimed AfterSync hit in Stopping. After SimDisk::crash the copies were (sequence 19, clean, epoch 1) and (18, dirty, epoch 1). The clean write had already been submitted (ckpt.rs:442–453). Section 3 allows it to persist in full even before WriteDone. At recover.rs:616 the clean copy, has_cache and two good copies permit warm recovery, and the warm path persisted to end_replay. The runner uses on_crash for interrupted shutdown, so section 6.2 rejects that cache hit. This conflicts with warm eligibility on a disk indistinguishable from a completed shutdown. Resolve the contract before changing the oracle or the crash distribution.

**Independent counters.** Ran the release measurement probe over 9712..9760 (48 seeds, 32.05 s, 0.668 s per seed). Structural checks sampled peak SSD bytes 43,618,304, narrow overflow buckets 423 and verify reads 922. Live-segment fill includes obsolete bytes and verify reads alone do not establish a durable install gap. Independent counters at checkpoint start found 37 starts with durable_lsn > install.mark(). At handle/tick entry with Fill pending, index::release and alloc recorded 78 frees and 95 allocations from the free list. These totals do not pair individual bucket IDs. All 12 warm-window crashes followed a replay still warm at end_replay.

```text
crashes 132   checkpoints 1840   checkpoints_multi 347
shutdowns 51  clean_reopens 51   crash_in_stopping 17
crash_after_warm 12   cache_found_after_clean 1856
read_flips 9868   read_errs 5225   read_slows 12880
read_faults_booting 227   read_faults_ready 14866
aims_missed 10/95   reopens 183   crash_torn 75
```

| CkptPoint | 9712..9760 strikes | Matching aims | 0..24 strikes | Matching aims |
|---|---:|---:|---:|---:|
| BetweenWrites | 5 | 4 | 2 | 2 |
| BeforeSync | 34 | 21 | 18 | 13 |
| SyncInFlight | 16 | 13 | 12 | 12 |
| AfterSync | 14 | 14 | 9 | 9 |
| SbWriteInFlight | 14 | 9 | 10 | 6 |
| SbSyncInFlight | 14 | 11 | 7 | 6 |
| AfterEffect | 16 | 13 | 10 | 10 |

Joined count_aim to crash by seed and step. Every point has direct hits in both samples. The fixed range missed 4/62. At 9758 step 103678, a missed SbSyncInFlight credited AfterEffect. Other extra strikes in the independent sample were unaimed. The test at stage6_runner.rs:1033–1036 checks strikes and an aggregate miss bound, so does not require matching aims per point.

**Core necessity.** In an isolated copy I removed only the check_ready_superblock call. Both check::durable_tests::ready_ tests failed with “want INV-20, got Ok”. Separately removing only D0Rig::with's disk.poke failed both with “newest valid stable superblock is missing” (nocheck.log, nodisk.log). With HEAD both pass. The imports, shared helper, two tests and correctly offset rig write are focused changes. No runtime write or recovery behavior changed. The older fixtures still need repair (#2). The tie in #6 is the edge case to the unique-maximum rule.

**Existing tests and scenarios.** Release stage6_runner passed 25 with one ignored measurement, including the unchanged golden digests and zero new counters on older scenarios, real shard reopens and FatalAfterClean. All 16 scenario unit tests passed. The nbuckets assertion now applies only to collide_tags (scenario.rs:1129). This narrows a general assertion for noncolliding scenarios, with no loss for existing shard scenarios. Tests for default and list membership now account for ckpt. Older scenario parameters, golden values, checks and fault rules were retained. No legacy scenario draws an aim. The only runner diff biases enabled checkpoint targets. The CLI tests do not hardcode cache-ssd. The new default is present at HEAD, but the scenario was added in 51238f6 and the default changed separately in d673e14, contrary to the same-commit requirement and R7 (five commits since 2a4ef6c).

**Load and fault cross-check.** A second probe over 9712..9736 summed the encoded lengths of records reached from index slots at structural checks (check.rs:781–806), peaking at 41,631,944 bytes versus 33,554,432 RAM bytes. It logged 78 boot flips and 40 boot errors at submission. Of 7,278 slow selections, 3,620 replaced a longer ordinary latency with a shorter one (load.log). The tuned workload uses 16 or 320 pages, one per tick, 8192 keys per class, 25% durable, 60% PUT and 10% DELETE, cache-enabled SSD, TTL floor 600 seconds for expiring PUTs, 48 KiB D0 threshold and 1 s interval. The inherited cache-ssd slow range itself predates the diff.


## Not checked

The review run was cut off by the provider before the reviewer wrote this section. Reviewer: gpt-6.3-astra; author of the code: gpt-6.2-sol.

## Resolution

1. Gates: they run again on the final commit; the result is in the merge.
2. Fixed in 7f23acb: the three fixtures have a valid disk state, INV-20 is unchanged.
3. Contract gap, not a core bug: D-36 (a3a9924). The runner reads the disk after the crash and decides by itself whether a warm start is allowed (bba98fd). Wrong, stale and deleted values still fail INV-4.
4. Fixed by 3; mutant g is now caught by INV-19, the split page (df59eba).
5. Fixed in b1f1212: a slow read of `ckpt` takes 7 to 12 ms, above the ordinary 6 ms. Older scenarios keep their digests.
6. Fixed in a3974d2, with a test that failed before.
7. Accepted: the history is not rewritten.
8. Fixed in b1f1212: `clean_reopens` counts at `Ready`, and the coverage test counts warm starts and the crashes after them on the real shard. With `warm` forced to false both are 0 and the test fails.

About half of the clean reopens of `ckpt` find an empty cache. That is the contract: a cache record that is only in RAM is dropped at shutdown (`architecture.md` section 13.3, step 4).

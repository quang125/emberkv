# Review T-8.1

Commit: ddc756b (T-8.1: format and open a store of several shards), checked against base 3f9018c

- Verdict: PASS

No invariant can be broken, no check became weaker, every acceptance criterion has a test. Three code paths that the contract names had no test (findings 1 to 3); proposed tests are in target/proposed-tests.patch and kill the matching planted bugs.

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | store.rs:191-197 | Contract step 4 (a failure in shard k removes the shard files made before it, locks held) has no test: planted bug P6 survives all existing tests. The code itself is right (probe A: with an error injected at every fallocate/pwrite/fsync/linkat/unlink call, 3 shards, the directory is empty afterwards). | proposed test `a_failure_in_a_later_shard_removes_the_shards_made_before_it` |
| 2 | SHOULD FIX | store.rs:161-163 | Contract step 2 (directory lock against two `format` commands) has no test: P8 (lock removed) survives. | proposed test `a_locked_directory_stops_format_before_it_changes_anything` |
| 3 | NOTE | store.rs:512-524 | Non-UTF-8 `shard-*.dat` names are now listed (the base skipped them); no test, P12 survives. Behaviour is right (format refuses without --force, --force deletes it, run refuses with a clear reason). | proposed test `a_non_utf8_shard_name_counts_as_an_old_store` |
| 4 | NOTE | store.rs:245-254 | `--force` removes old files one by one after all locks are held; if one removal fails (e.g. a directory named `shard-007.dat`), earlier old files are already gone and no new store exists. Contract says only "if any lock is missing, delete nothing", so it is allowed. | `mkdir shard-007.dat` in a store, `format --force`: exit 1, shard-000/001 gone |
| 5 | NOTE | store.rs:194 | Cleanup removes earlier shards by name without comparing the inode (other paths do). Safe while the directory lock is held. | code |
| 6 | NOTE | store.rs:265-303 | Two old names that are hard links of one inode make `--force` wait 5 s and fail "in use" (the file is locked by itself). Nothing is deleted. | `ln shard-000.dat shard-001.dat`, `format --force` |
| 7 | NOTE | after a crash | A partial store left by a killed `format` makes plain `format` say "use --force" (right, but surprising); `--force` cleans it and the stale `.shard-*.tmp`. | probe B |
| 8 | NOTE | commit message | Tagged [INV-19]; stage-8.md T-8.1 says Invariants: INV-21. | docs/invariants.md |
| 9 | NOTE | test | `only_the_last_shard_syncs_the_directory` is NEW against base 3f9018c, not changed. Its expectation is correct (last step is `sync dir` only for the last shard, one sync in total). Order file sync, link, remove, dir sync is covered by the one-shard test. | git show 3f9018c |
| 10 | NOTE | stage-8.md | English of the contract matches the code on every point I checked (order of steps, 5 s shared limit, 0600, sb_seq 1 and 2, ram split with remainder dropped, code 2 after the whole store is checked). Only mismatch: the INV tag above. | read |

## Planted bugs
Run: `cargo test -p emberkv-server --no-fail-fast` (unit + tests/store.rs + ram_only), one bug at a time, tree restored each time.
| id | change | noticed by |
|---|---|---|
| P1 | dir sync after every shard | unit only_the_last_shard_syncs_the_directory |
| P2 | dir sync never | 3 unit tests (build_store order and failure steps) |
| P3 | store_id not compared | store.rs reject_inconsistent_last_shard |
| P4 | hash_seed not compared | reject_inconsistent_last_shard |
| P5 | ram not divided by n | split_ram_per_shard |
| P6 | no cleanup of earlier shards on failure | NONE (finding 1); new test kills it |
| P7 | file mode 0644 | format_makes_one_zeroed_file..., force_replaces_the_store... |
| P8 | no directory lock | NONE (finding 2); new test kills it |
| P9 | --force removes only as many old files as new shards | force_changes_shard_count, force_waits_for_the_last_lock... |
| P10 | RAM check before the shard checks | ram_gb_must_give..., run_refuses_a_bad_store..., split_ram_per_shard |
| P11 | port bound before the store is checked | kill_9 test, a_second_run_and_format_force... |
| P12 | non-UTF-8 names skipped | NONE (finding 3); new test kills it |
| P13 | MAX_SHARDS 999 | lib unit format_accepts_counts_that_fit_three_digit_shard_names |
| P14 | busy old file ignored, deleted anyway | a_second_run_and_format_force..., force_refuses_when_the_file_is_replaced... |
| P15 | stale temp removed even when locked | format_removes_an_unlocked_temp_file_and_keeps_a_locked_one |
| P16 | `shard_id != position` check removed | NONE, equivalent: the file-name check and `shard_id >= nshards` already cover it |
| P17 | link before the second file sync | format_allocates_writes_a_then_b_and_syncs... |
| P18 | hash_seed differs per shard | format_four_shards and 2 more |
| P19 | multi-shard run exits 1 not 2 | only_serving_multiple_shards..., split_ram_per_shard |
| P20 | Hello nshards = 1 | open_locks_every_shard |

## What was checked
- Baseline `cargo test -p emberkv-server`: unit 30, ram_only 10, store 32 + 1 ignored (200-round kill test), all green; io_uring works here.
- Lost behaviour: 0600, hard_link, remove_stale_temps, lock_and_remove (with the deadline now shared), read_if_same, plan_format overflow, `no_ttl_classes: false` are all kept. `--wall-scale` and `--no-ttl-classes` do not exist on base 3f9018c, so nothing was lost.
- Probe A (LD_PRELOAD fault injector, errors EIO at call 1..9 of fallocate, pwrite64, fsync, linkat, unlink; 3 shards): exit 1, directory empty each time, also for dir sync failure.
- Probe B (kill -9 before and after each of those calls): the result is always either a complete store (`run` code 2 "not supported yet") or a refused one (`run` code 1, count mismatch or no store); `format --force` afterwards succeeds and removes the temp files. Power loss is not simulated; argument: file data is synced before link, the directory entries are all-or-nothing by name set, a mixed old/new set after `--force` fails the store_id or count check.
- Probe C: two concurrent `format`, with and without --force: one wins, the other gets "already holds" or ends with a consistent store; no temp left. Probe D: directory locked elsewhere: exit 1 "in use", nothing created. Probe F: dangling symlink, symlink to an outside file (link removed, target kept), non-UTF-8 name, foreign file `other.txt` untouched.
- run: order of checks (shard checks, then RAM split, then code 2), locks released on every error (Vec dropped), store_id and hash_seed never in a message (read all error strings; tests check hex and decimal).

## Not checked
- `scripts/check.sh` (fmt, clippy, whole workspace) and the simulation gate were not run; only the emberkv-server crate tests.
- Real power loss; behaviour on a file system without flock on directories; `--shards 1000` (only the usage check in lib tests); the 200-round kill test.
- `format` beside a live multi-shard `run` (not servable until T-8.2); the one-shard case is covered by an existing test.

## Follow-up (coordinator)

- Findings 1 and 2 and the listing of names that are not UTF-8: the proposed tests are in the repository.
- The other notes are accepted as they are; the contract allows them.

# Review T-1.7

- **Commit:** `adf7ac5c6a2978b9f289996ccac7e709f62a8831`
- **Gates rerun:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `scripts/lint-core.sh` all pass. The workspace has 96 passing tests, including 47 tests of `emberkv-sim`. The lint prints `LINT OK`.
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [model.rs:398](crates/emberkv-sim/src/model.rs:398) | The PUT that receives `NOT_FOUND` is correctly flagged with `INV-23`, but `forget` leaves the PUT in the list in an unclear state. Under section 6.7, a write that receives a code other than `OK` must be discarded. | Send a durable PUT, get `NOT_FOUND`, then have a GET return that PUT's value. The GET is accepted, while it must report `INV-6`. |
| 2 | BLOCKER | [model.rs:216](crates/emberkv-sim/src/model.rs:216) | `settle` only confirms a candidate that is still uncertain. A PUT that a GET observed while it was still waiting for `OK` can revert to uncertain when the connection closes. Section 6.7 requires that the candidate matched by observation be settled. | Confirm durable PUT `v1`, send PUT `v2`, have a GET on another connection return `v2` before that PUT gets a reply. Close the connection of PUT `v2`, then have the next GET return `v1`. The model accepts `v1`, while it must report `INV-3`. |
| 3 | BLOCKER | [model.rs:244](crates/emberkv-sim/src/model.rs:244), [model.rs:381](crates/emberkv-sim/src/model.rs:381) | The model checks the phase when it sees `ERR_NOT_READY` or `ERR_SHUTTING_DOWN`, but still accepts a normal reply or `ERR_FULL` in a phase that must refuse new requests. `architecture.md` section 4.2 requires the reply for `Booting` and `Draining`. | Send a valid PUT in `Booting`, get `OK` or `ERR_FULL`. Send a PUT in `Draining`, get `OK`. All three are accepted, while they must report `INV-23`. |
| 4 | BLOCKER | [model.rs:569](crates/emberkv-sim/src/model.rs:569) | When observing the cache right after a crash, the signature check runs before the rule that the cache must be empty. Section 6.2 and acceptance 7 require `INV-4` if the cache returns a value in this observation. | Call `on_crash`, then observe a cache key that returns `Value([1])`. The model reports `INV-2`, while it must report `INV-4`. |
| 5 | BLOCKER | [model.rs:619](crates/emberkv-sim/src/model.rs:619) | When observing the cache after a clean shutdown, the Model uses the whole candidate set of the GET at run time. Section 6.3 and acceptance 8 require the newest value or `NOT_FOUND`. | Confirm cache PUT `v1`, send PUT `v2`, close the connection before a reply, then call `on_clean_restart`. Observing `v1` is accepted, while under section 6.3 it must report `INV-3`. |
| 6 | BLOCKER | [model.rs:627](crates/emberkv-sim/src/model.rs:627) | After a clean shutdown, a durable value whose TTL has expired is tagged `INV-5` by the run-time GET table. Section 6.3 and acceptance 8 tag `INV-1` for a durable result that differs from the model. | Confirm durable PUT sent at 1000 with TTL 10 seconds, call `on_clean_restart`, then observe that same value at 1010. The model reports `INV-5`, while the candidate gives `NOT_FOUND` and it must report `INV-1`. |
| 7 | SHOULD FIX | [model.rs:864](crates/emberkv-sim/src/model.rs:864) | The TTL test records the `OK` of a PUT at 1005 and only then sends a GET with `wall_s = 1000`. The simulated clock must move forward. | Change the send time of the first GET to 1005, keep the reply times 1009 and 1010. This time sequence already passed in the control test in `/tmp`. |

## What was checked

- Read `git log --oneline -5` and the diff of the commit. Checked each Contract item, the common conventions for types and unit test placement, and all 20 acceptance criteria. The existing tests for acceptance 7 and 8 miss the cases in findings 4–6.
- Checked each row and the priority order of the GET table, the candidate set at run time and at reopen, the way an uncertain command is settled, the TTL at the time a `Reply` is emitted, and the error codes by phase. Four control tests with valid replies all pass. Eight tests that reproduce the findings confirm the six BLOCKER findings.
- Checked the `(conn, req_id)` mapping, repeated replies or replies with no pending request, `unanswered`, connection closing on crash and clean shutdown, the structural check cycle, and the table of 24 IDs.
- Tried eight independent mutants in `/tmp`. The suite catches all eight, including changing the 64 cycle to 63, changing the expiry boundary, loosening `ERR_NOT_READY`, removing the comparison after the signature, keeping a refused PUT, removing the confirmation of an uncertain command, removing the cache check before a crash, and removing the connection close on clean shutdown. Two probing changes for findings 1 and 6 both pass all 47 existing tests, which confirms the gap in testing.
- Manual review of R4 under D-21 at commit `97fa663`. The T-1.7 diff touches only `emberkv-sim`. Going through the calls and macros in `emberkv-core`, no I/O path, clock read or random number generation was found. The worktree is clean after the review.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh` are not on the branch yet. The four component commands of `check.sh` were run separately. The simulation gate `quick` and the crash and clean shutdown flow through `Runner` could not be run on this commit.
## Re-review 2

- **Commit:** `2c2a1795fc058c033e3e8e3324fee2c0bf537728` (`T-1.7: fix review drop non-OK writes, settle seen writes, phase replies, restart observation rules`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 102 tests, including 53 tests of `emberkv-sim`. `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** BLOCK

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [model.rs:432](crates/emberkv-sim/src/model.rs:432) | The new exception for `bad = true` allows input-validation error codes when the request has been fed to the machine in the `Booting` or `Draining` phase. `sim.md` section 6.7 requires `bad = true` for those codes to be valid. `architecture.md` sections 4.2 and 13.3 also require the machine to return the phase's refusal code for a new request. | Send a GET with an empty key and `bad = true` in each phase, and get `ERR_BAD_REQUEST`. Both are accepted, while they must report `INV-23`. The control cases with `ERR_NOT_READY` and `ERR_SHUTTING_DOWN` respectively both pass. |
| 2 | BLOCKER | [model.rs:444](crates/emberkv-sim/src/model.rs:444) | In `Ready`, `Model` accepts `OK` for an invalid PUT and confirms the write anyway. `architecture.md` sections 9 and 18 require the size limit to be checked before writing, and `ERR_TOO_LARGE` to be returned when the value exceeds the limit. | Send a durable PUT with a value of length `VAL_MAX + 1`, with a valid signature and `bad = true`. Get `OK`, then have a valid GET on the same key return that value. Both pass. The first `OK` reply must be reported as `INV-23`. |
| 3 | BLOCKER | [model.rs:637](crates/emberkv-sim/src/model.rs:637) | After a clean shutdown, `NOT_FOUND` skips the settle step even when it matches the latest DELETE. `sim.md` section 6.7 exempts only the `NOT_FOUND` of the cache at run time from settling. Skipping the settle lets an old version appear in the next GET. | A cache PUT `v1` gets `OK`, send a DELETE on the same key, then close the connection before a reply. Call `on_clean_restart`, observe `NOT_FOUND`, then have a normal GET return `v1`. The model accepts `v1`, while the DELETE already matches the observation and the GET must report `INV-3`. |
| 4 | SHOULD FIX | [model.rs:1669](crates/emberkv-sim/src/model.rs:1669) | The test that observes the cache value after a clean shutdown stops as soon as the newest version is accepted. It misses a regression in the step that settles the version just seen. | Remove only the `settle` call when observing a cache value after a clean shutdown. All 53 unit tests still pass. The added test, which confirms PUT `v1`, leaves PUT `v2` uncertain, observes `v2` after a clean shutdown, and then has a GET see `v1`, catches this mutant. |

### What was checked

- Read `git log --oneline 4478438..HEAD` and `git show` of the only commit in that range. Checked the whole `Model` and `Checker` against the Contract, the common conventions, and the 20 acceptance criteria.
- Re-ran the reproduction sequences from the previous report through `Checker`. The six BLOCKER cases all reproduce on `4478438` and give the correct codes on HEAD for the old sequences. The SHOULD FIX case on TTL used the time advancing from 1000 through 1005 to 1009 and 1010. Finding 1 above is in the new `bad = true` branch.
- Settling a PUT that a GET observed while it was still waiting for a reply matches `sim.md` section 6.7. Through `Checker`, the PUT stays in `unanswered` until the connection closes. `architecture.md` sections 6.3 and 9.3 require that a durable PUT is installed after the commit, and then replies before releasing the lock so that a GET on the same key can run.
- Tried eight independent mutants. The existing suite catches seven, including regressions in error codes, settling of writes, recovery, and TTL boundaries. The added test catches the remaining mutant from finding 4.
- Manual review of R4 under D-21 at `97fa663`. The T-1.7 diff does not touch `emberkv-core`. All tests ran on a copy in `/tmp`, and the worktree is clean after the review.

### Not checked

- HEAD only has `scripts/lint-core.sh` in `scripts/`. `scripts/check.sh`, `scripts/sim.sh` and `Runner` are not on the branch yet, so the simulation gate `quick` and the crash and clean shutdown flow through `Runner` could not be run.
## Re-review 3

- **Commit:** `00db4e691dbc23116ca4a5579d6713768aadc1d0` (`T-1.7: fix review phase error only outside Ready, defect codes for bad requests, settle cache NOT_FOUND after clean restart`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 106 tests, including 57 tests of `emberkv-sim`. `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** BLOCK

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [model.rs:381](crates/emberkv-sim/src/model.rs:381) | A PUT that must be refused still enters the candidate set. A command is removed only when `on_reply` receives a reply. If the connection closes or the machine crashes before that, the command becomes uncertain and its value is accepted. | Confirm durable PUT `v1`, send PUT `v2` of length `VAL_MAX + 1` with `bad = true` in `Ready`. While the PUT is pending, a GET that returns `v1` is reported as `INV-3` even though it is valid. If the connection of the PUT closes or the machine crashes before a reply, a GET or an observation after reopen that returns `v2` is accepted, instead of `INV-6`. The valid PUT sent in `Draining` followed by a crash also slips through. |
| 2 | BLOCKER | [model.rs:699](crates/emberkv-sim/src/model.rs:699) | After a clean shutdown, a `NOT_FOUND` for a latest PUT that is still within its TTL goes through the path that does not settle. A normal GET afterwards then reconsiders the old candidate chain and may accept a version that section 6.3 has removed at the time of reopen. | Confirm cache PUT `v1`, send PUT `v2` with no TTL, then close the connection before a reply. Call `on_clean_restart`, observe `NOT_FOUND`, then have a GET return `v1` when there is no new write. `Model` accepts `v1` instead of reporting `INV-3`. |
| 3 | BLOCKER | [model.rs:439](crates/emberkv-sim/src/model.rs:439) | A PUT that a GET has observed can later receive `ERR_FULL`, and the whole chain still passes. `on_reply` removes the write and ignores the contradiction with the value that was returned. Section 6.7 requires that a write receiving a code other than `OK` has no effect. | Confirm durable PUT `v1`, send PUT `v2`, have a GET return `v2` while the PUT is still pending. Then return `ERR_FULL` for the PUT and have the next GET return `v1`. All three replies pass. The contradiction must be detected when `ERR_FULL` is received. |
| 4 | SHOULD FIX | [model.rs:302](crates/emberkv-sim/src/model.rs:302), [model.rs:622](crates/emberkv-sim/src/model.rs:622) | The unit tests miss the valid code for `STATS bad`, and the cache `NOT_FOUND` rule at run time does not settle a write. | Try two mutants separately. Change the `STATS bad` code to `ERR_WRONG_SHARD`, or enable settling of the cache `NOT_FOUND` at run time. Each mutant still passes all 57 unit tests. The added test catches both, with the cache case using the confirmed PUT `v1`, an uncertain DELETE, and then GETs that return `NOT_FOUND` and `v1` respectively. |

### What was checked

- Read `git log --oneline cd4ff27..HEAD` and `git show` of the only commit. Checked `Model` and `Checker` against the Contract, the common conventions, and all 20 acceptance criteria.
- Re-ran all the BLOCKER and SHOULD FIX cases of the two previous reports through `Checker`. The old cases all give the expected results on HEAD, including the TTL sequence `1000 → 1005 → 1009 → 1010` and the two cases of settling the cache after a clean shutdown. The current unit tests catch the mutant that removes settling when observing a cache value.
- The priority order of codes by phase matches the lifecycle of the shard. In `Ready`, the defect codes are correct at the boundaries tried. With an empty key and a value over the limit at the same time, both `ERR_BAD_REQUEST` and `ERR_TOO_LARGE` have grounds, and `ERR_WRONG_SHARD` is rejected. `STATS bad` receives `ERR_BAD_REQUEST` because `Op::Stats` has no key to classify by length or shard.
- Manual review of R4 under D-21 at `97fa663`. All tests ran on a copy in `/tmp`. The worktree is clean after the review.

### Not checked

- The branch does not have `scripts/check.sh`, `scripts/sim.sh` and `Runner`. The four component commands of `check.sh` were all run. The simulation gate `quick` and the crash and clean shutdown flow through `Runner` could not be run.
## Re-review 4

- **Commit:** `cd71fdfde8df4b738632200b0c560418565265d5` (`T-1.7: fix review refused writes never candidates, cache NOT_FOUND after clean restart means absent, seen write then error reply`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 111 tests, including 62 tests of `emberkv-sim`. `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** BLOCK

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [`NOT_FOUND` branch](crates/emberkv-sim/src/model.rs:721), [reply error check](crates/emberkv-sim/src/model.rs:504) | A `NOT_FOUND` can prove that a pending durable write took effect. This branch settles the candidate but ignores the `seen` mark, so a later `ERR_FULL` is accepted, even though the refused write is the only way to explain the GET result. Under `sim.md` section 6.7, a write that is observed to take effect and receives a code other than `OK` is `INV-6`. | **DELETE:** durable PUT `v1` with no TTL gets `OK`. Send a DELETE on the same key, have a GET return `NOT_FOUND` while the DELETE is still pending, then return `ERR_FULL` for the DELETE. **Expired PUT:** keep `v1` as above, send PUT `v2` with TTL 10 seconds at 1000, have a GET return `NOT_FOUND` at 1010 while the PUT is still pending, then return `ERR_FULL` for the PUT. In both cases, `Checker` accepts `ERR_FULL` and the next GET returns `v1`. It must report `INV-6` at the `ERR_FULL` reply. |
| 2 | SHOULD FIX | [Test that refused writes must not take effect](crates/emberkv-sim/src/model.rs:2019) | The unit tests cover PUT outside `Ready` and DELETE with `bad = true` in `Ready`, but miss DELETE outside `Ready`. A mutant that puts a DELETE with valid input into the write list in every phase still passes all 62 unit tests. | In a copy, change the condition of the DELETE branch alone from `takes_effect` to `!bad`. Confirm durable PUT `v1`, send a DELETE with `bad = false` in `Draining`, then crash before a reply. The original reports `INV-1` when the `NOT_FOUND` is observed after reopen. The mutant accepts `NOT_FOUND`. |

### What was checked

- Read `git log --oneline 6a052cb..HEAD` and `git show` of the only commit in that range. Checked the whole `Model` and `Checker` against the Contract, the common conventions, and the 20 acceptance criteria.
- Re-ran 16 tests through `Checker` covering every BLOCKER and SHOULD FIX item of the previous three reports. The old sequences all give the expected results, including the TTL boundary `1000 → 1005 → 1009 → 1010`. The existing tests catch three of the earlier mutants: settling of the cache value after a clean shutdown, the error code for `STATS bad`, and settling of the cache `NOT_FOUND` at run time.
- Discarding PUT and DELETE that must be refused early matches the phase and input rules. Keeping the PUT signature lets table 6.1 identify the correct value of the invalidated command and report `INV-6`. Only the observation of the durable group after a clean shutdown uses `INV-1` under section 6.3.
- The absence of a settled mark after a clean shutdown matches the cache `NOT_FOUND`, including when the latest PUT is still within its TTL. Both confirmed and uncertain PUTs were checked. Both old values are rejected, and the new PUT can still be read afterwards.
- Reporting `INV-6` when a PUT has already exposed the value and then receives `ERR_FULL` matches section 6.7. For `NOT_FOUND`, the control checks were the durable DELETE on a key that was empty, and the case where the cache may lose a record at run time. Both still allow `ERR_FULL` when the observation has not proven that the write took effect.
- Manual review of R4 under D-21 at `97fa663`. T-1.7 does not touch `emberkv-core`. All tests and mutants ran in `/tmp`. The worktree is clean after the review.

### Not checked

- HEAD does not have `scripts/check.sh`, `scripts/sim.sh` and `Runner`. The four component commands of `check.sh` were run. The simulation gate `quick`, the crash and clean shutdown flow through `Runner`, and the check of all responses at `Stopped` and at the end of the run were not checked.
## Re-review 5

- **Commit:** `aa6ef9eda3282eb52bb0f64c2103ea8c6207fa71` (`T-1.7: fix review NOT_FOUND proving a pending write marks it seen, DELETE outside Ready test`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 114 tests, including 65 tests of `emberkv-sim`. `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** PASS

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [model.rs:312](crates/emberkv-sim/src/model.rs:312), [model.rs:315](crates/emberkv-sim/src/model.rs:315) | The unit tests miss two branches of `mark_if_proven`. (a) The commit says the `seen` mark still reaches a pending write that a previous GET settled, but no test keeps that behavior. (b) When `m` is removed, the candidate set must include the whole chain of uncertain commands below `m`, but no test keeps this either. | Try each mutant separately in `/tmp`. **(a)** Change `if proven {` to `if proven && list[m].state == WriteState::Sent {`. All 65 unit tests still pass. The test catches the mutant: durable PUT `v1` gets `OK`, send DELETE `d1` then DELETE `d2`, GET returns `NOT_FOUND`, `d1` receives `ERR_FULL`, GET returns `NOT_FOUND` again, then `d2` receives `ERR_FULL`. The original reports `INV-6`. The mutant accepts, even though now only `d2` explains the second GET. **(b)** Change `candidates(&rest, rule.before, rule.scope)` to `candidates(&rest, rule.before, Scope::Latest)`. All 65 tests still pass. The test catches the mutant: durable PUT `v0` gets `OK`, DELETE gets `OK`, PUT `v1` loses the connection, DELETE `d` is still pending, PUT `v3` loses the connection, GET returns `NOT_FOUND`, then `d` receives `ERR_FULL`. The original accepts, because the confirmed DELETE also explains the `NOT_FOUND`. The mutant reports `INV-6`. |
| 2 | NOTE | [model.rs:312](crates/emberkv-sim/src/model.rs:312) | This is the reverse side of the limit that was accepted for two commands waiting together. When `m` is removed, the calculation treats the commands still in the "sent" state as having taken effect. So `m` can be marked even when every pending command that was refused would also explain the observation. A correct machine cannot produce this order, because a durable write holds the key lock until it has a reply (`architecture.md` 6.3), so the reply of a DELETE always comes before a GET. This case has two pending commands, so it is not rated BLOCKER. | On a key that was never written, send PUT `p1` then DELETE `d2`, both still pending. GET returns `NOT_FOUND`, then `d2` receives `ERR_FULL`. The model reports `INV-6`, while the sequence "`p1` and `d2` both receive `ERR_FULL`, empty key" is still consistent. |

### What was checked

- Read `git log --oneline c01f9db..HEAD`. This range has exactly one commit, `aa6ef9e`. Read its `git show`. The diff touches only `crates/emberkv-sim/src/model.rs` (131 lines added, 15 lines removed), which is within "Files touched".
- Read `AGENTS.md`, the T-1.7 spec and the common conventions, `sim.md` sections 5 and 6 (6.1–6.7), and the four previous review reports.
- **Re-review 4, finding 1 (BLOCKER):** fixed. The two sequences in the report were reproduced correctly through `Checker` (separate connections for PUT, DELETE and GET), for the DELETE and for the PUT that expires at 1010. Both now report `INV-6` at the `ERR_FULL` reply. Extra cases where only one pending command explains the observation were tried, and all report `INV-6` correctly:
  - an expired PUT directly before an uncertain chain;
  - a DELETE below an uncertain chain;
  - a cache PUT whose value a GET saw, followed by `ERR_FULL`.
- **Control for false marking:** the following cases are all accepted:
  - a durable DELETE on an empty key;
  - a DELETE after a confirmed DELETE;
  - an expired PUT after an expired PUT;
  - the cache losing a record at run time;
  - a DELETE that comes after a GET, where the GET returns `NOT_FOUND`: it reports `INV-3` and does not mark;
  - a command that has already been marked and then receives `OK`.
- **A marked command that loses its reply:** if the connection closes, a later GET `v1` reports `INV-3`. If the machine crashes, the observation of `v1` reports `INV-1`.
- **Re-review 4, finding 2 (SHOULD FIX):** fixed. The test `round4_2_delete_outside_ready_never_takes_effect` covers `Booting`, `Draining` and `Stopped`. The mutant that changes the DELETE from `takes_effect` to `!bad` is now caught by this test.
- **Coordinator's accepted limit:** two DELETEs waiting together, a GET returns `NOT_FOUND`, both receive `ERR_FULL`, then the GET returns `v1`. The model accepts the whole sequence, as already recorded. It is not counted as a finding.
- **The CHẶN and NÊN SỬA cases of the previous four rounds:** the 13 tests `review1_*` and `round*` still pass on HEAD, including the TTL sequence `1000 → 1005 → 1009 → 1010`.
- **Check of the new logic:** the value branch marks every matching command, including confirmed ones. This is harmless, because a repeated reply is blocked by `INV-22` before the `seen` mark is considered. A command refused by phase or because of `bad` never enters the list, so it does not touch the mark. After a crash or a clean shutdown, every "sent" command becomes uncertain and stops being waited for, so the mark is no longer read.
- **Test sensitivity:** 10 mutants were tried on `mark_if_proven`, its call, and the DELETE branch. The existing suite catches 8. The two remaining mutants are described in finding 1, and 12 added tests in `/tmp` catch both.
- **R4 under D-21:** the diff does not touch `emberkv-core`, and `scripts/lint-core.sh` prints `LINT OK`.
- All tests ran in the temporary worktree `/tmp/r5/wt`, which was removed afterwards. The `T-1.7` worktree is clean and HEAD is still at `aa6ef9e`.

### Not checked

- HEAD only has `scripts/lint-core.sh` in `scripts/`. `scripts/check.sh`, `scripts/sim.sh` and `Runner` are not there yet. The four component commands of `check.sh` were run. The simulation gate `quick`, the crash and clean shutdown flow through `Runner`, and the check of all responses at `Stopped` and at the end of the run could not be run.
- The cost of copying the whole write list of the key in `mark_if_proven` on each matching `NOT_FOUND` GET during a long simulation run was not measured.

# Review T-2.9

- **Commit:** `95978c739b696eb2e43a95f4de45e190b52fedf4`
- **Gates rerun:** `cargo fmt --all -- --check` passes; `cargo clippy --workspace --all-targets -- -D warnings` passes (no warnings); `cargo test --workspace` passes (119 tests, 0 failures); `scripts/lint-core.sh` prints `LINT OK`. Run on a copy in /tmp; the worktree was not changed.
- **Verdict:** PASS

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | `crates/emberkv-uring/src/conn.rs:232-242` (`Answer::Driver => true`) | Deviates from the wording of the spec (decision by the agent, number 1). Under the T-2.9 spec, architecture section 16 and protocol section 5 rule 4, a request "not yet answered" is a request "handed to the machine" whose response is not yet fully written. The code also counts `HELLO` and frames rejected by `parse_request` in the limit, so a connection can stop reading before the machine holds the full `CONN_PENDING_MAX` requests. This approach is stricter than the spec and reasonable: without the count, a client that does not read but keeps sending `HELLO` or broken frames would make the `out` buffer grow without limit. The invariant of acceptance 1 (the machine receives at most written + MAX) still holds, and there is no risk of a hang, because these replies are written when the client reads. Even so, this is a documentation deviation with no `D-n` or spec note (R2, PROCESS section 6 last line). | Read the code. The unit test `driver_answers_count_and_stray_machine_replies_do_not` confirms this behavior. Proposal: the human decides. Fix the spec (architecture section 16, protocol section 5) to say that control-layer frames answered by the driver also count toward the limit, or remove that counting. |
| 2 | NOTE | `crates/emberkv-uring/src/driver.rs:601-606` | Decision number 7 (EMFILE not handled). When `accept` returns an error (EMFILE, ENFILE, ENOBUFS...), the driver re-arms accept at once. The next accept fails immediately, so the loop spins at 100% CPU (each turn also calls `tick`) until an fd is returned. It does not hang and does not give wrong data. This code belongs to T-2.8. | Lower `ulimit -n`, then open connections until the limit is hit: CPU of the driver thread reaches 100%. A back-off (for example waiting one `IDLE_WAIT` before re-arming accept after an error) should be added in a later task. |
| 3 | NOTE | `crates/emberkv-uring/src/driver.rs:264, 758-760` | Decision number 4 (keep every `WakeAt`). This matches `sim.md` section 2 ("place an empty event at that time" for each `WakeAt`). But `wakes` is unbounded in size if the machine emits far-future marks on every `tick`, because each mark is removed only once the clock has passed it. The core in stage 2 emits only `now + TICK_WAKE_NS` (1 ms), so this set always stays small. It must be reviewed when later stages have long marks (expiry, checkpoint). | Read the code: the fake machine emits `WakeAt { now + 3600 s }` on every `tick`, and `wakes.len()` grows with the number of `tick`s. |
| 4 | NOTE | `docs/STATE.md` | The commit does not update `STATE.md` (PROCESS section 6 has the line "STATE.md records the new state"). On this branch `STATE.md` is still at stage 0, and the T-2.8 commit did not touch it either. The overnight process may record state somewhere else. Noted for the human to confirm. | `git show --stat HEAD` |

## What was checked

- `git log --oneline -5` and `git show 95978c7`. Scope: `sys.rs`, `driver.rs`, `conn.rs`, `tests/flow.rs` are in "Files touched". `lib.rs` (`pub mod sys`) and `tests/net.rs` are in the "always in scope" list. Did not touch `emberkv-core` or `docs/`.
- **R4 and D-21:** the commit does not change `emberkv-core`, and `lint-core.sh` reports OK. No new I/O, clock or random numbers enter the core.
- **`sys` Contract:** the signatures `pub fn now() -> Time` and `pub fn stop_flag() -> io::Result<&'static AtomicBool>` match; the module is `pub`. `mono_ns` comes from `CLOCK_MONOTONIC`, `wall_s` from `CLOCK_REALTIME`, neither is clamped (only saturated at the two ends of `u32`). No `libc` calls remain in `driver.rs` and `conn.rs`, only constants (`E*`, `SOCK_CLOEXEC`, `MSG_NOSIGNAL`). `Driver` takes `Time` from `sys::now`. `Instant` is used only for internal wait deadlines, not fed into the machine.
- **unsafe blocks and `// SAFETY:`:** all 15 `unsafe` sites in `sys.rs` and `driver.rs` have a `// SAFETY:` that describes the facts correctly:
  - `clock_gettime` receives a live pointer.
  - `zeroed` is valid for `sigaction`.
  - `sigemptyset` and `sigaction`: a null old-action pointer is valid.
  - `TcpStream::from_raw_fd` on the accept branch after `Stopped`: a new fd, closed exactly once.
  - The signal handler only `store`s into a static `AtomicBool` with no lock (there is a `compile_error!` if the 8-bit atomic is missing), and does not touch errno. It is safe in async-signal context.
  - `SA_RESTART` is correct; there is no `SA_SIGINFO`, so the one-argument signature is correct.
  - The unsafe blocks of T-2.8 did not change in nature. The new overload branch (`arm_recv` refuses when `at_limit`, `take_frames` stops) does not touch buffers lent to the kernel.
- **Overload:** `unanswered = awaiting + reply_ends.len()`. `take_frames` checks `at_limit` before each frame. At the limit it cuts no frame and does not re-arm `recv`. `on_send` reopens the connection (processes frames still in the buffer first, then `recv`) when the count drops. A response counts as answered only when `written_bytes` passes its last offset, which matches the definition "last byte written". Stray replies from the machine are not counted, so they do not open extra room. Tested: one stopped connection does not block another.
- **WakeAt:** `wait_time` takes the minimum of `IDLE_WAIT` and the earliest mark; a mark already passed gives a wait time of 0. Each turn removes the marks ≤ `now` and then calls `tick`. With several marks, the later one still waits (test with two marks at 5 ms and 40 ms).
- **Stop sequence:** the flag is checked after each wait, and `Shutdown` is passed to the machine exactly once. Requests reaped in the same batch still go before `Shutdown`, and requests arriving while Draining still enter the machine. After `Stopped`:
  - no more reads, no more calls to the machine;
  - new connections are closed;
  - the responses already queued are written for at most 500 ms.

  Measured on the copy: with a client that does not read, `run` returns about 604 ms after the flag is set, and `Drop` afterward takes about 2 ms. The 2-second budget of T-2.10 is still enough.
- **Fatal:** `run` returns `Err` containing `reason`, and no later actions are taken.
- **Assessment of the 7 decisions:**
  - (1) See finding 1.
  - (2) Draining for 500 ms after `Stopped`: reasonable, within 1 second.
  - (3) `Stopped` without a flag also ends `run`: reasonable, because architecture section 4.2 says that once the core is `Stopped` it ignores every event.
  - (4) See finding 3.
  - (5) The flag is checked after each wait: latency is at most `IDLE_WAIT` = 100 ms, which meets the target.
  - (6) A stopped connection is not read: this matches the words "stop reading". The consequence is that a client that closes during a stop is noticed only after reopening. Extra test X1 confirms that after the machine replies, it still receives `ConnClosed`.
  - (7) See finding 2.
- **Checking against acceptance:**
  - 1: `c1_unanswered_requests_are_capped_until_the_client_reads` uses 8 KiB payloads, 2,000 requests. Each sample checks the upper bound, based on `/proc/net/tcp`; at the stop the bound is hit exactly; afterward the client receives all 2,000 replies. Two extra tests also check it.
  - 2: `c2_…` runs 20 rounds, and checks that each interval is within 5..=50 ms.
  - 3: `c3_…` has no connections, exactly one `Shutdown`, and `run` returns within 1 second after `Stopped`.
  - 4: `c4_…`.
  - 5: `sys::tests::c5_…`.
  - 6: `c6_…`: SIGTERM and SIGINT set the flag, the process stays alive, a second call returns the same pointer, and a driver can be stopped by that flag.
- **Flaky runs:** ran `flow` 15 times in a row, then 5 parallel runs (4 `flow` processes, 2 `net` and the unit tests at once, while another copy was building mutants). No failures.
- **Extra tests by the reviewer (on the copy, then deleted):**
  - X1: the client disconnects during a stop, then the machine replies: the machine receives `ConnClosed`.
  - X2: PUT of 3,001 bytes, with the frame spanning the 64 KiB buffer: at the stop the machine received exactly 1,024; afterward all 2,000 are answered exactly once.
  - X3: about 80,000 to 140,000 SIGTERMs sent in a burst to the process while 16 connections send 160,000 requests in a burst: `run` does not fail from EINTR, and all replies arrive.

  Each test ran 5 times, and all passed.
- **Test sensitivity (mutants on the copy):** 17 of 18 mutants were killed:
  - removing `at_limit` in `take_frames`;
  - removing the reopen in `on_send`;
  - changing `>=` to `>`;
  - not counting the driver's replies;
  - counting stray replies;
  - removing `request_to_machine`;
  - `wait_time` skipping a mark (killed by both c2 and the two-mark test);
  - keeping only the last mark;
  - not removing passed marks;
  - not draining after `Stopped`;
  - draining for 3 seconds;
  - `Stopped` needing the flag;
  - `Shutdown` repeated;
  - `Fatal` ignored;
  - `SA_RESETHAND` instead of `SA_RESTART` (the test process is killed by SIGTERM);
  - `IDLE_WAIT` of 2 seconds;
  - `mono` taken from `CLOCK_REALTIME`.

  The only surviving mutant is "re-arm accept after `Stopped`", which is harmless.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh` are not on the branch, so the stage gate and the simulation gate were not run.
- Not run under Miri or ASan (io_uring does not run under Miri). Memory safety was checked only by eye and by integration tests.
- The fallback branch for when the kernel refuses `SINGLE_ISSUER | DEFER_TASKRUN` was not tried on real hardware (kernel 6.18 accepts both flags); this branch has only a unit test with a closure.
- Real EMFILE was not tried (finding 2 was inferred from the code).
- `c6` sends signals to the whole process, while the other tests in the same binary block in `read()` with `SO_RCVTIMEO`. In theory, a signal landing on that thread would make `read` return EINTR and `expect` panic. In practice the kernel prefers the main thread (waiting on a futex), and the parallel runs and X3 never failed, so this is not recorded as a finding.
- The branch built on T-2.8 is not fully reviewed; only the T-2.9 part was assessed.

## Re-review 2

- **Commit:** `c3ce2d9` (`T-2.9: SIGTERM while waiting, per the documentation update`), compared with `0328935` of T-2.8
- **Gates rerun** (on a copy in /tmp): `cargo fmt --all -- --check` passes; `cargo clippy --workspace --all-targets -- -D warnings` passes, no warnings; `cargo test --workspace` passes, 0 failures, 2 tests `ignored`; `scripts/lint-core.sh` prints `LINT OK`
- **Verdict:** PASS

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | `crates/emberkv-uring/src/driver.rs:242-244` (`is_retry`), `:833-838` (`on_send`) | There is one more signal path that loses replies, besides `EINTR` from the wait call. A blocked send (the client reads slowly) can complete with `-ECANCELED` even though the driver did not cancel it. The driver treats that as a fatal error, closes the connection, and drops all owed replies. Case caught: 385 requests still in the machine, 639 replies not yet written. The client gets EOF after about 1,370 of 3,000 replies. The likely cause is that the kernel could not create an `iou-wrk` thread while the driver thread had a signal pending. This is inference, not traced in the kernel. Not rated BLOCKER, because it needs many signals in quick succession: a single signal did not reproduce it. Proposal: the driver should cancel only commands of a `closing` connection, so `-ECANCELED` on a connection that is not `closing` should be retried like `EINTR`. | 32 connections, each with 3,000 requests (1 in 11 is `HELLO`), replies of 3,000 bytes, half closed one way, some clients wait 300 ms before reading. At the same time, `pthread_kill(SIGTERM)` is sent in a burst to the driver thread. Failure counts: no signal 0/40; burst 12/20; every 50 µs 19/30; every 200 µs 12/30; every 1 ms 8/30; every 5 ms 0/30. Every failure in these seven batches had `send res -125`. Adding `ECANCELED` to `is_retry`: 0/40 failures, although 24 runs did hit `-125`. |
| 2 | SHOULD FIX | `crates/emberkv-uring/src/driver.rs:932-944` (`Drop`, line 940) | `Drop` only counts completions and discards their results. If the accept command completes successfully at that point, the new fd leaks and that connection is never closed: the client hangs until the process exits. This goes against the comment "Dropping the driver closes every connection". The line has existed since T-2.8. It still affects the stop sequence of T-2.9, because `run` returns while the accept is still in the ring, whereas the `Stopped` branch of `complete` does close the fd. The harm is small for a server that exits right after `run`, but real when `Driver` is dropped while the process keeps running. Proposal: in `Drop`, close the fd of every completion of `Kind::Accept` with `res >= 0`. | (a) `Driver::new`, client `connect`, `drop(driver)`, repeated 50 times: 50 fds leak, and 50/50 clients see no close. (b) 200 rounds of `run` then stop, with a thread that keeps calling `connect`: 200 fds leak; with no clients, 0 leak. |
| 3 | NOTE | `crates/emberkv-uring/src/driver.rs:473-477`, `:243` | The two `EINTR` branches have no behavior test. Remove the `EINTR` branch in `push`, or remove `EINTR` from `is_retry`, and every test still passes. The test `eintr_from_the_ring_is_not_an_error` only checks the classifier function. Reading the code, both branches are correct; the `push` branch calls `submit` with `want = 0`, so a real `EINTR` is hard to hit. | Mutants on the copy, run with `cargo test -p emberkv-uring`. |
| 4 | NOTE | `crates/emberkv-uring/src/driver.rs:519`, `:850` | Removing one or both `read_closed` checks makes no test fail. Probably harmless: the connection is just read once more and gets 0 again. | Three mutants on the copy. |
| 5 | NOTE | `crates/emberkv-uring/tests/signal.rs` (`sigterm_thread`), `driver.rs:1290` (test) | The tests call `libc::pthread_kill` and `libc::getsockopt` directly, while the spec and `architecture.md` section 16 say "every `libc` call is inside the `sys` module". Both are only in test code and have a correct `// SAFETY:`. The documents should state clearly that this sentence does not apply to tests. | Read the code. |

### What was checked

- **Findings of earlier rounds.** Round 1 had no BLOCKER.
  - SHOULD FIX number 1 (counting `HELLO` and broken frames in the limit) was resolved by D-23. `architecture.md` section 16, `protocol.md` section 5 and the code agree.
  - NOTE number 2 (accept spin when fds run out) was fixed. Real test with `RLIMIT_NOFILE`: 20 `tick`s per second, CPU about 0.001 s in 1 second. Old connections are still served, and a waiting connection is accepted about 100 ms after an fd is available.
- **(a) Manual part** (`git range-diff`, reading all of `conn.rs` and `driver.rs`).
  - `awaiting_replies` increases only in `request_to_machine` and decreases only in `queue_response(Answer::Machine)`. It is shared by `drained` and `unanswered`, and is not counted twice.
  - `reply_ends` decreases only when the last byte has been written.
  - A connection closed one way while it is stopped from reading: EOF is seen only after reopening and after cutting all frames already received. A connection closes only when it owes no replies.
  - Stress test with 32 connections, in the runs where finding 1 did not occur: each `req_id` is answered exactly once, requests reach the machine in order, `ConnClosed` fires exactly once, not before replies are owed, and no request comes after it.
- **(b) EINTR.**
  - `wait`, `finish_sends` and `Drop` all treat `EINTR` as normal, and all have a wait limit, so none loops forever.
  - Retrying `submit` does not submit twice: the library computes the number of commands from the head and tail of the queue, and the kernel moves the head itself.
  - Accept and recv that hit `EINTR` are re-armed. The remaining gap is finding 1.
- **(c) `unsafe`.** The two new commits add no `unsafe` block in the main code. The receive and send windows are still held by the `*_in_flight` flags. `Conn` leaves the table only when no command remains. The reopen path from `on_send` runs only when no recv is in the ring. The `// SAFETY:` comments match the code.
- **(d) Timers and accept.** `wait_time`, the removal of passed marks, and the accept rest interval are correct. Dense `WakeAt` marks do not shorten the accept rest interval.
- **(e) Flaky runs.** 16 `signal` processes in parallel, 12 runs each (192 runs), together with 6 `flow` runs and 40 loops that consume CPU, on a 20-thread machine: 0 failures. The signal test sits alone in its own file, as acceptance 6 requires.
- **Test sensitivity.** 15 runnable mutants:
  - 10 killed: `EINTR` in `wait` as an error (killed by `signal.rs`); `drained` ignoring owed replies; removing `close_if_drained`; closing at once on EOF; re-arming accept at once; never reopening accept; removing the rest interval; not clearing the rest mark; not reading again after a send; removing the limit.
  - 5 survived: see findings 3 and 4.
- **Acceptance 1 to 6** each have a matching test, and all pass. The `sys` Contract is unchanged from round 1. `emberkv-core` is not touched (R4, D-21).
- The worktree is clean after the review; the copies were deleted.

### Not checked

- `scripts/check.sh` and the simulation gate: not run, because they were not in this round's list of commands.
- Finding 1 on kernels other than 6.18 (WSL2). A single signal was tried at 361 moments (250 µs apart, from 0 to 90 ms) and never failed, but that does not fully rule it out. Older kernels may be more prone to it.
- Not run under ASan, Miri or valgrind; memory safety was checked only by reading the code and by integration tests.
- A real `EINTR` in `push` was not produced.
- The T-2.8 part (`0328935`) was reviewed by another session; here only finding 2 is raised, because it touches the stop sequence.

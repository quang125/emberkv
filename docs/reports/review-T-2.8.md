# Review T-2.8

- **Commit:** `0b68d64185fa20c7e9f2ef49bbac17dbde5eca7b`
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes: `emberkv-uring` has 15 unit tests and 14 integration tests (`tests/net.rs`); the other crates are `emberkv-buf` 6, `emberkv-core` 29, `emberkv-hash` 14, `emberkv-proto` 22. `scripts/lint-core.sh` passes (`LINT OK`). WSL kernel `6.18.58.1`, cargo `1.101.0`.
- **Verdict:** PASS

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [driver.rs:590](crates/emberkv-uring/src/driver.rs:590), [driver.rs:479](crates/emberkv-uring/src/driver.rs:479), [driver.rs:514](crates/emberkv-uring/src/driver.rs:514) | When a client only closes its write side (`shutdown(Write)`), the driver treats `recv` returning 0 as the connection being over. `close_conn` calls `shutdown(Both)`, cancels the running send, and drops every response still in the queue. The client receives one response cut off in the middle of a frame. This does not break the wording of INV-22 ("unless the connection closes first"). But a client that works as "send everything, close the write side, then read" (as `nc -N` does) loses the replies to requests it correctly sent. The driver should stop reading at EOF but still send the remaining responses, then close fully. Or this behavior should be written into `protocol.md`. | On the copy in `/tmp`, add a test: send `GET huge` (the fake machine returns 64 MiB), call `shutdown(Write)`, wait 200 ms, then read to EOF. The client receives only 4,157,952 of 67,108,876 bytes, and the machine receives `ConnClosed`. |
| 2 | SHOULD FIX | [driver.rs:546](crates/emberkv-uring/src/driver.rs:546) | When accept fails (for example `EMFILE` when fds run out), the driver re-arms accept at once. That accept fails at once too, so the loop spins: it takes 100% CPU and calls `tick` about 1.9 million times per second, against about 9 times per second when idle. Shutdown still takes effect in time (about 0.3 ms). There should be a back-off for accept errors that are not temporary, for example re-arming on the next turn after `IDLE_WAIT` has passed. No test covers the accept error branch: the mutant "do not re-arm accept on error" passes the whole test suite. | Run a test with `ulimit -n 40` that opens 200 connections which send nothing, then count `Seen::Tick` over 1 second: 1,907,973 counted. |
| 3 | SHOULD FIX | [driver.rs:311](crates/emberkv-uring/src/driver.rs:311) | `Driver::local_addr` is a `pub` function outside the Contract. Assessment: the function is useful and harmless (the tests use port 0, and T-2.10 will also need the real port), so keep it. But it does not fall into either of the two deviation kinds reported later under `PROCESS.md` section 6. It must be added to the T-2.8 Contract by the procedure in section 10.3 (no `D-n` needed). | Read the Contract block of T-2.8 in `docs/stages/stage-2.md`: `impl Driver` has only `new` and `run`. |
| 4 | NOTE | [driver.rs:713](crates/emberkv-uring/src/driver.rs:713) | The memory safety when dropping `Driver` (cancel with `CancelBuilder::any()`, wait up to 1 s for `in_flight` to reach 0, otherwise `mem::forget` the `Conn`s) matches the analysis. But no test proves it. The mutant "set `in_flight = 0`, remove the wait step" and the mutant "remove `mem::forget`" both pass the whole test suite. ASan cannot see this kind of bug either, because it does not track the kernel reading or writing freed memory. A white-box test would help: drop the driver while a send is blocked, then check `in_flight == 0` before `conns` is freed (for example through a counter used only in tests). | On the copy in `/tmp`, insert `self.in_flight = 0;` at the start of `Drop::drop`: the 29 tests of `emberkv-uring` still pass. |
| 5 | NOTE | [driver.rs:448](crates/emberkv-uring/src/driver.rs:448) | `MSG_NOSIGNAL` is set on every send, as required. Remove the flag and the tests still pass, because Rust's runtime sets `SIGPIPE` to ignored for the test binary. There is no cheap check in `cargo test`. The flag is kept correct only by eye review. | Mutant deleting `.flags(libc::MSG_NOSIGNAL)`: all tests pass. |
| 6 | NOTE | [driver.rs:363](crates/emberkv-uring/src/driver.rs:363), [driver.rs:387](crates/emberkv-uring/src/driver.rs:387) | The `# Safety` section of `push` requires "every fd that the command names stays open until the completion is reaped". The `// SAFETY:` of `arm_accept` says the listener closes only "after `Drop` has waited or cancelled". In the `Drop` branch where 1 s passes and commands remain, the listener is still closed while accept may still be in the kernel. This causes no UB: accept does not use the process's memory, and io_uring holds a reference to the file. The comments are stricter than the reality; they should be changed to match. | Read `Drop::drop`: `mem::forget` only keeps `conns`; `listener` is still dropped with its field. |
| 7 | NOTE | [driver.rs:532](crates/emberkv-uring/src/driver.rs:532) | When `complete` returns `Err` partway through, the remaining completions of the batch are dropped, even though `in_flight` has already subtracted all of them. Memory stays safe: the `*_in_flight` flags stay set, which only keeps `Conn` alive longer. But if `run` is called again after `Err`, that connection never reads or writes again, and the fd of a successful accept in the batch leaks. Today `Err` is treated as the end, so no fix is needed yet. The doc of `run` should say so. | Read `reap`: `break` on the first error, then `done.clear()`. |
| 8 | NOTE | [conn.rs:186](crates/emberkv-uring/src/conn.rs:186) | After a large response, `wbuf` and `out` keep their capacity (`clear` does not return memory, and `swap` alternates the two buffers). So a connection that once received 64 MiB holds 64 MiB until it closes. `rbuf` has shrunk back to `READ_BUF_INIT`. This is a performance matter, not correctness. | Read `send_window` and `queue_response`. |

## What was checked

- Read `AGENTS.md`, `PROCESS.md` sections 6 and 7 (plus 10.3), the T-2.8 spec and the general conventions of stage 2, `architecture.md` sections 2, 3, 4.1 to 4.3 and 16, `protocol.md` sections 1 to 5, INV-22 and INV-23 in `invariants.md`, `sim.md` section 6.6, D-21. Read `git log --oneline -5` and `git show` of the T-2.8 commit. The commit touches only the three files in "Files touched", plus `Cargo.toml` (adds `io-uring = "0.7"` and `libc = "0.2"`, matching the table in section 2), the `mod`/`pub use` lines in `lib.rs`, and `Cargo.lock`. It does not touch `emberkv-core`, so R4 still holds (D-21: no new I/O, clock or random numbers in the core; `lint-core.sh` passes).
- Contract: `Driver::new` and `Driver::run` match their signatures. `Driver` is `!Send`/`!Sync` because of `PhantomData<*mut ()>`, so `new`, `run` and `Drop` must run on the same thread as `SINGLE_ISSUER`. The ring opens with `SINGLE_ISSUER | DEFER_TASKRUN`. If the kernel refuses, it reopens without the flags and prints a warning (`open_ring_with` has unit tests for both branches; the real fallback cannot run here because kernel 6.18 accepts the flags). The loop does the four steps in order, and `tick` is called every turn, even when the turn has no event. `Reply` is mapped by the state table (`Value` and `Stats` become `OK` with a payload). There are unit tests for all 11 variants, and a TCP test sees all 9 status codes. `HELLO` is answered by the driver with `hello.encode`. An error frame returns the code from `parse_request` as is. `Fatal` closes only that connection. `ConnClosed` fires exactly once per connection, thanks to the `closing` flag. `Read`/`Write`/`Sync`/`Trim` make `run` return `Unsupported`; `WakeAt`/`Stopped`/`Fatal` are ignored. `Time` comes from `std::time`, is not clamped, and `mono_ns` never decreases. All seven acceptance criteria have matching tests (`c1` to `c7`), and each test checks exactly what its criterion requires.
- io_uring memory safety, reading every `unsafe` block and every `// SAFETY:`:
  - The recv window (the empty tail of `rbuf`) and the send window (the unsent part of `wbuf`) are on the heap, so they do not move when `Conn` is moved inside the `BTreeMap`.
  - The operations that can move or free a buffer (`compact`, `resize`, `shrink_if_large`, `swap`) run only when the matching `*_in_flight` flag is off. A new response is always written to `out`, separate from `wbuf`.
  - The flag is set before `push`, and cleared again if `push` fails. Errors from `push` come only from `submit()`, when the entry has not yet entered the queue.
  - `Conn` (and its fd) is dropped only when `idle()`.
  - The cancel command uses `user_data`, not the fd, and connection IDs are never reused, so when an fd is reused the old cancel command cannot touch the new connection.
  - `in_flight` matches the real number of commands: each SQE has exactly one CQE, including cancel commands, and the driver uses no multishot commands.
  - Read `io-uring 0.7.17` (`submit_and_wait`, `submit_with_args`) to confirm the `GETEVENTS` flag and how deferred task work runs.
- Attempts to break it, all done on the copy in `/tmp`:
  - 3,000 concurrent connections, each with 4 requests, so the CQ (2,048 slots) can overflow: all replies arrive and all `ConnClosed` events fire.
  - 200 rounds of closing connections while a 64 MiB send runs, mixed with new connections (fd reuse): all correct.
  - Drop the driver while 8 sends are blocked: dropped within 40 to 53 ms.
  - After 300 connections closed midway (half mid-send, half closed because `frame_len` was wrong): no fd leak (8 before, 8 after).
  - Half-close (finding 1) and accept `EMFILE` (finding 2).
  - 1,000 PUT requests of 8 KiB sent back to back, then the client closes: the server does not panic.
- Flaky failures: `cargo test -p emberkv-uring` ran 30 times in release and 30 times in debug, then 10 batches of 16 test processes in parallel (12 `net` copies, 4 unit copies, release). Not one failure.
- ASan: `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zsanitizer=address cargo test -p emberkv-uring --target x86_64-unknown-linux-gnu` on the stable toolchain available (confirmed the binary has `__asan_report` symbols). 29/29 tests pass, with no reports.
- Test sensitivity, with 22 mutants on the copy. Caught by tests:
  - `IDLE_WAIT` set to 1,500 ms (`c7`);
  - removing `tick`;
  - not sending again after a short send (`reply_queued_behind_a_send_in_flight_goes_out`);
  - removing both `shutdown` and the cancel command in `close_conn`, or dropping `Conn` while a command is still in the kernel (`closed_connection_with_a_blocked_send_is_dropped`);
  - putting `HELLO` into the machine;
  - not returning the error frame;
  - `Fatal` not closing the connection;
  - removing `ConnClosed`;
  - changing the `Stats` or `Value` mapping;
  - always opening the ring without flags;
  - removing `compact` or `shrink`;
  - not re-arming recv;
  - `READ_BUF_MAX - 1`.

  Not caught: removing `MSG_NOSIGNAL` (finding 5); removing only `shutdown` or only the cancel command (the two mechanisms back each other up, which is acceptable); removing the wait step or `mem::forget` in `Drop` (finding 4); not re-arming accept on error (finding 2).
- Worktree `/home/a/code/wt/T-2.8` was not changed (`git status` clean). The `/tmp` copies were deleted.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh` are not on this branch yet.
- Valgrind is not installed. No nightly toolchain is available. ASan runs thanks to `RUSTC_BOOTSTRAP` on stable, but without `-Zbuild-std` the standard library is not checked. Neither ASan nor Valgrind can see the kernel reading or writing freed memory, so the buffer safety for memory the kernel borrows here was checked by analysis and mutants, not by tools.
- The fallback branch for when the kernel refuses `SINGLE_ISSUER | DEFER_TASKRUN` was checked only through `open_ring_with` with a fake closure. The WSL kernel 6.18 accepts both flags, so the real branch cannot run.
- `docs/STATE.md` on the branch still shows stage 0 and has no T-2.8 line. The state may be recorded on another branch, so this session did not check the "STATE.md records the new state" item of `PROCESS.md` section 6.

# Review T-2.8

- **Commit:** `0328935681e174777d1db21694b21faf53009255` (round 2; includes `f8ea6f5`)
- **Gates rerun:** `scripts/check.sh` passes (`CHECK OK`; fmt, clippy, test, `LINT OK`); `emberkv-uring` has 20 unit tests and 20 integration tests passing, with 1 test `ignored`, which is the child-process part of `accept_pauses_on_fd_shortage_and_recovers`. `scripts/sim.sh quick` passes (`SIM OK 0`; on this branch the script so far runs only `--regressions`). Kernel `6.18.58.1`, cargo `1.101.0`.
- **Verdict:** PASS

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [driver.rs:575](crates/emberkv-uring/src/driver.rs:575), [driver.rs:826](crates/emberkv-uring/src/driver.rs:826), [driver.rs:1148](crates/emberkv-uring/src/driver.rs:1148) | The code is correct, but the tests do not prove "buffers live until the operation completes". `DropRecord` only records the `in_flight` counter and the `leak` variable, not when the real `Conn`s are freed. Three mutants that free buffers early still pass the whole test suite, including acceptance 8 and the three new white-box tests. Criterion 8, read literally (no hang, no panic, has `// SAFETY:`), still passes, so it is not a BLOCKER. There should be a test-only marker on each `Conn`, to record when the `Conn` is freed and which commands are still in the kernel at that point. | On the copy in `/tmp`, one at a time: (a) insert `self.conns.clear();` just before `let deadline` in `Drop::drop`; (b) delete the `mem::forget` line; (c) remove `&& c.idle()` in `remove_if_done`. In all three, `cargo test -p emberkv-uring` still passes. |
| 2 | NOTE | [driver.rs:669](crates/emberkv-uring/src/driver.rs:669) | After EOF, the driver has no command on the connection until a response is sent. So a client that closes fully (not only the write side) while it still owes replies is detected only when a response is sent. If the machine never replies, the fd is held forever and `ConnClosed` never arrives. A machine that is correct per INV-22 always replies, so this does not violate the Contract, and `Driver` does not hang. Keep this in mind for T-2.9 and when a command must wait for the SSD. | Fake machine holds every response; 50 clients send 1 request and then `drop`. After 0.5 s: 0 `ConnClosed`, fd count rises from 8 to 58. Let the machine reply: all `ConnClosed` arrive, fds return to 8. If the client closes with RST while `recv` is still waiting, the connection closes at once. |
| 3 | NOTE | [net.rs:964](crates/emberkv-uring/tests/net.rs:964) | `accept_shortage_child` assumes the two lowest free fds are adjacent (`lowest_free + driver_fds`). If the test process inherits an fd right after the first free fd, `Driver::new` fails with `EMFILE` and the test fails falsely. | `(exec 4</dev/null; cargo test -p emberkv-uring --test net accept_pauses)`: fails with `Driver::new: Os { code: 24 }`. |
| 4 | NOTE | [conn.rs:87](crates/emberkv-uring/src/conn.rs:87) | In `drained()`, the condition `!has_unsent()` is not caught by any test. It is needed when a short send and EOF arrive in the same batch. The condition `!send_in_flight` is redundant, because `has_unsent()` already covers the send in flight; harmless. A unit test for `drained()` in `conn.rs` should be added. | Remove `!has_unsent()`: all tests pass, including the separate test with 400 connections closed one way. |
| 5 | NOTE | [driver.rs:432](crates/emberkv-uring/src/driver.rs:432), [driver.rs:361](crates/emberkv-uring/src/driver.rs:361), [driver.rs:1044](crates/emberkv-uring/src/driver.rs:1044) | Three places where the wording does not match. (a) The `// SAFETY:` of `arm_accept` says `Drop` submits every entry before the fields are dropped; in the `break` branch for a non-temporary error, an entry may not have been submitted. Harmless: an entry that is never submitted is never seen by the kernel. (b) The doc of `run` does not say that after `Err`, the fd of a successful accept in the rest of the batch leaks until the process exits. (c) The comment of `closed_connection_with_a_blocked_send_is_dropped` now sits on the helper function `driver_with_blocked_send`. | Read the code. |
| 6 | NOTE | [stage-2.md](docs/stages/stage-2.md) | `local_addr` is now in the Contract, as round 1 required. But the spec change is in the `T-2.8:` commit, not a `docs:` commit, and `STATE.md` has no open question with an answer, as `PROCESS.md` section 10.3 requires. | `git show --stat f8ea6f5`; `docs/STATE.md` section "Open questions". |
| 7 | NOTE | [net.rs:100](crates/emberkv-uring/tests/net.rs:100), [driver.rs:1040](crates/emberkv-uring/src/driver.rs:1040) | The tests that use 64 MiB responses can fail from timeouts when the machine is overloaded. In 5 rounds of 32 parallel processes, round 1 failed 32/32 and round 2 failed 15/32; the next three rounds did not fail. 3 more rounds gave 0/96. Only the tests that use 64 MiB failed. Conjecture: a process gets stuck while allocating 64 MiB, because in `half_closed_client_gets_every_reply` the fake machine has not yet recorded the request (it builds the 64 MiB value before recording). No sign of a driver error, but it could not be reproduced to confirm. | Run 16 `net` instances and 16 unit-test instances at the same time (release), while the machine is busy with other work. |

## What was checked

- **Scope:** read `AGENTS.md`, `PROCESS.md` sections 6, 7, 8, 10, the T-2.8 and T-2.9 specs, `architecture.md` sections 3, 4.3, 16, `protocol.md` sections 1 to 6, the round 1 review, and all of `driver.rs`, `conn.rs`, `net.rs`. The two commits touch only the three files of the task and one line in `stage-2.md`. They do not touch `emberkv-core`, so R4 and D-21 still hold.
- **Checking round 1's findings:**
  - 1 (one-way close): fixed, with three tests.
  - 2 (accept spin): fixed, with a child-process test.
  - 3 (`local_addr`): now in the Contract; see finding 6. The function is useful and harmless, so keep it.
  - 4 (tests for `Drop`): partly fixed; see finding 1.
  - 6 and 7 (wording): fixed; small details remain in finding 5.
  - 5 (`MSG_NOSIGNAL` has no test) and 8 (write buffer does not shrink): kept as they are, acceptable. The flag is still set on every send.
- **Contract and acceptance:** the signatures of the three functions match. Criteria 1 to 7 have tests `c1` to `c7`. Criterion 8 has `dropping_the_driver_with_reads_in_flight_is_safe` (64 connections, 100 rounds) and a white-box version. The argument "if there is a reply, `recv` is already in the kernel" in test 8 is correct, because `recv` is queued before send. `SO_REUSEADDR` has two tests, and both fail when the flag is turned off.
- **Memory safety (reading the code):** each point in the `// SAFETY:` of `arm_recv` and `arm_send` matches the code: the in-flight flags stop buffers from moving or shrinking, `Conn` leaves the map only when `idle()`, `run` returns early or panics and the map stays intact, and `Drop` waits for `in_flight` to reach 0 or calls `mem::forget`. The cancel command uses `user_data`, and connection IDs are not reused, so a reused fd is not affected.
- **Attempts to break it (extra tests in `/tmp`), all behaved correctly:**
  - 64 connections closed one way, where the machine never replies: `run` stops after 100 ms, drop takes 1 ms.
  - The machine panics while 32 connections are open, with a 64 MiB send running, 20 rounds: `Drop` always finishes under 0.9 s.
  - `run` returns `Err` while 64 connections are open, the client sends more, 20 rounds: no hang.
  - `HELLO`, a valid request, an error frame, and half a frame in one send, then the write side closes, 200 rounds: all 4 replies arrive before the close.
  - Close one way and then fully while a 64 MiB send is blocked, 30 rounds: no fd leak, exactly one `ConnClosed` per connection.
  - 400 connections closed one way with 60 to 259 replies of 8 KiB each per connection: all replies arrive.
  - 60 connections when the server has only a few fds left: all are served gradually, `tick` runs 72 to 136 times, no spin.
- **Repeated runs:** 10 debug rounds and 10 release rounds in a row, with no failures. Parallel runs: see finding 7.
- **ASan** (`RUSTC_BOOTSTRAP=1`, `-Zsanitizer=address`): no memory access errors. LeakSanitizer reports a leak only in `drop_leaks_buffers_when_an_operation_never_completes` (67,175,836 bytes), which is the deliberate `mem::forget`; without that test it is clean.
- **Test sensitivity, 17 mutants:**
  - Caught (11): closing right at EOF; not pausing accept; pausing without re-arming; removing `EMFILE` from the list; `drained` ignoring owed replies; not closing after the last send; not closing at EOF with nothing owed; not decreasing `awaiting_replies`; `Drop` setting `in_flight = 0`; `Drop` not cancelling commands; disabling `SO_REUSEADDR`.
  - Not caught (6): three of those in finding 1; two of those in finding 4; removing `shutdown` in `Drop` (the cancel command is enough, acceptable).
- The worktree `/home/a/code/wt/T-2.8` was not changed. The `/tmp` copies were deleted.

## Not checked

- Valgrind and the nightly toolchain are not available. ASan cannot see the kernel reading or writing freed memory, so that part rests on code reading.
- The fallback branch for when the kernel refuses both flags was checked only with a fake closure; this kernel accepts both.
- The cause of the failures in finding 7 is only a conjecture; it could not be reproduced.
- `ENFILE`, `ENOBUFS`, `ENOMEM` on accept were checked only through the classifier function, without causing real errors.

# Review T-4.5

- **Commit:** `b379ab0`. Scope `git show b379ab0` (`crates/emberkv-uring` only).
- **Gates rerun:** not rerun in full, as requested (the author ran them). The `--lib`, `--test file` and `--test flow` tests were rerun as a baseline for the mutants, and all passed.
- **Verdict:** T-4.5 PASS. No `BLOCK`.

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX (existed before T-4.5) | [driver.rs:679](crates/emberkv-uring/src/driver.rs:679) | `push` (the socket path) treats `EAGAIN` and `EBUSY` from `submit` as fatal: `run` returns `Err`, and the whole shard stops. The file path (`try_push`) defers them to the next turn. On the kernel in use I could not make `submit` return either error, even when the completion queue overflows, so this is a defensive gap, not a failure seen under load. See "Doubts about `Driver::push`". | Fault injection: route `push` through `submit_full_queue`, ring of 4 slots, 20 connections each sending 1 byte at once: `run` returns `Err` (codes 11 and 16) in under 1 ms. |
| 2 | SHOULD FIX (test) | [driver.rs:708](crates/emberkv-uring/src/driver.rs:708), [driver.rs:1995](crates/emberkv-uring/src/driver.rs:1995) | No test checks `in_flight` after `try_push` succeeds on the second attempt (after room is freed). `Drop` relies entirely on this number to decide when to free buffers; a wrong count here would let the kernel write into freed memory. The code is correct now. Fix: add `assert_eq!(d.in_flight, in_flight + 4)` after the last `submit_files` of `full_ring_leaves_file_operations_for_the_next_turn`. | Mutant m2 (increase `in_flight` only when the first push succeeds): all existing tests still pass. My random load test on an 8-slot ring catches it. |
| 3 | SHOULD FIX (test) | [driver.rs:2185](crates/emberkv-uring/src/driver.rs:2185) | The rule "no file command is retried" is tested only for `Write`. Fix: add `Read` and `Sync` to `failed_write_is_reported_and_not_retried`. | Mutant m5 (`Read` that gets `EINTR`, `EAGAIN` or `ECANCELED` is resubmitted and not reported to the machine): survived. |
| 4 | SHOULD FIX | [file.rs:232](crates/emberkv-uring/src/file.rs:232) | The `Trim` segment that is waited on most recently jumps ahead of segments that have been waiting longer (last in, first out). If the queue keeps holding `Trim` and a `Trim` is continually followed by a new `Write`, the oldest waiting `Write` can wait a very long time; if that `Write` is a durable batch, every durable command waits behind it. It is not a deadlock: the number of waiting Writes in the core is bounded. It matches the contract wording ("moves to the front of the queue"), so not a `BLOCK`. Fix: insert after segments that already have a waiting `Write`, so that waiting segments keep their arrival order. | Test on `FileOps`: 4 segments in flight; each step adds one `Trim` and one `Write` that touches it, then lets one segment finish. After 1,000 steps, the segment that the first `Write` waits for still has not been submitted. |
| 5 | NOTE | [driver.rs:549](crates/emberkv-uring/src/driver.rs:549), [driver.rs:611](crates/emberkv-uring/src/driver.rs:611) | If `open` emits `Stopped`, `run` still completes the turn and calls the machine after `Stopped`. The core does not currently emit `Stopped` during open, as far as I can see. A simple fix: `run` checks `self.stopped` at the start. | Test: `open` emits `Stopped`, stop flag already set: the machine is called 2 more times. |
| 6 | NOTE | [file.rs:199](crates/emberkv-uring/src/file.rs:199) | The read buffer is allocated when the command is queued, not when it is submitted. The queue has no limit, so waiting `Read`s hold RAM: estimated about 12 MiB per connection that pipelines 1,024 large GET values. If RAM runs out, `AlignedBuf::zeroed` stops the process; it does not return an `Err`. Allocation could move into `start_next`. | Read the code. |
| 7 | NOTE (for the core's tasks) | [file.rs:274](crates/emberkv-uring/src/file.rs:274) | This layer holds back a `Write` only until **after** a `Trim`, as the contract requires. A `Trim` issued while a `Write` or `Read` is still running overlaps with it, and a `Trim` segment is submitted before the `Read` and `Write` queue. The core must wait for all I/O of a segment to finish before it runs `Trim` on it. `architecture.md` section 16 is broader ("a `Write` whose range touches such a `Trim`"); the words "issued before it" should be added. | Read the code. |
| 8 | NOTE (test) | [sys.rs:163](crates/emberkv-uring/src/sys.rs:163), [driver.rs:220](crates/emberkv-uring/src/driver.rs:220), [driver.rs:597](crates/emberkv-uring/src/driver.rs:597), [driver.rs:624](crates/emberkv-uring/src/driver.rs:624) | Four points the contract names that no test holds: `allocate` retries on `EINTR`; the `DATASYNC` flag; submitting files right after `reap`; not submitting more `Trim` in `finish_sends`. None of them affects the correctness of the data. | Mutants m4, m7, m9, m8: survived. |

## Doubts about `Driver::push`

- **Can it happen:** the ring shared with file operations fills up more often (up to 516 file commands in one turn), so `push` calls `submit` more often. But I could not produce a real error on kernel 6.18:
  - 8-slot ring, 16,000 empty commands, completion queue overflowing (`cq_overflow` set): 2,000 `submit` calls, 0 errors, all 16,000 completions received.
  - Real driver with an 8-slot ring, 300 connections, 120,000 GETs, each GET with one file read: `run` returns `Ok`, all replies sent.
- From my memory of the kernel code, `submit` returns `EBUSY` on overflow only in kernels older than 6.1 (D-5 requires 6.1 or later), and `EAGAIN` only when the kernel cannot allocate memory for any command. I have not checked this against the 6.1 source.
- **Proposed fix:** do not return `Ok(false)` as the file path does, because the callers (`arm_accept`, `arm_recv`, `arm_send`, `close_conn`) would forget the command.
  - Add a FIFO `backlog: VecDeque<squeue::Entry>` to `Driver`. When `push` hits a temporary error, or when this queue is not empty, it stores the entry there and returns `Ok`.
  - At the start of each turn, before `submit_files`, push this queue into the ring in order. Cancel commands therefore still come after the command they cancel.
  - The flags `recv_in_flight` and `send_in_flight` stay as they are, so `Conn` and the fd stay alive. `in_flight` increases only when the entry actually enters the ring. `Drop` clears this queue before waiting.
  - `finish_sends` must also push this queue. A cancel command in `Drop` must be retried during the wait loop, otherwise accept never completes and `Drop` always leaks buffers.

## Points checked closely

- **Owner of the buffers:** a `FileOp` enters the table before the pointer is taken. The entry leaves the table only at `finish` (after its completion is taken) or `put_back` (the kernel has not seen it). Moving an entry in a `BTreeMap` does not move the `AlignedBuf` memory. The `Rc` in `FileOp` stops the machine from editing a shared buffer.
- **Exit paths:** `Fatal`, `Stopped`, an error in the middle of a `reap` turn, and panics all leave the table intact until `Drop`. A `reap` turn cut off midway has subtracted all the `in_flight` it should, and those commands have already completed in the kernel. On wait timeout, both `conns` and `files` leak.
- **Sequence numbers:** not reused; running out is an error, so no completion can land on a new entry.
- **fds:** `file` is not replaced and is closed after the ring. An entry not yet submitted when the ring closes is never seen by the kernel; a submitted command keeps its own reference to the file.
- **`Write` touching a `Trim`:** the check covers both the segment in the kernel and the segment in the queue; waits for all segments and is released even if the `Trim` fails. A `Trim` issued later does not hold a `Write` issued earlier, so there is no waiting cycle. `put_back` returns the segment to the front of the queue.
- **`Sync`:** the core issues it only when every needed `WriteDone` has arrived, so it is safe for it to pass a `Write` that is being held.
- **Results:** only a result of exactly the requested length is success; a short write, including 0 bytes, is `EIO`; every negative number is an error; there is no retry path.
- **Alignment and ranges:** offset, length, address, window, and the `i64` and `u32` limits are all checked before submission.
- **`O_DIRECT`:** reopened only when the error is `EINVAL` and `allow_buffered` is on; other errors are passed through unchanged.

## What was checked

- **Random load on a real file (ext4, `O_DIRECT`):** 209,051 commands with replies (`Read`, `Write` in a shared window, `Sync`) and 1,626 `Trim`s, on a 1,024-slot ring and an 8-slot ring. The machine writes new data right into a range just `Trim`med and compares the content of each read with the last write. No wrong bytes. At the end the command table and the three waiting queues are empty, `in_flight` equals 1 (accept), the number of entries freed equals the number of commands submitted, and no entry was freed early.
- **11 mutants:** the existing tests catch 5 (removing the `Trim` segment from the queue when checking overlap; `Drop` not leaking `files`; swallowing `EINTR` from `Sync`; a released `Write` losing its place in order; `Drop` stops waiting when a temporary error occurs). Six survived: m2 (finding 2), m5 (finding 3), m4, m7, m8, m9 (finding 8).

## Not checked

- Kernel 6.1: the machine has only 6.18.
- A real `EAGAIN` from `submit`: only results with injected errors.
- The full 1,000-round run of acceptance 6 and the 100-round run of acceptance 8: not rerun.
- Real disk errors (`EIO` from a device): checked only through a function that changes the result, and through `/dev/full`.

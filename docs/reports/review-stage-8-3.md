# Stage 8, third review: findings and resolution

Independent review of the stage 8 changes under `crates`. Verdict: BLOCK, with
three SHOULD FIX findings and five NOTEs. No BLOCKER.

| # | Finding | Resolution |
|---|---------|------------|
| 1 | SHOULD FIX: with stderr redirected to a regular file, nothing was written: `pwritev2` with `RWF_NOWAIT` is refused for buffered files. Variadic syscall arguments had the wrong width. | A plain `write` for regular files. The remaining raw syscalls pass `c_long`. |
| 2 | SHOULD FIX: the signal handler reached `isatty`, which is not async-signal-safe. | The `TCGETS` system call is made directly. |
| 3 | SHOULD FIX: a long pipeline took all request ids when queued, so no ids were skipped between its rounds. | Each round takes its ids when it is sent. The check that the id space suffices for the whole batch, skips included, still runs before anything is sent. |
| 4 | NOTE: without `/proc`, opening a shard file failed as if the file were missing. | The error now says that `/proc` may not be mounted and is not `NotFound`. Stores still need `/proc`. |
| 5 | NOTE: the shard file given to `io_uring` had `O_NONBLOCK`. | Removed. |
| 6 | NOTE: `Waker::wake` cleared its flag on every write error. | It keeps the flag when the socket is full. After another error it still clears it; a caller that skipped its write meanwhile waits at most until the next wake or the 100 ms idle wait. |
| 7 | NOTE: diagnostics are dropped on a write-only FIFO or without `/proc`. | Not changed. |
| 8 | NOTE: `assert_lock_released` accepts a release delayed by up to 10 s. | Not changed. |

## Tests

Each fails when its fix alone is undone.

- 1: `fatal_shard_exits_with_full_stderr_pipe`, `panicking_shard_exits_with_full_stderr_pipe`
  and `second_signal_exits_with_full_stderr_pipe` now also run with stderr in a file.
- 2: `writing_to_a_character_device_does_not_call_isatty`.
- 3: `small_frames_are_split_at_the_per_connection_limit` and
  `both_shards_receive_their_first_group_before_any_reply` require a skip between rounds.
- 4: `a_missing_proc_is_not_reported_as_a_missing_file`.
- 5: `a_shard_file_is_opened_in_blocking_mode`.
- 6: `full_wake_socket_keeps_the_flag_until_the_driver_drains_it`.

`review_status_and_duplicate_queue` no longer forges a duplicate id in the queue:
queued requests have no id any more. It now checks that the ids sent increase, and
the send path still refuses a repeated id.

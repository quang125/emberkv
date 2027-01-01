# Review T-9.2 (fifth round)

- Reviewed commit `3423787`. The review verdict was BLOCK.
- The review covered workload shutdown and test isolation. The device-mapper
  note concerned metadata collection.

## Findings and resolution

| Level | Finding | Resolution and regression coverage |
|---|---|---|
| BLOCKER 1 | A zombie leader masked live threads in the workload group, in the worker itself, and in escaped processes. | The supervisor checks thread states through procfs for all three cases and uses a nonblocking final wait. Tests exercise all three with a real thread that survives its leader. |
| BLOCKER 2 | The inherited control FIFO descriptor let workloads hold the controller's stop pipe open. | The launcher closes both original FIFO descriptors after redirecting stdin. The supervisor closes extra inherited descriptors, and its worker replaces stdin and closes the wake pipe before exec. A workload descriptor probe reproduced the FIFO and an unrelated inherited descriptor and now finds neither. |
| SHOULD FIX 1 | An unreaped worker could hide exited adopted children from the orphan reaper. | The supervisor reaps other adopted children by PID when the worker is first in the wait queue. A subreaper test verifies that the orphan is reaped while the worker remains waitable. |
| SHOULD FIX 2 | Restricted or truncated procfs reads and non-leader PID reuse could abort shutdown. | Process discovery tolerates unreadable or short stat records. An unreadable thread of a known workload still counts as potentially live. The pidfd handler tolerates disappearing PIDs and TIDs rejected with ENOENT or EINVAL. Tests inject the read errors and both pidfd errors. |
| SHOULD FIX 3 | The controller could poll a PID after waiting for it or miss a new supervisor with a reused PID. | After wait the controller reads the stop status directly. During launch and interruption cleanup it uses the Bash job table. Tests simulate a reused PID and a supervisor that exits without a status. |
| SHOULD FIX 4 | The fake cgroup carried a stale worker PID into the next run. | The fixture resets membership during preparation and checks ancestry before its pidfd sends. A test checks the stub membership at supervisor startup, before the next worker joins. |
| NOTE 1 | Escaped warm-up and measurement children held callers' stderr open. | Both phases write stderr to per-phase `.err` logs. Tests capture the controller's output and verify that it returns while an escaped child still holds its stderr open. |
| NOTE 2 | The metadata collector looked for device-mapper links under the backing disk. | It checks the resolved device's own sysfs entry first, with a fallback for partitions. A device-mapper symlink test verifies the mount lookup. |

## Verification

The focused tests reproduced all eight findings against the reviewed scripts
and passed after the fixes. The tests used fake block devices, mount commands
and cgroups. All execution was unprivileged.

`scripts/tests/bench-scripts.sh` passed three consecutive runs with 438 checks
passed and zero failed each time. The suite skipped ShellCheck because it was
unavailable.

`scripts/check.sh` printed `CHECK OK` with Cargo offline. The initial command
sandbox denied io_uring setup. The unprivileged retry outside that sandbox
passed the io_uring tests and the rest of the gate.

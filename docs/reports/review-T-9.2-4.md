# Review T-9.2 (fourth round)

- Reviewed: d1140e0 (`scripts/bench-run.sh`, `scripts/bench-env.sh`,
  `scripts/tests/bench-scripts.sh`, the runbooks and the third report).
- Verdict: BLOCK
- No real block device, mount or cgroup was touched; nothing ran as root.

## Findings and resolution

| # | Level | Finding | Resolution |
|---|---|---|---|
| 1 | BLOCKER | The script could signal a reaped process id or group id (stale "$!", or after wait). | Fixed by design: bench-run.sh sends no signal. A supervisor per run keeps the worker unreaped until after the last signal to its group, signals cgroup members (first) through pidfds after checking start time and membership, and is asked to stop by closing a pipe. "$!" is used only after a fork that happened. |
| 2 | SHOULD FIX | Zombies in the group counted as running. | Fixed: the supervisor counts only processes that are not zombies, and reaps adopted orphans. |
| 3 | SHOULD FIX | awk, sort, paste and tr from PATH decided about wiping. | Fixed: builtins only, also for the drive counter read before a wipe; signatures that cannot be named are refused. |
| 4 | SHOULD FIX | bench-env.sh --device failed for links. | Fixed: the link is followed. |
| 5 | SHOULD FIX | The tests did not restore SIGHUP. | Fixed: INT, HUP, TERM and PIPE are reset. |
| 6 | NOTE | Padded wipefs lines were compared as text. | Fixed: compared as TYPE OFFSET UUID tuples; the stub pads like wipefs. |

## Remaining

- A process that left both the workload's process group and its cgroup is
  reported and left running; the run fails.
- Whatever somebody else moves into the benchmark cgroup is treated as
  workload. SIGKILL of the supervisor itself runs no cleanup (the script then
  reports that the stop is not confirmed).
- Under nohup, SIGHUP does not stop a run.
- TO VERIFY on dedicated hardware: the supervisor as root with a real
  systemd-run scope and cgroup.kill.

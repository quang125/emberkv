# Review T-9.2 (third round)

- Reviewed: the T-9.2 scripts (`scripts/bench-run.sh`, `scripts/bench-env.sh`,
  `scripts/tests/bench-scripts.sh`) at d805708 plus the changes then pending on
  top of it.
- Scope: the scripts only. The runbooks in `docs/bench/` were not present in the
  reviewed tree and were not reviewed against the scripts.
- Verdict: BLOCK
- Method: read the code and reproduced with fake roots and stubs; no real block
  device, mount or cgroup was touched.

## Findings

| # | Level | Finding |
|---|---|---|
| 1 | BLOCKER | Whole disks with inactive ZFS, RAID, LVM, LUKS or file system signatures, or an unprobed partition table, were wiped: no on-disk signature probe. |
| 2 | BLOCKER | A signal left workload grandchildren running (so unmount failed), and a signal during mount left the disk mounted. |
| 3 | SHOULD FIX | The open-file check failed on zombies, missed mmap with a closed descriptor, and was slow. |
| 4 | SHOULD FIX | ext4 lazy initialisation wrote to the disk during measurements. |
| 5 | SHOULD FIX | A reused output directory mixed results of different runs; --name could be a path. |
| 6 | SHOULD FIX | bench-env.sh --device did not find a disk mounted by bench-run.sh. |
| 7 | NOTE | Help text promised latency percentiles; mount flags dropped; non-atomic --out; duplicate system names; discarded stderr; size units; octal parsing. |
| 8 | NOTE | A second mkfs campaign failed on its own ext4; process state (spec status, STATE.md). |

## Resolution

| # | Status | How |
|---|---|---|
| 1 | Fixed | wipefs --no-act probe of the opened device before every destructive step, plus a read of both ends of the disk; any signature, probe failure or unexpected output refuses. --erase-signature must name exactly the types found. Later runs accept only what was authorized and the ext4 created by the same invocation (by UUID). |
| 2 | Fixed | The workload runs in its own session; after every run, on failure and on INT, TERM, HUP or PIPE, its process group and cgroup get SIGTERM, then SIGKILL, each with a 10 s limit, before cleanup. If it cannot be confirmed stopped, no further run starts. A signal or failure during mount is followed by unmounting the new mount. |
| 3 | Fixed | /proc/<pid>/map_files is checked too; a process whose threads have all exited is skipped; one stat per batch of entries. |
| 4 | Fixed | mkfs.ext4 always runs with -E lazy_itable_init=0,lazy_journal_init=0. |
| 5 | Fixed | Earlier results in the output directory are moved to previous.*; --name with "/" or "." or ".." is refused. |
| 6 | Fixed | --device falls back to matching the major:minor number. |
| 7 | Partly | Fixed: help text, data=/barrier mount flags, atomic --out, duplicate names, leading zeros. Open: see below. |
| 8 | Partly | A later campaign passes --erase-signature ext4. Open: spec status and STATE.md are outside this fix. |

## Open

- summary.json records no p50/p99/p999 (they stay in the run logs).
- bench-env.sh still discards stderr of version commands.
- --mem-limit reads KB/MB/GB/TB as binary units and rejects KiB/MiB/GiB; a
  value that is not a multiple of the page size fails only after preparation.
- Data on a raw disk without a signature that libblkid knows cannot be
  detected.
- A holder can still appear between the last check and the destructive tool.
  Threads with a private descriptor table are not inspected.
- A workload process that leaves both the process group and the cgroup (for
  example into a child cgroup or another scope) is not stopped. SIGKILL of
  bench-run.sh itself runs no cleanup.
- TO VERIFY on dedicated hardware: the real wipefs, setsid, systemd-run scope,
  cgroup.kill and map_files behaviour as root. Only stubs were run.

# Review T-9.2

Verdict BLOCK for the workspace gate. The shell suite passes with fake roots. The sandbox refused io_uring initialization in six `emberkv-bench` tests.

## Findings and fixes

| # | Level | Problem | Fix and verification |
|---|---|---|---|
| 1 | BLOCKER | The first version let environment overrides provide the mount and swap records used for a wipe. It also resolved destructive tools through `PATH`. | Execution rejects either root override, including an empty value. The destructive path uses fixed tool locations and clears the tool environment. Tests cover both hook variables, PATH shadowing and Bash startup injection. |
| 2 | BLOCKER | The first version relied on mount source names and device names. Aliases, mount namespaces and indirect block-device use can hide a system disk. The rewrite still allowed a live holder without a mount or swap entry. | Compare major and minor numbers from mountinfo and sysfs, walk partitions and holders, inspect visible mount namespaces and check active swap, loop backing files and mounted Btrfs membership. Refuse an active holder even when idle. Tests cover the whole disk, its partition, and a mapped holder as root, mount or swap, as well as another namespace, a swapfile, a loop backing file and missing records. The idle device-mapper and MD holder cases both invoked discard stubs before the fix. |
| 3 | BLOCKER | The first version passed a device pathname back to destructive tools after checking it. The rewrite pinned a descriptor and rechecked the path and disk sequence, but passed a replacement node with the same device number. | Require literal confirmation, match `--drive` to the wipe device, check the device number, disk sequence and node identity, and give preparation tools the checked descriptor path. Tests cover missing and mismatched confirmation, a partition, a symlink retargeted after discard, and a node replaced at the same device number. The node replacement reached the format stub before the fix. |
| 4 | BLOCKER | The first version let format and mount options change preparation behavior and unmounted whatever occupied the mount point between runs. | Restrict formatting to ext4 with enumerated options and limit mount options to known flags. Validate the prepared mount ID and device number before unmounting. Tests reject a forced format, an external journal and a bind option. The three-run test verifies descriptor-based preparation and unmount between runs. |
| 5 | SHOULD FIX | A trailing slash, `.`, or `..` could make the drive-stat path refer to a directory outside the intended device entry. | Reject those drive basenames. All three dry-run regression cases were accepted before the fix. |
| 6 | SHOULD FIX | The first version ran phases in separate systemd scopes and used floating-point arithmetic on disk counters. Metadata also included unfiltered version text and mount options. | Keep each run in one cgroup and verify its memory and swap limits. Compute byte deltas with integer arithmetic and emit filtered JSON metadata. Tests cover a single scope per run, stable and unstable warm-up, backwards counters and precision above 2^53, median and range, and metadata containing private or malformed text. |

## Gates

- `bash -n` passed for the two benchmark scripts and the shell suite. ShellCheck was unavailable.
- `bash scripts/tests/bench-scripts.sh` finished with `147 passed, 0 failed`. Destructive branches ran only in private copies against fake roots and recording stubs.
- `scripts/check.sh` passed formatting and Clippy, then stopped after six embedded tests failed when io_uring returned `Operation not permitted`. Subsequent workspace test targets and the script's lint step were not reached. A separate `scripts/lint-core.sh` run printed `LINT OK`.
- `scripts/sim.sh quick` ran with four jobs and printed `SIM OK 200`.

## Bare-metal verification

A dedicated Linux host and scratch SSD are needed to verify real discard and ext4 preparation through the descriptor path, mount identification and cleanup between repetitions, and the visibility of competing device users. The checks take snapshots. Keep the device out of concurrent mount, swap, array activation and hotplug activity while running the benchmark. Verify cgroup and page-cache accounting on the host, observe actual write counters and warm-up behavior under load, and record each system's version and non-default parameters in its runbook.

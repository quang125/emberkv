# Review of benchmark and report tools

Reviewed HEAD `daa29df` (including commit `5934fa7`, fifth-review fixes for T-9.2, and commit `119d694`, T-9.5 report builder/checker).

## Verdicts

- Part A (`scripts/bench-run.sh`, `scripts/bench-env.sh`, `scripts/tests/bench-scripts.sh`): **BLOCK** -> **FIXED** (all findings A1-A6 fixed with reproducing tests)
- Part B (`scripts/report.sh`, `scripts/tests/report-scripts.sh`, `docs/reports/final-template.md`): **BLOCK** -> **FIXED** (all findings B1-B7 fixed with reproducing tests)

---

## Part A: bench-run.sh, bench-env.sh, bench-scripts.sh

### Audit of the fifth-review fixes (commit `5934fa7`, `docs/reports/review-T-9.2-5.md`)

1. **BLOCKER 1 (zombie leader masking live threads):** Implemented in `running(pid)` (`scripts/bench-run.sh:128-141`), `adopted()` (`226-231`), and nonblocking `os.waitpid(worker, os.WNOHANG)` (`328-331`). Covered by real multi-threaded tests in `scripts/tests/bench-scripts.sh:2092-2225`. **Regression/defect:** calling `os.listdir("/proc")` and `os.listdir("/proc/<pid>/task")` with an active non-restarting `SIGCHLD` handler triggers `EINTR` (see Finding A1 below). A thread-turnover window also remains in `running(pid)` (Finding A5).
2. **BLOCKER 2 (leaked control FIFO / inherited FDs):** Fixed. `launch_supervisor` (`scripts/bench-run.sh:1303-1310`) closes `CONTROL_FD`, `CONTROL_READ_FD`, and `WIPE_FD`; `SUPERVISOR_PY` (`272-276`) closes all FDs > 2; worker (`287-295`) closes `wake_read`/`wake_write` and `dup2`s `/dev/null` onto FD 0; controller closes `CONTROL_READ_FD` (`1336-1337`). Verified by `workload_fds` test.
3. **SHOULD FIX 1 (unreaped worker hiding adopted orphans):** Fixed in `reap_orphans()` (`scripts/bench-run.sh:234-251`) by scanning `adopted()` when `waitid` returns `worker`. Verified by subreaper unit test, though `adopted()` is also exposed to `EINTR` (Finding A1).
4. **SHOULD FIX 2 (restricted/truncated procfs and `pidfd_open` `ENOENT`/`EINVAL`):** Fixed in `read_stat`/`stat`/`running`/`signal_member` (`scripts/bench-run.sh:109-141, 185-206`). Verified by injected error tests.
5. **SHOULD FIX 3 (polling reaped supervisor PID / reused PID adoption):** Fixed in `adopt_supervisor`, `supervisor_is_running`, `stop_workload`, and `execute_runs` (`scripts/bench-run.sh:1313-1319, 1580-1619, 1974`). One cleanup gap remains on the signal path (Finding A3).
6. **SHOULD FIX 4 (fake cgroup stale worker PID):** Fixed in `scripts/tests/bench-scripts.sh` (`cat` stub resets `cg/cgroup.procs`, harness checks ancestry before `pidfd_send_signal`, `cgroup_reset` test checks empty membership at supervisor startup).
7. **NOTE 1 (escaped warmup/measure stderr):** Fixed (`scripts/bench-run.sh:1419, 1441` redirect stderr to `.err` logs). Verified by `warmup_stderr` and `measure_stderr` tests.
8. **NOTE 2 (device-mapper sysfs lookup in `bench-env.sh`):** Fixed (`scripts/bench-env.sh:535-536` checks `$SYS_ROOT/block/$name/dev` before `$SYS_ROOT/block/$TGT_DEVICE/$name/dev`). Verified by `env_mapper_link` test.

### Findings (Part A)

#### BLOCKER A1: `SIGCHLD` handler interrupts `os.listdir` with `EINTR`, aborting workload shutdown before `SIGKILL` / `cgroup.kill`
- **Location:** `scripts/bench-run.sh:279-280`, `scripts/bench-run.sh:132`, `scripts/bench-run.sh:145`, `scripts/bench-run.sh:332-338`
- **Details:** `SUPERVISOR_PY` installs `signal.signal(signal.SIGCHLD, lambda number, frame: None)` (`279`) without `signal.siginterrupt(signal.SIGCHLD, False)` (`SA_RESTART`) and keeps that handler active throughout shutdown. On Python 3.12, CPython does not retry `EINTR` in `os.listdir`. Whenever any child or adopted orphan exits while the supervisor runs `processes()` (`145`), `running()` (`132`), or `reap_orphans()` -> `adopted()` (`245`), `os.listdir("/proc")` or `os.listdir("/proc/<pid>/task")` raises `InterruptedError: [Errno 4] Interrupted system call`.
- **Concrete input and impact:**
  1. Running `bash scripts/tests/bench-scripts.sh` directly failed 3 checks (`leftover_after_run` and `zombie_orphan`) out of 448. Reproducing `leftover_after_run` (`--load-cmd "sleep 20 >/dev/null 2>&1 & echo \$! >>'$d/log/holders'"`) produced on run 2:
     `bench-run: error: cannot confirm that the workload stopped: [Errno 4] Interrupted system call: '/proc'` (exit 1).
  2. During shutdown, if a child exits immediately on `SIGTERM` while a daemonized (`setsid`) workload process in the cgroup ignores `SIGTERM`, `SIGCHLD` interrupts `os.listdir("/proc")` in `stopped_within()`. Control jumps to `except Exception` (`332-338`), which only calls `os.killpg(worker, signal.SIGKILL)` and skips `signal_all(signal.SIGKILL)` and `cgroup.kill`, leaving the cgroup-only workload process running.
- **Status:** FIXED. Set `signal.siginterrupt(signal.SIGCHLD, False)` (`SA_RESTART`), added `listdir_retry()` retrying `InterruptedError` in `processes()`, `running()`, and FD closing, and called `signal_all(signal.SIGKILL)` (with `os.killpg` fallback) in the supervisor `except Exception` handler (`scripts/bench-run.sh`).
- **Tests:** `a1_listdir_eintr_retried`, `a1_sigchld_sa_restart`, `a1_eintr_during_shutdown_cgroup_kill` (`scripts/tests/bench-scripts.sh`).

#### SHOULD FIX A2: Final run writes `summary.json` with `"status": "ok"` before verifying/unmounting the final mount or restoring cgroup settings
- **Location:** `scripts/bench-run.sh:1961-2015`, `scripts/bench-run.sh:1621-1671`
- **Details:** For runs `1..RUNS-1`, `unmount_prepared` runs at line `1961` before the next run and aborts before `write_summary_json "ok"` if the mount was replaced or cannot unmount. For the final run (`i == RUNS`), `write_summary_json "ok"` executes at line `2009` *before* `cleanup_trap EXIT` invokes `unmount_prepared` (`1628`) and restores `memory.max` / `memory.swap.max` (`1630-1643`).
- **Concrete input:** Run a 3-run `--wipe` execution where `--load-cmd` on `BENCH_RUN_INDEX=3` alters the mount ID at `$MOUNT_PATH` (simulating a replaced mount) or `chmod 444` makes `$CGROUP_DIR/memory.max` unwritable (as in test `C3`). Verified: `bench-run.sh` prints `bench-run: error: prepared mount was replaced` and exits `1`, yet `$OUT_DIR/summary.json` already contains `"status": "ok"`, so `scripts/report.sh` accepts the failed run as good.
- **Status:** FIXED. Invoked `cleanup_state` after the final run and before `write_summary_json "ok"`; on failure writes `"status": "error"` and exits non-zero (`scripts/bench-run.sh`).
- **Tests:** `a2_final_run_replaced_mount_not_ok`, `a2_final_run_cgroup_restore_fail_not_ok` (`scripts/tests/bench-scripts.sh`).

#### SHOULD FIX A3: `stop_workload` returns on signal cleanup without waiting for the supervisor process to exit
- **Location:** `scripts/bench-run.sh:1580-1619`, `scripts/bench-run.sh:103-106`
- **Details:** When `cleanup_trap` calls `stop_workload` (`waited=0`), the loop at `1602-1606` breaks as soon as `-s "$WORKLOAD_STATUS_FILE"` is true, clears `SUPERVISOR_PID`, and returns without waiting for `$SUPERVISOR_PID` to exit or reaping it. Because `finish()` (`103-106`) writes `status` non-atomically and only then calls `os._exit(code)`, `bench-run.sh` can exit while the supervisor is still alive (holding inherited stdout/stderr) or observe a partially written status file. In addition, `supervisor_is_running` (`1581`) uses `jobs -p` rather than `jobs -r -p`, which can still list a recently exited (Done) job until Bash reaps it.
- **Concrete input:** Send `SIGTERM` to `bench-run.sh` during a run when the supervisor is delayed between writing `$WORKLOAD_STATUS_FILE` and `os._exit(code)`; `bench-run.sh` exits `143` while the supervisor process is still running.
- **Status:** FIXED. `SUPERVISOR_PY::finish` writes to a temp file and renames via `os.replace`; worker status/cgroup/metrics files use atomic `write_atomic` temp+`mv -fT`; `supervisor_is_running` uses `jobs -r -p`; `stop_workload` waits until the supervisor exits and reaps it with `wait` before returning (`scripts/bench-run.sh`).
- **Tests:** `a3_atomic_status_write`, `a3_jobs_r_p`, `a3_supervisor_reaped_before_exit` (`scripts/tests/bench-scripts.sh`).

#### SHOULD FIX A4: Zero measurement throughput is accepted as `"status": "ok"`
- **Location:** `scripts/bench-run.sh:1452-1456`
- **Details:** Warm-up rejects `<= 0` via `is_stable_window` (`532`), but the measurement check (`1453`) only requires `^0*([0-9]+)(\.[0-9]+)?$`.
- **Concrete input:** `--measure-cmd "echo ops_per_s=0"` (for example a client that ran 0 ops and exited 0). Verified: `bench-run.sh` exits `0` and writes `summary.json` with `"status": "ok"` and `"ops_per_s": {"median": 0, ...}`.
- **Status:** FIXED. Required measurement `ops_per_s` to contain a non-zero digit (`> 0`), failing the run otherwise (`scripts/bench-run.sh`).
- **Tests:** `a4_zero_measure_ops_rejected` (`scripts/tests/bench-scripts.sh`).

#### NOTE A5: Thread-turnover window in `running(pid)`
- **Location:** `scripts/bench-run.sh:128-141`
- **Details:** If a workload process with a zombie leader (`Z`) has a non-leader thread `T1` that spawns `T2` and exits between `os.listdir("/proc/<pid>/task")` and `read_stat(tasks + "/" + tid + "/stat")`, `read_stat` returns `None` for `T1` and `T2` was not in the snapshot, so `running(pid)` returns `False` while `T2` is alive. For non-worker processes (no `waitpid` check), this can miss a live thread.
- **Concrete input:** A multi-threaded helper whose leader called `pthread_exit` and whose worker thread spawns a replacement thread and exits during `running(pid)`.
- **Status:** FIXED. `running(pid)` rescans `/proc/<pid>/task` whenever any `tid` vanishes mid-pass (up to 32 passes, failing closed to `True` on sustained churn) (`scripts/bench-run.sh`).
- **Tests:** `a5_running_thread_turnover` (`scripts/tests/bench-scripts.sh`).

#### NOTE A6: Small signal windows leaving cgroup settings or mount behind
- **Location:** `scripts/bench-run.sh:1244`, `scripts/bench-run.sh:1256`, `scripts/bench-run.sh:1925-1929`, `scripts/bench-run.sh:1305`
- **Details:** `prepare_cgroup_dir_for_run` sets `CHANGED_CGROUP_MEM_MAX=1` (`1244`) and `CHANGED_CGROUP_SWAP_MAX=1` (`1256`) *after* writing `memory.max` / `memory.swap.max` (compare `1272`, which sets it before); a signal delivered right after the write skips restoration. Also `SIGQUIT` is ignored in `SUPERVISOR_PY` (`263`) but not trapped in `execute_runs` (`1925-1929`), so `SIGQUIT` exits the controller without unmounting `$MOUNT_PATH` or restoring cgroup limits.
- **Status:** FIXED. Set `CHANGED_CGROUP_MEM_MAX=1` and `CHANGED_CGROUP_SWAP_MAX=1` before writing `memory.max` / `memory.swap.max`; trapped `QUIT` in `execute_runs` (`rc=131`), ignored `QUIT` during `cleanup_trap` and `launch_supervisor` (`scripts/bench-run.sh`).
- **Tests:** `a6_sigquit_cleanup`, `a6_cgroup_flag_before_write` (`scripts/tests/bench-scripts.sh`).

### Wipe/unmount and stray-signal checks (no findings)

- Checked `open_wipe_device`, `check_wipe_safety`, `check_wipe_identity`, `collect_wipe_ids`, `check_mounts`, `check_other_mount_namespaces`, `check_swaps_and_loops`, `check_open_fds`, `probe_signatures`, `run_prepare`, `recover_pending_mount`, `mount_id_at_point`, and `unmount_prepared`. All destructive operations act on `$WIPE_FD_PATH` with repeated identity/diskseq/signature/mount-ID checks and `clean_exec`. No path was found to wipe or unmount a device other than the named drive. (Untouched in these fixes.)
- Checked all signal call sites (`cgroup.kill`, `pidfd_send_signal` with starttime + membership re-check, `killpg`/`kill` on unreaped `worker`; controller calls no `kill`). No path was found to signal a process outside the workload (given the documented trust boundary that anything placed into the benchmark cgroup is treated as workload).

### Not checked (Part A)

- Did not run `scripts/bench-run.sh --execute` as root, against real block devices, real `blkdiscard`/`wipefs`/`mkfs.ext4`/`mount`/`umount`, real `systemd-run --scope`, or real `cgroup.kill`.
- Did not run ShellCheck (not installed in this environment).

---

## Part B: report.sh, report-scripts.sh, final-template.md

### Hypothesis spec comparison (`docs/design.md` sec. 6, `docs/stages/stage-9.md`, stage specs)

Note: `docs/benchmark.md` does not exist in this repository. Thresholds, units, directions, formulas, and minimum run counts were checked against `docs/design.md` section 6, `docs/stages/stage-9.md` (T-9.2, T-9.4, T-9.5), `docs/stages/stage-2.md` (T-2.11), `docs/stages/stage-5.md` (T-5.6), `docs/stages/stage-6.md` (T-6.6), `docs/stages/stage-7.md` (T-7.6), `docs/stages/stage-8.md` (T-8.5), and `docs/bench/README.md`.

| ID | Spec threshold / unit / dir | `report.sh` threshold | Spec min runs | `report.sh` min runs | Notes |
|---|---|---|---|---|---|
| H1 | `<= 13 bytes` | `<= 13 bytes` | `>= 3` (T-9.2 #5) | `>= 3` | Matches |
| H2 | `<= 0.6` (TTL classes on) | `<= 0.6` | `>= 3` | `>= 3` | Fixed: checks `trace_seconds >= 86400` (Finding B4) |
| H3 | `>= 70%` (TTL classes on) | `>= 70%` | `>= 3` | `>= 3` | Fixed: checks `trace_seconds >= 86400` (Finding B4) |
| H4 | `<= 2` (75% fill, 3x overwrite, Zipf 0.99, incl. ckpt) | `<= 2` | `>= 3` | `>= 3` | Fixed: checks `overwrite_mult >= 3` (Finding B4) |
| H5 | `>= 3 times` (geomean over YCSB A, B, C, 10x RAM) | `>= 3 times` | `>= 3` per config | `>= 3` per config | Fixed: ratio of medians (B1); required `emberkv-report` params and `record_bytes` bound (B2) |
| H6 | `<= 2 times` (half-load open PUT p99 / fallocate floor p99) | `<= 2 times` | `>= 3` | `>= 3` | Fixed: cross-level param parity, `latency_over_100s`, required error counters, `ops_per_s` (B5) |
| H7 | `>= 80%` (8 shards, >= 16 phys cores, server-limited) | `>= 80%` | `>= 3` | `>= 3` | Matches; stays INCONCLUSIVE without `h7/selection.txt` |
| H8 | `<= 10 seconds` (80 GB, native Linux, median of `>= 10` rounds) | `<= 10 seconds` | `>= 10` rounds (T-6.6 #1) | `>= 1` log with `>= 10` rounds | Matches T-6.6; note T-9.2 #5 asks for `>= 3` repeats per config |

### Producer vs docs alignment

- `scripts/bench-h6.sh` (producer fix, 3 lines): `docs/reports/final-template.md` and `scripts/report.sh` named `h6/run-N-env.json`, which `bench-h6.sh` did not write; added per-run `bench-env.sh` capture in `bench-h6.sh` (smaller than removing per-run verification) and updated `docs/reports/final-template.md`. Tested by `h6 stub exec writes per-run env snapshots` (`scripts/tests/bench-scripts.sh`).
- `docs/reports/final-template.md` (doc fix): updated H5 ratio wording to `median(emberkv) / median(rocksdb)`, documented mandatory `emberkv-report-run-N.txt` and `record_bytes <= 8447` for H5, and documented mandatory non-null equal mount metadata on all `run-N-env.json`.

### Findings (Part B)

#### BLOCKER B1: H5 pairs independent runs by run index (`median(a_i / b_i)`) instead of ratio of medians (`median(emberkv) / median(rocksdb)`), letting run order flip `MISSED` to `MET`
- **Location:** `scripts/report.sh:683`, `scripts/report.sh:701-703`, `scripts/report.sh:773-776`, `docs/reports/final-template.md:119-120`
- **Details:** `emberkv-h5-ycsb-{a,b,c}` and `rocksdb-h5-ycsb-{a,b,c}` are separate, independent `bench-run.sh` invocations. `read_h5()` zips run `i` of emberkv with run `i` of RocksDB (`683`) and computes `prod(median(values) for values in samples)` (`701`). Because `median(a_i / b_i)` is not invariant to permuting independent runs, the H5 verdict depends on arbitrary run order and can come out better than the per-system medians allow. (By contrast, H6 at `scripts/report.sh:489-491` computes `median(put_p99) / median(floor_p99)`.)
- **Concrete input:** For each of YCSB A, B, C, set `emberkv` runs to `[250, 290, 350]` (median `290`) and `rocksdb` runs to `[100, 90, 110]` (median `100`). The ratio of medians is `290 / 100 = 2.90 < 3` (`MISSED`), and reordering RocksDB to `[110, 100, 90]` yields `2.90` (`MISSED`). Verified with `scripts/report.sh build`: with `[100, 90, 110]`, `report.sh` computes paired ratios `[2.5, 3.222..., 3.1818...]`, median `3.181818181818182`, and outputs **H5 `MET`**. Similarly, `emberkv=[90, 95, 115]` (median `95`) vs `rocksdb=[100, 90, 110]` (median `100`) yields paired median `1.0455 >= 1`, hiding a RocksDB win from `## Where this store loses` (`773-776`).
- **Status:** FIXED. Changed H5 and all comparison-pair loss checks to use `median(emberkv) / median(other)` with order-invariant min/max endpoint bounds (`min(a)/max(b) .. max(a)/min(b)`); updated `docs/reports/final-template.md` (`scripts/report.sh`, `docs/reports/final-template.md`).
- **Tests:** `B1: h5_ratio_of_medians_order_invariant`, `B1: h5_rocksdb_win_by_medians`, `B1: non_h5_comparison_pair_ratio_of_medians` (`scripts/tests/report-scripts.sh`).

#### BLOCKER B2: `emberkv-report-run-N.txt` is silently skipped when missing, its `[params]` are never checked against H5 requirements, and `record_bytes` has no upper bound
- **Location:** `scripts/report.sh:553-567`, `scripts/report.sh:584-589`, `scripts/report.sh:668-674`
- **Details:**
  1. `merge_bench_report()` (`555`) returns silently if `emberkv-report-run-{index}.txt` does not exist, and `read_comparison()` never calls `run_ids` on `emberkv-report-run-*.txt`. A missing report file (e.g. run 3 deleted because it had `err_full > 0`) or a stale extra report file (`emberkv-report-run-4.txt`) goes unnoticed as long as `run-3-measure.log` contains `p99_us`.
  2. `merge_bench_report()` (`559`) reads only `sectioned(lines)["result"]` and discards `["params"]`. It never verifies that the actual `emberkv-bench` run parameters (`workload`, `durable_pct=100`, `zipf=0.99`, `transport=embedded`, `keys * (key_size + value_size)`) agree with the manually created `config.json`.
  3. In `read_h5()` (`671-674`), `record_bytes` has no upper bound (emberkv records are at most `255 + 8192 = 8447` bytes of payload). Any `data_bytes > 5 * mem_limit_bytes` passes by setting `record_bytes = data_bytes`.
- **Concrete input:** Verified with `scripts/report.sh build`: in `emberkv-h5-ycsb-{a,b,c}`, set `config.json` to `data_bytes: 5121, record_bytes: 5121` (5x RAM on `mem_limit_bytes=1024`), put `workload=C`, `durable_pct=0`, `zipf=0`, `transport=tcp` in `[params]` of `emberkv-report-run-1.txt` and `emberkv-report-run-2.txt`, and omit `emberkv-report-run-3.txt`. `report.sh` reports **H5 `MET`** (`Complete`).
- **Status:** FIXED. Required `emberkv-report-run-N.txt` for every run of emberkv benchmark comparisons, validated `[params]` across runs and against `config.json` and H5 requirements (`command=ycsb`, `workload`, `transport=embedded`, `durable_pct=100`, `get_pct`, `zipf=0.99`, `keys * (key_size + value_size) == data_bytes`, `record_bytes <= 8447`, `100 * live >= 99 * target`), and added `check_no_extra_run_files` rejecting extra/missing/malformed run files in every directory (`scripts/report.sh`).
- **Tests:** `B2: h5_missing_emberkv_report`, `B2: h5_extra_emberkv_report`, `B2: h5_params_mismatch_config`, `B2: h5_5x_ram_via_large_record_bytes`, `B2: h5_record_bytes_above_8447`, `B2: extra_run_file_rejected` (`scripts/tests/report-scripts.sh`).

#### BLOCKER B3: Unmounted campaign `env.json` disables filesystem and mount-option checks for every run
- **Location:** `scripts/report.sh:232-234`, `docs/reports/final-template.md:88-90`
- **Details:** `final-template.md` and `docs/bench/README.md` document capturing `env.json` before mounting (`--device`), which produces `"filesystem": null, "mount_options": null`. In `environment()` (`232-234`), `require(configured is None or configured == observed, ...)` skips validation whenever `expected` has `None`, without requiring run snapshots to have non-null mount metadata or to agree with each other.
- **Concrete input:** Verified with `scripts/report.sh build`: `env.json` has `"filesystem": null, "mount_options": null`, `emberkv-h5-ycsb-{a,b,c}/run-*-env.json` has `"filesystem": "tmpfs", "mount_options": "rw"` (or `nobarrier`), and `rocksdb-h5-ycsb-{a,b,c}/run-*-env.json` has `"filesystem": "ext4", "mount_options": "rw,noatime"`. `report.sh` reports **H5 `MET`**.
- **Status:** FIXED. Required every run snapshot (`run-N-env.json`, `h6/env.json`) to carry non-null `target.filesystem` and `target.mount_options` (`require_mount=True`) and verified equality across all runs within each hypothesis, H5 workload/campaign, and comparison pair (`scripts/report.sh`, `docs/reports/final-template.md`).
- **Tests:** `B3: run_null_mount_rejected`, `B3: h5_mismatched_mount_with_null_campaign_env`, `B3: legacy_mismatched_mount_across_runs`, `B3: non_h5_comparison_pair_mismatched_mount` (`scripts/tests/report-scripts.sh`).

#### SHOULD FIX B4: H4 does not verify `overwrite_mult >= 3`, and H2/H3 do not verify 24-hour trace duration
- **Location:** `scripts/report.sh:306-318`, `scripts/report.sh:289-294`
- **Details:** `docs/stages/stage-7.md` (T-7.6 #1) requires overwriting `3x` SSD capacity after 75% fill; `scripts/bench.sh h4` logs `overwrite_mult=<n>` on the `h4: ` line, but `legacy_run()` only checks `fill_pct == 75` (`308`). Similarly, `docs/stages/stage-5.md` (T-5.6 #8) specifies the first 24 hours (`86400` s), but `legacy_run()` (`289`) accepts any positive `trace_seconds`.
- **Concrete input:** Verified with `scripts/report.sh build`: `h4/run-{1..3}.log` with `h4: fill_pct=75 overwrite_mult=0.1 ... clean_segs=0` and `H4=2.0000` produces **H4 `MET`**.
- **Status:** FIXED. Enforced `metric(config, "overwrite_mult") >= 3` for H4 and `seconds >= 86400` for H2/H3 (`scripts/report.sh`).
- **Tests:** `B4: h4_overwrite_mult_below_3`, `B4: h2_trace_below_24h`, `B4: h3_trace_below_24h` (`scripts/tests/report-scripts.sh`).

#### SHOULD FIX B5: H6 omits cross-level parameter parity, `latency_over_100s`, required error counters, and `ops_per_s` validation
- **Location:** `scripts/report.sh:470-485`
- **Details:**
  1. Line `478` keys `configs` separately by `1`, `64`, and `"open"`, so `put-c64-run-*.txt` and `put-half-run-*.txt` are never checked to share `keys`, `key_size`, `value_size`, `transport`, or `ram_gb`.
  2. Line `474` allows `err_full` and `err_corrupt` to be absent (`key not in r`), never checks `latency_over_100s == 0` (unlike `merge_bench_report` at `561`), and never reads or validates `ops_per_s` in `put-c1-run-*.txt` or `put-half-run-*.txt`.
- **Concrete input:** Verified with `scripts/report.sh build`: `put-c64-run-*.txt` has `value_size=8192` (`ops_per_s=100`), `put-half-run-*.txt` has `value_size=16`, `rate=50`, `ops_per_s=broken`, `latency_over_100s=50`, `p99_us=40.0`, and `put-c1-run-*.txt` has `ops_per_s=broken`. `report.sh` outputs **H6 `MET`**.
- **Status:** FIXED. Enforced cross-level/cross-run shared parameter parity (requiring `keys`, `key_size`, `value_size`, `transport`), required `err_full == 0`, `err_corrupt == 0`, `latency_over_100s == 0`, and validated positive `ops_per_s` across all three H6 load levels (`scripts/report.sh`).
- **Tests:** `B5: h6_cross_level_param_mismatch`, `B5: h6_latency_over_100s_nonzero`, `B5: h6_missing_error_counters`, `B5: h6_invalid_c1_ops_per_s`, `B5: h6_invalid_half_ops_per_s` (`scripts/tests/report-scripts.sh`).

#### SHOULD FIX B6: `tokens()` silently truncates a space-damaged number in multi-field log lines
- **Location:** `scripts/report.sh:90-91`, `scripts/report.sh:334-346`
- **Details:** `tokens(line)` extracts `([A-Za-z0-9_]+)=([^\s]+)` and ignores any trailing bare token without `=`. If corruption turns a character inside a number into whitespace (for example `.` -> space), `tokens()` parses the truncated prefix as a valid number. When that value does not change the median or max, `confirm_rounded` still passes.
- **Concrete input:** Verified with `scripts/report.sh build`: in `h8/run-1.log` (10 rounds, median `10.000`, max `11.000`), round 1 has `recovery_s=9 500` (damaged from `9.500`). `report.sh` reads `9` without error and outputs `| H8 | <= 10 seconds | 10 | 9 .. 11 | 10 | 10 | MET |`.
- **Status:** FIXED. Tightened `tokens(line, prefix="", suffix="")` to split every remaining whitespace-separated token and reject any bare/malformed token not matching `key=value` (`scripts/report.sh`).
- **Tests:** `B6: space_damaged_number_rejected` (`scripts/tests/report-scripts.sh`).

#### SHOULD FIX B7: Missing/stale files, zero throughput in non-H5 comparisons, and boolean `schema_version` go unnoticed
- **Location:** `scripts/report.sh:389-390`, `scripts/report.sh:532-550`, `scripts/report.sh:603`, `scripts/report.sh:441, 577, 721`
- **Details:**
  1. `389-390`: if both `h2/` (stale) and `h2-h3/` (new) exist, `h2-h3/` is silently ignored without flagging conflicting directories.
  2. `532-550`: `trace_hit_rate()` checks `stats-before-run-{index}.txt` / `stats-after-run-{index}.txt` per run without validating `run_ids` across the directory, so missing or stale extra stats files go unnoticed.
  3. `603`: `ops` is parsed with `number(value)` (`positive=False`), so a non-H5 comparison run with `ops_per_s=0` is marked `Complete`.
  4. `441`, `577`, `721`: `schema_version == 1` omits `type(...) is int` (unlike `205`), accepting JSON `true`.
- **Concrete input:** `emberkv-trace/summary.json` with `"schema_version": true`, `run-*-metrics` containing `3 0 512`, `run-*-measure.log` containing `ops_per_s=0`, and a missing `stats-before-run-3.txt` alongside `stats-before-run-1.txt` and `stats-before-run-2.txt`.
- **Status:** FIXED. Rejected conflicting `h2/`/`h3/` + `h2-h3/` directories, checked `run_ids` equality on `stats-before-run-*.txt` and `stats-after-run-*.txt`, required positive `ops` for all comparisons, and enforced `type(schema_version) is int` in `read_h6`, `read_comparison`, and `machine_table` (`scripts/report.sh`).
- **Tests:** `B7: conflicting_h2_and_h2_h3_dirs`, `B7: trace_missing_stats_before`, `B7: trace_extra_stats_before`, `B7: non_h5_zero_ops_rejected`, `B7: boolean_schema_version_h6`, `B7: boolean_schema_version_comparison` (`scripts/tests/report-scripts.sh`).

### Not checked (Part B)

- `docs/benchmark.md` (file does not exist in this repository; checked against `docs/design.md`, `docs/stages/stage-9.md`, and stage 2/5/6/7/8 specs instead).
- Did not check real bare-metal campaign raw files under `docs/reports/raw/` (none exist in this checkout).
- Did not run `scripts/check.sh` or Rust unit tests (`cargo test`), as this review targeted the shell/report tools only.

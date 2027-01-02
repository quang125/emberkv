# Benchmark runbooks for comparison systems

This directory contains the runbooks required by Stage 9 task T-9.3
(`docs/stages/stage-9.md`). Each file documents how to install, configure, and
run one comparison system under the Stage 9 measurement protocol (T-9.2), and
lists where its workload is not equivalent to emberkv.

No benchmark results are recorded here. Any version, commit hash, build step,
CLI flag, or configuration option that was not checked in
`docs/bench/research.md` or verified against code is marked `TO VERIFY` with
the exact source or command to check before running a campaign.

## Index

- [rocksdb.md](rocksdb.md) -- RocksDB `v11.14.0` (embedded LSM-tree store;
  required for H5 and the durable half of the mixed workload).
- [garnet.md](garnet.md) -- Garnet `v2.2.15` (Microsoft hybrid-log server,
  chosen over standalone FASTER `v2.6.5`; TCP hybrid-log reference point).
- [cachelib.md](cachelib.md) -- CacheLib `v2026.12.14.00` with Navy (embedded
  RAM+SSD cache; cache part only because it has no per-write fsync durability).
- [valkey.md](valkey.md) -- Valkey `9.2.2` (pure-RAM TCP server, chosen over
  Redis; pure-RAM reference point and the cache half of the mixed workload).
- [redis.md](redis.md) -- Redis `8.12.2` and the in-memory comparison of
  emberkv, Redis and Valkey with `scripts/bench-compare-ram.sh`.

Optional systems mentioned in `docs/stages/stage-9.md` (Dragonfly with SSD
tiering, Aerospike) are not included in this set.

## Fresh-machine checklist

Complete these prerequisites on a bare-metal Linux machine before running any
runbook:

1. **Build emberkv release binaries:**
   ```bash
   CARGO_BUILD_JOBS=4 cargo build --release -p emberkv-server -p emberkv-bench
   ```
   Every runbook invokes `./target/release/emberkv-server` and
   `./target/release/emberkv-bench`.
2. **Prepare the dedicated SSD and mount point:**
   - Ensure the target drive `/dev/<nvme_dev>` is a whole unpartitioned block
     device with no active mounts, holders, swap, or open file descriptors
     (`scripts/bench-run.sh` refuses to wipe a disk that has partitions).
   - Create an empty mount point directory before running (`mkdir -p "$MOUNT"`),
     and leave it unmounted before invoking `scripts/bench-run.sh --execute
     --wipe`.
3. **Privileges and direct script invocation:**
   - `--execute --wipe`, `mount`/`umount`, and cgroup v2 `MemoryMax` /
     `MemorySwapMax` require root privileges (`sudo` or root shell).
   - Invoke `./scripts/bench-run.sh` (or `scripts/bench-run.sh`) directly so
     its `#!/bin/bash -p` privileged startup mode is active. Do NOT run
     `bash scripts/bench-run.sh` (`scripts/bench-run.sh` refuses non-`-p`
     invocations).
4. **CPU governor and drive PLP check:**
   - Set the CPU frequency governor consistently across all cores (for example
     `performance`) and confirm it appears in `env.json`.
   - Check and record whether the dedicated SSD has power-loss protection (PLP)
     (for example from vendor datasheet / `nvme id-ctrl` / SMART attributes);
     PLP changes bare `fdatasync` latency by tens of times and must be stated
     in the H6 and final reports (T-9.4 item 4).

## Rules that hold for every system

1. **Install outside the repo (rule R5, T-9.3 item 5).** Clone, build, and
   install every comparison system and external load tool outside the emberkv
   repository (for example under `$BENCH_ROOT`, such as `/opt/bench-systems`).
   Never add a comparison system's library to `Cargo.toml` or commit its source
   into this repo.
2. **Bare-metal Linux with a dedicated SSD (Stage 9 scope).** Run campaigns on
   bare-metal Linux with a dedicated whole block device for storage tests.
   Record the machine and software environment once per campaign with
   `scripts/bench-env.sh`. Because `$MOUNT_POINT` must be empty and unmounted
   before `scripts/bench-run.sh --execute --wipe` (and is unmounted on exit),
   do NOT pass `--path "$MOUNT_POINT"` while unmounted (that resolves to the
   OS root drive via `findmnt -T`). Instead, pass `--device /dev/<nvme_dev>`
   when unmounted (recording `ext4` and `noatime` from the runbook):

   ```bash
   scripts/bench-env.sh --device /dev/<nvme_dev> --out "$OUT_DIR/env.json" \
     rocksdb="<version-cmd>" garnet="<version-cmd>" \
     cachelib="<version-cmd>" valkey="<version-cmd>"
   ```

   Alternatively, pass `--path "$MOUNT_POINT"` ONLY while the dedicated
   benchmark SSD is mounted at `$MOUNT_POINT`, and unmount `$MOUNT_POINT`
   before invoking `scripts/bench-run.sh --execute --wipe`.

   Note from `scripts/bench-env.sh`: its release-number parser matches 2-part
   or 3-part dotted numbers (`v?X.Y` or `v?X.Y.Z` with optional
   `-alpha`/`-beta`/`-rc`). Versions with 4 dotted parts (such as CacheLib
   `v2026.12.14.00`) do not match that regex and must also be recorded in the
   campaign notes or formatted to 3 parts for `bench-env.sh`.
3. **Equal RAM cap via cgroup v2 (T-9.2 item 2).** Every run is wrapped in
   `scripts/bench-run.sh` with the same `--mem-limit <size>` (for example `8G`).
   `scripts/bench-run.sh` enforces `MemoryMax=<bytes>` and `MemorySwapMax=0`
   via `--cgroup-mode systemd` (default, using `systemd-run --scope`) or
   `--cgroup-mode dir --cgroup-dir <leaf>`. The Linux kernel page cache counts
   toward this limit. One cgroup holds `--load-cmd`, all `--warmup-cmd`
   windows, and `--measure-cmd` for each run.
   - **Client RSS accounting:** Because `scripts/bench-run.sh` runs
     `--load-cmd`, `--warmup-cmd`, and `--measure-cmd` inside that single
     cgroup, running a TCP load generator inside `bench-run.sh` charges client
     RSS against the server's `MemoryMax`. `emberkv-bench`'s Zipf sampler needs constant memory, but `.NET`
     `Resp.benchmark` allocates its own CLR heap. For TCP server comparisons
     where client RSS is material, either run the server in its own capped
     cgroup and keep the TCP client outside it (as `scripts/bench-h6.sh` does),
     or measure and subtract client RSS identically on both sides and confirm
     cgroup `memory.peak` never hits `MemoryMax`. For embedded comparisons,
     client and store share one process inside the cgroup.
4. **Clean drive, load, warm-up, then measure (T-9.2 item 3).**
   `scripts/bench-run.sh` defaults to `--dry-run` (prints planned commands
   only). For real measurements, pass `--execute --wipe <dev>
   --i-know-this-erases <dev> --prepare-mode both --fs ext4
   --mount-opts noatime --mount-point <dir>` (a run without `--wipe` is
   diagnostic only). `--wipe` requires a whole unpartitioned block device with
   no active mounts, holders, swap, open file descriptors or memory mappings,
   and an existing empty mount point. After `--load-cmd`, `bench-run.sh` repeats `--warmup-cmd`
   up to `--warmup-max-windows` (default `20`) until `STABLE_WINDOW_COUNT=3`
   consecutive windows have relative spread
   `((max - min) / mean) * 100 <= STABLE_SPREAD_PCT` (`5%`), then runs
   `--measure-cmd`.
   - **Embedded `O_DIRECT` warm-up rule:** For server systems, `--warmup-cmd`
     warms the running server process before `--measure-cmd`. For embedded
     processes using `O_DIRECT` (`emberkv-bench --embedded --dir`, RocksDB
     `db_bench --use_direct_reads=1`, CacheLib `cachebench`), `--warmup-cmd`
     and `--measure-cmd` run as separate OS processes, so in-process RAM is
     discarded when `--warmup-cmd` exits and the OS page cache does not carry
     `O_DIRECT` reads across processes. Never treat separate-process
     `--warmup-cmd` alone as warming an embedded store's RAM. Instead, run an
     in-process warm-up phase inside `--measure-cmd` that checks 3 consecutive
     windows within 5% relative spread up to a maximum warm-up time (failing
     nonzero if stability is never reached):
     - `emberkv-bench --warmup-seconds <window_sec> --warmup-max-seconds
       <max_sec> --drive-stat /sys/block/<nvme_dev>/stat`: runs consecutive
       warm-up windows until 3 consecutive windows are within 5% spread,
       prints every window in `[warmup]` of the `--out` report, excludes
       warm-up from stdout / `[result]` / `[stats_before]`..`[stats_after]`,
       and separates `warmup_device_bytes_written` / `warmup_ssd_bytes_written`
       from `measure_device_bytes_written` / `measure_ssd_bytes_written`.
     - For RocksDB `db_bench`, verify 3 consecutive stable windows from its
       periodic interval output (`TO VERIFY`; see [rocksdb.md](rocksdb.md)).
     - Both H5 drivers use a fixed in-process warm-up of 300 seconds and a
       120-second measurement by default. They report the throughput range
       in each phase from 5-second samples. See the [H5 runbook](rocksdb.md).
     - External `--warmup-cmd` windows then check SSD/thermal repeatability
       only.

   **On-disk signatures.** Before anything destructive, `bench-run.sh` probes
   the opened disk (`wipefs --no-act`) and refuses if it finds any signature
   (file system, partition table, RAID, LVM, LUKS, ZFS, swap), or if the probe
   fails. A disk used by an earlier campaign with `--prepare-mode mkfs` or
   `both` still carries `ext4`. Only after checking that this is the scratch
   disk and that its data may be destroyed, add `--erase-signature <types>`,
   naming every type exactly as the refusal prints it (for example
   `--erase-signature ext4` or `--erase-signature gpt,PMBR`). The option is
   refused if the disk does not carry exactly those types. Data written to a
   raw disk without a signature cannot be detected.

   `mkfs.ext4` always runs with `-E lazy_itable_init=0,lazy_journal_init=0`,
   so that no file system initialisation writes to the disk during a
   measurement (preparation takes longer).
5. **Device-level bytes written (T-9.2 item 4).** `scripts/bench-run.sh` runs
   `sync -f "$MOUNT_POINT"` (or `sync`) before and after `--measure-cmd` and
   computes `bytes_written = (after - before) * 512` from field 7 of
   `/sys/block/<drive>/stat`. Never replace device-level writes with a store's
   internal counters.
   - **Shutdown-flush accounting for servers:** When a server is stopped at
     the end of `--measure-cmd` (so `bench-run.sh` can unmount `$MOUNT_POINT`
     cleanly), any clean-shutdown flush or checkpoint written on exit is
     included in `bench-run.sh`'s `bytes_written`. Record all three endpoints
     from field 7 of `/sys/block/<nvme_dev>/stat` using
     `./scripts/bench-server.sh sectors`:
     1. `run-$BENCH_RUN_INDEX-sectors-before-measure.txt` right before the
        benchmark starts in `--measure-cmd`,
     2. `run-$BENCH_RUN_INDEX-sectors-before-stop.txt` (with `--sync-mount
        "$MOUNT"`) immediately before `./scripts/bench-server.sh stop`, and
     3. `run-$BENCH_RUN_INDEX-sectors-after-stop.txt` (with `--sync-mount
        "$MOUNT"`) immediately after `./scripts/bench-server.sh stop`.
     From those three files:
     - `measure_bytes_written = (sectors_before_stop - sectors_before_measure) * 512`
     - `shutdown_flush_bytes = (sectors_after_stop - sectors_before_stop) * 512`
   - **RAM used (`memory.peak`):** Because `--cgroup-mode systemd` destroys
     the transient `.scope` cgroup as soon as `--measure-cmd` exits, every
     `--measure-cmd` captures `memory.peak` (and `memory.current`) of its own
     cgroup right before exiting via
     `./scripts/bench-server.sh mem-peak --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt`.
     This works identically in both `--cgroup-mode systemd` and
     `--cgroup-mode dir`.
6. **At least 3 runs, report median and range (T-9.2 item 5).** Pass
   `--runs 3` (minimum and default) or higher. `scripts/bench-run.sh` writes
   median, min, max, and range for `ops_per_s` and `bytes_written` to
   `<out-dir>/summary.json`. Logs, metrics and `summary.json` of an earlier
   invocation in the same `--out-dir` are moved to `<out-dir>/previous.*`.
   `--name` must not contain `/`.
7. **Output contract and per-run filenames for `scripts/bench-run.sh`.**
   - `--warmup-cmd` and `--measure-cmd` must print `ops_per_s=<n>` (or a single
     numeric line `<n>`) on stdout. `--measure-cmd` must also print
     `ops=<n>` and `elapsed_s=<s.fff>` (unless an emberkv structured report or
     `run-<i>-trace-summary.txt` provides completed-work evidence) and should
     print `p50_us=<n>`, `p99_us=<n>`, and `p999_us=<n>` (all preserved in
     `run-<i>-measure.log`) and save raw tool output for traceability
     (`docs/stages/stage-9.md` T-9.5 item 6). `scripts/report.sh` checks that
     every compared system has completed-work evidence (`ops >= 1000`,
     `elapsed_s >= 10`, consistent with `ops_per_s`; for `emberkv-trace`, a
     required `run-<i>-trace-summary.txt` meeting the span and lag limits of
     `scripts/bench.sh`).
   - `scripts/bench-run.sh` exports `BENCH_RUN_INDEX` (`1..N`) into the
     environment of `--load-cmd`, `--warmup-cmd`, and `--measure-cmd`, and its
     `archive_previous_results` archives `$OUT_DIR/run-[1-9]*-*` and
     `$OUT_DIR/summary.json`. Every per-run log, raw output, report, config
     copy, PID file, sector snapshot, `STATS` snapshot, and `memory.peak` file
     MUST be named `run-$BENCH_RUN_INDEX-<kind>.<ext>` (escaped as
     `run-\$BENCH_RUN_INDEX-<kind>.<ext>` inside double-quoted command
     strings) so runs 2 and 3 never overwrite earlier runs and re-running in
     the same `--out-dir` cleanly archives every previous artifact.
   - `scripts/bench-run.sh` executes commands with `/bin/bash -c "$1"` without
     `pipefail`. Always prefix piped `--warmup-cmd` and `--measure-cmd`
     strings with `set -o pipefail;` so a failing benchmark before `tee`/`awk`
     cannot exit 0.
8. **Transport parity and server lifecycle (T-9.3 item 3).**
   - Embedded libraries (RocksDB, CacheLib) are compared against
     `emberkv-bench --embedded`.
   - Server systems (Garnet, Valkey) are compared over loopback TCP
     (`127.0.0.1`) on the same machine against `emberkv-server` plus
     `emberkv-bench --port <port>`.
   - When wrapping a server inside `scripts/bench-run.sh`, run all setup steps
     (`mkdir`, `format`, `cp`) in the foreground BEFORE starting the server,
     and manage server startup, port checks, readiness, and shutdown through
     `./scripts/bench-server.sh` (never background an `&&` list like
     `setup && $SERVER &`, never use `wait` on a non-child PID, and never use
     `pkill` or `killall`):
     - **Start (`./scripts/bench-server.sh start`):** Checks that
       `$HOST:$PORT` is free and that the control socket can be bound (within
       Linux's 107-byte `AF_UNIX` filename limit) BEFORE launching the server
       (refuses if any process is already bound/listening; runbooks also use
       dedicated non-default ports `16379`/`17000`), starts the server directly
       under a holder so the server's own PID and `/proc/<pid>/stat` start time
       are recorded in `run-$BENCH_RUN_INDEX-<kind>.pid`, and waits for
       readiness with a bounded timeout while stopping both server and holder
       on any exit or signal before ready.
     - **Stop (`./scripts/bench-server.sh stop`):** Reads `<pid> <starttime>`,
       verifies both PID and `/proc/<pid>/stat` start time match, signals only
       through a pidfd (preventing PID-reuse races), sends `SIGTERM` with a
       bounded wait, fails nonzero if the server died earlier, exits nonzero
       during shutdown, or is missing its control socket without a proved clean
       exit, and if still alive sends `SIGKILL` via pidfd and exits nonzero.
   - Whatever is still running when a run ends, fails or is interrupted is
     stopped by `bench-run.sh` (process group and cgroup: `SIGTERM`, then
     `SIGKILL` after 10 s). This is a safety net, not a clean server shutdown.
     A process that left both the group and the cgroup is reported, not
     signalled, and the run fails.
9. **Durability parity (T-9.3 item 4).** For durable-class comparisons, every
   write must be acknowledged only after `fsync`/`fdatasync` (or `O_SYNC`
   equivalent on the durable write path), with batching / group commit enabled
   where supported. Match `fdatasync` vs `fsync` where both engines support it
   (`emberkv-uring` uses `fdatasync` via `FsyncFlags::DATASYNC`). A system that
   cannot guarantee per-write sync durability is compared only in the cache
   part, and its runbook states so explicitly.
10. **Record every non-default parameter (T-9.2 item 6).** Every non-default
    setting and the reason for it is listed in the system's runbook.

## Verified notes on emberkv's own tools

Checked against `crates/emberkv-server/src/lib.rs`,
`crates/emberkv-bench/src/lib.rs`, `embedded.rs`, `workload.rs`, `report.rs`,
`trace.rs`, `crates/emberkv-uring/src/driver.rs`, and
`crates/emberkv-core/src/stats.rs`:

- `emberkv-server format --dir <dir> --shards <n> --shard-gb <gib>
  --max-keys <keys per shard> [--force]`: supports `1..=1000` shards. Pass
  `--force` on non-wipe diagnostic re-runs so run 2+ can overwrite the
  existing store directory (under `--wipe`, the mount is freshly formatted
  each run).
- `emberkv-server run --dir <dir> --port <base port> --ram-gb <gib>
  [--allow-buffered] [--wall-scale <k>] [--no-ttl-classes]` and
  `emberkv-server run --ram-only --port <base port> --ram-gb <gib>
  --max-keys <keys> [--hash-seed <seed>] [--wall-scale <k>]`.
- `emberkv-bench fill --port <port> [--host <host>] --keys <n>
  --key-size <bytes> --value-size <bytes> [--class cache|durable]`: TCP only;
  prints `filled=<n>`.
- `emberkv-bench ycsb --workload <a|b|c|d|f>` and `emberkv-bench mix
  --get-pct <0..100> --zipf <theta>`: support either TCP (`--port`, optional
  `--host`) or `--embedded` (`--ram-gb`, `--dir <path>` or `--ram-only`,
  `--no-prefill`; `--max-keys`/`--hash-seed` are RAM-only and refused with
  `--dir` because the superblock fixes them; `--shards` selects shard count
  in RAM-only mode and optionally verifies the formatted store's shard count
  with `--dir`, opening all shards in `--dir` when omitted). Both accept
  `--warmup-seconds <s, default 0>` and `--warmup-max-seconds <s, default 20 *
  warmup-seconds>` to run consecutive in-process warm-up windows until 3
  consecutive windows have throughput spread `<= 5%` (exiting nonzero if
  stability is never reached before `--warmup-max-seconds`), excluded from
  stdout, `[result]`, and `[stats_after] - [stats_before]`; the `--out` report
  prints all warm-up windows in `[warmup]`, records measured process CPU time
  (`cpu_user_s`, `cpu_sys_s`, `cpu_s`, `ops_per_cpu_s`) in `[result]` for
  embedded runs, and separates warm-up writes from measured writes
  (`warmup_ssd_bytes_written` / `measure_ssd_bytes_written`, plus
  `warmup_device_bytes_written` / `measure_device_bytes_written` when
  `--drive-stat /sys/block/<dev>/stat` is passed). Read-only runs
  (`--get-pct 100` or YCSB C) exit nonzero on any cache or durable miss across
  TCP, embedded prefill, and embedded `--no-prefill` unless `--allow-misses`
  is explicitly passed. Both print `ops_per_s=`, `p50_us=`, `p99_us=`,
  `p999_us=` and accept `--out <path>`.
- `emberkv-bench` key format is fixed-width zero-padded decimal (`key_for`),
  max 255 bytes; value max is 8192 bytes; Zipf draws `1 / (rank + 1)^theta`
  (default `0.99` for `ycsb`) in constant memory and, in `mix` and YCSB A, B, C
  and F, spreads the ranks over the keys with a fixed bijection
  (`workload::Scramble`).
- **Sizing formulas for emberkv (from `docs/design.md` sections 5 and 6,
  `crates/emberkv-server/src/lib.rs`, and `crates/emberkv-bench/src/workload.rs`):**
  - Target live durable dataset: `live_bytes = keys * (key_bytes + val_bytes)`.
    For 10x RAM (e.g., 80 GiB live payload on an `8G` cgroup), set
    `keys = floor(10 * mem_limit_bytes / (key_bytes + val_bytes))`.
  - SSD file size (`--shard-gb`): `docs/design.md` section 5 requires live
    durable data `< 75%` of SSD capacity (`>= 25%` cleaner headroom; `ERR_FULL`
    bursts begin around 80%), plus per-record header/alignment overhead
    (approx. 32-64 bytes per record plus superblock/checkpoint reserve). Set
    total SSD capacity to
    `total_gb = ceil((keys * (key_bytes + val_bytes + 64)) / 0.75 / 1073741824)`
    (for example `114` GiB for 80 GiB live data with 16+1024-byte records).
    With `N` shards, pass `--shards N`,
    `--max-keys ceil(keys / N)`, and
    `--shard-gb ceil(total_gb * 1024 / N) / 1024` (whole 1 MiB segments per
    shard, keeping total store size equal across shard counts).
  - Record-image RAM (`--ram-gb`): `--ram-gb` sizes record-image segments
    across the whole store (divided evenly per shard, requiring at least 32
    segments of 1 MiB per shard on SSD); the hash index adds
    `index_bytes ~= 13 * max_keys_per_shard * N` bytes (H1) outside
    `--ram-gb`. Set:
    `ram_gb = (mem_limit_bytes - 13 * max_keys_per_shard * N - overhead_bytes) / 1073741824`,
    leaving headroom (`overhead_bytes`, e.g., 256-512 MiB for I/O buffers,
    stack, and OS metadata) so cgroup v2 `MemoryMax` (`MemorySwapMax=0`) does
    not OOM-kill the process.
- `emberkv-bench trace --file <path> --port <port> [--host <host>]
  [--speed <factor, default 1.0>] [--max-seconds <s, default 86400; 0=all>]`:
  TCP only; replays Twitter cache-trace CSV against the cache class (using
  `key_str.as_bytes()`, ignoring the CSV `key_size` column), prints
  `total=`, `sent=`, `skipped=`, `skipped_pct=`, `err_full=`, `replayed_s=`,
  `behind_s=` (does not print `ops_per_s=`), and exits nonzero if `sent == 0`
  or `err_full > 0`.
- `emberkv-bench stats --port <port>` reads shard 0 only (complete while
  `--shards 1`).

## Comparison matrix

| System | Mode | Durability class compared | Hypothesis / Stage 9 part | emberkv workload compared on | Primary metrics |
|---|---|---|---|---|---|
| RocksDB (`v11.14.0`) | Embedded | Durable (`--sync=1 --use_fsync=0`, `fdatasync` + pipelined group commit, matching emberkv's `fdatasync`; `--use_fsync=1` sensitivity check `TO VERIFY`) | **H5** (10x RAM durable; geo-mean throughput >= 3x over A, B, C) and **T-9.5 Mixed part** (durable half paired with Valkey) | `emberkv-bench ycsb --embedded --dir <dir> [--shards <n>] --workload a\|b\|c --class durable --zipf 0.99 --fixed-warmup-seconds 300 --seconds 120 --drive-stat /sys/block/<dev>/stat`; two-class `mix` / `ycsb` with `--durable-pct` | `ops_per_s`, `ops_per_cpu_s`, `p99_us`, device `bytes_written`, `shards` |
| Garnet (`v2.2.15`, chosen over FASTER `v2.6.5`) | Server (loopback TCP) | Durable (`--aof --aof-commit-wait --device-type FileStream`, per `microsoft/garnet#2281`); Cache (AOF off) | Hybrid-log reference point (no formal hypothesis threshold; architectural peer from `docs/design.md` sec. 8) | `emberkv-server run --dir <dir>` + `emberkv-bench ycsb --port <port> --workload a\|b\|c --class durable\|cache --zipf 0.99` | `ops_per_s`, `p99_us`, device `bytes_written` |
| CacheLib with Navy (`v2026.12.14.00`) | Embedded | **Cache only** (cannot meet per-write fsync durability rule) | **T-9.5 Cache part** (stage 5 cache-trace replay; relates to H2/H3 context) and cache-class synthetic reference | `emberkv-server run --dir <dir>` + `emberkv-bench trace --file <csv> --port <port>` (TCP; see [cachelib.md](cachelib.md)); `emberkv-bench mix\|ycsb --embedded --dir <dir> --class cache --warmup-seconds <w> --warmup-max-seconds <m>` | Hit ratio, device `bytes_written`, RAM used |
| Valkey (`9.2.2`, chosen over Redis) | Server (loopback TCP) | **Cache / pure-RAM only** for SSD-scale comparisons (RAM-only engine; optional AOF note in [valkey.md](valkey.md)) | **T-9.5 Pure-RAM reference** and **T-9.5 Mixed part** (cache half paired with RocksDB under one total RAM cap) | `emberkv-server run --ram-only` (or `--dir`) + `emberkv-bench ycsb\|mix --port <port> --class cache`; two-class `--durable-pct` against Valkey + RocksDB pair | `ops_per_s`, `p99_us`, RAM used |

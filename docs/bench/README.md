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

Optional systems mentioned in `docs/stages/stage-9.md` (Dragonfly with SSD
tiering, Aerospike) are not included in this set.

## Rules that hold for every system

1. **Install outside the repo (rule R5, T-9.3 item 5).** Clone, build, and
   install every comparison system and external load tool outside the emberkv
   repository (for example under `$BENCH_ROOT`, such as `/opt/bench-systems`).
   Never add a comparison system's library to `Cargo.toml` or commit its source
   into this repo.
2. **Bare-metal Linux with a dedicated SSD (Stage 9 scope).** Run campaigns on
   bare-metal Linux with a dedicated whole block device for storage tests.
   Record the machine and software environment once per campaign with
   `scripts/bench-env.sh`:

   ```bash
   scripts/bench-env.sh --path "$MOUNT_POINT" --out "$OUT_DIR/env.json" \
     rocksdb="<version-cmd>" garnet="<version-cmd>" \
     cachelib="<version-cmd>" valkey="<version-cmd>"
   ```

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
6. **At least 3 runs, report median and range (T-9.2 item 5).** Pass
   `--runs 3` (minimum and default) or higher. `scripts/bench-run.sh` writes
   median, min, max, and range for `ops_per_s` and `bytes_written` to
   `<out-dir>/summary.json`. Logs, metrics and `summary.json` of an earlier
   invocation in the same `--out-dir` are moved to `<out-dir>/previous.*`.
   `--name` must not contain `/`.
7. **Output contract for `scripts/bench-run.sh`.** `--warmup-cmd` and
   `--measure-cmd` must print `ops_per_s=<n>` (or a single numeric line `<n>`)
   on stdout. `--measure-cmd` should also print `p50_us=<n>`, `p99_us=<n>`, and
   `p999_us=<n>` (all preserved in `run-<i>-measure.log`) and save raw tool
   output for traceability (`docs/stages/stage-9.md` T-9.5 item 6).
8. **Transport parity (T-9.3 item 3).**
   - Embedded libraries (RocksDB, CacheLib) are compared against
     `emberkv-bench --embedded`.
   - Server systems (Garnet, Valkey) are compared over loopback TCP
     (`127.0.0.1`) on the same machine against `emberkv-server` plus
     `emberkv-bench --port <port>`.
   - When wrapping a server inside `scripts/bench-run.sh`, start the server
     inside `--load-cmd` (redirecting stdin/stdout/stderr to files and saving
     its PID to a file) so it stays inside the run's cgroup across load,
     warm-up, and measurement. Stop it cleanly at the end of `--measure-cmd`
     using its saved PID (`kill -TERM` and `wait`, never `pkill` or `killall`)
     so `bench-run.sh` can cleanly unmount the filesystem before the next run.
     Whatever is still running when a run ends, fails or is interrupted is
     stopped by `bench-run.sh` (process group and cgroup: `SIGTERM`, then
     `SIGKILL` after 10 s). This is a safety net, not a clean server shutdown.
     A process that left both the group and the cgroup is reported, not
     signalled, and the run fails.
9. **Durability parity (T-9.3 item 4).** For durable-class comparisons, every
   write must be acknowledged only after `fsync`/`fdatasync` (or `O_SYNC`
   equivalent on the durable write path), with batching / group commit enabled
   where supported. A system that cannot guarantee this is compared only in the
   cache part, and its runbook states so explicitly.
10. **Record every non-default parameter (T-9.2 item 6).** Every non-default
    setting and the reason for it is listed in the system's runbook.

## Verified notes on emberkv's own tools

Checked against `crates/emberkv-server/src/lib.rs`,
`crates/emberkv-bench/src/lib.rs`, `embedded.rs`, `workload.rs`, `report.rs`,
and `trace.rs`:

- `emberkv-server format --dir <dir> --shards <n> --shard-gb <gib>
  --max-keys <keys per shard> [--force]`: currently enforces `--shards 1`
  (multi-shard support and `--pin` arrive in Stage 8).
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
  `--no-prefill`; `--shards`/`--max-keys`/`--hash-seed` only with RAM-only,
  refused with `--dir` because the superblock fixes them). Both print
  `ops_per_s=`, `p50_us=`, `p99_us=`, `p999_us=` and accept `--out <path>` for
  the full report with `[params]`, `[result]` (including cache/durable hit
  rates), `[stats_before:shard=<i>]`, and `[stats_after:shard=<i>]`.
- `emberkv-bench` key format is fixed-width zero-padded decimal (`key_for`),
  max 255 bytes; value max is 8192 bytes; Zipf draws `1 / (rank + 1)^theta`
  (default `0.99` for `ycsb`).
- `emberkv-bench --embedded --dir <path>` prefills `0..keys` unless
  `--no-prefill` is passed, and persists acknowledged durable writes on clean
  shutdown. When `--warmup-cmd` and `--measure-cmd` are separate invocations,
  each process opens with an empty in-process RAM hot region (the same reopen
  behavior as `db_bench --use_existing_db=1`).
- `emberkv-bench trace --file <path> --port <port> [--host <host>]
  [--speed <factor, default 1.0>] [--max-seconds <s, default 86400; 0=all>]`:
  TCP only; replays Twitter cache-trace CSV against the cache class and prints
  `total=`, `sent=`, `skipped=`, `skipped_pct=`, `err_full=` (does not print
  `ops_per_s=`).

## Comparison matrix

| System | Mode | Durability class compared | Hypothesis / Stage 9 part | emberkv workload compared on | Primary metrics |
|---|---|---|---|---|---|
| RocksDB (`v11.14.0`) | Embedded | Durable (`fsync` + pipelined group commit) | **H5** (10x RAM durable; geo-mean throughput >= 3x over A, B, C) and **T-9.5 Mixed part** (durable half paired with Valkey) | `emberkv-bench ycsb --embedded --dir <dir> --workload a\|b\|c --class durable --zipf 0.99`; two-class `mix` / `ycsb` with `--durable-pct` | `ops_per_s`, `p99_us`, device `bytes_written` |
| Garnet (`v2.2.15`, chosen over FASTER `v2.6.5`) | Server (loopback TCP) | Durable (`--aof --aof-commit-wait --device-type FileStream`, per `microsoft/garnet#2281`); Cache (AOF off) | Hybrid-log reference point (no formal hypothesis threshold; architectural peer from `docs/design.md` sec. 8) | `emberkv-server run --dir <dir>` + `emberkv-bench ycsb --port <port> --workload a\|b\|c --class durable\|cache --zipf 0.99` | `ops_per_s`, `p99_us`, device `bytes_written` |
| CacheLib with Navy (`v2026.12.14.00`) | Embedded | **Cache only** (cannot meet per-write fsync durability rule) | **T-9.5 Cache part** (stage 5 cache-trace replay; relates to H2/H3 context) and cache-class synthetic reference | `emberkv-server run --dir <dir>` + `emberkv-bench trace --file <csv> --port <port>` (TCP; see [cachelib.md](cachelib.md)); `emberkv-bench mix\|ycsb --embedded --dir <dir> --class cache` | Hit ratio, device `bytes_written`, RAM used |
| Valkey (`9.2.2`, chosen over Redis) | Server (loopback TCP) | **Cache / pure-RAM only** for SSD-scale comparisons (RAM-only engine; optional AOF note in [valkey.md](valkey.md)) | **T-9.5 Pure-RAM reference** and **T-9.5 Mixed part** (cache half paired with RocksDB under one total RAM cap) | `emberkv-server run --ram-only` (or `--dir`) + `emberkv-bench ycsb\|mix --port <port> --class cache`; two-class `--durable-pct` against Valkey + RocksDB pair | `ops_per_s`, `p99_us`, RAM used |

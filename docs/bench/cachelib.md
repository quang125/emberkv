# CacheLib with Navy benchmark runbook

CacheLib (with its Navy flash cache engine) is the embedded hybrid RAM+SSD
cache baseline for the **Stage 9 cache part** (`docs/stages/stage-9.md` T-9.3
and T-9.5 item 2): replaying the Stage 5 public cache trace on emberkv and on
CacheLib, comparing hit ratio, device bytes written, and RAM used.

**Cache part ONLY (T-9.3 item 4):** CacheLib has **no per-write fsync
durability**. It cannot meet the durable-class rule (acknowledge each write
only after `fsync` with batching), so it is **excluded from H5 and all
durable-class comparisons** and is compared strictly in the cache part.

## Version

- **Release tag:** `v2026.12.14.00`.
- **Repository:** `meta/CacheLib` on GitHub (moved from `facebook/CacheLib`).
- **Commit SHA:** `TO VERIFY` -- after cloning `meta/CacheLib` and checking
  out tag `v2026.12.14.00`, record `git rev-parse v2026.12.14.00^{commit}`.
- **Version command for `scripts/bench-env.sh`:** Note from
  `scripts/bench-env.sh`: its release regex matches 2-part or 3-part dotted
  numbers (`v?X.Y` or `v?X.Y.Z`), so a 4-part tag like `v2026.12.14.00` will
  not parse directly. Pass a 3-part tag command (for example
  `cachelib="echo 2026.12.14"`) and record the exact 4-part tag
  `v2026.12.14.00` and commit SHA in the campaign notes. (`TO VERIFY` whether
  `cachebench --version` prints a version string.)

## Install outside the repo

Install CacheLib outside the emberkv repository (for example under
`BENCH_ROOT=/opt/bench-systems`). Never add CacheLib to emberkv's workspace
(rule R5).

```bash
export BENCH_ROOT=/opt/bench-systems
mkdir -p "$BENCH_ROOT"
# TO VERIFY: confirm exact clone URL, supported Linux distro packages,
# build script path (e.g. ./contrib/build.sh), and build flags for cachebench
# in meta/CacheLib at tag v2026.12.14.00.
git clone https://github.com/meta/CacheLib.git "$BENCH_ROOT/CacheLib"
cd "$BENCH_ROOT/CacheLib"
git checkout v2026.12.14.00
# TO VERIFY: exact build command and resulting cachebench binary path.
./contrib/build.sh -j
```

## Durability setting

- **Meets the T-9.3 durability rule:** **No.**
- **Reason (confirmed in `docs/bench/research.md`):** CacheLib + Navy is a
  volatile RAM+SSD cache. Writes are acknowledged in DRAM and asynchronously
  admitted/flushed to Navy flash storage without per-write `fsync` guarantees.
  Acknowledged writes are not crash-durable.
- **Comparison scope:** Cache class ONLY (Stage 5 trace replay in T-9.5 item 2,
  plus optional cache-only synthetic workloads). Never compared on durable
  workloads or H5.

## Configuration

`docs/bench/research.md` lists the candidate `cachebench` JSON keys
(`getRatio`, `setRatio`, `keySizeRange`, `valSizeRange`, `cacheSizeMB`,
`nvmCacheSizeMB`) and explicitly marks them **`(NOT checked)`**. Every
`cachebench` JSON key below is therefore `TO VERIFY` against
`cachelib/cachebench/runner/Config.h`, `cachelib/cachebench/util/CacheConfig.h`,
and example JSON configs in `meta/CacheLib` at tag `v2026.12.14.00`.

### `cache_config` (all keys `TO VERIFY` at `v2026.12.14.00`)

| JSON key (`TO VERIFY`) | Value | Default | Reason |
|---|---|---|---|
| `cacheSizeMB` | `<ram_mb>` (inside cgroup `--mem-limit`) | none | DRAM cache budget, sized to match emberkv's RAM budget inside the same cgroup v2 `MemoryMax`. |
| `nvmCacheSizeMB` | `<ssd_mb>` | `0` (Navy off) | Enables Navy SSD tier sized to match emberkv's SSD capacity. |
| `nvmCachePaths` | `["/mnt/bench-ssd/cachelib/navy.dat"]` | empty | Places Navy backing file on the wiped ext4 filesystem (or raw block device if `--prepare-mode blkdiscard` is used; record which). |
| `navyBigHashSizePct`, `navySmallItemMaxSize` | record default or tuned value | `TO VERIFY` | Controls split between Navy BigHash (small items) and BlockCache (large items). Keep defaults unless justified and recorded. |
| `navyParcelMemoryMB`, `navyBlockSize`, `navyReaderThreads`, `navyWriterThreads` | record values | `TO VERIFY` | Navy I/O queue, block size, and memory overhead counted inside cgroup v2. |
| `navyAdmissionPolicy` / reinsertion policy | record default or tuned value | `TO VERIFY` | Flash admission and reinsertion directly govern flash bytes written (comparable to emberkv's S3-FIFO admission and 25% reinsertion cap). |
| `usePosixShm` / `enableNvmCache` / `poolRebalanceIntervalSec` | record values | `TO VERIFY` | Confirm exact required fields in `v2026.12.14.00`. |

### `test_config` (all keys `TO VERIFY` at `v2026.12.14.00`)

- **Trace replay (T-9.5 item 2, Stage 5 Twitter cache trace):** `TO VERIFY`
  exact `generator` name (e.g., `"replay"`), `traceFileName` /
  `traceFileNames`, column format expected by `cachebench` vs Twitter
  cache-trace CSV (`timestamp,anonymized_key,key_size,value_size,client_id,operation,ttl`),
  TTL column handling, and replay speed / virtual time scaling.
- **Synthetic cache workload (optional embedded throughput check):** `TO VERIFY`
  `getRatio`, `setRatio`, `keySizeRange`, `valSizeRange`, `numKeys`, `numOps`,
  `numThreads`, `ttlSecs`, and exact Zipf `0.99` key-distribution parameter
  (`Not answered` in `docs/bench/research.md`).

Example JSON skeleton (ALL keys `TO VERIFY` against `meta/CacheLib`
`v2026.12.14.00`):

```json
{
  "cache_config": {
    "cacheSizeMB": 1024,
    "nvmCacheSizeMB": 8192,
    "nvmCachePaths": ["/mnt/bench-ssd/cachelib/navy.dat"]
  },
  "test_config": {
    "generator": "<TO_VERIFY_TRACE_OR_SYNTHETIC_GENERATOR>",
    "traceFileName": "<TO_VERIFY_CONVERTED_TRACE_PATH>",
    "numThreads": 1,
    "getRatio": 0.95,
    "setRatio": 0.05,
    "keySizeRange": [16, 17],
    "valSizeRange": [100, 101]
  }
}
```

## Warm-up parity for chronological trace replay

**Never warm a trace-replay cache with unrelated synthetic `emberkv-bench mix`
keys:** synthetic keys with `ttl_s=0` remain immortal in the live cache and
pollute RAM, hash-index slots, SSD segments, hit ratio, and `bytes_written`.
Likewise, `cachebench` starts with an empty DRAM cache in every process, so
running a separate-process `--warmup-cmd` for CacheLib discards DRAM before
`--measure-cmd`.

To keep the Stage 5 trace replay strictly fair across both systems:

1. **Both systems start from a clean empty cache** and replay the **exact same
   filtered chronological trace** inside `--measure-cmd` (either full-trace
   cold-start over a long trace where the warm-up prefix is a small fraction,
   or with the exact same trace warm-up prefix excluded from reported hit ratio
   and `bytes_written`; `TO VERIFY` whether `cachebench` supports an in-run
   warm-up prefix exclusion or periodic progress stats file such as
   `--progress_stats_file`).
2. Because `scripts/bench-run.sh` requires 3 stable `--warmup-cmd` windows
   before `--measure-cmd`, use a **non-mutating no-op probe** (`echo
   ops_per_s=1`) as `--warmup-cmd` for chronological trace replay on **both**
   CacheLib and emberkv so neither cache is polluted or asymmetrically warmed
   before the trace starts, and record this explicitly in the campaign notes.
3. For **synthetic embedded cache throughput runs** (not chronological trace
   replay), use `emberkv-bench mix|ycsb --embedded --dir ... --class cache
   --warmup-seconds <window_sec> --warmup-max-seconds <warmup_max_sec>
   --drive-stat /sys/block/<nvme_dev>/stat` (3-window `<= 5%` stability) and
   `cachebench`'s in-process warm-up phase (`TO VERIFY` at `v2026.12.14.00`).

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Load tool:** `cachebench` (built from `meta/CacheLib` at `v2026.12.14.00`).
- **CLI flags to verify (`TO VERIFY`):** Check `cachebench --help` at
  `v2026.12.14.00` for exact flags (such as `--json_test_config`,
  `--progress_stats_file`, `--progress`) and stdout format for `ops`,
  `elapsed_s`, throughput (`ops_per_s`), hit ratio, and RAM usage (into
  `run-$BENCH_RUN_INDEX-measure.log`).

### CacheLib command (wrapped in `scripts/bench-run.sh`)

The command below defaults to `--dry-run`; pass `--execute` to run. All
`cachebench` flags and parsers marked `TO VERIFY` must be checked against
`cachebench --help` at `v2026.12.14.00`. Per-run outputs use
`$BENCH_RUN_INDEX` exported by `scripts/bench-run.sh`.

```bash
CACHEBENCH="$BENCH_ROOT/CacheLib/<TO_VERIFY_BIN_PATH>/cachebench"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/cachelib-trace

# Prepare directory and per-run config copy inside $OUT (named
# run-$BENCH_RUN_INDEX-* so bench-run.sh archives it on re-runs).
LOAD_CMD="mkdir -p $MOUNT/cachelib $OUT && \
  cp /path/to/verified-cachebench.json \
    $OUT/run-\$BENCH_RUN_INDEX-cachebench-config.json"

# Chronological trace replay starts from a clean empty cache on both systems
# (no mutating separate-process warm-up; see "Warm-up parity" above).
WARMUP_CMD="echo ops_per_s=1"

MEASURE_CMD="set -o pipefail; rc=0; \
  $CACHEBENCH \
    --json_test_config=$OUT/run-\$BENCH_RUN_INDEX-cachebench-config.json \
    --progress_stats_file=$OUT/run-\$BENCH_RUN_INDEX-cachelib-progress.out | \
    tee $OUT/run-\$BENCH_RUN_INDEX-cachelib-raw.out | \
    awk '<TO_VERIFY_PARSE_OPS_AND_HIT_RATIO>' || rc=\$?; \
  ./scripts/bench-server.sh mem-peak \
    --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  exit \$rc"

./scripts/bench-run.sh \
  --name cachelib-trace \
  --drive /dev/<nvme_dev> \
  --mem-limit 2G \
  --runs 3 \
  --wipe /dev/<nvme_dev> \
  --i-know-this-erases /dev/<nvme_dev> \
  --prepare-mode both \
  --fs ext4 \
  --mount-opts noatime \
  --mount-point "$MOUNT" \
  --out-dir "$OUT" \
  --load-cmd "$LOAD_CMD" \
  --warmup-cmd "$WARMUP_CMD" \
  --measure-cmd "$MEASURE_CMD"
```

### Paired emberkv commands

Checked against `crates/emberkv-server/src/lib.rs`,
`crates/emberkv-bench/src/lib.rs`, `src/trace.rs`,
`crates/emberkv-core/src/stats.rs`, and `scripts/bench.sh`:

**Sizing and cgroup notes:**
- Size `--shard-gb` to match CacheLib's `nvmCacheSizeMB` (e.g., `8` GiB for
  `8192` MiB). Add `--force` to `emberkv-server format` for non-wipe
  diagnostic re-runs.
- Size `--ram-gb` below `--mem-limit` after subtracting the hash index
  (`~13 * max_keys` bytes outside `--ram-gb`), `emberkv-bench trace` RSS
  (since `bench-run.sh` runs the TCP client inside the same cgroup; keep the
  client outside the server's cgroup if client RSS is material), and runtime
  overhead (`256-512` MiB).

1. **Stage 5 trace replay (T-9.5 item 2):** `emberkv-bench trace` is currently
   **TCP-only** (`--port`, optional `--host`; no `--embedded` flag), prints
   `total=`, `sent=`, `skipped=`, `skipped_pct=`, `err_full=`, `replayed_s=`,
   `behind_s=` (not `ops_per_s=`), and exits nonzero if `sent == 0` or
   `err_full > 0`. Wrap it
   with `emberkv-server run --dir ... --wall-scale <k>` managed by
   `./scripts/bench-server.sh` (`PORT=17000`, avoiding default `7000`),
   starting from a clean empty cache (matching CacheLib), failing fast if
   `stats`, `trace`, or server stop fails, recording all three sector
   endpoints, and capturing cgroup `memory.peak` before exiting:

   ```bash
   EMBER_SRV=./target/release/emberkv-server
   EMBER_BENCH=./target/release/emberkv-bench
   DEV_NAME="<nvme_dev>"
   MOUNT=/mnt/bench-ssd
   OUT=./bench-results/emberkv-trace
   PORT=17000
   TRACE_FILE=/path/to/twitter-trace.csv
   SPEED=60
   MAX_SEC=86400

   LOAD_CMD="mkdir -p $OUT && \
     $EMBER_SRV format --dir $MOUNT/emberkv --shards 1 \
       --shard-gb <ssd_gb> --max-keys <max_keys> && \
     ./scripts/bench-server.sh start \
       --pid-file $OUT/run-\$BENCH_RUN_INDEX-emberkv.pid \
       --log $OUT/run-\$BENCH_RUN_INDEX-emberkv-server.log \
       --host 127.0.0.1 --port $PORT --ready-timeout 25 \
       --ready-cmd '$EMBER_BENCH stats --port $PORT' \
       -- $EMBER_SRV run --dir $MOUNT/emberkv --port $PORT \
            --ram-gb <ram_gb> --wall-scale $SPEED"

   # Non-mutating probe so the server starts trace replay with an empty cache,
   # matching CacheLib (never warm with synthetic immortal mix keys).
   WARMUP_CMD="echo ops_per_s=1"

   MEASURE_CMD="rc=0; t0=''; t1=''; \
     ./scripts/bench-server.sh sectors --drive $DEV_NAME \
       --out $OUT/run-\$BENCH_RUN_INDEX-sectors-before-measure.txt || rc=1; \
     if [ \"\$rc\" -eq 0 ] && $EMBER_BENCH stats --port $PORT \
       > $OUT/run-\$BENCH_RUN_INDEX-stats-before.txt; then \
       t0=\$(date +%s.%N); \
       $EMBER_BENCH trace --file $TRACE_FILE --port $PORT \
         --speed $SPEED --max-seconds $MAX_SEC \
         > $OUT/run-\$BENCH_RUN_INDEX-trace-summary.txt || rc=\$?; \
       t1=\$(date +%s.%N); \
       if ! $EMBER_BENCH stats --port $PORT \
         > $OUT/run-\$BENCH_RUN_INDEX-stats-after.txt; then \
         [ \"\$rc\" -eq 0 ] && rc=1; \
       fi; \
     else \
       rc=1; \
     fi; \
     ./scripts/bench-server.sh sectors --drive $DEV_NAME --sync-mount $MOUNT \
       --out $OUT/run-\$BENCH_RUN_INDEX-sectors-before-stop.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
     ./scripts/bench-server.sh stop \
       --pid-file $OUT/run-\$BENCH_RUN_INDEX-emberkv.pid --timeout 30 || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
     ./scripts/bench-server.sh sectors --drive $DEV_NAME --sync-mount $MOUNT \
       --out $OUT/run-\$BENCH_RUN_INDEX-sectors-after-stop.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
     ./scripts/bench-server.sh mem-peak \
       --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
     if [ \"\$rc\" -eq 0 ]; then \
       sent=\$(awk -F= '\$1==\"sent\"{print \$2}' $OUT/run-\$BENCH_RUN_INDEX-trace-summary.txt); \
       err_full=\$(awk -F= '\$1==\"err_full\"{print \$2}' $OUT/run-\$BENCH_RUN_INDEX-trace-summary.txt); \
       replayed_s=\$(awk -F= '\$1==\"replayed_s\"{print \$2}' $OUT/run-\$BENCH_RUN_INDEX-trace-summary.txt); \
       behind_s=\$(awk -F= '\$1==\"behind_s\"{print \$2}' $OUT/run-\$BENCH_RUN_INDEX-trace-summary.txt); \
       if [ \"\${sent:-0}\" -le 0 ] || [ \"\${err_full:-0}\" -gt 0 ] || \
         ! awk -v span=\"\${replayed_s:-}\" -v beh=\"\${behind_s:-}\" \
           -v max_s=\"$MAX_SEC\" -v spd=\"$SPEED\" \
           'BEGIN { \
             if (span !~ /^[0-9]+$/ || beh !~ /^[0-9]+(\.[0-9]+)?$/) exit 1; \
             if (max_s > 0 && (span + 1) * 100 < max_s * 95) exit 1; \
             if (max_s > 0 && beh * spd * 100 > max_s * 5) exit 1; \
             exit 0; \
           }'; then \
         rc=1; \
       else \
         awk -v s=\"\$sent\" -v a=\"\$t0\" -v b=\"\$t1\" \
           'BEGIN{dt=b-a; if(dt<=0) dt=1e-6; printf \"ops_per_s=%.0f\\n\", s/dt}'; \
       fi; \
     fi; \
     exit \$rc"

   ./scripts/bench-run.sh \
     --name emberkv-trace \
     --drive "/dev/$DEV_NAME" \
     --mem-limit 2G \
     --runs 3 \
     --wipe "/dev/$DEV_NAME" \
     --i-know-this-erases "/dev/$DEV_NAME" \
     --prepare-mode both \
     --fs ext4 \
     --mount-opts noatime \
     --mount-point "$MOUNT" \
     --out-dir "$OUT" \
     --load-cmd "$LOAD_CMD" \
     --warmup-cmd "$WARMUP_CMD" \
     --measure-cmd "$MEASURE_CMD"
   ```

   **Extracting the three T-9.5 item 2 metrics from per-run files:**
   - **Hit ratio (emberkv):** Using counter names from
     `crates/emberkv-core/src/stats.rs` (`get_cache`, `hit_ram_cache`,
     `hit_ssd_cache`, `miss_cache`) in `run-<i>-stats-before.txt` and
     `run-<i>-stats-after.txt` (note: `emberkv-bench stats` reads shard 0 only,
     which is complete while `--shards 1`):
     ```text
     delta(x) = after[x] - before[x]
     hit_ratio = (delta(hit_ram_cache) + delta(hit_ssd_cache)) / delta(get_cache)
     ```
     Cross-check that
     `delta(hit_ram_cache) + delta(hit_ssd_cache) + delta(miss_cache) == delta(get_cache)`.
   - **Device bytes written:** Take `bytes_written` from
     `<out-dir>/summary.json`, and for emberkv compute exact measurement vs
     shutdown writes from the three saved sector files:
     `measure_bytes_written = (run-<i>-sectors-before-stop - run-<i>-sectors-before-measure) * 512`
     and
     `shutdown_flush_bytes = (run-<i>-sectors-after-stop - run-<i>-sectors-before-stop) * 512`.
   - **RAM used:** Read `memory_peak_bytes` (and `memory_current_bytes`) from
     `run-<i>-memory-peak.txt` captured inside the run's cgroup before exit
     for BOTH CacheLib and emberkv (works in both `--cgroup-mode systemd` and
     `--cgroup-mode dir`); for emberkv also record store-reported RAM
     `ram_segs_used * 1048576 + index_bytes` from `run-<i>-stats-after.txt`.

2. **Synthetic cache-only embedded comparison:** When comparing throughput in
   embedded mode without TCP, use `emberkv-bench mix --embedded --dir
   $MOUNT/emberkv --class cache --warmup-seconds <window_sec>
   --warmup-max-seconds <warmup_max_sec> --drive-stat /sys/block/$DEV_NAME/stat ...`
   or `emberkv-bench ycsb --embedded --dir $MOUNT/emberkv --class cache
   --warmup-seconds <window_sec> --warmup-max-seconds <warmup_max_sec>
   --drive-stat /sys/block/$DEV_NAME/stat ...` (both emit `ops_per_s=`,
   `p50_us=`, `p99_us=`, `p999_us=` directly and record `hit_rate_cache`,
   warm-up windows, and separated warm-up/measured bytes written in
   `--out $OUT/run-\$BENCH_RUN_INDEX-emberkv-report.txt`).

## Points where the workload is not equivalent

1. **No durable class in CacheLib:** CacheLib is cache-only. emberkv reserves
   SSD space (`RESERVE_CACHE`) for the durable class and enforces durable
   invariants in the same engine.
2. **Transport asymmetry on trace replay:** `cachebench` runs embedded
   in-process, whereas `emberkv-bench trace` (`crates/emberkv-bench/src/trace.rs`)
   currently runs over loopback TCP to `emberkv-server`. Hit ratio, device
   bytes written, and RAM used (the three metrics required by T-9.5 item 2)
   are not distorted by TCP framing, but throughput and latency on trace replay
   are NOT directly comparable unless both run embedded.
3. **Trace schema, key size, and skipped records:** `emberkv-bench trace`
   consumes Twitter cache-trace CSV
   (`timestamp,anonymized_key,key_size,value_size,client_id,operation,ttl`),
   maps `get`/`gets`, `set`, and `delete`, and skips unsupported ops (`add`,
   `replace`, `cas`, etc.), malformed lines, keys > 255 bytes, and `set` values
   > 8192 bytes. Importantly, `crates/emberkv-bench/src/trace.rs` parses and
   **ignores** the CSV `key_size` column (`let _key_size`), sending
   `key_str.as_bytes()` directly as the key while using `value_size` for the
   value length. Before running T-9.5 item 2, filter the trace identically for
   both systems AND match key-size handling identically when preparing traces
   for `cachebench` (`TO VERIFY` `cachebench` input format) so both engines
   receive the exact same operation sequence and key/value byte sizes.
4. **Accelerated virtual time and TTLs:** `emberkv-server --wall-scale <k>` and
   `emberkv-bench trace --speed <k>` speed up both replay pacing and wall-clock
   TTL expiry by factor `k`. Verify how `cachebench` handles trace timestamps
   and TTL expiration when replaying faster than real time (`TO VERIFY`).
5. **Warm-up and steady-state windows:** A real trace is non-stationary, and
   `cachebench` starts a fresh DRAM cache on every process launch. Measure the
   exact same trace slice from a clean empty cache on both systems and record
   whether an in-trace warm-up prefix is excluded from hit-ratio / write-byte
   totals.
6. **Shutdown flushes inside `--measure-cmd`:** Stopping `emberkv-server` at
   the end of `--measure-cmd` can include shutdown writes in `summary.json`'s
   `bytes_written`; compute `measure_bytes_written = (before_stop - before_measure) * 512`
   and `shutdown_flush_bytes = (after_stop - before_stop) * 512` from
   `run-<i>-sectors-before-measure.txt`, `run-<i>-sectors-before-stop.txt`, and
   `run-<i>-sectors-after-stop.txt`.
7. **Flash architecture:** Navy splits small items into an on-flash hash table
   (BigHash) and larger items into a block cache with admission/reinsertion
   policies. emberkv writes all admitted cache items into 8 TTL-banded 1 MiB
   append-only segments (`C0..C7`) and drops expired segments whole without
   copying.
8. **Raw device vs filesystem:** Navy is often deployed on a raw block device
   (`--prepare-mode blkdiscard`), while emberkv uses one preallocated file per
   shard on ext4 (`--prepare-mode both`). Run both on ext4 for apples-to-apples
   filesystem parity, or document any raw-device run separately.

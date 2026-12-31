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

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Load tool:** `cachebench` (built from `meta/CacheLib` at `v2026.12.14.00`).
- **CLI flags to verify (`TO VERIFY`):** Check `cachebench --help` at
  `v2026.12.14.00` for exact flags (such as `--json_test_config`,
  `--progress_stats_file`, `--progress`) and stdout format for throughput
  (`ops_per_s`), hit ratio, and RAM usage.
- **Warm-up and single-process caveat (`TO VERIFY`):** `cachebench` runs setup
  and workload execution inside one process and does not keep DRAM cache state
  across separate CLI invocations. For chronological trace replay (T-9.5 item
  2), confirm whether `cachebench` supports warm-up / steady-state windowing
  or whether a split trace (warm-up prefix vs measured suffix) or single-run
  replay wrapper is required.

### CacheLib command (wrapped in `scripts/bench-run.sh`)

The command below defaults to `--dry-run`; pass `--execute` to run. All
`cachebench` flags and parsers marked `TO VERIFY` must be checked against
`cachebench --help` at `v2026.12.14.00`.

```bash
CACHEBENCH="$BENCH_ROOT/CacheLib/<TO_VERIFY_BIN_PATH>/cachebench"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/cachelib-trace
CFG="$OUT/cachebench-config.json"

# Prepare directory and Navy backing file location inside the wiped mount.
LOAD_CMD="mkdir -p $MOUNT/cachelib $OUT && \
  cp /path/to/verified-cachebench.json $CFG"

# TO VERIFY: cachebench does not persist DRAM across processes; verify whether
# warm-up windows use a short calibration config or an in-tool warmup phase,
# and verify exact awk parser for ops_per_s and hit ratio.
WARMUP_CMD="$CACHEBENCH --json_test_config=<TO_VERIFY_WARMUP_CFG> | \
  awk '<TO_VERIFY_PARSE_OPS_PER_S>'"

MEASURE_CMD="$CACHEBENCH --json_test_config=$CFG | \
  tee $OUT/cachelib-raw.out | awk '<TO_VERIFY_PARSE_OPS_AND_HIT_RATIO>'"

scripts/bench-run.sh \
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
`crates/emberkv-bench/src/lib.rs`, `src/trace.rs`, and `scripts/bench.sh`:

1. **Stage 5 trace replay (T-9.5 item 2):** `emberkv-bench trace` is currently
   **TCP-only** (`--port`, optional `--host`; no `--embedded` flag) and prints
   `total=`, `sent=`, `skipped=`, `skipped_pct=`, `err_full=` (not
   `ops_per_s=`). Wrap it with `emberkv-server run --dir ... --wall-scale <k>`
   and emit `ops_per_s` from `sent / elapsed_s` while capturing `STATS` before
   and after (as `scripts/bench.sh h2`/`h3` does):

   ```bash
   EMBER_SRV=./target/release/emberkv-server
   EMBER_BENCH=./target/release/emberkv-bench
   MOUNT=/mnt/bench-ssd
   OUT=./bench-results/emberkv-trace
   PID_FILE="$OUT/emberkv-trace.pid"
   PORT=7000
   TRACE_FILE=/path/to/twitter-trace.csv
   SPEED=60
   MAX_SEC=86400

   LOAD_CMD="mkdir -p $OUT && \
     $EMBER_SRV format --dir $MOUNT/emberkv --shards 1 \
       --shard-gb <ssd_gb> --max-keys <max_keys> && \
     $EMBER_SRV run --dir $MOUNT/emberkv --port $PORT \
       --ram-gb <ram_gb> --wall-scale $SPEED \
       </dev/null >$OUT/emberkv-server.log 2>&1 & \
     echo \$! > $PID_FILE && \
     for _ in \$(seq 1 500); do \
       $EMBER_BENCH stats --port $PORT >/dev/null 2>&1 && break; \
       sleep 0.05; \
     done"

   # Short warm-up probe on the running server (or use a warm-up trace prefix).
   WARMUP_CMD="$EMBER_BENCH mix --port $PORT --keys <warm_keys> --get-pct 90 \
     --seconds <warmup_sec> --conns 1 --zipf 0.99 --class cache"

   MEASURE_CMD="rc=0; \
     $EMBER_BENCH stats --port $PORT > $OUT/stats-before.txt && \
     t0=\$(date +%s.%N); \
     $EMBER_BENCH trace --file $TRACE_FILE --port $PORT \
       --speed $SPEED --max-seconds $MAX_SEC > $OUT/trace-summary.txt || rc=\$?; \
     t1=\$(date +%s.%N); \
     $EMBER_BENCH stats --port $PORT > $OUT/stats-after.txt || true; \
     if [ -f $PID_FILE ]; then \
       pid=\$(cat $PID_FILE); \
       kill -TERM \"\$pid\" 2>/dev/null || true; \
       while kill -0 \"\$pid\" 2>/dev/null; do sleep 0.05; done; \
       rm -f $PID_FILE; \
     fi; \
     sent=\$(awk -F= '\$1==\"sent\"{print \$2}' $OUT/trace-summary.txt); \
     awk -v s=\"\${sent:-0}\" -v a=\"\$t0\" -v b=\"\$t1\" \
       'BEGIN{dt=b-a; if(dt<=0) dt=1e-6; printf \"ops_per_s=%.0f\\n\", s/dt}'; \
     exit \$rc"

   scripts/bench-run.sh \
     --name emberkv-trace \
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

2. **Synthetic cache-only embedded comparison:** When comparing throughput in
   embedded mode without TCP, use `emberkv-bench mix --embedded --dir
   $MOUNT/emberkv --class cache ...` or `emberkv-bench ycsb --embedded --dir
   $MOUNT/emberkv --class cache ...` (both emit `ops_per_s=`, `p50_us=`,
   `p99_us=`, `p999_us=` directly and record `hit_rate_cache` in `--out`).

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
3. **Trace schema and skipped records:** `emberkv-bench trace` consumes Twitter
   cache-trace CSV (`timestamp,anonymized_key,key_size,value_size,client_id,operation,ttl`),
   maps `get`/`gets`, `set`, and `delete`, and skips unsupported ops (`add`,
   `replace`, `cas`, etc.), malformed lines, keys > 255 bytes, and `set` values
   > 8192 bytes. Before running T-9.5 item 2, filter the trace identically for
   both systems (`TO VERIFY` `cachebench` input format) so both engines receive
   the exact same operation sequence.
4. **Accelerated virtual time and TTLs:** `emberkv-server --wall-scale <k>` and
   `emberkv-bench trace --speed <k>` speed up both replay pacing and wall-clock
   TTL expiry by factor `k`. Verify how `cachebench` handles trace timestamps
   and TTL expiration when replaying faster than real time (`TO VERIFY`).
5. **Warm-up and steady-state windows:** A real trace is non-stationary, and
   `cachebench` starts a fresh DRAM cache on every process launch. Measure the
   same trace slice on both systems and record whether warm-up is a trace
   prefix or excluded from hit-ratio / write-byte totals.
6. **Flash architecture:** Navy splits small items into an on-flash hash table
   (BigHash) and larger items into a block cache with admission/reinsertion
   policies. emberkv writes all admitted cache items into 8 TTL-banded 1 MiB
   append-only segments (`C0..C7`) and drops expired segments whole without
   copying.
7. **Raw device vs filesystem:** Navy is often deployed on a raw block device
   (`--prepare-mode blkdiscard`), while emberkv uses one preallocated file per
   shard on ext4 (`--prepare-mode both`). Run both on ext4 for apples-to-apples
   filesystem parity, or document any raw-device run separately.

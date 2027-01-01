# RocksDB benchmark runbook

RocksDB is the required embedded baseline for **H5** (`docs/design.md` section
6, `docs/stages/stage-9.md` T-9.3 and T-9.5 item 1): durable data sized to 10x
the RAM limit, running YCSB workloads A, B, and C with Zipf 0.99 under the same
cgroup v2 RAM limit and the same per-write sync durability level. RocksDB also
serves as the durable half of the T-9.5 item 3 mixed-workload pair ("Valkey as
the cache plus RocksDB as the durable store").

Because RocksDB is an embedded library, it is compared against `emberkv-bench`
in `--embedded --dir <path>` mode (T-9.3 item 3).

## Version

- **Release tag:** `v11.14.0` (released 2026-12-02).
- **Repository:** `meta/rocksdb` on GitHub (moved from `facebook/rocksdb`).
- **Commit SHA:** `TO VERIFY` -- after cloning `meta/rocksdb` and checking out
  tag `v11.14.0`, record `git rev-parse v11.14.0^{commit}`.
- **Version command for `scripts/bench-env.sh`:** `TO VERIFY` -- check whether
  `db_bench --version` prints a dotted release number on its first non-empty
  line; if not, pass `rocksdb="git -C $BENCH_ROOT/rocksdb describe --tags --exact-match"`.

## Install outside the repo

Install RocksDB outside the emberkv workspace (for example under
`BENCH_ROOT=/opt/bench-systems`). Never add RocksDB to emberkv's `Cargo.toml`
(rule R5).

```bash
export BENCH_ROOT=/opt/bench-systems
mkdir -p "$BENCH_ROOT"
# TO VERIFY: confirm exact HTTPS clone URL for meta/rocksdb and build prerequisites
# (C++ compiler, gflags, libsnappy/liblz4/libzstd/zlib) in INSTALL.md at v11.14.0.
git clone https://github.com/meta/rocksdb.git "$BENCH_ROOT/rocksdb"
cd "$BENCH_ROOT/rocksdb"
git checkout v11.14.0
# Check out the release tag BEFORE building.
# IMPORTANT: pass DEBUG_LEVEL=0 so Makefile builds an optimized release binary
# without debug assertions (default in RocksDB's Makefile is DEBUG_LEVEL=1).
# TO VERIFY: confirm exact release build command (DEBUG_LEVEL=0 make db_bench
# vs CMake -DCMAKE_BUILD_TYPE=Release, and whether PORTABLE=1 or EXTRA_CXXFLAGS
# are needed) in INSTALL.md and Makefile at tag v11.14.0.
DEBUG_LEVEL=0 make -j"$(nproc)" db_bench
# TO VERIFY: verify release mode / assertions disabled (e.g., check compiler
# flags logged during build for -O2/-O3 and -DNDEBUG, and confirm db_bench
# output header does not report a debug build at v11.14.0).
```

## Durability setting

- **Meets the T-9.3 durability rule:** Yes.
- **Primary parity settings (matching emberkv's `fdatasync`):**
  - `--sync=1` -- every write waits for a WAL sync before acknowledging.
  - `--use_fsync=0` -- use `fdatasync` on WAL sync, matching `emberkv-uring`,
    which commits durable writes with `fdatasync`
    (`types::FsyncFlags::DATASYNC` in `crates/emberkv-uring/src/driver.rs`) and
    matching `emberkv-bench fsync-floor`. Using `--use_fsync=1` (full `fsync`,
    flushing non-essential `mtime`/`ctime` metadata on every WAL commit) would
    unfairly penalize RocksDB relative to emberkv.
    (`TO VERIFY`: confirm in `db/db_impl/db_impl_write.cc` and
    `env/io_posix.cc` at `v11.14.0` that `--use_fsync=0` calls `fdatasync`,
    whether WAL files are preallocated or grow on write, and whether RocksDB's
    WAL documentation or power-cut tests flag any caveat with `fdatasync` on
    ext4; if so, also record a `--use_fsync=1` sensitivity run.)
  - `--enable_pipelined_write=1` (default `true` in `v11.14.0`) -- keeps
    RocksDB's pipelined write / group-commit path active so concurrent writers
    batch WAL syncs instead of serializing one sync per thread.
- **Verification before measuring (`TO VERIFY`):** Confirm in
  `tools/db_bench_tool.cc` at `v11.14.0` that `--sync=1` applies to every write
  operation in the selected read-write benchmark and that WAL writes are
  grouped across threads when `--threads > 1`.

## Configuration

Every non-default parameter and its reason (T-9.2 item 6):

| Parameter | Value | Default | Reason / status |
|---|---|---|---|
| `--sync` | `1` | `0` (`false`) | Required for durable-class parity: acknowledge writes only after WAL sync. Checked in `docs/bench/research.md`. |
| `--use_fsync` | `0` (`fdatasync`) | `0` (`false`) | Matches emberkv's `fdatasync` (`FsyncFlags::DATASYNC`). Checked in `docs/bench/research.md`. Keep `--use_fsync=1` only as a `TO VERIFY` sensitivity check if RocksDB `v11.14.0` WAL docs indicate `fdatasync` is unsafe on ext4. |
| `--enable_pipelined_write` | `1` | `1` (`true`) | Explicit record that group commit / pipelined write batching is enabled. Checked in `docs/bench/research.md`. |
| `--use_direct_reads` | `1` | `0` (`false`) | Avoids double caching in Linux page cache and matches emberkv's `O_DIRECT` reads. Checked in `docs/bench/research.md`. |
| `--use_direct_io_for_flush_and_compaction` | `1` | `0` (`false`) | Avoids page-cache pollution during flushes/compactions; matches emberkv's `O_DIRECT` writes. Checked in `docs/bench/research.md`. |
| `--cache_size` | `<cache_bytes>` (fraction of cgroup `--mem-limit`) | small default | Sizes RocksDB's block cache within the shared cgroup v2 RAM limit. Checked in `docs/bench/research.md`. `TO VERIFY` safe fraction of `--mem-limit` after memtables, index/filter blocks, and WAL page cache (see RAM budget note below). |
| `--compression_type` | `none` | `snappy` (`TO VERIFY`) | Match emberkv's uncompressed values. `TO VERIFY` flag name and value in `db_bench --help` at `v11.14.0`. |
| `--cache_index_and_filter_blocks` | `1` | `0` (`TO VERIFY`) | Account SST index and bloom-filter memory inside `--cache_size` so total RAM stays predictable under cgroup v2. `TO VERIFY` exact flag name and default at `v11.14.0`. |
| `--bloom_bits` | `10` | `-1` (`TO VERIFY`) | Standard point-lookup filter for LSM-tree reads; omitting it would force extra SST block reads on 10x-RAM point lookups. `TO VERIFY` exact flag name and default at `v11.14.0`. |
| `--write_buffer_size` | `<wb_bytes>` (e.g. `67108864`) | `67108864` (`TO VERIFY`) | Explicitly bound per-memtable RAM inside cgroup v2 (`MemorySwapMax=0`). `TO VERIFY` flag name and default at `v11.14.0`. |
| `--max_write_buffer_number` | `<wb_num>` (e.g. `4`) | `2` (`TO VERIFY`) | Bound total memtable RAM (`write_buffer_size * max_write_buffer_number`) inside `--mem-limit`. `TO VERIFY` flag name and default at `v11.14.0`. |
| `--max_background_jobs` | `<bg_jobs>` (matched to core budget) | `2` (`TO VERIFY`) | Control flush/compaction background thread count and record it explicitly. `TO VERIFY` flag name and default at `v11.14.0`. |
| Key distribution (Zipf 0.99) | see below | uniform | `docs/bench/research.md` found **no flag named `zipf`** in `db_bench_tool.cc`. `TO VERIFY` `--read_random_exp_range` and `--benchmarks=mixgraph` parameters in `tools/db_bench_tool.cc` at `v11.14.0`, or evaluate an external YCSB driver linked against RocksDB outside the repo. |

**Sizing and RAM budget formulas:**

- **Dataset size (`<keys>`):** For 10x RAM (for example 80 GiB live payload on
  `--mem-limit 8G`), set
  `keys = floor(10 * mem_limit_bytes / (key_bytes + val_bytes))`.
- **RocksDB RAM cap (`TO VERIFY`):** Under `scripts/bench-run.sh`, cgroup v2
  `MemoryMax` with `MemorySwapMax=0` is the binding RAM cap for all processes,
  including buffered WAL pages. Size `--cache_size` plus memtables
  (`--write_buffer_size * --max_write_buffer_number`) below `--mem-limit` with
  headroom for compaction buffers and WAL page cache, and verify `memory.peak`
  during a diagnostic run.
- **emberkv SSD capacity (`<ssd_gb>`) and RAM (`<ram_gb>`):**
  - `docs/design.md` section 5 requires live durable data `< 75%` of SSD
    capacity (`>= 25%` cleaner headroom; `ERR_FULL` bursts begin near 80%). Set
    `ssd_gb >= ceil((keys * (key_bytes + val_bytes + 64)) / 0.75 / 1073741824)`
    (for example `>= 115` GiB for 80 GiB live data with ~1 KiB records).
  - `emberkv-server`'s `--ram-gb` (`crates/emberkv-server/src/lib.rs`) sizes
    record-image segments only; the hash index adds `~13 * max_keys` bytes
    (H1) outside `--ram-gb`, and `emberkv-bench`'s `Zipf::new`
    (`crates/emberkv-bench/src/workload.rs`) allocates `8 * keys` bytes when
    `theta > 0` inside the same embedded process. Set:
    `ram_gb = (mem_limit_bytes - 13 * keys - 8 * keys - overhead_bytes) / 1073741824`
    (with `overhead_bytes` of 256-512 MiB for I/O buffers and runtime
    overhead), and verify `memory.peak < MemoryMax`.

## In-process warm-up for embedded `O_DIRECT` runs

Because `scripts/bench-run.sh` runs `--warmup-cmd` and `--measure-cmd` as
separate processes, any in-process RAM cache (RocksDB's block cache and
emberkv's RAM hot region) is discarded when `--warmup-cmd` exits; with
`O_DIRECT` reads, the OS page cache does not preserve hot data across
processes. Running `--measure-cmd` cold would violate T-9.2 item 3 and bias H5
asymmetrically (emberkv promotes a durable key into its RAM hot region on the
second read, whereas RocksDB caches whole SST blocks on the first read and
reloads index/filter blocks).

Therefore, both systems run an **in-process warm-up phase inside
`--measure-cmd`** that requires **3 consecutive windows with relative spread
`<= 5%`** (and fails nonzero if stability is not reached within the maximum
warm-up time) before measuring:

- **emberkv:** Pass `--warmup-seconds <window_sec> --warmup-max-seconds
  <warmup_max_sec> --drive-stat /sys/block/$DEV_NAME/stat` to
  `emberkv-bench ycsb --embedded --dir ...` in `MEASURE_CMD`. `emberkv-bench`
  runs consecutive warm-up windows of `<window_sec>` on the open
  `EmbeddedStore` until 3 consecutive windows have positive throughput with
  `((max - min) / mean) * 100 <= 5%`, exiting nonzero if stability is not
  reached within `<warmup_max_sec>`. Warm-up ops, latencies, and counter
  increments are excluded from stdout, `[result]`, and
  `[stats_after] - [stats_before]`. The `--out` report prints every warm-up
  window in `[warmup]` and separates warm-up writes
  (`warmup_device_bytes_written`, `warmup_ssd_bytes_written`) from measured
  writes (`measure_device_bytes_written`, `measure_ssd_bytes_written`).
- **RocksDB (`TO VERIFY`):** Run `db_bench` with periodic interval reporting
  (`--report_interval_seconds=<window_sec>` with
  `--report_file=$OUT/run-\$BENCH_RUN_INDEX-rocksdb-intervals.csv`, or
  `--stats_interval_seconds=<window_sec>`, `TO VERIFY` exact flag names and
  CSV/stdout column format in `tools/db_bench_tool.cc` at `v11.14.0`) over a
  single open-DB run containing a warm-up prefix followed by `<measure_sec>`
  (or comma-chained phases if `db_bench` supports independent durations,
  `TO VERIFY`). After `db_bench` completes, check the saved interval output in
  `MEASURE_CMD` using the exact same rule as `scripts/bench-run.sh` and
  `emberkv-bench`:
  1. Read the per-window throughputs (one per `<window_sec>` window) from the
     warm-up prefix (up to `<warmup_max_windows>`).
  2. Check that 3 consecutive windows immediately preceding the measured phase
     all have `ops_per_s > 0` and relative spread
     `((max - min) / mean) * 100 <= 5%`.
  3. If stability was NOT reached within `<warmup_max_windows>`, exit nonzero
     so `bench-run.sh` rejects the run instead of recording `"status": "ok"`.
  4. Report throughput and latency ONLY from the measured window after the 3
     stable warm-up windows (`TO VERIFY` whether `db_bench` resets histograms
     between comma-chained benchmarks or requires an external RocksDB YCSB
     driver for exact post-warm-up p99 and `/sys/block/<dev>/stat` phase
     separation).
- **Role of `scripts/bench-run.sh`'s external `--warmup-cmd`:** Keep the
  external `--warmup-cmd` windows short and identical on both sides to verify
  SSD/thermal repeatability before `--measure-cmd`. Device `bytes_written` in
  `summary.json` spans the entire `--measure-cmd`; for emberkv, read
  `measure_device_bytes_written` vs `warmup_device_bytes_written` from
  `run-<i>-emberkv-report.txt`. For `db_bench`, note that `summary.json`'s
  `bytes_written` includes warm-up writes unless an external RocksDB driver
  snapshots `/sys/block/<dev>/stat` between warm-up and measure.

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Load tool:** `db_bench` built from `meta/rocksdb` at `v11.14.0` with
  `DEBUG_LEVEL=0`.
- **Flags to verify before running (`TO VERIFY`):** Check `db_bench --help` and
  `tools/db_bench_tool.cc` at `v11.14.0` for exact names and semantics of
  `--db`, `--benchmarks`, `--use_existing_db`, `--num`, `--key_size`,
  `--value_size`, `--threads`, `--duration`, `--histogram`, `--seed`,
  `--readwritepercent`, `--bloom_bits`, `--write_buffer_size`,
  `--max_write_buffer_number`, `--max_background_jobs`,
  `--read_random_exp_range`, and `mixgraph` flags, plus the exact stdout line
  format to parse `ops_per_s` and p50/p99/p99.9 from the second (measured)
  benchmark phase.

### RocksDB command (H5 template)

The command below runs in `--dry-run` mode by default; add `--execute` to run.
Replace placeholders (`<...>`) with campaign values (for example 8G RAM limit,
80G dataset for 10x RAM). Flags marked `TO VERIFY` must be checked against
`db_bench --help` at `v11.14.0` before executing. Per-run outputs use
`$BENCH_RUN_INDEX` exported by `scripts/bench-run.sh`.

```bash
DB_BENCH="$BENCH_ROOT/rocksdb/db_bench"
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/rocksdb-h5-ycsb-a

# Common flags (checked flags from research: --use_direct_reads,
# --use_direct_io_for_flush_and_compaction, --cache_size,
# --enable_pipelined_write, --sync, --use_fsync;
# TO VERIFY remaining flags in db_bench --help at v11.14.0).
COMMON_FLAGS="--db=$MOUNT/rocksdb \
  --num=<keys> --key_size=<key_bytes> --value_size=<val_bytes> \
  --use_direct_reads=1 --use_direct_io_for_flush_and_compaction=1 \
  --cache_size=<cache_bytes> --enable_pipelined_write=1 \
  --compression_type=none --cache_index_and_filter_blocks=1 \
  --bloom_bits=10 --write_buffer_size=<wb_bytes> \
  --max_write_buffer_number=<wb_num> --max_background_jobs=<bg_jobs>"

# Load phase: populate 10x RAM dataset (TO VERIFY --benchmarks=fillseq and
# whether --sync=0 is acceptable for initial bulk load followed by flush/sync).
LOAD_CMD="mkdir -p $MOUNT/rocksdb $OUT && \
  $DB_BENCH $COMMON_FLAGS --use_existing_db=0 --sync=0 \
  --benchmarks=fillseq --threads=1"

# External stability check and in-process warm-up + measure (example: YCSB A =
# 50% GET / 50% PUT). Uses --use_fsync=0 (fdatasync) to match emberkv.
# TO VERIFY: exact benchmark name, Zipf 0.99 flags (no --zipf flag exists in
# db_bench_tool.cc; check --benchmarks=mixgraph or --read_random_exp_range),
# --report_interval_seconds / --report_file column layout, and awk parser.
RUN_COMMON="$DB_BENCH $COMMON_FLAGS --use_existing_db=1 \
  --sync=1 --use_fsync=0 --threads=<conns> --histogram=1 \
  --readwritepercent=50 <TO_VERIFY_ZIPF_099_FLAGS>"

WARMUP_CMD="set -o pipefail; \
  $RUN_COMMON --benchmarks=<TO_VERIFY_YCSB_BENCH> --duration=<ext_warmup_sec> | \
  tee -a $OUT/run-\$BENCH_RUN_INDEX-rocksdb-warmup.out | \
  awk '<TO_VERIFY_PARSE_OPS_PER_S>'"

# In-process warm-up + measured window on one open DB with interval reporting
# (TO VERIFY --report_interval_seconds / --report_file / --benchmarks behavior
# at v11.14.0). After db_bench exits, verify from the interval CSV that 3
# consecutive warm-up windows before the measured phase stayed within 5%
# spread (failing nonzero if not), then record cgroup memory.peak.
MEASURE_CMD="set -o pipefail; rc=0; \
  $RUN_COMMON --benchmarks=<TO_VERIFY_YCSB_BENCH>,<TO_VERIFY_YCSB_BENCH> \
    --duration=<measure_sec> \
    --report_interval_seconds=<window_sec> \
    --report_file=$OUT/run-\$BENCH_RUN_INDEX-rocksdb-intervals.csv | \
    tee $OUT/run-\$BENCH_RUN_INDEX-rocksdb-raw.out | \
    awk '<TO_VERIFY_PARSE_SECOND_PHASE_OPS_AND_LAT>' || rc=\$?; \
  if [ \"\$rc\" -eq 0 ]; then \
    awk -F, -v max_w=<warmup_max_windows> '
      # TO VERIFY: adjust NR>1 and column \$2 to match db_bench report_file CSV.
      NR > 1 && \$2 ~ /^[0-9]+(\.[0-9]+)?$/ && \$2 + 0 > 0 {
        n++; v[n] = \$2 + 0;
        if (n >= 3 && n <= max_w) {
          a = v[n-2]; b = v[n-1]; c = v[n];
          lo = a; if (b < lo) lo = b; if (c < lo) lo = c;
          hi = a; if (b > hi) hi = b; if (c > hi) hi = c;
          mean = (a + b + c) / 3.0;
          if ((hi - lo) * 100.0 <= 5.0 * mean) stable = 1;
        }
      }
      END { exit(stable ? 0 : 1) }
    ' $OUT/run-\$BENCH_RUN_INDEX-rocksdb-intervals.csv || rc=1; \
  fi; \
  ./scripts/bench-server.sh mem-peak \
    --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  exit \$rc"

./scripts/bench-run.sh \
  --name rocksdb-h5-ycsb-a \
  --drive "/dev/$DEV_NAME" \
  --mem-limit 8G \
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

For YCSB B and C, change the read/write ratio (`95%` GET for B; `100%` GET
read-only benchmark for C) and `--name` / `--out-dir` accordingly.

### Paired emberkv command (H5 embedded)

All `emberkv-server` and `emberkv-bench` flags below are checked against
`crates/emberkv-server/src/lib.rs` and `crates/emberkv-bench/src/lib.rs`.
Note that `emberkv-bench fill` is TCP-only; in `--embedded --dir` mode, running
`ycsb` without `--no-prefill` prefills keys `0..keys` in batches of 512 and
persists all durable writes on clean shutdown. Pass `--force` to
`emberkv-server format` if running non-wipe diagnostic re-runs.

```bash
EMBER_SRV=./target/release/emberkv-server
EMBER_BENCH=./target/release/emberkv-bench
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/emberkv-h5-ycsb-a

# Format a 1-shard store (emberkv-server format currently supports --shards 1;
# multi-shard arrives in Stage 8) and prefill 0..keys durable records.
# Pass --zipf 0 so the 1 s throwaway read does not allocate an 8*keys Zipf CDF.
# Add --force to format if running non-wipe diagnostic re-runs.
LOAD_CMD="mkdir -p $OUT && \
  $EMBER_SRV format --dir $MOUNT/emberkv --shards 1 \
    --shard-gb <ssd_gb> --max-keys <keys> && \
  $EMBER_BENCH ycsb --workload c --embedded --dir $MOUNT/emberkv \
    --ram-gb <ram_gb> --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class durable --zipf 0 --seconds 1 --conns <conns>"

WARMUP_CMD="$EMBER_BENCH ycsb --workload a --embedded --dir $MOUNT/emberkv \
  --no-prefill --ram-gb <ram_gb> --keys <keys> --key-size <key_bytes> \
  --value-size <val_bytes> --class durable --zipf 0.99 \
  --seconds <ext_warmup_sec> --conns <conns>"

# --warmup-seconds runs consecutive in-process warm-up windows until 3
# consecutive windows stay within 5% spread (or fails nonzero after
# --warmup-max-seconds). --drive-stat separates warmup_device_bytes_written
# from measure_device_bytes_written in the report. On YCSB C (--workload c),
# omitting --allow-misses causes any miss to fail nonzero.
MEASURE_CMD="rc=0; \
  $EMBER_BENCH ycsb --workload a --embedded --dir $MOUNT/emberkv \
    --no-prefill --ram-gb <ram_gb> --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class durable --zipf 0.99 \
    --warmup-seconds <window_sec> --warmup-max-seconds <warmup_max_sec> \
    --seconds <measure_sec> --conns <conns> \
    --drive-stat /sys/block/$DEV_NAME/stat \
    --out $OUT/run-\$BENCH_RUN_INDEX-emberkv-report.txt || rc=\$?; \
  ./scripts/bench-server.sh mem-peak \
    --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  exit \$rc"

./scripts/bench-run.sh \
  --name emberkv-h5-ycsb-a \
  --drive "/dev/$DEV_NAME" \
  --mem-limit 8G \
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

Use `--workload b` and `--workload c` for YCSB B and C. Size `<ssd_gb>` and
`<ram_gb>` using the sizing formulas above so live durable data stays under 75%
of SSD capacity and record images + hash index + `Zipf` CDF fit inside
`--mem-limit 8G` without hitting OOM.

## Points where the workload is not equivalent

1. **Key distribution (Zipf 0.99):** `emberkv-bench` samples ranks with exact
   Zipf `1 / (rank + 1)^0.99` (top 10% of 1M keys receive 80%-90% of accesses).
   `db_bench_tool.cc` has no `--zipf` flag (`docs/bench/research.md`).
   `--read_random_exp_range` is exponential, not Zipf; `mixgraph` uses a
   two-term power-law model that must be checked and calibrated (`TO VERIFY`)
   or replaced with an external YCSB driver.
2. **In-process warm-up and device `bytes_written`:** Both systems require 3
   consecutive stable in-process warm-up windows (`<= 5%` spread) inside
   `--measure-cmd` before measuring (`--warmup-seconds` / `--warmup-max-seconds`
   / `--drive-stat` in `emberkv-bench`; interval output check `TO VERIFY` in
   `db_bench`). While throughput and latency exclude the warm-up phase,
   `scripts/bench-run.sh` reads `/sys/block/<drive>/stat` around the entire
   `--measure-cmd`. For emberkv, `run-<i>-emberkv-report.txt` separates
   `warmup_device_bytes_written` from `measure_device_bytes_written` (and
   `warmup_ssd_bytes_written` from `measure_ssd_bytes_written`). For
   `db_bench`, `summary.json`'s `bytes_written` includes warm-up writes unless
   an external RocksDB driver snapshots `/sys/block/<drive>/stat` between
   warm-up and measure; state this explicitly in the report.
3. **Sequential bulk load (`fillseq`) vs LSM layout on YCSB C:** Loading
   RocksDB with `--benchmarks=fillseq` creates non-overlapping sorted SSTs with
   minimal L0 overlap. Because YCSB C is 100% reads, warm-up adds no compaction
   debt, measuring RocksDB on an idealized unfragmented LSM layout (consistent
   with YCSB's sequential load phase, favorable to RocksDB on C). Consider a
   `--benchmarks=fillrandom` (`TO VERIFY`) sensitivity check for YCSB C and
   state the load method explicitly in the report.
4. **Storage architecture (LSM-tree vs hash-indexed log):** RocksDB maintains
   sorted SST files across levels (supporting range scans) and runs background
   flushes and multi-level compactions. emberkv is an unsorted hash-indexed
   segmented log with no range scans and single-copy durable storage (D0 ->
   D1 -> D2).
5. **Concurrency / sharding:** Until Stage 8 adds multi-shard support,
   `emberkv-server format` and `emberkv-bench --embedded --dir` run a single
   shard thread (`--shards 1`), while RocksDB serves all caller threads against
   a shared DB plus `--max_background_jobs` flush/compaction threads. State
   thread counts and shard counts explicitly in the report.
6. **WAL I/O path:** emberkv writes D0 via `io_uring` with `O_DIRECT` and
   `fdatasync`. RocksDB's WAL writes go through buffered filesystem I/O plus
   `fdatasync` (`--use_fsync=0`) even when `--use_direct_reads` and
   `--use_direct_io_for_flush_and_compaction` are set (`TO VERIFY` whether a
   direct-I/O WAL option exists in `v11.14.0`), so WAL buffers count against
   cgroup page cache.
7. **Value verification and payload generation:** `emberkv-bench` verifies
   every GET payload byte-for-byte against `value_for(i, size)`. `TO VERIFY`
   whether `db_bench` generates random/incompressible values and whether it
   verifies read payloads.
8. **Open-loop pacing:** `emberkv-bench` supports `--mode open --rate <ops/s>`
   with coordinated-omission-free latency from scheduled time; `TO VERIFY`
   whether `db_bench` supports equivalent open-loop latency measurement
   (H5 uses closed-loop throughput and p99).
9. **TTL and two-class sharing:** RocksDB has no native per-key TTL in core
   `DB` and no cache/durable class separation. H5 runs durable YCSB A/B/C
   without TTL; the mixed workload (T-9.5 item 3) pairs RocksDB with Valkey.

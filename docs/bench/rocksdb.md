# RocksDB benchmark runbook

RocksDB is the required embedded baseline for **H5** (`docs/design.md` section
6, `docs/stages/stage-9.md` T-9.3 and T-9.5 item 1): durable data sized to 10x
the RAM limit, running YCSB workloads A, B, and C with Zipf 0.99 under the same
cgroup v2 RAM limit and the same per-write fsync durability level. RocksDB also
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
# TO VERIFY: confirm exact release build command (Makefile target `db_bench`
# vs CMake release build, and whether PORTABLE=1 or EXTRA_CXXFLAGS are needed)
# in INSTALL.md and Makefile at tag v11.14.0.
make -j"$(nproc)" db_bench
```

## Durability setting

- **Meets the T-9.3 durability rule:** Yes.
- **Settings (from `docs/bench/research.md`):**
  - `--sync=1` -- every write waits for a WAL sync before acknowledging.
  - `--use_fsync=1` -- use `fsync` instead of `fdatasync` on WAL sync.
    (`TO VERIFY`: compare `--use_fsync=1` vs `--use_fsync=0` (`fdatasync`)
    against emberkv's `fdatasync` on preallocated segments, and verify in
    `db/db_impl/db_impl_write.cc` at `v11.14.0` whether RocksDB's WAL files are
    preallocated or grow on write.)
  - `--enable_pipelined_write=1` (default `true` in `v11.14.0`) -- keeps
    RocksDB's pipelined write / group-commit path active so concurrent writers
    batch WAL syncs instead of serializing one `fsync` per thread.
- **Verification before measuring (`TO VERIFY`):** Confirm in
  `tools/db_bench_tool.cc` at `v11.14.0` that `--sync=1` applies to every write
  operation in the selected read-write benchmark and that WAL writes are
  grouped across threads when `--threads > 1`.

## Configuration

Every non-default parameter and its reason (T-9.2 item 6):

| Parameter | Value | Default | Reason / status |
|---|---|---|---|
| `--sync` | `1` | `0` (`false`) | Required for durable-class parity: acknowledge writes only after WAL sync. Checked in `docs/bench/research.md`. |
| `--use_fsync` | `1` | `0` (`false`) | Explicit `fsync` for WAL durability. Checked in `docs/bench/research.md`. (`TO VERIFY` `fsync` vs `fdatasync` parity with emberkv.) |
| `--enable_pipelined_write` | `1` | `1` (`true`) | Explicit record that group commit / pipelined write batching is enabled. Checked in `docs/bench/research.md`. |
| `--use_direct_reads` | `1` | `0` (`false`) | Avoids double caching in Linux page cache and matches emberkv's `O_DIRECT` reads. Checked in `docs/bench/research.md`. |
| `--use_direct_io_for_flush_and_compaction` | `1` | `0` (`false`) | Avoids page-cache pollution during flushes/compactions; matches emberkv's `O_DIRECT` writes. Checked in `docs/bench/research.md`. |
| `--cache_size` | `<bytes>` (fraction of cgroup `--mem-limit`) | small default | Sizes RocksDB's block cache within the shared cgroup v2 RAM limit. Checked in `docs/bench/research.md`. `TO VERIFY` safe fraction of `--mem-limit` after memtables, index/filter blocks, and WAL page cache (see RAM budget note below). |
| `--compression_type` | `none` | `snappy` (`TO VERIFY`) | Match emberkv's uncompressed values. `TO VERIFY` flag name and value in `db_bench --help` at `v11.14.0`. |
| `--cache_index_and_filter_blocks` | `1` | `0` (`TO VERIFY`) | Account SST index and bloom-filter memory inside `--cache_size` so total RAM stays predictable under cgroup v2. `TO VERIFY` exact flag name and default at `v11.14.0`. |
| `--bloom_bits` | `10` (or default) | `-1` (`TO VERIFY`) | Standard point-lookup filter for LSM-tree reads; record exact value used. `TO VERIFY` flag name and default at `v11.14.0`. |
| `--write_buffer_size`, `--max_write_buffer_number` | tuned within RAM cap | defaults (`TO VERIFY`) | Bound memtable RAM inside cgroup v2 (`MemorySwapMax=0`). `TO VERIFY` flag names, defaults, and combined RAM usage at `v11.14.0`. |
| Key distribution (Zipf 0.99) | see below | uniform | `docs/bench/research.md` found **no flag named `zipf`** in `db_bench_tool.cc`. `TO VERIFY` `--read_random_exp_range` and `--benchmarks=mixgraph` parameters in `tools/db_bench_tool.cc` at `v11.14.0`, or evaluate an external YCSB driver linked against RocksDB outside the repo. |

**RAM cap note (`TO VERIFY`):** `docs/bench/research.md` leaves RocksDB's
internal RAM caps unanswered. Under `scripts/bench-run.sh`, cgroup v2
`MemoryMax` with `MemorySwapMax=0` is the binding RAM cap for all processes,
including Linux page cache (such as buffered WAL pages). Size `--cache_size`
plus memtables (`--write_buffer_size * --max_write_buffer_number`) below
`--mem-limit` with enough headroom to avoid OOM-kill during compaction and
verify peak `memory.peak` in the cgroup during a dry/diagnostic test.

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Load tool:** `db_bench` built from `meta/rocksdb` at `v11.14.0`.
- **Flags to verify before running (`TO VERIFY`):** Check `db_bench --help` and
  `tools/db_bench_tool.cc` at `v11.14.0` for exact names and semantics of
  `--db`, `--benchmarks`, `--use_existing_db`, `--num`, `--key_size`,
  `--value_size`, `--threads`, `--duration`, `--histogram`, `--seed`,
  `--readwritepercent`, `--read_random_exp_range`, and `mixgraph` flags, plus
  the exact stdout line format to parse `ops_per_s` and p50/p99/p99.9.

### RocksDB command (H5 template)

The command below runs in `--dry-run` mode by default; add `--execute` to run.
Replace placeholders (`<...>`) with the campaign values (for example 8G RAM
limit, 80G dataset for 10x RAM). Flags marked `TO VERIFY` must be checked
against `db_bench --help` at `v11.14.0` before executing.

```bash
DB_BENCH="$BENCH_ROOT/rocksdb/db_bench"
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
  --compression_type=none --cache_index_and_filter_blocks=1"

# Load phase: populate 10x RAM dataset (TO VERIFY --benchmarks=fillseq and
# whether --sync=0 is acceptable for initial bulk load followed by flush/sync).
LOAD_CMD="mkdir -p $MOUNT/rocksdb && \
  $DB_BENCH $COMMON_FLAGS --use_existing_db=0 --sync=0 \
  --benchmarks=fillseq --threads=1"

# Warm-up window and measure window (example: YCSB A = 50% GET / 50% PUT).
# TO VERIFY: exact benchmark name and Zipf 0.99 flags (no --zipf flag exists
# in db_bench_tool.cc; check --benchmarks=mixgraph or --read_random_exp_range)
# and exact awk parser for db_bench stdout ops/sec and histogram percentiles.
RUN_BENCH="$DB_BENCH $COMMON_FLAGS --use_existing_db=1 \
  --sync=1 --use_fsync=1 --threads=<conns> --histogram=1 \
  --benchmarks=<TO_VERIFY_YCSB_BENCH> --readwritepercent=50 \
  <TO_VERIFY_ZIPF_099_FLAGS>"

WARMUP_CMD="$RUN_BENCH --duration=<warmup_sec> | tee $OUT/rocksdb-warmup.out | \
  awk '<TO_VERIFY_PARSE_OPS_PER_S>'"

MEASURE_CMD="$RUN_BENCH --duration=<measure_sec> | tee $OUT/rocksdb-raw.out | \
  awk '<TO_VERIFY_PARSE_OPS_AND_LAT>'"

scripts/bench-run.sh \
  --name rocksdb-h5-ycsb-a \
  --drive /dev/<nvme_dev> \
  --mem-limit 8G \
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

For YCSB B and C, change the read/write ratio (`95%` GET for B; `100%` GET
read-only benchmark for C) and `--name` / `--out-dir` accordingly.

### Paired emberkv command (H5 embedded)

All `emberkv-server` and `emberkv-bench` flags below are checked against
`crates/emberkv-server/src/lib.rs` and `crates/emberkv-bench/src/lib.rs`.
Note that `emberkv-bench fill` is TCP-only; in `--embedded --dir` mode, running
`ycsb` without `--no-prefill` prefills keys `0..keys` in batches of 512 and
persists all durable writes on clean shutdown.

```bash
EMBER_SRV=./target/release/emberkv-server
EMBER_BENCH=./target/release/emberkv-bench
MOUNT=/mnt/bench-ssd
OUT=./bench-results/emberkv-h5-ycsb-a

# Format a 1-shard store (emberkv-server format currently supports --shards 1;
# multi-shard arrives in Stage 8) and prefill 0..keys durable records.
LOAD_CMD="$EMBER_SRV format --dir $MOUNT/emberkv --shards 1 \
    --shard-gb <ssd_gb> --max-keys <keys> && \
  $EMBER_BENCH ycsb --workload c --embedded --dir $MOUNT/emberkv \
    --ram-gb <ram_gb> --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class durable --seconds 1 --conns <conns>"

WARMUP_CMD="$EMBER_BENCH ycsb --workload a --embedded --dir $MOUNT/emberkv \
  --no-prefill --ram-gb <ram_gb> --keys <keys> --key-size <key_bytes> \
  --value-size <val_bytes> --class durable --zipf 0.99 \
  --seconds <warmup_sec> --conns <conns>"

MEASURE_CMD="$EMBER_BENCH ycsb --workload a --embedded --dir $MOUNT/emberkv \
  --no-prefill --ram-gb <ram_gb> --keys <keys> --key-size <key_bytes> \
  --value-size <val_bytes> --class durable --zipf 0.99 \
  --seconds <measure_sec> --conns <conns> --out $OUT/emberkv-report.txt"

scripts/bench-run.sh \
  --name emberkv-h5-ycsb-a \
  --drive /dev/<nvme_dev> \
  --mem-limit 8G \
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

Use `--workload b` and `--workload c` for YCSB B and C. Size `<ram_gb>` so
record images plus the hash index fit inside `--mem-limit 8G` without hitting
OOM.

## Points where the workload is not equivalent

1. **Key distribution (Zipf 0.99):** `emberkv-bench` samples ranks with exact
   Zipf `1 / (rank + 1)^0.99` (top 10% of 1M keys receive 80%-90% of accesses).
   `db_bench_tool.cc` has no `--zipf` flag (`docs/bench/research.md`).
   `--read_random_exp_range` is exponential, not Zipf; `mixgraph` uses a
   two-term power-law model that must be checked and calibrated (`TO VERIFY`)
   or replaced with an external YCSB driver.
2. **Cold in-process RAM across separate process invocations:** Because
   `scripts/bench-run.sh` invokes `--warmup-cmd` and `--measure-cmd` as
   separate commands, both `db_bench --use_existing_db=1` and
   `emberkv-bench --embedded --dir --no-prefill` close and reopen their
   in-process RAM caches (RocksDB block cache and emberkv's RAM hot region) at
   the start of `--measure-cmd`. With `O_DIRECT` enabled, the Linux page cache
   does not bridge this gap. Use a long enough `--measure-cmd` duration (or
   note the cold-cache ramp at the start of the window) and keep durations
   identical across both systems.
3. **Storage architecture (LSM-tree vs hash-indexed log):** RocksDB maintains
   sorted SST files across levels (supporting range scans) and runs background
   flushes and multi-level compactions. emberkv is an unsorted hash-indexed
   segmented log with no range scans and single-copy durable storage (D0 ->
   D1 -> D2).
4. **Concurrency / sharding:** Until Stage 8 adds multi-shard support,
   `emberkv-server format` and `emberkv-bench --embedded --dir` run a single
   shard thread (`--shards 1`), while RocksDB serves all caller threads against
   a shared DB plus background flush/compaction threads. State thread counts
   and shard counts explicitly in the report.
5. **WAL I/O path:** emberkv writes D0 via `io_uring` with `O_DIRECT` and
   `fdatasync`. RocksDB's WAL writes go through buffered filesystem I/O plus
   `fsync`/`fdatasync` even when `--use_direct_reads` and
   `--use_direct_io_for_flush_and_compaction` are set (`TO VERIFY` whether a
   direct-I/O WAL option exists in `v11.14.0`), so WAL buffers count against
   cgroup page cache.
6. **Value verification and payload generation:** `emberkv-bench` verifies
   every GET payload byte-for-byte against `value_for(i, size)`. `TO VERIFY`
   whether `db_bench` generates random/incompressible values and whether it
   verifies read payloads.
7. **Open-loop pacing:** `emberkv-bench` supports `--mode open --rate <ops/s>`
   with coordinated-omission-free latency from scheduled time; `TO VERIFY`
   whether `db_bench` supports equivalent open-loop latency measurement
   (H5 uses closed-loop throughput and p99).
8. **TTL and two-class sharing:** RocksDB has no native per-key TTL in core
   `DB` and no cache/durable class separation. H5 runs durable YCSB A/B/C
   without TTL; the mixed workload (T-9.5 item 3) pairs RocksDB with Valkey.

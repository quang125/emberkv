# RocksDB benchmark runbook

H5 compares embedded RocksDB and file-backed, embedded emberkv on durable
YCSB A, B, and C at Zipf 0.99 with 10 times the shared cgroup RAM cap in
live key and value bytes. Report the throughput and p99 of each workload.
H5 uses the geometric mean of the three median throughput ratios
(emberkv / RocksDB), with a threshold of 3.

## Pinned version and build

Use RocksDB [v11.14.0](https://github.com/facebook/rocksdb/tree/v11.14.0),
commit [3f56cbf410d680da46af16e6f19ab10da52be2f5](https://github.com/facebook/rocksdb/commit/3f56cbf410d680da46af16e6f19ab10da52be2f5).
The repository has moved to `meta/rocksdb`. The clone URL
`https://github.com/facebook/rocksdb` redirects there. The annotated tag's
peeled commit was checked with `git ls-remote`.

On the Linux measurement host, build the static release library and the H5
driver as an ordinary user. The script defaults to one build job and checks
the required tools and C++ standard headers before cloning. Set
`H5_BUILD_JOBS` to increase parallelism on a host with enough RAM.

```bash
export BENCH_ROOT="$HOME/bench-systems"
bench/rocksdb/build.sh "$BENCH_ROOT/h5"
"$BENCH_ROOT/h5/h5_driver" --version
```

[`INSTALL.md`](https://github.com/facebook/rocksdb/blob/v11.14.0/INSTALL.md)
and the [Makefile](https://github.com/facebook/rocksdb/blob/v11.14.0/Makefile)
specify `make static_lib` for a release archive and require a C++20 compiler.
The script uses `DEBUG_LEVEL=0 PORTABLE=0` to retain native CPU optimizations.
The public C++ headers require C++20, so the C++17 driver uses the
[public C API](https://github.com/facebook/rocksdb/blob/v11.14.0/include/rocksdb/c.h).
The script selects the platform link dependencies from the Makefile.
Compression codecs and gflags are optional upstream and disabled for H5,
which uses uncompressed data and builds the library without upstream tools.
RocksDB stays outside the emberkv workspace and Cargo dependency graph.

## Workload and durability

The driver ports the constant-memory rejection-inversion Zipf sampler,
the rank-to-key permutation, SplitMix64, and emberkv's derived connection
and warm-up window streams. A uses 50% GET, B uses 95% GET, and C uses
100% GET. Each operation consumes the op-choice draw before the key draw,
including on C. All runs use the durable class, TTL 0, and one outstanding
operation per connection. Each worker sees the same ordered stream of
operations in both generators. Runtime throughput determines how many
operations each engine completes from that stream. Thread interleaving can
differ.

Initial load writes ascending key IDs with emberkv's zero-padded decimal
keys and deterministic byte values, 512 records per synchronous batch.
The scrambled mapping spreads popular ranks across that sequential layout.
RocksDB flushes and finishes scheduled compactions before closing the load
phase. The settled sorted layout favors RocksDB on read-only C by reducing
overlapping SST reads. The emberkv path uses embedded prefill followed by one
uniform read, since the current embedded CLI couples prefill to a benchmark
command.

On the pinned tag, the
[write path](https://github.com/facebook/rocksdb/blob/v11.14.0/db/db_impl/db_impl_write.cc)
passes a synced writer group through the WAL and syncs it before completion.
[`WritableFileWriter`](https://github.com/facebook/rocksdb/blob/v11.14.0/file/writable_file_writer.cc)
selects `Sync` with `use_fsync=false`, and
[Linux `PosixWritableFile::Sync`](https://github.com/facebook/rocksdb/blob/v11.14.0/env/io_posix.cc)
calls `fdatasync`. WAL creation
[sets the preallocation block size](https://github.com/facebook/rocksdb/blob/v11.14.0/db/db_impl/db_impl_open.cc).
The [POSIX file system](https://github.com/facebook/rocksdb/blob/v11.14.0/env/fs_posix.cc)
specifies keep-size allocation for logs and disables mmap and direct WAL
writes. The WAL therefore stays buffered even with direct SST I/O.
Neither the source review nor H5 exercises power-cut recovery.

The tag's
[`db_bench_tool.cc`](https://github.com/facebook/rocksdb/blob/v11.14.0/tools/db_bench_tool.cc)
has an exponential key-range option and the `mixgraph` distribution
options. It has no flag for emberkv's Zipf sequence. The H5 driver also
controls the exact point where measurement starts and verifies the returned
bytes on every GET. A missing key, mismatched value, or RocksDB error fails
the run.

## Configuration

The library defaults below come from
[`options.h`](https://github.com/facebook/rocksdb/blob/v11.14.0/include/rocksdb/options.h),
[`advanced_options.h`](https://github.com/facebook/rocksdb/blob/v11.14.0/include/rocksdb/advanced_options.h),
and [`table.h`](https://github.com/facebook/rocksdb/blob/v11.14.0/include/rocksdb/table.h).

| Setting | H5 default | RocksDB library default | Reason |
|---|---|---|---|
| WriteOptions sync | true | false | Acknowledge after WAL sync, including on load. |
| use_fsync | false | false | Match emberkv's fdatasync and avoid unnecessary metadata sync. |
| `--enable-pipelined-write` | 1 | false | Let RocksDB overlap WAL and memtable groups and benefit from concurrent sync batching. The tag's db_bench also enables pipelining. |
| use_direct_reads | true | false | Match emberkv's direct reads and avoid double caching. |
| use_direct_io_for_flush_and_compaction | true | false | Keep SST writes from competing with the block cache for RAM. |
| compression | none | Build-dependent | Match emberkv's uncompressed values. |
| cache_index_and_filter_blocks | true | false | Include index and filter blocks in the LRU capacity. Keep the default metadata priority to help point lookups. |
| `--bloom-bits` | 10 | No filter policy | Avoid SST data-block reads when a lookup misses a level. Use 0 to disable. |
| `--write-buffer-size` | 64 MiB | 64 MiB | Reserve the standard per-memtable size. |
| `--max-write-buffer-number` | 4 | 2 | Give RocksDB more buffering before stalls during flush or compaction. |
| `--max-background-jobs` | Available cores (min 2) | 2 | Match the cores given to the server (RocksDB tuning guide) so flushes and compactions keep up with 64 writers without stalling. |
| `--max-subcompactions` | `max(1, min(4, jobs / 2))` | 1 | Parallelize large L0-to-L1 and lower-level compactions in proportion to `--max-background-jobs`. |
| `--block-size` | 4096 (4 KiB) | 4096 (4 KiB) | Match 4 KiB NVMe/filesystem page alignment and keep direct-read amplification low for 1 KiB point lookups without compression. Pass `8192` or `16384` for 8 KiB and 16 KiB sensitivity runs. |
| `--ram-budget` | 8 GiB minus 512 MiB | Unset | Budget the block cache and memtables. The runner derives this from its cap and headroom. |
| `--cache-size` | RAM budget minus memtables | 32 MiB internal cache | Give RocksDB the full remaining budget for cached blocks. The cgroup supplies the hard limit, including temporary cache pins. |

`memtables = write_buffer_size * max_write_buffer_number`. Cache size plus
memtables may use the full configured RocksDB RAM budget. The cgroup also
charges client and worker memory, table-reader overhead, temporary
compaction buffers, and buffered WAL pages. The 512 MiB default headroom
covers those allocations and similar runtime overhead for emberkv. Check
`memory.peak` on the measurement host. The runner sizes emberkv's record
images to RAM cap minus headroom minus `13 * keys` for the index, and rounds
SSD capacity up to whole GiB for 75% live occupancy with 64 extra bytes per
record. The shared key count is
`floor(10 * mem_limit_bytes / (key_size + value_size))`.

The campaign defaults are a shared 8 GiB cap, 16-byte keys, 1024-byte values,
64 connections, the emberkv default seed `982441418477`, a 5-second warm-up
window, a 60-second minimum warm-up, a 1200-second warm-up limit (raised from 100 s for both stores alike
because RocksDB workload A still had background compaction swings beyond 100 s
after load during the T-9.11 rehearsal), and a 30-second measurement. Standalone
driver runs default to 16-byte values, as in `emberkv-bench`. The paired
runner passes the same explicit values to both binaries.

## Run on a mounted SSD

Build emberkv with `scripts/bench-build.sh build` and build the pinned
RocksDB driver. Pass an existing writable directory on the mounted SSD and
a results directory. Repeating the same command resumes an interrupted run
and retries failed attempts while retaining completed repetitions. The SSD needs room for the larger of the two fresh
stores. With the default sizing, emberkv reserves 114 GiB.

```bash
scripts/bench-h5.sh plan --out ./bench-results/h5 --work-dir /mnt/bench-ssd
scripts/bench-h5.sh run --out ./bench-results/h5 --work-dir /mnt/bench-ssd
```

The runner uses a fresh scratch directory per attempt and removes that
directory afterward. It runs three pairs per workload, with the leading
system alternating in execution order. Format, load, warm-up, measurement,
and peak-memory collection share one user systemd scope per attempt with
the same CPU mask, `MemoryMax` and `MemorySwapMax=0` for both systems.
The runner raises the inherited soft file descriptor limit to its hard limit
before starting either engine and requires at least 65536 descriptors. The
result records the effective limit as `nofile`.
The `emberkv-server` binary is used for its offline format command. The
workloads run embedded.

Pass `--rocksdb-malloc PATH` to preload a shared allocator library in the
RocksDB driver for load and measurement. Use a path without whitespace or
colons. The RocksDB results record the resolved path as `rocksdb_malloc` and
resumption checks the library contents against the original campaign.

Each process opens its DB once for warm-up and measurement. Both complete
enough whole windows to cover `--warmup-min-seconds` and require the final
three positive-throughput windows to have
`100 * (max - min) / mean <= 5` before the limit. The measured window starts
fresh per-thread RNG streams and histograms. The driver uses the same
logarithmic nanosecond bins as emberkv and emits `INCONCLUSIVE` when a percentile
falls beyond 100 seconds. It samples field 7 of the SSD's Linux stat file at
the phase boundaries and multiplies differences by 512. Measured counters
exclude warm-up and shutdown. Both measurements use live device counters
with no file-system-wide sync at the boundaries. The counters cover all
I/O to the device, so use an otherwise idle SSD.

WAL, flush, compaction, and stall metrics are deltas of `WAL_FILE_BYTES`,
`FLUSH_WRITE_BYTES`, `COMPACT_WRITE_BYTES`, and `STALL_MICROS`
(`rocksdb.stall.micros`) in RocksDB's
[ticker definitions](https://github.com/facebook/rocksdb/blob/v11.14.0/include/rocksdb/statistics.h)
and [ticker names](https://github.com/facebook/rocksdb/blob/v11.14.0/monitoring/statistics.cc).
These describe RocksDB work credited during the window, including work
originating earlier. Write-stall event snapshots from
`rocksdb.cf-write-stall-stats` and `rocksdb.db-write-stall-stats` before and
after the measured window are written to `run-<i>-rocksdb-stalls.txt`, with
the event delta printed as `write_stall_events`. They supplement the physical
device counter. At shutdown, `h5_driver` waits for remaining scheduled
compactions (`wait_for_compact` with `flush=false`, `close_db=true`) and
reports `shutdown_flush_bytes_written`, `shutdown_compaction_bytes_written`,
and `shutdown_device_bytes_written` separately from the measured window,
matching emberkv's measured/shutdown split.

Raw directories use the `<system>-h5-ycsb-<profile>` names expected by
`scripts/report.sh`. Each has per-run logs, metrics, environment, memory
peak, memory events, status, and workload evidence. The runner captures
`memory.peak` and `memory.events` inside each scope after format, load, or
measurement exits, including on failure. The scope uses `OOMPolicy=continue`
so the collector can run after the kernel kills a benchmark process.
A positive `oom_kill` or `oom_group_kill` counter gives the attempt status
`FAILED (OOM kill)`. When a repetition is retried, `run-<i>-attempt-<n>/`
keeps the previous scope log, memory files, and status.
The RocksDB driver's
`run-<i>-h5-config.json` is also accepted by `scripts/bench-run.sh` for
building the series `config.json` in a prepared campaign. Failed attempts
are retained in `run-order.tsv`, per-run status files, and series summaries.
Any failed attempt causes a nonzero campaign exit and withholds that
series' median and range. The mounted runner records `preparation: none`
without falsifying it; `scripts/report.sh` accepts an H5 campaign when both
systems in every pair share the same preparation and prints the limitation
`drive not wiped; same mounted file system for both` next to the verdict.

## Run with drive wipe (`bench-run.sh`)

To wipe a dedicated NVMe drive before every run (recording
`preparation: both`), use `scripts/bench-run.sh` with the same shared sizing
as `scripts/bench-h5.sh` (for 8 GiB cap, 512 MiB headroom, 16-byte keys,
1024-byte values: `KEYS=82595524`, `SHARD_GB=114`, `EMBER_RAM_GB=6.4998`,
`ROCKS_BUDGET=8053063680`, `ROCKS_CACHE=7784628224`). Because both embedded
drivers open the database once and run the 3-window stability warm-up
in-process immediately before measurement, `--warmup-cmd` emits a constant
placeholder line so `bench-run.sh`'s external loop advances without closing
the warm database; real warm-up evidence is recorded by `--measure-cmd`.

For emberkv (`emberkv-h5-ycsb-{a,b,c}`, uppercase `W` for `A`/`B`/`C`):

```bash
export KEYS=82595524 SHARD_GB=114 EMBER_RAM_GB=6.4998
for w in a b c; do
  W=${w^^}
  OUT="$RESULTS_DIR/emberkv-h5-ycsb-$w"
  sig=(); [[ $w == a ]] || sig=(--erase-signature ext4)
  sudo scripts/bench-run.sh --execute \
    --name "emberkv-h5-ycsb-$w" --drive "$DRIVE" --mem-limit 8G --runs 3 \
    --wipe "$DRIVE" --i-know-this-erases "$DRIVE" "${sig[@]}" \
    --prepare-mode both --fs ext4 --mount-opts noatime --mount-point "$MNT" \
    --out-dir "$OUT" \
    --load-cmd "target/release/emberkv-server format --dir '$MNT/emberkv-db' --shards 1 --shard-gb $SHARD_GB --max-keys $KEYS && target/release/emberkv-bench ycsb --embedded --dir '$MNT/emberkv-db' --ram-gb $EMBER_RAM_GB --keys $KEYS --key-size 16 --value-size 1024 --class durable --workload C --zipf 0 --conns 1 --ops 1 --seed 982441418477" \
    --warmup-cmd "echo ops_per_s=1" \
    --measure-cmd "target/release/emberkv-bench ycsb --embedded --dir '$MNT/emberkv-db' --ram-gb $EMBER_RAM_GB --no-prefill --class durable --workload $W --keys $KEYS --key-size 16 --value-size 1024 --zipf 0.99 --seed 982441418477 --conns 64 --seconds 30 --warmup-seconds 5 --warmup-min-seconds 60 --warmup-max-seconds 1200 --out \"$OUT/run-\$BENCH_RUN_INDEX-emberkv-report.txt\" && scripts/bench-server.sh mem-peak --out \"$OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt\""
done
```

For RocksDB (`rocksdb-h5-ycsb-{a,b,c}`):

```bash
export KEYS=82595524 ROCKS_BUDGET=8053063680 ROCKS_CACHE=7784628224
export ROCKS_DRIVER="$BENCH_ROOT/h5/h5_driver"
for w in a b c; do
  W=${w^^}
  OUT="$RESULTS_DIR/rocksdb-h5-ycsb-$w"
  sudo scripts/bench-run.sh --execute \
    --name "rocksdb-h5-ycsb-$w" --drive "$DRIVE" --mem-limit 8G --runs 3 \
    --wipe "$DRIVE" --i-know-this-erases "$DRIVE" --erase-signature ext4 \
    --prepare-mode both --fs ext4 --mount-opts noatime --mount-point "$MNT" \
    --out-dir "$OUT" \
    --system-version "rocksdb=$ROCKS_DRIVER --version" \
    --load-cmd "$ROCKS_DRIVER load --dir '$MNT/rocksdb-db' --keys $KEYS --key-size 16 --value-size 1024 --ram-budget $ROCKS_BUDGET --cache-size $ROCKS_CACHE --write-buffer-size 67108864 --max-write-buffer-number 4 --block-size 4096 --bloom-bits 10 --enable-pipelined-write 1" \
    --warmup-cmd "echo ops_per_s=1" \
    --measure-cmd "$ROCKS_DRIVER run --dir '$MNT/rocksdb-db' --workload $W --keys $KEYS --key-size 16 --value-size 1024 --zipf 0.99 --seed 982441418477 --conns 64 --seconds 30 --warmup-seconds 5 --warmup-min-seconds 60 --warmup-max-seconds 1200 --ram-budget $ROCKS_BUDGET --cache-size $ROCKS_CACHE --write-buffer-size 67108864 --max-write-buffer-number 4 --block-size 4096 --bloom-bits 10 --enable-pipelined-write 1 --out-dir '$OUT' --run-index \"\$BENCH_RUN_INDEX\" && scripts/bench-server.sh mem-peak --out \"$OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt\""
done
```

For an isolated driver check, `h5_driver selftest` prints fixed generator
outputs without opening RocksDB. The vectors in
`crates/emberkv-bench/tests/h5_vectors.rs` cover the default workload,
64-bit uniform draws and value wraparound, and the Zipf theta 1 limit.
The C++ self-test can also be compiled with `-DH5_SELFTEST_ONLY` and
`-ffp-contract=off` using only the standard library.

## Remaining differences

- RocksDB is a sorted LSM with background flush and multi-level compaction.
  emberkv is a hash-indexed log with a segmented cleaner and a single
  file-backed shard in this campaign. RocksDB's caller threads can run
  against a shared DB along with its background workers.
- RocksDB caches SST blocks on access and retains metadata in its block
  cache. emberkv promotes hot durable records into its RAM region and keeps
  a separate key index. Their physical footprint, compaction and cleaning
  debt, and effective cache hit rates differ under the same RAM cap.
- RocksDB commits through a buffered WAL. emberkv writes D0 through
  io_uring using direct I/O. Both wait for fdatasync before acknowledging
  durable writes. Kernel page cache and file-system accounting can differ.
- Both drivers compare returned bytes in place. RocksDB returns a pinned
  value and emberkv returns an owned value. Scheduling and call overhead
  differ. Different warm-up rates can leave different operation counts and
  background work at the measured phase boundary.
- This driver covers durable A/B/C without expiry. A mixed-class
  measurement would pair RocksDB with Valkey and needs a separate driver
  for class routing and TTL.

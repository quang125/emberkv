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
and warm-up streams. A uses 50% GET, B uses 95% GET, and C uses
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
`memory.peak` on the measurement host. The runner accepts `--shards N`
(default 1, `1..=1000`) to run `N` emberkv shards on the same drive under the
same total memory budget, total store size, live dataset, and 64 total
connections. It sizes each shard's index for
`max_keys_per_shard = ceil(keys / N)`, sizes total emberkv record images to
`RAM cap - headroom - 13 * max_keys_per_shard * N` (requiring at least 32
record-image segments of 1 MiB per shard), rounds total SSD capacity up to
whole GiB for 75% live occupancy with 64 extra bytes per record, and splits
that total evenly across shards in whole 1 MiB segments
(`per_shard_segs = ceil(total_gb * 1024 / N)`). The shared key count is
`floor(10 * mem_limit_bytes / (key_size + value_size))`. Keys route with
emberkv's own hash routing (`KeyHash::shard(nshards)`), and each shard runs
on its own thread with its own `io_uring` ring.

The campaign defaults are a shared 8 GiB cap, 16-byte keys, 1024-byte values,
64 connections, 1 emberkv shard (`--shards 1`), the emberkv default seed
`982441418477`, 300 seconds of warm-up, and 120 seconds of measurement. Set
the paired runner's `--shards`, `--warmup-seconds`, and `--seconds` to change
the emberkv shard count or phase durations.
Standalone driver runs default to 16-byte values, as in `emberkv-bench`.
The paired runner passes the same explicit workload and phase parameters
to both binaries.

In the T-9.14 rehearsal, RocksDB with jemalloc reached a
`memory.peak` of 8,225,894,400 bytes with the full 7,784,628,224-byte cache
under the 8 GiB cap. Workload A varied between roughly 22,000 and 48,000
ops/s across 5-second windows over 1,200 seconds, averaging about 39,000
ops/s. The oscillations during compaction persisted throughout the run.
Both systems now warm up and measure for the same durations.

## Run on a mounted SSD

Build emberkv with `scripts/bench-build.sh build` and build the pinned
RocksDB driver. Pass an existing writable directory on the mounted SSD and
a results directory. Repeating the same command resumes an interrupted
campaign. Each retry reruns both systems for a failed or unfinished pair.
The SSD needs room for the larger of the two fresh stores. With the default
sizing, emberkv reserves 114 GiB total (for example `114` GiB with
`--shards 1`, or eight `14.25` GiB shard files with `--shards 8`).

```bash
scripts/bench-h5.sh plan --out ./bench-results/h5 --work-dir /mnt/bench-ssd \
    --mem-limit 8G --rocksdb-malloc "$JEMALLOC_SO" --cache-size 7784628224
```

Run the measurement campaign with an 8 GiB cap per engine, jemalloc for
RocksDB, and its full 7,784,628,224-byte block cache (add `--shards 8` to
match an 8-core host with 8 emberkv shards under the same cap, store size,
and 64 connections):

```bash
scripts/bench-h5.sh run --out ./bench-results/h5 --work-dir /mnt/bench-ssd \
    --mem-limit 8G --shards 8 --rocksdb-malloc "$JEMALLOC_SO" --cache-size 7784628224
```

The runner uses a fresh scratch directory per attempt and removes that
directory afterward. It runs three pairs per workload, with the leading
system alternating in execution order. Format, load, warm-up, and measurement
share one user systemd scope per attempt with the same CPU mask, `MemoryMax`
and `MemorySwapMax=0` for both systems.
The runner raises the inherited soft file descriptor limit to its hard limit
before starting either engine and requires at least 65536 descriptors. The
result records the effective limit as `nofile`.
The `emberkv-server` binary is used for its offline format command. The
workloads run embedded. Default `--shards 1` leaves the previous behaviour
and resumption identity unchanged; changing `--shards` changes `.h5-identity`
and requires a fresh `--out` directory. The emberkv shard count is recorded
in `run-<i>-emberkv-report.txt`, `run-<i>-h5-config.json`, `config.json`,
`summary.json`, and every H5 table generated by `scripts/report.sh` (the
hypothesis row reason, the H5 workload table `emberkv shards` column, and the
comparison table `Shards` column).

Set `JEMALLOC_SO` to the installed jemalloc shared library path. The runner's
`--rocksdb-malloc PATH` preloads that library for RocksDB load and
measurement. Use a path without whitespace or colons. The RocksDB results
record the resolved path as `rocksdb_malloc` and
resumption checks the library contents against the original campaign.

Each process opens its DB once. It drives a continuous fixed warm-up with
a dedicated RNG stream, then starts measurement with fresh per-thread RNG
streams and histograms. Both drivers record completed operations per second
in consecutive 5-second intervals during each phase, plus each phase's
minimum and maximum. A final partial interval uses its own duration.
These samples describe variation. Operations still in flight at the phase
deadline drain before counters are captured, and their completions are
excluded from the diagnostic samples. Both drivers use the same logarithmic
nanosecond bins and flag latencies above 100 seconds. Each driver samples
field 7 of the SSD's Linux stat file at the phase boundaries and multiplies
differences by 512. Both drivers also sample process-wide CPU time
(`getrusage(RUSAGE_SELF)`, user plus system across all engine and worker
threads) at the start and end of the measured window and record `cpu_user_s`,
`cpu_sys_s`, `cpu_s`, and `ops_per_cpu_s`. Measured counters
exclude warm-up and shutdown. Both measurements use live device counters
with no file-system-wide sync at the boundaries. The counters cover all
I/O to the device, so use an otherwise idle SSD.
For multi-shard emberkv runs, counters, histograms, per-shard operation
counts, and internal SSD bytes written are summed across all shards, and
`summary.json` records `shards`, `cpu_s`, and `ops_per_cpu_s` alongside
`ops_per_s` and `bytes_written`. `scripts/report.sh` displays `Shards` and
`Ops/CPU-s median (min .. max)` in the comparison table.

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
`scripts/report.sh`. Each attempt gets a `run-<i>-attempt-<n>/` directory
for its logs, metrics, environment, configuration, status, and memory
evidence. The numbered files at the series root point to the latest
attempt. `run-order.tsv` identifies the pair and attempt for each scope.
Series summaries count every attempt and list earlier failures.

A collector outside the memory cap reads `memory.peak` and `memory.events`.
The scope stays available for the final snapshot after the workload exits
and uses `OOMPolicy=continue`. A positive `oom_kill` or `oom_group_kill`
counter yields `FAILED (OOM kill)`. If the scope disappears before the
collector can obtain final evidence, the status records that evidence is
unavailable. The attempt fails in either case.

A failed latest attempt causes a nonzero campaign exit and withholds its
series median and range. After a successful retry, the summary shows the
latest complete measurements. The report makes H5 `INCONCLUSIVE` if any
pair was retried or if the attempt archives, published files, or
`run-order.tsv` disagree. It includes attempt counts and earlier failures
in the evidence table. The mounted runner records `preparation: none`.
The report accepts paired measurements made on the same mounted file
system and labels them accordingly.

The RocksDB driver's `run-<i>-h5-config.json` is also accepted by
`scripts/bench-run.sh` for building the series configuration in a prepared
campaign.

## Run with drive wipe (`bench-run.sh`)

To wipe a dedicated NVMe drive before every run (recording
`preparation: both`), use `scripts/bench-run.sh` with the same shared sizing
as `scripts/bench-h5.sh` (for 8 GiB cap, 512 MiB headroom, 16-byte keys,
1024-byte values, 1 shard: `KEYS=82595524`, `SHARDS=1`, `SHARD_GB=114`,
`MAX_KEYS_PER_SHARD=82595524`, `EMBER_RAM_GB=6.4998`,
`ROCKS_BUDGET=8053063680`, `ROCKS_CACHE=7784628224`; for 8 shards use
`SHARDS=8`, `SHARD_GB=14.25`, `MAX_KEYS_PER_SHARD=10324441`). Because both embedded
drivers run a fixed warm-up in the process that performs measurement,
`--warmup-cmd` emits a constant placeholder to advance the generic
`bench-run.sh` loop. The driver records H5 warm-up evidence in
`--measure-cmd`.

For emberkv (`emberkv-h5-ycsb-{a,b,c}`, uppercase `W` for `A`/`B`/`C`):

```bash
export KEYS=82595524 SHARDS=1 SHARD_GB=114 MAX_KEYS_PER_SHARD=82595524 EMBER_RAM_GB=6.4998
for w in a b c; do
  W=${w^^}
  OUT="$RESULTS_DIR/emberkv-h5-ycsb-$w"
  sig=(); [[ $w == a ]] || sig=(--erase-signature ext4)
  sudo scripts/bench-run.sh --execute \
    --name "emberkv-h5-ycsb-$w" --drive "$DRIVE" --mem-limit 8G --runs 3 \
    --wipe "$DRIVE" --i-know-this-erases "$DRIVE" "${sig[@]}" \
    --prepare-mode both --fs ext4 --mount-opts noatime --mount-point "$MNT" \
    --out-dir "$OUT" \
    --load-cmd "target/release/emberkv-server format --dir '$MNT/emberkv-db' --shards $SHARDS --shard-gb $SHARD_GB --max-keys $MAX_KEYS_PER_SHARD && target/release/emberkv-bench ycsb --embedded --dir '$MNT/emberkv-db' --shards $SHARDS --ram-gb $EMBER_RAM_GB --keys $KEYS --key-size 16 --value-size 1024 --class durable --workload C --zipf 0 --conns 1 --ops 1 --seed 982441418477" \
    --warmup-cmd "echo ops_per_s=1" \
    --measure-cmd "target/release/emberkv-bench ycsb --embedded --dir '$MNT/emberkv-db' --shards $SHARDS --ram-gb $EMBER_RAM_GB --no-prefill --class durable --workload $W --keys $KEYS --key-size 16 --value-size 1024 --zipf 0.99 --seed 982441418477 --conns 64 --seconds 120 --fixed-warmup-seconds 300 --out \"$OUT/run-\$BENCH_RUN_INDEX-emberkv-report.txt\" && scripts/bench-server.sh mem-peak --out \"$OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt\""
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
    --load-cmd "env LD_PRELOAD='$JEMALLOC_SO' $ROCKS_DRIVER load --dir '$MNT/rocksdb-db' --keys $KEYS --key-size 16 --value-size 1024 --ram-budget $ROCKS_BUDGET --cache-size $ROCKS_CACHE --write-buffer-size 67108864 --max-write-buffer-number 4 --block-size 4096 --bloom-bits 10 --enable-pipelined-write 1" \
    --warmup-cmd "echo ops_per_s=1" \
    --measure-cmd "env LD_PRELOAD='$JEMALLOC_SO' $ROCKS_DRIVER run --dir '$MNT/rocksdb-db' --workload $W --keys $KEYS --key-size 16 --value-size 1024 --zipf 0.99 --seed 982441418477 --conns 64 --seconds 120 --fixed-warmup-seconds 300 --ram-budget $ROCKS_BUDGET --cache-size $ROCKS_CACHE --write-buffer-size 67108864 --max-write-buffer-number 4 --block-size 4096 --bloom-bits 10 --enable-pipelined-write 1 --out-dir '$OUT' --run-index \"\$BENCH_RUN_INDEX\" && scripts/bench-server.sh mem-peak --out \"$OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt\""
done
```

For an isolated driver check, `h5_driver selftest` prints fixed generator
outputs without opening RocksDB. The vectors in
`crates/emberkv-bench/tests/h5_vectors.rs` cover the default workload,
64-bit uniform draws and value wraparound, and the Zipf theta 1 limit.
The C++ self-test can also be compiled with `-DH5_SELFTEST_ONLY` and
`-ffp-contract=off` using only the standard library.

## Remaining differences

- RocksDB is a sorted LSM with background flush and multi-level compaction
  whose caller threads run concurrently against one shared DB alongside
  background workers. emberkv is a hash-indexed log with a segmented cleaner
  that scales by independent shards (`--shards N`, default 1), each running
  on its own thread and `io_uring` ring. Always report the shard count and
  `ops_per_cpu_s` alongside wall-clock throughput.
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

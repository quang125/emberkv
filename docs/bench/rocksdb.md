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
| `--max-background-jobs` | 2 | 2 | Allow simultaneous flush and compaction without reserving cores from foreground workers. Adjust for the measurement host. |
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
window, a 100-second warm-up limit, and a 30-second measurement. Standalone
driver runs default to 16-byte values, as in `emberkv-bench`. The paired
runner passes the same explicit values to both binaries.

## Run on a mounted SSD

With the emberkv release binaries and the pinned RocksDB driver built, pass
an existing writable directory on the mounted SSD and an empty or new
results directory. The SSD needs room for the larger of the two fresh
stores. With the default sizing, emberkv reserves 114 GiB.

```bash
scripts/bench-h5.sh plan --out ./bench-results/h5 --work-dir /mnt/bench-ssd
scripts/bench-h5.sh run --out ./bench-results/h5 --work-dir /mnt/bench-ssd
```

The runner uses a fresh scratch directory per attempt and removes that
directory afterward. It runs three pairs per workload, with the leading
system alternating in execution order. Format, load, warm-up, measurement,
and peak-memory collection share one user systemd scope per attempt with
the same `MemoryMax` and `MemorySwapMax=0` for both systems. The
`emberkv-server` binary is used for its offline format command. The
workloads run embedded.

Each process opens its DB once for warm-up and measurement. Three
consecutive positive-throughput windows must have
`100 * (max - min) / mean <= 5` before the limit. The measured window starts
fresh per-thread RNG streams and histograms. The driver uses the same
logarithmic nanosecond bins as emberkv and emits `INCONCLUSIVE` when a percentile
falls beyond 100 seconds. It samples field 7 of the SSD's Linux stat file at
the phase boundaries and multiplies differences by 512. Measured counters
exclude warm-up and shutdown. Both measurements use live device counters
with no file-system-wide sync at the boundaries. The counters cover all
I/O to the device, so use an otherwise idle SSD.

WAL, flush, and compaction bytes are deltas of `WAL_FILE_BYTES`,
`FLUSH_WRITE_BYTES`, and `COMPACT_WRITE_BYTES` in RocksDB's
[ticker definitions](https://github.com/facebook/rocksdb/blob/v11.14.0/include/rocksdb/statistics.h)
and [ticker names](https://github.com/facebook/rocksdb/blob/v11.14.0/monitoring/statistics.cc).
These describe RocksDB work credited during the window, including work
originating earlier. They supplement the physical device counter.

Raw directories use the `<system>-h5-ycsb-<profile>` names expected by
`scripts/report.sh`. Each has per-run logs, metrics, environment, memory
peak, status, and workload evidence. The RocksDB driver's
`run-<i>-h5-config.json` is also accepted by `scripts/bench-run.sh` for
building the series `config.json` in a prepared campaign. Pass
`--out-dir "$OUT" --run-index "$BENCH_RUN_INDEX"` to the driver and register
its `--version` command with `bench-run.sh --system-version`. Failed attempts
are retained in `run-order.tsv`, per-run status files, and series summaries.
Any failed attempt causes a nonzero campaign exit and withholds that
series' median and range. The mounted runner records `preparation: none`.
The formal report requires drive preparation and treats these results as
diagnostic evidence.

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
- The RocksDB driver verifies pinned bytes in place and the emberkv client
  verifies a returned value. Validation, scheduling, and call overhead
  differ. Different warm-up rates can leave different operation counts and
  background work at the measured phase boundary.
- This driver covers durable A/B/C without expiry. A mixed-class
  measurement would pair RocksDB with Valkey and needs a separate driver
  for class routing and TTL.

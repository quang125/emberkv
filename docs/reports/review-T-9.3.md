# Review of Stage 9 T-9.3 Benchmark Runbooks (`docs/bench/*.md`)

- **Commit:** `1ee09d806d5b948e46aadd8644e1bc0e63b2cdc3`
- **Verdict:** `BLOCK`

## Findings

### BLOCKER

1. **`docs/bench/README.md:93` -- `wait` fails on a server PID started in `--load-cmd`.**
   - **Problem:** Rule 8 instructs operators to start a server in `--load-cmd` and stop it at the end of `--measure-cmd` using "`kill -TERM` and `wait`". In `scripts/bench-run.sh:900-907`, `--load-cmd` and `--measure-cmd` run in separate `/bin/bash -c` invocations, so the server is not a child of `--measure-cmd`'s shell. Calling `wait "$pid"` on a non-child PID in Bash fails immediately with exit code 127 without waiting for the server to exit, aborting `--measure-cmd` or racing with `umount`.
   - **Correction:** Replace `wait` in Rule 8 with a non-child wait loop (`while kill -0 "$pid" 2>/dev/null; do sleep 0.05; done`, with a timeout fallback), matching `garnet.md:160` and `valkey.md:152`.

2. **`docs/bench/README.md:40-43` -- `scripts/bench-env.sh --path "$MOUNT_POINT"` records the OS root drive instead of the benchmark SSD.**
   - **Problem:** Rule 4 requires `$MOUNT_POINT` to be empty and **unmounted** before `scripts/bench-run.sh --execute --wipe` runs (`scripts/bench-run.sh:663, 738`), and `bench-run.sh` unmounts `$MOUNT_POINT` on exit (`scripts/bench-run.sh:1049, 1072`). Running `scripts/bench-env.sh --path "$MOUNT_POINT"` outside a run resolves `$MOUNT_POINT` via `findmnt -T` (`scripts/bench-env.sh:375`) to the parent (root) filesystem, silently recording the OS drive's model/firmware/filesystem instead of the dedicated NVMe SSD.
   - **Correction:** Tell the operator to pass `--device /dev/<nvme_dev>` when unmounted (recording ext4/noatime from the runbook), or to run `scripts/bench-env.sh --path "$MOUNT_POINT"` only while the benchmark SSD is mounted (and unmount it again before invoking `scripts/bench-run.sh --wipe`).

3. **`docs/bench/README.md:130-134`, `docs/bench/rocksdb.md:135-139, 183-191, 222-231`, `docs/bench/cachelib.md:145-149` -- Separate-process warm-up is discarded before `--measure-cmd`, violating T-9.2 item 3 and biasing embedded comparisons.**
   - **Problem:** `scripts/bench-run.sh` runs `--warmup-cmd` and `--measure-cmd` as separate processes. With `O_DIRECT` (`--use_direct_reads=1` on RocksDB; default `O_DIRECT` on emberkv), the OS page cache does not preserve hot data across processes. Each `--warmup-cmd` starts cold, warms in-process RAM, and exits, throwing it away; `--measure-cmd` then starts completely cold again (0% RAM hit rate). This violates T-9.2 item 3 ("run a warm-up until throughput is stable ... Measure only after that") and biases H5 asymmetrically: emberkv promotes a durable key into its RAM hot region only on the **second** read (`docs/design.md` sec. 3), whereas RocksDB caches whole SST blocks on the first read (and must also reload SST index/filter blocks). The 3-window stability check in `bench-run.sh` only measures repeatability of cold starts, not warm steady state.
   - **Correction:** Do not present cold-start separate-process invocations as fulfilling warm-up for embedded stores. Document an in-process warm-up phase before the measured window (or explicitly record the tooling gap in `emberkv-bench --embedded` / `bench-run.sh` and fix the measurement method before running H5).

4. **`docs/bench/rocksdb.md:41` -- `make -j"$(nproc)" db_bench` builds a DEBUG binary unless `DEBUG_LEVEL=0` is set.**
   - **Problem:** Although lines 37-40 have a `TO VERIFY` comment about release builds, the command on line 41 runs `make -j"$(nproc)" db_bench` without `DEBUG_LEVEL=0`. In RocksDB's Makefile, `db_bench` defaults to `DEBUG_LEVEL=1` (assertions enabled, unoptimized/debug checks), making RocksDB drastically slower and making H5 grossly unfair against RocksDB.
   - **Correction:** Change line 41 to `DEBUG_LEVEL=0 make -j"$(nproc)" db_bench` (or CMake `-DCMAKE_BUILD_TYPE=Release`, marked `TO VERIFY` against `INSTALL.md`/`Makefile` at `v11.14.0`) and add an explicit check that assertions/debug mode are disabled.

5. **`docs/bench/rocksdb.md:49-53, 69, 131` -- `--use_fsync=1` penalizes RocksDB compared with emberkv's `fdatasync`.**
   - **Problem:** `emberkv-uring` commits durable writes with `fdatasync` (`types::FsyncFlags::DATASYNC` in `crates/emberkv-uring/src/driver.rs:228`), and `emberkv-bench fsync-floor` measures `fdatasync` (`docs/stages/stage-9.md` T-9.4). `rocksdb.md:69` and `:131` configure RocksDB with `--use_fsync=1`, forcing full `fsync` (flushing non-essential metadata like `mtime`/`ctime` on every WAL commit) instead of `fdatasync` (`--use_fsync=0`). On ext4/NVMe, full `fsync` is substantially slower than `fdatasync` (POSIX/Linux `fdatasync` already syncs file-size metadata needed to read appended WAL bytes), unfairly depressing RocksDB in H5.
   - **Correction:** Set `--use_fsync=0` (`fdatasync`) as the primary parity setting matching emberkv, keeping `--use_fsync=1` only as a `TO VERIFY` sensitivity check if RocksDB's `v11.14.0` WAL docs or power-cut tests show `fdatasync` is unsafe.

6. **`docs/bench/rocksdb.md:114-118` vs `:76` -- `--bloom_bits` omitted from `COMMON_FLAGS`, crippling RocksDB point lookups.**
   - **Problem:** The config table (`rocksdb.md:76`) lists `--bloom_bits=10` (default `-1`), yet `COMMON_FLAGS` (`rocksdb.md:114-118`) omits `--bloom_bits` while setting `--cache_index_and_filter_blocks=1`. Without bloom filters on a 10x-RAM point-lookup workload (YCSB A/B/C), RocksDB must search extra SST blocks per lookup, making H5 unfair against RocksDB. `COMMON_FLAGS` also omits `--write_buffer_size`, `--max_write_buffer_number`, and background-job thread limits (`--max_background_jobs`).
   - **Correction:** Add `--bloom_bits=10`, `--write_buffer_size`, `--max_write_buffer_number`, and `--max_background_jobs` (marked `TO VERIFY` at `v11.14.0`) to `COMMON_FLAGS` so the runnable template matches the table and keeps RAM/threads controlled.

7. **`docs/bench/cachelib.md:203-205` -- Synthetic `emberkv-bench mix` warm-up pollutes the live cache with immortal keys before trace replay.**
   - **Problem:** `WARMUP_CMD` runs `emberkv-bench mix --port $PORT --keys <warm_keys> --get-pct 90 ... --class cache` (zero-padded decimal keys with `ttl_s=0`, no expiry) against the same running `emberkv-server` right before `MEASURE_CMD` runs `emberkv-bench trace`. Those synthetic immortal keys occupy RAM, hash-index slots, and SSD cache segments during the Twitter trace replay, contaminating hit ratio and device `bytes_written`. Meanwhile, CacheLib's `WARMUP_CMD` (`cachelib.md:145`) runs a separate process and discards DRAM before `MEASURE_CMD`.
   - **Correction:** Never warm a trace-replay server with unrelated synthetic `mix` keys. Use the same trace warm-up prefix (or identical cold-start replay over a long trace with warm-up prefix excluded from reported hit ratio / write totals) on both emberkv and CacheLib.

8. **`docs/bench/valkey.md:138-139` -- `valkey-benchmark -t set -n <keys> -r <keys>` populates only ~63.2% of the keyspace, biasing Valkey reads.**
   - **Problem:** Random uniform sampling of `<keys>` writes over `<keys>` distinct keys leaves `e^-1 ~= 36.8%` of keys absent, whereas `emberkv-bench fill --keys <keys>` (`valkey.md:196-197`) populates 100% of `0..<keys>`. During `WARMUP_CMD`/`MEASURE_CMD`, ~36.8% of Valkey `GET`s return short `nil` misses instead of `<val_bytes>` payloads, inflating Valkey throughput and mismatching hit ratios. Furthermore, `valkey-benchmark` uses fixed 16-byte keys (`key:000000000000`) and ignores `<key_bytes>` if `<key_bytes> != 16`.
   - **Correction:** Populate all `<keys>` deterministically (e.g., via `valkey-cli --pipe` or an external loader using exact `<key_bytes>` keys matching `emberkv-bench`), or constrain `<key_bytes>=16` and verify 100% keyspace population (`DBSIZE == <keys>`) before measurement.

9. **`docs/bench/rocksdb.md:135, 138, 191`, `docs/bench/garnet.md:141, 156, 202, 219`, `docs/bench/cachelib.md:149, 196, 208, 211, 213`, `docs/bench/valkey.md:132, 148, 191, 208` -- Fixed output paths overwrite runs 1 and 2 across `--runs 3`.**
   - **Problem:** `scripts/bench-run.sh` runs `--load-cmd`, `--warmup-cmd`, and `--measure-cmd` 3+ times without exporting a run index. Fixed output paths (`rocksdb-raw.out`, `emberkv-report.txt`, `garnet-raw.out`, `garnet-server.log`, `emberkv-server.log`, `cachelib-raw.out`, `stats-before.txt`, `stats-after.txt`, `trace-summary.txt`, `valkey-raw.csv`, `valkey-server.log`) are overwritten on every run, destroying the per-run raw reports and `STATS` snapshots required by T-9.2 item 5 and T-9.5 item 6.
   - **Correction:** Generate unique per-run filenames inside the commands (e.g., `run_tag=$(date -u +%Y%m%dT%H%M%SZ)-$$` or `mktemp`) so every repetition's raw outputs and `STATS` are preserved.

### SHOULD FIX

10. **`docs/bench/garnet.md:139-180, 197-243`, `docs/bench/cachelib.md:189-240`, `docs/bench/valkey.md:129-172, 188-232` -- TCP load generators run inside the server's `--mem-limit` cgroup.**
    - **Problem:** `scripts/bench-run.sh` places `--load-cmd`, `--warmup-cmd`, and `--measure-cmd` inside the same `MemoryMax` cgroup. Running the TCP benchmark client inside the server's cgroup charges client memory against the server's RAM limit. In particular, `emberkv-bench`'s `Zipf::new(n, theta)` allocates `vec![0.0f64; n]` (`crates/emberkv-bench/src/workload.rs:47`), costing `8 * keys` bytes (640 MiB for 80M keys; 2.56 GiB for 320M keys), and `.NET` `Resp.benchmark` allocates its own CLR heap. By contrast, `scripts/bench-h6.sh` explicitly keeps TCP `emberkv-bench` outside the server's cgroup.
    - **Correction:** Document how to keep TCP load generators outside the server's cgroup (or measure and account for client RSS -- including `8 * keys` bytes for `Zipf` in embedded mode too -- when sizing `--ram-gb` / `MemoryMax`).

11. **`docs/bench/garnet.md:158-162, 221-225`, `docs/bench/cachelib.md:214-218`, `docs/bench/valkey.md:150-154, 210-214` -- Stopping the server inside `--measure-cmd` includes shutdown flushes in device `bytes_written`.**
    - **Problem:** `scripts/bench-run.sh:930-936` reads `/sys/block/<drive>/stat` before and after `--measure-cmd`. Sending `kill -TERM` to the server inside `--measure-cmd` charges any clean-shutdown checkpoint or AOF/log flush (which Garnet performs and emberkv will perform once Stage 6 checkpoints land) into the measurement window's `bytes_written`, even on read-only YCSB C.
    - **Correction:** Document this distortion and separate server teardown from the timed `bytes_written` window (or confirm and subtract shutdown flush bytes).

12. **`docs/bench/valkey.md:141-148` -- `-t get,set` runs sequentially (2 CSV rows) and gives no formula to combine throughput.**
    - **Problem:** `valkey-benchmark -t get,set -n <N> --csv` runs `SET` then `GET` sequentially (emitting two CSV rows), not an interleaved 50/50 mix like `emberkv-bench mix --get-pct 50`. Although `valkey.md:254-258` notes the non-equivalence, the command template gives no combining formula for `awk`: averaging the two `rps` values arithmetically is wrong for equal op counts (`-n` each); total throughput over both phases is the harmonic mean `2 / (1/rps_set + 1/rps_get)`.
    - **Correction:** Either compare separate read-only (`-t get` vs `--get-pct 100`) and write-only (`-t set` vs `--get-pct 0`) runs when using `valkey-benchmark`, or specify the harmonic-mean formula explicitly if combining equal-count `get` and `set` phases.

13. **`docs/bench/rocksdb.md:178, 204-206`, `docs/bench/garnet.md:200`, `docs/bench/cachelib.md:193` -- Missing sizing formulas for `<keys>`, `<ssd_gb>`, `<ram_gb>`, and `--force` caveat.**
    - **Problem:** For 10x-RAM durable data (e.g., 80 GiB on 8 GiB RAM), `docs/design.md` sec. 5 requires live durable data `< 75%` of SSD capacity (`>= 25%` cleaner headroom; `ERR_FULL` bursts from ~80%), and `emberkv`'s hash index adds `~13 * max_keys` bytes (H1) outside `--ram-gb` (`crates/emberkv-server/src/lib.rs:45`), plus `8 * keys` bytes for `Zipf` in embedded mode (`workload.rs:47`). A fresh operator setting `--shard-gb 80` for 80 GiB live data will hit `ERR_FULL`, and setting `--ram-gb` near `8` will OOM-kill under `MemoryMax=8G`. Also, omitting `--force` on `emberkv-server format` breaks non-wipe diagnostic re-runs on run 2.
    - **Correction:** Add explicit sizing formulas for `<keys>`, `--shard-gb` (`>= live_bytes / 0.75` plus header/alignment margin), and `--ram-gb` (`mem_limit - index_bytes - zipf_bytes - overhead`), and note `--force` for diagnostic re-runs.

14. **`docs/bench/README.md` (fresh-machine prerequisites missing).**
    - **Problem:** A fresh operator following the runbooks on a new bare-metal Linux machine is missing required setup steps: (a) building release binaries `cargo build --release -p emberkv-server -p emberkv-bench` (every runbook references `./target/release/...` without a build step); (b) creating an empty mount point (`mkdir -p "$MOUNT"`) and ensuring the target disk has no partitions (required by `scripts/bench-run.sh:696`); (c) root/`sudo` privileges needed for `--wipe`, `mount`/`umount`, and cgroup v2 `MemoryMax`/`MemorySwapMax`, plus direct script invocation (`./scripts/bench-run.sh`, not `bash scripts/bench-run.sh`, required by `scripts/bench-run.sh:1440` `-p` check); (d) setting the CPU frequency governor (e.g. `performance`) and checking drive PLP status (needed for T-9.4/final report).
    - **Correction:** Add a short "Fresh-machine checklist" section to `docs/bench/README.md` covering those four prerequisites.

15. **`docs/bench/rocksdb.md:135-139`, `docs/bench/garnet.md:149, 155-156`, `docs/bench/cachelib.md:145, 148-149`, `docs/bench/valkey.md:141, 146-148` -- Missing `set -o pipefail` in piped commands.**
    - **Problem:** `scripts/bench-run.sh:901` runs commands via `/bin/bash -c "$1"` without `pipefail`. In `cmd | tee ... | awk ... || rc=$?`, if `cmd` exits non-zero, `awk` exits 0 and hides the failure (`rc` remains `0`).
    - **Correction:** Prefix every piped `WARMUP_CMD` and `MEASURE_CMD` with `set -o pipefail;`.

16. **`docs/bench/garnet.md:143-146, 204-207`, `docs/bench/cachelib.md:198-201`, `docs/bench/valkey.md:134-137, 193-196` -- Server readiness loops exit 0 on timeout.**
    - **Problem:** `for _ in $(seq 1 N); do <check> && break; sleep 0.05; done && <next>` exits 0 when the loop times out because `sleep 0.05` returns 0, proceeding to the load command even if the server crashed or never bound the port.
    - **Correction:** Set a `ready=0` flag before the loop, set `ready=1; break` on success, and fail with `[ "$ready" -eq 1 ]` (and check `kill -0 "$pid"`) after the loop.

17. **`docs/bench/cachelib.md:208-221` -- Missing hit-ratio / RAM extraction formulas and broken `t0` error handling.**
    - **Problem:** T-9.5 item 2 compares hit ratio, device bytes written, and RAM used, yet `cachelib.md` does not show how to compute emberkv's cache hit ratio from `stats-before.txt`/`stats-after.txt` (`(delta_hit_ram_cache + delta_hit_ssd_cache) / delta_get_cache` using counter names in `crates/emberkv-core/src/stats.rs:32, 44, 48`) or how to record peak RAM (`memory.peak` from cgroup v2 vs `STATS`). Also, on line 208 (`stats ... && t0=$(date +%s.%N);`), if `stats` fails, `&&` skips setting `t0` while `;` continues to `emberkv-bench trace`, leaving `t0` empty so `awk` computes `dt ~= 1.7e9`.
    - **Correction:** Add the exact hit-ratio and RAM formulas using `stats.rs` counter names (and note that `emberkv-bench stats` reads shard 0 only), and fail fast (`|| exit 1`) if `stats-before` fails.

18. **`docs/bench/garnet.md:182` -- Cache-class Garnet run omits SSD capacity / compaction settings.**
    - **Problem:** `garnet.md:182` instructs omitting `--aof --aof-commit-wait --device-type FileStream` for cache-class runs while keeping `--storage-tier`, without specifying how Garnet bounds SSD usage or compacts/evicts its hybrid log on disk (unlike emberkv's fixed `--shard-gb`), nor showing the paired `--class cache` emberkv flags.
    - **Correction:** Document Garnet's disk-cap / log-compaction flags (`TO VERIFY` at `v2.2.15`) and explicitly note `--class cache` for the paired emberkv run.

19. **`docs/bench/valkey.md:234-242` -- T-9.5 item 3 mixed workload (Valkey + RocksDB) lacks concrete commands and RAM-split protocol.**
    - **Problem:** T-9.5 item 3 requires running the same two-class mixed workload on emberkv and on Valkey (cache) + RocksDB (durable) under one total RAM cap, but `valkey.md:234-242` provides only one paragraph with no runnable `scripts/bench-run.sh` template, no paired `emberkv-server --dir` + `emberkv-bench mix --durable-pct <p> --ttl <spec>` command, and no specification of how the static Valkey/RocksDB RAM split is chosen (e.g., matching the workload's durable/cache ratio or sweeping splits).
    - **Correction:** Add the concrete paired `emberkv` mixed-workload command (using `--dir`, `--durable-pct`, `--ttl`) and the Valkey + RocksDB cgroup launch/teardown template with an explicit RAM-partitioning rule.

### NOTE

20. **`docs/bench/rocksdb.md:123-124` -- `fillseq` load creates an idealized unfragmented LSM layout for YCSB C.**
    - **Problem:** Loading with `--benchmarks=fillseq` produces non-overlapping sorted SSTs with minimal L0 overlap; because YCSB C is 100% reads, `WARMUP_CMD` adds no compaction debt, measuring RocksDB on a best-case LSM layout (favorable to RocksDB on C, though consistent with YCSB's sequential load phase).
    - **Correction:** Document this in "Points where the workload is not equivalent" (or verify whether `fillrandom` should be used or sensitivity-checked for YCSB C).

21. **`docs/bench/cachelib.md:259-265` -- `emberkv-bench trace` uses the anonymized key's byte length, not the CSV `key_size` column.**
    - **Problem:** `crates/emberkv-bench/src/trace.rs:149-151` parses and ignores the CSV `key_size` column (`let _key_size`), sending `key_str.as_bytes()` directly while using `value_size` for the value length. If `cachebench` is fed converted traces that synthesize keys of length `key_size`, key sizes can differ between the two systems.
    - **Correction:** Note in `cachelib.md` item 3 to match key-size handling identically when preparing the trace for `cachebench`.

## What was checked

- `docs/stages/stage-9.md` (`### T-9.3`, `### T-9.5`, plus T-9.1, T-9.2, T-9.4)
- `docs/design.md` (sections 1-8, especially section 6)
- `scripts/bench-run.sh`, `scripts/bench-env.sh`, `scripts/bench-h6.sh`, `scripts/bench.sh` (`h2`/`h3` reference)
- `crates/emberkv-bench/src/lib.rs`, `embedded.rs`, `workload.rs`, `report.rs`, `trace.rs`
- `crates/emberkv-server/src/lib.rs`, `crates/emberkv-uring/src/driver.rs`, `crates/emberkv-core/src/stats.rs`, `shard.rs`, `consts.rs`
- `docs/bench/README.md`, `docs/bench/research.md`, `docs/bench/rocksdb.md`, `docs/bench/garnet.md`, `docs/bench/cachelib.md`, `docs/bench/valkey.md`

## What was not checked

- Upstream repositories, build systems, CLI flags, and runtime behavior of RocksDB `v11.14.0`, Garnet `v2.2.15`, CacheLib `v2026.12.14.00`, and Valkey `9.2.2` (no downloads, builds, or network access; items marked `TO VERIFY` remain to be verified against live checkouts).
- Executing `scripts/bench-run.sh`, `scripts/bench-h6.sh`, or `scripts/bench-env.sh` on bare-metal hardware.

## Resolution

1. Fixed: replaced `wait` in `docs/bench/README.md` Rule 8 with a non-child `kill -0` poll loop with timeout fallback and added timeout fallbacks in `garnet.md`, `cachelib.md`, and `valkey.md`.
2. Fixed: updated `docs/bench/README.md` Rule 2 to pass `--device /dev/<nvme_dev>` when unmounted (or `--path "$MOUNT_POINT"` only while mounted and unmounted before `--wipe`).
3. Fixed: added `--warmup-seconds` in-process warm-up to `emberkv-bench` (`mix` and `ycsb`, TCP and `--embedded`), excluded from results and `[stats_before]`/`[stats_after]` delta with tests, and documented in-process warm-up for emberkv and RocksDB (`TO VERIFY`) in `README.md`, `rocksdb.md`, and `cachelib.md`.
4. Fixed: updated `docs/bench/rocksdb.md` build command to `DEBUG_LEVEL=0 make -j"$(nproc)" db_bench` (`TO VERIFY`) with a release/no-assertions check.
5. Fixed: set `--use_fsync=0` (`fdatasync`, matching `emberkv-uring`'s `FsyncFlags::DATASYNC`) as primary parity in `docs/bench/rocksdb.md` and `README.md`, keeping `--use_fsync=1` as a `TO VERIFY` sensitivity check.
6. Fixed: added `--bloom_bits=10`, `--write_buffer_size`, `--max_write_buffer_number`, and `--max_background_jobs` (`TO VERIFY`) to both the table and `COMMON_FLAGS` in `docs/bench/rocksdb.md`.
7. Fixed: removed synthetic `emberkv-bench mix` warm-up from `docs/bench/cachelib.md` trace replay and matched clean-cache trace-replay warm-up parity across CacheLib and emberkv.
8. Fixed: replaced random `valkey-benchmark` load in `docs/bench/valkey.md` with deterministic 100% keyspace population (`key:%012d`, `<key_bytes>=16`, `DBSIZE == <keys>`, `TO VERIFY`).
9. Fixed: exported `BENCH_RUN_INDEX` in `scripts/bench-run.sh` (with test in `scripts/tests/bench-scripts.sh`) and used `run-$BENCH_RUN_INDEX` in every runbook's per-run output paths.
10. Fixed: documented cgroup client RSS accounting (including `8 * keys` bytes for `Zipf`) and keeping TCP clients outside the server cgroup in `README.md`, `rocksdb.md`, `garnet.md`, `cachelib.md`, and `valkey.md`.
11. Fixed: documented shutdown-flush distortion in `bytes_written` and added pre-stop `/sys/block/<dev>/stat` sector snapshots before `kill -TERM` in `README.md`, `garnet.md`, `cachelib.md`, and `valkey.md`.
12. Fixed: switched `docs/bench/valkey.md` `valkey-benchmark` templates to separate read-only (`-t get`) / write-only (`-t set`) runs and documented the harmonic-mean formula `2 / (1/rps_get + 1/rps_set)` for combined equal-count phases.
13. Fixed: added explicit sizing formulas for `<keys>`, `--shard-gb` (`< 75%` SSD utilization), and `--ram-gb` (subtracting `~13 * max_keys` index and `8 * keys` Zipf CDF) plus the `--force` caveat in `README.md` and runbooks.
14. Fixed: added a "Fresh-machine checklist" section to `docs/bench/README.md` covering release builds, empty mount point / unpartitioned disk, root + direct `./scripts/bench-run.sh` invocation, and CPU governor / PLP check.
15. Fixed: prefixed every piped `WARMUP_CMD` and `MEASURE_CMD` with `set -o pipefail;` across `rocksdb.md`, `garnet.md`, `cachelib.md`, and `valkey.md`, and recorded the rule in `README.md`.
16. Fixed: updated every server readiness loop in `garnet.md`, `cachelib.md`, and `valkey.md` to track `ready=0`, check `kill -0 "$pid"`, and fail on timeout via `[ "$ready" -eq 1 ]`.
17. Fixed: fixed `t0` error handling in `docs/bench/cachelib.md` `MEASURE_CMD`, added exact hit-ratio (`(delta(hit_ram_cache) + delta(hit_ssd_cache)) / delta(get_cache)`) and RAM (`memory.peak` and `ram_segs_used * 1048576 + index_bytes`) formulas, and noted shard-0 scope of `emberkv-bench stats`.
18. Fixed: added Garnet SSD cap / hybrid-log compaction flags (`TO VERIFY` at `v2.2.15`) and paired `--class cache` emberkv flags in `docs/bench/garnet.md`.
19. Fixed: added concrete paired `emberkv` mixed-workload and Valkey + RocksDB shared-cgroup templates with an explicit static RAM-partitioning and sweep protocol in `docs/bench/valkey.md`.
20. Fixed: documented the `fillseq` unfragmented LSM layout effect on YCSB C and `fillrandom` sensitivity check (`TO VERIFY`) in `docs/bench/rocksdb.md`.
21. Fixed: documented `emberkv-bench trace` ignoring the CSV `key_size` column (`key_str.as_bytes()`) and requiring identical key-size handling for `cachebench` in `docs/bench/cachelib.md`.

## Third review

All 9 findings and 3 notes from the second review (`target/review-T-9.3.md`, HEAD `0b4d4d1`) were verified against code and runbooks and resolved without editing `scripts/bench-run.sh` or `scripts/bench-env.sh`:

1. **Findings 1, 2, 9 (server lifecycle, PID safety, port collision):** Added `scripts/bench-server.sh` (`start`, `stop`, `sectors`, `mem-peak`) and switched all 7 server templates in `garnet.md`, `cachelib.md`, and `valkey.md` (plus `README.md`) to run setup steps in the foreground and call `bench-server.sh`. `start` verifies the target port is free before launching (templates also use non-default ports `16379`/`17000`), starts the server directly (no `&&` subshell), saves `<pid> <starttime>` from `/proc/<pid>/stat` to `run-$BENCH_RUN_INDEX-<kind>.pid`, and polls readiness with a timeout while verifying the server stays alive. `stop` requires both PID and start time to match before signaling, fails nonzero if the server died earlier or its PID was reused, sends `SIGTERM` with a bounded wait, and escalates to `SIGKILL` with a nonzero exit. Tested with harmless fake Python servers in `scripts/tests/bench-scripts.sh`.
2. **Finding 3 (per-run archiving):** Renamed every per-run output, PID, config, `STATS`, sector, and `memory.peak` file across `docs/bench/{rocksdb,garnet,cachelib,valkey}.md` to `run-$BENCH_RUN_INDEX-<kind>.<ext>`, matching `bench-run.sh`'s `run-[1-9]*-*` archive glob (verified in `scripts/tests/bench-scripts.sh`).
3. **Finding 4 (in-process warm-up stability and byte separation):** Updated `emberkv-bench` (`mix` and `ycsb`) so `--warmup-seconds` runs consecutive warm-up windows until 3 consecutive windows have throughput spread `<= 5%`, bounded by `--warmup-max-seconds` (exiting nonzero if unstable). Added `[warmup]` window listing and separated `warmup_ssd_bytes_written` / `measure_ssd_bytes_written` (and `warmup_device_bytes_written` / `measure_device_bytes_written` / `shutdown_device_bytes_written` via `--drive-stat`) in `RunReport`. Documented the equivalent `db_bench` interval-output stability check (`TO VERIFY`) in `docs/bench/rocksdb.md`.
4. **Finding 5 (read-only misses and trace errors):** Enforced nonzero exit on read-only (`--get-pct 100` / YCSB C) misses across TCP, embedded prefill, embedded `--no-prefill`, and undersized cache runs unless `--allow-misses` is explicitly passed; enforced nonzero exit in `emberkv-bench trace` when `sent == 0` or `err_full > 0` (and added matching guards in `cachelib.md`). Left a note in `target/progress.md` for `bench-run.sh` to also reject `ops_per_s=0`.
5. **Finding 6 (shutdown-flush endpoints):** All server `MEASURE_CMD` templates now capture `run-$BENCH_RUN_INDEX-sectors-before-measure.txt`, `run-$BENCH_RUN_INDEX-sectors-before-stop.txt`, and `run-$BENCH_RUN_INDEX-sectors-after-stop.txt` via `scripts/bench-server.sh sectors`, with both measurement and shutdown-flush formulas documented.
6. **Finding 7 (RAM used):** All `MEASURE_CMD` templates (embedded and server, including `cachelib.md`) now capture own-cgroup `memory.peak` (and `memory.current`) into `run-$BENCH_RUN_INDEX-memory-peak.txt` via `scripts/bench-server.sh mem-peak` before the run/scope ends.
7. **Finding 8 (mixed-workload TTL asymmetry and `max_keys`):** Documented `max_keys >= 2 * keys` for two-class `emberkv-server format` and added the durable-key TTL asymmetry (item 8) to `docs/bench/valkey.md`.
8. **Notes 10, 11, 12:** Fixed `valkey.md` `LOAD_CMD` with `set -o pipefail;` and exact RESP bulk strings handling `val_bytes=0` (tested in `bench-scripts.sh`); added `--zipf 0` to `rocksdb.md` `LOAD_CMD`; noted historical commit `64f743f` message without rewriting git history.
9. **Open / unverified:** External system commands and flags remain marked `TO VERIFY` (not run without downloads/network); optional `bench-run.sh` `ops_per_s=0` rejection is noted in `target/progress.md` for the `bench-run.sh` agent.

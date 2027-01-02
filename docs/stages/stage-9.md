# Stage 9: Measurement campaign

Spec status: DRAFT. When the stage opens, the agent adds "Files touched" and "Contract" for each task, and rechecks the installation method, version and parameters of each comparison system against that system's official documentation at that time.

## Goal

One report that answers with numbers: where this store beats the existing systems and where it loses. The two remaining hypotheses (H5, H6) are measured, and the six earlier hypotheses are measured again under the same conditions.

## Scope

- In: a standard workload suite, measurement discipline, a runbook for each comparison system, running the measurements, writing the report.
- Out: optimizing performance to make the numbers "look good". Every code change in this stage must be a bug fix or an addition to the measurement tools. To optimize, open a new stage through a `D-n`.

Machine: Linux running directly on the hardware is required, with one SSD drive or partition set aside for it (`roadmap.md` section 4).

What is new in this stage in the repo layout (`architecture.md` section 3): `emberkv-bench` gains dependencies on `emberkv-uring`, `emberkv-core`, `emberkv-buf`, for the embedded mode and for `fsync-floor`; the script `scripts/bench-env.sh`; the directory `docs/bench/`.

## Tasks

### T-9.1 Standard workload suite

- **Goal:** `emberkv-bench` can generate the workloads that other systems can also generate.
- **Read first:** `design.md` sections 1, 6; `architecture.md` section 3 (dependencies of `emberkv-bench`).
- **Files touched:** `crates/emberkv-bench/Cargo.toml`, `crates/emberkv-bench/src/lib.rs`, the new modules `crates/emberkv-bench/src/workload.rs`, `crates/emberkv-bench/src/embedded.rs`, `crates/emberkv-bench/src/report.rs`, and the shared store-open/embedded-driver hooks in `crates/emberkv-uring` (`src/store.rs`, `src/driver.rs`, `src/lib.rs`) reused by `crates/emberkv-server/src/store.rs`. Do not edit `hist.rs`, `main.rs`, or `scripts/bench.sh`.
- **Contract:**
  - `Cargo.toml` adds the three workspace dependencies fixed by `architecture.md` section 3: `emberkv-uring`, `emberkv-core`, `emberkv-buf` (no new external library, rule R5). `emberkv-bench` uses `#![forbid(unsafe_code)]`; `emberkv-buf` is retained with `use emberkv_buf as _;` until T-9.4 (`fsync-floor`).
  - The public surface of `lib.rs` is preserved: `EXIT_USAGE`, `EXIT_FAILURE`, `USAGE`, `BenchError`, `run(args: &[String], out: &mut dyn Write) -> Result<(), BenchError>`. Existing subcommands (`fill`, `stats`, `mix`) and their `stdout` output lines keep their format (`scripts/bench.sh` parses them): `fill` prints `filled=<n>`, `stats` prints the raw `STATS` text of shard 0, and `mix` (and `ycsb`) print the four lines `ops_per_s=`, `p50_us=`, `p99_us=`, `p999_us=`.
  - **Module layout for future growth:** split into `workload` (YCSB, `TtlDist`, `Rng`, `Zipf`, `key_for`, `value_for`), `embedded` (runs `Shard` in-process), `report` (captures `STATS` of every shard and writes the text result file), and `lib` (CLI parsing, backend selection, worker loop). This does not implement `trace` / `--speed` (T-5.6) or `--threads` / per-shard throughput (T-8.5), while keeping room for them in `run` and `WorkerResult`.
  - **Module `workload`:**
    - `Workload`: `A` (50% GET, 50% overwriting PUT on `0..keys`, Zipf), `B` (95% GET, 5% overwriting PUT on `0..keys`, Zipf), `C` (100% GET on `0..keys`, Zipf), `D` (95% latest-distribution GET `total - 1 - zipf.sample()`, 5% inserting PUT with a `next_key` counter starting at `keys`), `F` (50% GET, 50% read-modify-write: one GET followed by one PUT on the same key from the client, Zipf). Case-insensitive. `E`/`e` is rejected with `BenchError::Usage` stating that the store does not support range scans.
    - `TtlDist`: `None` (`0` or `none`), `Fixed(u32)` (`<s>`, `0` becomes `None`), `Uniform { min, max }` (`<min>..<max>`, requiring `min <= max`), `Weighted { entries, total_weight }` (`<t1>:<w1>,<t2>:<w2>,...`, non-empty, each weight `> 0`, total does not overflow `u64`). Implements `Display` to record the exact configuration string in the result file.
    - `Zipf::new(n, theta)` and `Zipf::sample(&mut Rng) -> u64`: `theta == 0.0` samples uniformly; `theta > 0.0` uses probabilities proportional to `1 / (rank + 1)^theta`, summing weights in reverse from `n - 1` down to `0` and normalizing the cumulative weights to preserve floating-point accuracy. Rank 0 is hottest. With `n = 1,000,000` and `theta = 0.99`, the top 10% of ranks receive about 83% of accesses (within 80% to 90%).
    - `key_for` and `value_for` match the existing implementation so `fill` and `mix`/`ycsb` share key and value formatting. For workload D, if a new key id exceeds the width of `--key-size`, return `BenchError::Failed` instead of truncating and colliding keys.
  - **Subcommands `mix` (backward-compatible) and `ycsb` (new):**
    - `mix` keeps all existing required flags and defaults (`--class` defaults to `cache`, `--key-size` and `--value-size` default to 16), adding optional flags: `--durable-pct <0..100>`, `--ttl <spec>`, `--mode closed|open`, `--rate <ops/s>`, `--seed <u64>`, `--out <path>`, and the embedded flag group `--embedded`, `--ram-gb <gib>`, `--shards <n>`, `--max-keys <n>`, `--hash-seed <u64>`, `--ram-only`, `--dir <path>`, `--no-prefill`.
    - `ycsb` takes `--workload <a|b|c|d|f>`, `--keys <n>`, `--seconds <s>`, `--conns <c>`, optional `--zipf <theta, default 0.99>`, and the same remaining flags as `mix` (no `--get-pct`).
    - `--durable-pct` and `--class` cannot be given together (`Usage` error). When neither is given, `durable_pct = 0` (cache only); `--class durable` equals `durable_pct = 100`. When `durable_pct` is in `1..=99`, each operation picks `Class::Durable` when `rng.below(100) < durable_pct`, otherwise `Class::Cache`. Every PUT sends `ttl_s = ttl.sample(&mut rng)`.
    - **Driving mode (`Mode`):** defaults to `closed` (each connection sends sequentially, measuring `done - send`). With `--mode open` or `--rate`: `--rate > 0` finite is required; `--mode closed` with `--rate` is a `Usage` error. In open loop, worker `n` (in `0..conns`) schedules operation `k` at `scheduled = begin + (n + k * conns) / rate`; sleeps until `scheduled` if early (sends immediately if late to catch up), stops when `scheduled >= begin + duration` (except worker 0's first op), and records latency `done.saturating_duration_since(scheduled)` (including queueing delay).
  - **Embedded mode (`embedded`):**
    - When `--embedded` is given, `--host` and `--port` are refused (`Usage` error). No TCP socket is created.
    - Each shard (`0..shards`, default `shards = 1` in RAM-only mode) is a real `emberkv_core::shard::Shard` running on its own thread with the clock `emberkv_uring::sys::now()`, no lock around `Shard`, and no shortcut in the core. Keys route with `emberkv_hash::KeyHash::shard(nshards)`. On shutdown, `Event::Shutdown` is sent and the caller waits for `Action::Stopped`.
    - RAM-only mode (default when `--dir` is absent): checks `ram_segs_per_shard = floor(ram_gb * GiB / shards / SEG_SIZE) >= RAM_SEGS_MIN` (`ram_gb` defaults to `0.0625 * shards`), `max_keys` defaults to `keys`; refuses `--class durable` or `--durable-pct > 0` with `BenchError::Usage` because a RAM-only shard only supports the cache class. Unless `--no-prefill` is passed, loads `0..keys` before capturing baseline `STATS` and measuring. When `Action::WakeAt` is emitted, the shard thread waits with `recv_timeout` to call `Shard::tick`.
    - File-backed mode (`--embedded --dir <path>`): refuses contradicting RAM-only flags (`--ram-only`, `--shards`, `--max-keys`, `--hash-seed`). Reuses `emberkv_uring::store::open_store` (also used by `emberkv-server`) to check and exclusively lock the shard file, read and validate the superblocks, and build `ShardConfig` — giving clear errors when the directory holds no store, the store is in use, or the store has more than one shard. Runs the real `Shard` on its own thread through `emberkv_uring::Driver::with_file_embedded` and `Driver::run_embedded` (sharing the single driver loop with TCP mode, woken by a non-blocking Unix socket wakeup pair). Shutdown is graceful so all acknowledged durable writes persist on reopen.
  - **Result file (`report`, flag `--out <path>`):**
    - Before the measurement window, captures the full `STATS` of every shard (`Client::stats(0), Client::stats(1), ...` until `InvalidInput` on TCP, `Shard::stats().render()` in embedded RAM-only mode, or `Op::Stats` in embedded `--dir` mode); after the run finishes, captures them again.
    - Writes a text file with four sections in order: `[params]` (every run parameter), `[result]` (`ops`, `requests`, `elapsed_s`, `ops_per_s`, `p50_us`, `p99_us`, `p999_us`), `[stats_before:shard=<i>]` and `[stats_after:shard=<i>]` for each shard.
    - For YCSB F, one read-modify-write counts as 1 logical op (`ops`) and 2 requests (`requests`), with latency measured from GET start/scheduled time to PUT completion.
    - With `--out`, the four summary lines are still printed to `stdout`. Errors creating or writing the result file return `BenchError::Failed`.
- **Acceptance:**
  1. Five workloads as defined by YCSB: A (50% reads, 50% overwrites), B (95% reads), C (read only), D (read the latest), F (read then write back). Workload F is made of a GET followed by a PUT from the client. There is no workload E because the store does not scan ranges.
  2. A mixed workload over two classes: the ratio of durable keys to cache keys, the read/write ratio and the TTL distribution are all parameters.
  3. Two driving modes: closed loop (fixed number of connections) and open loop (fixed arrival rate, latency counted from the time the request was meant to be sent).
  4. An embedded mode: run the shards inside the generator process, without TCP, to compare with embedded libraries. This mode uses `emberkv-uring` and `emberkv-core` unchanged, with no shortcut in the core. From this task on, `emberkv-bench` depends additionally on `emberkv-uring`, `emberkv-core`, `emberkv-buf`.
  5. The result of each run is written to a text file containing: the parameters, throughput, p50, p99, p99.9, and the full `STATS` before and after.
  6. The Zipf distribution is checked: with 1 million keys and θ = 0.99, the top 10% of keys receive about 80% to 90% of the accesses.
- **Invariants:** none.
- **Review:** not needed.

### T-9.2 Measurement discipline

- **Goal:** Every number in the report is reproducible and comparable.
- **Read first:** `process/PROCESS.md` section 3.
- **Acceptance:**
  1. `scripts/bench-env.sh` records: CPU, core count, RAM, kernel, SSD model and firmware, file system, CPU frequency governor, the version of every system measured, the commit hash.
  2. RAM is limited for every system in the same way (cgroup v2), with the same number. The kernel page cache counts toward that limit.
  3. Wipe the drive clean (`blkdiscard` or recreate the file system), load the data, then warm up before measurement. The general warm-up ends when throughput is stable over 3 consecutive windows. For H5, both systems use a fixed warm-up and measurement duration. Record 5-second throughput samples and their range for each phase. See [the H5 runbook](../bench/rocksdb.md) for defaults and the mounted-filesystem procedure.
  4. Bytes written to the drive are taken from the device counter (`/sys/block/<drive>/stat`), not from the counter of the system being measured.
  5. Each configuration runs at least 3 times; the report gives the median and the range.
  6. Every non-default parameter of every system is recorded in the runbook, with the reason.
- **Invariants:** none.
- **Review:** required (someone else reading it must be able to rerun it).

### T-9.3 Runbook for the comparison systems

- **Goal:** Each comparison system has a file that explains how to install, configure and run an equivalent workload.
- **Read first:** `design.md` section 8.
- **Acceptance:**
  1. `docs/bench/<system>.md` for each system: RocksDB (required, for H5), a hybrid log store from Microsoft (FASTER or Garnet), CacheLib with Navy (for the cache part), and Valkey or Redis as a pure-RAM reference point. Dragonfly with SSD tiering and Aerospike are optional.
  2. Each file states: the version, how to install, the configuration, the load tool used, and the points where the workload is not equivalent to this store's workload.
  3. Embedded systems are compared with the embedded mode of `emberkv-bench`. Systems with a server are compared over the network on the same machine.
  4. The durability configuration is made equal when comparing the durable class: each write command is acknowledged only after fsync, with batching. A system that cannot do this is stated explicitly and is compared only in the cache part.
  5. The comparison systems are installed outside the repo. None of their libraries is added to the workspace (rule R5).
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-9.2.

### T-9.4 Measure H6

- **Goal:** Compare the latency of durable writes with the physical limit of the drive.
- **Read first:** `architecture.md` section 3 (the `unsafe` boundary, module `emberkv_uring::sys`), 10.
- **Acceptance:**
  1. `emberkv-bench fsync-floor`: write 4 KiB with `O_DIRECT` then `fdatasync`, repeated 100,000 times on the same drive, and print p50, p99, p99.9. Run it twice: on an area that has been written before, and on an area just allocated with `fallocate` but not yet written. D0 writes into the second kind of area, so H6 is compared with the number from the second run; the report gives both. This subcommand uses the aligned buffer of `emberkv-buf` and the safe functions of `emberkv_uring::sys`; `emberkv-bench` does not call `libc` and has no `unsafe`.
  2. Measure the p99 of a durable PUT at three load levels: 1 connection, 64 connections, and a load equal to half of the maximum throughput (open loop).
  3. H6 is taken at the third load level: the p99 of a durable PUT divided by the p99 of the measurement in acceptance item 1.
  4. The report states whether the drive has power loss protection, because that changes the fsync number by tens of times.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-9.2.

### T-9.5 Run and write the report

- **Goal:** The final report of the project.
- **Read first:** all of `design.md`; every `docs/reports/stage-*-close.md`.
- **Acceptance:**
  1. H5: durable data 10 times the RAM, YCSB workloads A, B, C with Zipf 0.99, compare throughput and p99 with RocksDB under the same RAM limit and the same durability level. H5 is met when the geometric mean of the throughput ratio (this store divided by RocksDB) over the three workloads A, B, C is not less than 3; each workload is also reported separately.
  2. Cache part: replay the trace from stage 5 on this store and on CacheLib; compare hit ratio, bytes written to the drive, and RAM used.
  3. Mixed part: the same two-class mixed workload runs on this store, and on the pair "Valkey as the cache plus RocksDB as the durable store" with the same total RAM.
  4. Measure H1, H2, H3, H4, H7, H8 again on this machine and record them next to the numbers from the earlier stages.
  5. `docs/reports/final.md` has five parts: a table of the eight hypotheses with threshold, measured number and result (`MET`, `MISSED` or `INCONCLUSIVE`); for each hypothesis that is not `MET`, a paragraph explaining the cause based on the counters; a section "Where this store loses" written plainly; the machine configuration; how to rerun.
  6. Every number in the report can be traced to a result file in `docs/reports/raw/`.
  7. An agent in a fresh session reviews the report with prompt P10 (`process/PROMPTS.md`): every conclusion must have a number behind it, that number must be traceable to a file in `docs/reports/raw/`, and no sentence may be stronger than its number. Any sentence the review session flags as failing is fixed, and then the report is reviewed again until no comments remain.
- **Invariants:** none.
- **Review:** required.
- **Depends on:** T-9.1, T-9.3, T-9.4.

### T-9.16 In-memory request paths and fitting cache data

- **Scope exception:** The human requested these optimizations on the stage/9
  task branch after measuring T-9.15. This task has separate logical commits.
- **Read first:** `architecture.md` sections 2, 3, 6, 8, 9, 15 and 17,
  `formats.md` sections 2 and 6, `protocol.md`, `sim.md`, `invariants.md`
  and D-43/D-44 in `decisions.md`.
- **Files touched:** `crates/emberkv-buf/src/{lib,crc_hw}.rs`,
  `crates/emberkv-hash/{Cargo.toml,src/lib.rs}`, cache request and RAM
  bookkeeping modules in `emberkv-core`, response framing in
  `emberkv-proto/src/lib.rs`, the SSD cache shutdown fixtures in
  `crates/emberkv-server/{src,tests}/store.rs`, and the affected documentation.
- **Acceptance:** CRC32C matches the reference for incremental and unaligned
  inputs. RAM GET uses one validated decode. Cache PUT reuses a verified address
  if there was no eviction. Fitting cache data survives repeated uniform and
  Zipf overwrites both with and without a file. Durable eviction follows its
  existing policy. Run the quick check and short simulation locally.
- **Invariants:** INV-2, INV-3, INV-5, INV-7, INV-8, INV-9, INV-13, INV-14,
  INV-15, INV-16, INV-18, INV-22, INV-23, INV-24.
- **Review:** required.

### T-9.17 Multi-shard H5 runner and CPU-time reporting

- **Goal:** Support `--shards N` (default 1) in `scripts/bench-h5.sh` and file-backed embedded `emberkv-bench`, and record measured process CPU time (user + system) in both H5 drivers so ops per CPU second is reported alongside wall-clock throughput.
- **Files touched:** `crates/emberkv-uring/src/sys.rs`, `crates/emberkv-bench/src/{embedded,lib,report}.rs`, `bench/rocksdb/h5_driver.cc`, `scripts/{bench-h5,bench-run,report}.sh`, `scripts/tests/{bench-h5,report-scripts}.sh`, `docs/bench/{rocksdb,README,cloud}.md`, `docs/reports/final-template.md`, `docs/architecture.md`, `docs/stages/stage-9.md`, `docs/STATE.md`.
- **Acceptance:**
  1. `scripts/bench-h5.sh --shards N` (default 1, preserving existing 1-shard behaviour and resumption identity) runs `N` emberkv shards on the same drive under the same total memory budget, total store size, live data, and 64 connections, routing keys with `KeyHash::shard(nshards)`, one thread per shard.
  2. Shard count is recorded in `run-<i>-emberkv-report.txt`, `run-<i>-h5-config.json`, `config.json`, `summary.json`, `.h5-identity`, and every H5 report table (`hypothesis_table`, `workload_table`, and `comparison_table`).
  3. Both embedded drivers (`emberkv-bench` and `bench/rocksdb/h5_driver.cc`) record `cpu_user_s`, `cpu_sys_s`, `cpu_s`, and `ops_per_cpu_s` over the measured window from `getrusage(RUSAGE_SELF)`, validated by `bench-h5.sh` and reported in `summary.json` and `scripts/report.sh`.
  4. Tests cover multi-shard sizing, routing coverage (every key loaded once), summed counters and SSD bytes written, resumption identity, and report rows.
- **Invariants:** none.
- **Review:** required.

### T-9.18 Cache-path throughput, batch prefetch, buffer reuse, and T-9.17 review fixes

- **Scope exception:** The human requested these general hot-path optimizations
  and T-9.17 runner review fixes on the `T-9.18` branch.
- **Read first:** `architecture.md` sections 3, 4, 6, 8, 9 and 16,
  `formats.md` sections 2, 6 and 7, `invariants.md`, `sim.md`.
- **Files touched:** `crates/emberkv-buf/src/{lib,prefetch}.rs`,
  `crates/emberkv-hash/src/lib.rs`,
  `crates/emberkv-core/src/{api,cstream,index,ops,ram,record,segtab,shard}.rs`,
  `crates/emberkv-uring/src/{conn,driver}.rs`,
  `crates/emberkv-bench/src/{embedded,lib}.rs`,
  `crates/emberkv-sim/mutants/*.patch`,
  `scripts/{bench-h5,report}.sh`, `scripts/tests/report-scripts.sh`,
  and affected documentation.
- **Acceptance:**
  1. RAM eviction/compaction walks check index liveness before verifying CRC on
     RAM-only segments, skip dead records without CRC, verify live records once
     before trusting/copying/spilling/unlinking, copy unchanged RAM records raw
     into `RAM_HOT`, and retain full segment sweep on corrupt live records or
     missing live slots. SSD walks keep full CRC validation (`formats.md`
     section 6).
  2. `Shard::handle_batch` performs two-stage prefetching (index buckets, then
     candidate RAM records) across chunks of ready events via safe hint helpers
     in `emberkv-buf`, producing byte-identical actions, ordering, and state to
     sequential `Shard::handle`.
  3. Single-pass index lookups (`for_each_candidate`, `find_slot`,
     `bump_freq_at`, `replace_at_with_freq`, `insert_returning_loc`) eliminate
     repeated bucket walks and `Candidates` allocations on GET/PUT/DELETE, and
     `Fifo::update_rank` sifts up without child reads when live bytes decrease.
  4. Send/receive buffer reuse (`SEND_BUF_KEEP = 256 KiB` with `shrink_to`) and
     chunked `Driver::run_turn` dispatch eliminate page-zeroing minor-fault
     churn under pipelined GET workloads.
  5. Open reviewer findings on T-9.17 (`scripts/bench-h5.sh`,
     `scripts/report.sh`, implicit multi-shard RAM scaling in `emberkv-bench`)
     are fixed with regression tests.
- **Invariants:** INV-2, INV-3, INV-5, INV-6, INV-7, INV-8, INV-9, INV-13,
  INV-14, INV-15, INV-16, INV-22, INV-23, INV-24.
- **Review:** required.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below.
- sim-full: 200000 all
- The H5 measurement has been run and is in the stage close report (threshold: the geometric mean of the throughput ratio over the three workloads A, B, C is not less than 3).
- The H6 measurement has been run and is in the stage close report (threshold: not more than 2 times).
- `docs/reports/final.md` has all five parts of acceptance item 5 of T-9.5 and has passed the review step of acceptance item 7.
- Reviews of T-9.2, T-9.5 are PASS.

## Risks and decisions for the human

- **Unfair comparison.** Each system has its own measurement tools and defaults. Where things cannot be made equal, say so in the report instead of choosing a configuration that favors this store.
- **A `MISSED` hypothesis is a valid result.** The project does not fail when H5 or H6 is `MISSED`; it fails when the report hides that. `MISSED` and `INCONCLUSIVE` do not block closing the stage. Do not change a threshold after seeing the numbers.
- **Consumer drives.** A drive without power loss protection has slow fsync; H6 measures a ratio so it still means something, but the absolute durable write throughput will be low. The report must state the drive type clearly.
- **Names and versions of the comparison systems change over time.** The list in T-9.3 is a proposal made when the package was written; the human finalizes it when the stage opens.

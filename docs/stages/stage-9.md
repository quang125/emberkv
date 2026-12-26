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
  3. Before each measurement: wipe the drive clean (`blkdiscard` or recreate the file system), load the data, then run a warm-up until throughput is stable over 3 consecutive windows. Measure only after that.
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

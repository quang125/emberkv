# Review of Measurement Tools (Post BUG-6)

Scope: `crates/emberkv-bench/src/*.rs`, `scripts/bench.sh` (`h1`, `h2`, `h3`, `h4`, `h7`, `h8`, `cold`), `scripts/bench-h6.sh`, `scripts/soak.sh`, `scripts/report.sh`. Read-only; no builds, tests, servers, or simulator runs executed.

## 1. Check of Commit `1de7400` (BUG-6 Fix)

- **`Rng::stream(seed, n)` (`crates/emberkv-bench/src/workload.rs:21-24`):** PASS. `next_u64` adds `GAMMA` and applies Stafford Mix13 (a bijection on `u64`), putting distinct `(seed, n)` at unrelated orbit positions. Python check across `seed in {0, 1, 2, SEED}` for 64 connections x (10 warm-up windows + 1 measured) = 704 streams: minimum orbit gap is `2^42.3` to `2^45.4` draws.
- **Two callers (`crates/emberkv-bench/src/lib.rs:1987, 2558`):** PASS. In-process warm-up uses `w_seed = Rng::stream(spec.seed ^ WARMUP_SEED_SALT, w_idx).0` and workers use `Rng::stream(ctx.seed, ctx.n)`: no correlation across connections, warm-up windows, or warm-up vs measured phase. (External warm-up in `bench-h6.sh` is separate; see F4.)
- **Record sample, trace replay, per-op draws:** PASS. `RecordTable::for_each_sampled_confirmed` (`record.rs:493`) uses one `Rng(seed ^ 0xD1B5_4A32_D192_ED03)` stream for Knuth Algorithm S; `trace.rs` uses no RNG; per-op draws (`lib.rs:2651-2785, 2875-2893`) advance one splitmix64 stream sequentially (class, opcode, key, TTL) with no correlation.
- **Test (`crates/emberkv-bench/src/workload.rs:619-632`):** PASS (see F10).

## 2. Findings

### F1 [BLOCKER] Open-loop `thread::sleep` timer slack inflates H6 p99
- **Where:** `crates/emberkv-bench/src/lib.rs:2552, 2643-2648, 2799`; impacts `scripts/bench-h6.sh:824`.
- **Input/state:** `Mode::Open` sleeps until `scheduled` via `thread::sleep` without lowering Linux's default `50_000 ns` timer slack (`/proc/self/timerslack_ns`) or spin-waiting the tail, then measures `lat = now - scheduled`. On this Linux host, 200 us sleeps overshoot by p50 +70 us, p99 +222 us. On a PLP NVMe drive with `fsync-floor` fallocate p99 = 40 us and true durable PUT p99 = 60 us (true H6 = 1.50 <= 2.0) at `rate = 50_000`, `conns = 64` (1,280 us period), every op sleeps before sending.
- **Wrong number & direction:** `put_half_max_p99_us` inflates **upward** to ~110-280 us and `H6_ratio` to ~2.75-7.0, falsely failing H6 with no warning.

### F2 [SHOULD FIX] `total_ssd_bytes_written` omits `ssd_bytes_d1` and `ssd_bytes_d2`
- **Where:** `crates/emberkv-bench/src/lib.rs:1653-1662`.
- **Input/state:** Sums only `ssd_bytes_d0`, `ssd_bytes_c`, `ssd_bytes_ckpt`, omitting `ssd_bytes_d1` and `ssd_bytes_d2` (`emberkv-core/src/stats.rs:64-66`). In a durable overwrite `--out` run with deltas `d0=100 MiB`, `d1=60 MiB`, `d2=40 MiB`, `ckpt=20 MiB`, `c=0`:
- **Wrong number & direction:** `warmup_ssd_bytes_written` and `measure_ssd_bytes_written` report `120 MiB` instead of `220 MiB` (wrong **downward**, hiding all cleaner writes). `bench.sh h4` and `report.sh` H4 read `d0/d1/d2/ckpt` directly and are unaffected.

### F3 [SHOULD FIX] `report.sh` defaults missing trace `speed` to 60
- **Where:** `scripts/report.sh:778`; `crates/emberkv-bench/src/lib.rs:277-286`.
- **Input/state:** `emberkv-bench trace` does not emit `speed=`, and `docs/bench/cachelib.md:261-264` redirects its stdout directly to `run-N-trace-summary.txt`. For `--speed 120`, `replayed_s=86400`, `behind_s=60.0` (virtual lag `7200 s` = 8.33% > 5% limit `4320 s`):
- **Wrong number & direction:** `report.sh` substitutes `speed=60`, computing lag `3600 s` (4.17%, wrong **downward**) and silently passes an invalid replay. (At `--speed 30`, lag is overstated **upward** 2x.)

### F4 [SHOULD FIX] `bench-h6.sh` warm-up reuses default seed and restarts embedded store cold
- **Where:** `scripts/bench-h6.sh:449-484`.
- **Input/state:** `run_put_level` invokes separate `mix` commands for warm-up and measurement with no `--seed`, and for `--transport embedded` runs two processes instead of `--warmup-seconds`.
- **Wrong number & direction:** (a) Both phases use default `SEED`, so the measured run's first `WARMUP_SECONDS` overwrites the exact keys warm-up placed in RAM; when `keys * value_size > ram_gb`, this skips cold-key SSD verify reads (**downward** latency bias). (b) With `--transport embedded`, warm-up shuts down and drops RAM before measurement opens cold (**upward** latency bias).

### F5 [SHOULD FIX] H6 lacks duration/op checks; `bench-h6.sh --summarize` checks only last run
- **Where:** `scripts/bench-h6.sh:364, 527-529, 625-627`; `scripts/report.sh:655-680`.
- **Input/state:** (a) Neither script enforces `seconds`/`elapsed_s >= 10` or `ops >= 1000` (unlike H5) or checks achieved Level 3 `ops_per_s` vs `rate`: `--runs 3 --seconds 0.1 --plp yes` yields `validity="bare_metal_ready"` and `MET` from ~50 ops without hitting a checkpoint (**downward** p99 bias). (b) `bench-h6.sh --summarize` overwrites scalar `seen_iters`, `seen_block_size`, `seen_conns_sat` in the loop and ignores `err_full`/`err_corrupt`: if `run-1` used `iters=100` and `run-3` used `100000`, it marks `bare_metal_ready` (caught later by `report.sh`).

### F6 [SHOULD FIX] `soak.sh` `cache_segs` fallback under-reports after `#RESTART`
- **Where:** `scripts/soak.sh:595-605, 645-663, 1354`.
- **Input/state:** `emberkv-core` has no `cseg_used`/`cache_segs` counter, resets `Stats` to 0 on restart, and preserves SSD cache segments across clean shutdown. Resuming `soak.sh` during `mixed_running` with 1,000 cache segments on SSD immediately calls `sample_server`:
- **Wrong number & direction:** `floor(ssd_bytes_c / 1 MiB) - freed = 0 - 0 = 0` (wrong **downward**, further depressed as pre-restart segments expire/evict), causing `soak.sh check` to fail `cache_segs_empty` on a healthy resumed run.

### F7 [NOTE] `pipeline_worker` latency depends on shard ID order
- **Where:** `crates/emberkv-bench/src/lib.rs:2908-2941`; `crates/emberkv-client/src/lib.rs:703-726`.
- **Input/state:** `finish_with` drains replies shard 0..N-1 sequentially. In 8-shard Zipf 0.99 (`--pipeline 256`), if shard 0 is hot (10 ms) and shards 1..7 take 2 ms, shards 1..7 wait behind shard 0.
- **Wrong number & direction:** `p50_us` inflates **upward** (~10 ms vs ~2 ms if shard 7 is hot). Documented in `USAGE`; H7 throughput verdict unaffected.

### F8 [NOTE] YCSB D fixes Zipf `n` at initial `--keys`
- **Where:** `crates/emberkv-bench/src/lib.rs:1917, 2656-2658`.
- **Input/state:** `--workload d --keys 100000 --zipf 0.99` after 50,000 inserts (`published = 150,000`).
- **Wrong number & direction:** Oldest 50,000 keys have probability 0 instead of ~3.4% tail weight, biasing hit rate and throughput slightly **upward**.

### F9 [NOTE] `bench.sh h7` `TIMEFORMAT` parses under ambient `LC_NUMERIC`
- **Where:** `scripts/bench.sh:1119, 1152-1153`.
- **Input/state:** `bench.sh` does not set `LC_ALL=C` globally; under a comma locale (`wall=15,050 user=4,800 sys=1,900`), `LC_ALL=C awk` truncates at `,`.
- **Wrong number & direction:** `gen_cores` drops from `0.45` to `0.33` (**downward** `gen_util`, potentially hiding generator saturation).

### F10 [NOTE] BUG-6 unit test checks only 2,000 draws per stream
- **Where:** `crates/emberkv-bench/src/workload.rs:619-632`.
- **Input/state:** Checks 64 streams x 2,000 draws; would miss a 5,000-step shift or warm-up/worker seeding overlap. Checking orbit distance `(s2 - s1) * GAMMA^-1` directly would catch any short shift.

## 3. Checked and Found Right

- **`Zipf` (`workload.rs:73-145`) & `Scramble` (`workload.rs:154-187`):** Exact Hormann-Derflinger 1996 rejection-inversion (verified `near` squeeze and endpoints in Python for `theta` 0.001..20.0); 4-round Feistel + cycle walking is a true bijection on `0..n`.
- **`Histogram` (`hist.rs`):** Log-linear 128 sub-bins/octave (1 us..100 s, <= 0.4% error); `known_percentile` returns `None` (`INCONCLUSIVE`) above 100 s.
- **`fsync_floor.rs`:** `O_CREAT|O_EXCL`, `fallocate` + `sync_all`, `O_DIRECT`, distinct block headers stamped before `t0`, separate `fallocate`/`overwrite` passes.
- **`bench.sh` (`h1`, `cold`, `h2`/`h3`, `h4`, `h7`, `h8`):** Exact counter deltas, `h4_settle` quiet-period check before/after overwrite, `h7` per-shard `/proc` CPU saturation gate (`limit=server`), `h8` `/proc/uptime` timing and checkpoint/replay checks.
- **`soak.sh` `check` & `report.sh` (H1-H5, H7, H8):** Exact rational arithmetic in `report.sh`, paired H5 config/RAM/mount checks, strict `full_ssd`, RSS, and `verify` checks in `soak.sh`.

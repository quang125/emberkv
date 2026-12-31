# Commands and client

This page documents every command-line program, every flag, the Rust client library (`emberkv-client`), and the simulation and measurement scripts currently in the repository.

No official performance measurement exists yet; the examples below show valid commands and output formats only (see [Measurements](measurements.md) and `docs/reports/`).

## Limits to know first

- **No durable-class cleaner yet (stage 7).** Overwritten and deleted durable records are not reclaimed yet. A store of durable data grows until free segments reach the durable reserve and then refuses durable writes with `ERR_FULL`.
- **Loopback only, no auth or TLS.** `emberkv-server` always binds `127.0.0.1` and has no authentication or encryption.
- **Stages 6 to 9 are open.** Multi-shard server, routing client, clean stop, `mix`/`ycsb --threads`, `scripts/bench.sh h7` and `scripts/bench.sh h8` are built; full H7/H8 measurements, the stage 7 cleaner (`scripts/bench.sh h4`, `cleaner`/`all` sim scenarios), `emberkv-bench fsync-floor`, `scripts/bench-env.sh`, and stage 9 comparison runbooks are not done yet.
- **Embedded `--dir` is single-shard only.** `emberkv-bench --embedded --dir <path>` currently rejects stores with more than one shard; `--embedded --ram-only` supports multiple `--shards`, and `emberkv-server run --dir` supports 1 to 1,000 shards.
- **Linux kernel 6.1+ required.** `emberkv-server` and `emberkv-bench --embedded --dir` use `io_uring` and `O_DIRECT`.

## Building

```sh
cargo build --release
```

This builds `target/release/emberkv-server`, `target/release/emberkv-bench`, and `target/release/emberkv-sim`.

## `emberkv-server`

Exit codes: `0` on clean stop or successful `format`, `1` on runtime failure (busy lock, busy port, corrupt store, fatal I/O error), `2` on bad arguments.

Usage (`USAGE` in `crates/emberkv-server/src/lib.rs`):

```text
usage: emberkv-server run --ram-only --port <base port> --ram-gb <gib> --max-keys <keys> [--hash-seed <seed>]
       emberkv-server run --dir <dir> --port <base port> --ram-gb <gib> [--pin] [--allow-buffered] [--ckpt-d0-mb <n>] [--ckpt-interval-s <n>]
       emberkv-server format --dir <dir> --shards <n> --shard-gb <gib> --max-keys <keys per shard> [--force]
```

Note: `--wall-scale <k>` (both `run` modes) and `--no-ttl-classes` (`run --dir`) are also accepted by the parser; they are omitted from the short usage line because they exist for measurements only.

### `emberkv-server format`

Creates `shard-000.dat` through `shard-<n-1>.dat` (mode `0600`) with a shared random `store_id` and `hash_seed`, preallocates space with `fallocate`, writes both superblock copies, and syncs each file and the directory.

| Flag | Required | Meaning |
|---|---|---|
| `--dir <dir>` | yes | Directory for the shard files (created if missing) |
| `--shards <n>` | yes | Number of shards, `1` to `1000` |
| `--shard-gb <gib>` | yes | Size of **each** shard file in GiB (fractional allowed; at least 1 MiB, at most 4,194,304 segments) |
| `--max-keys <k>` | yes | Key capacity **per shard** (at least 1; sets `nbuckets = ceil(k / 7)`) |
| `--force` | no | Lock and delete any existing `shard-*.dat` files before creating the new store |

Example (prints `emberkv-server: format done: <dir>` on success; re-formatting the same directory requires `--force`):

```sh
target/release/emberkv-server format --dir target/doc-demo-2 --shards 2 --shard-gb 0.0625 --max-keys 10000
target/release/emberkv-server format --dir target/doc-demo-2 --shards 2 --shard-gb 0.0625 --max-keys 10000 --force
```

### `emberkv-server run --ram-only`

Runs a single-shard, cache-only server in RAM with no files. Durable-class requests receive `ERR_BAD_REQUEST`.

| Flag | Required | Meaning |
|---|---|---|
| `--ram-only` | yes | Run in RAM only (always 1 shard) |
| `--port <port>` | yes | TCP port on `127.0.0.1` (`1..=65535`) |
| `--ram-gb <gib>` | yes | RAM for record images in GiB (fractional allowed; at least 8 MiB / `RAM_SEGS_MIN = 8` segments) |
| `--max-keys <k>` | yes | Key capacity of the hash index (`>= 1`) |
| `--hash-seed <u64>` | no | Hash seed, default `0` |
| `--wall-scale <k>` | no | Advance wall clock `k` times faster (`>= 1`, default `1`; measurement only) |

Flags `--dir`, `--pin`, `--allow-buffered`, `--no-ttl-classes`, `--ckpt-d0-mb`, and `--ckpt-interval-s` are rejected with `--ram-only`.

Example:

```sh
target/release/emberkv-server run --ram-only --port 17200 --ram-gb 0.0625 --max-keys 10000 --hash-seed 42 --wall-scale 1
```

### `emberkv-server run --dir`

Opens, exclusively locks and validates every `shard-*.dat` file in `--dir`, then spawns one thread and one `io_uring` ring per shard. Shard `i` listens on `127.0.0.1:(port + i)`. Busy locks and busy ports are retried for up to 5 seconds (`RETRY_FOR`).

| Flag | Required | Meaning |
|---|---|---|
| `--dir <dir>` | yes | Directory created by `emberkv-server format` |
| `--port <base port>` | yes | Port of shard 0; shard `i` binds `port + i` (must fit in `1..=65535`) |
| `--ram-gb <gib>` | yes | Total RAM for record images across the **whole store**, split equally across shards (each shard needs at least 32 MiB / `RAM_SEGS_MIN_SSD = 32` segments) |
| `--pin` | no | Pin shard `i` to the `i`-th CPU core allowed for the process (fails if shards > allowed cores) |
| `--allow-buffered` | no | Fall back to buffered I/O if the file system rejects `O_DIRECT` with `EINVAL` |
| `--ckpt-d0-mb <n>` | no | Trigger a checkpoint after `n` MiB of `D0` writes (`>= 1`; default `2048` MiB / `CKPT_D0_BYTES`) |
| `--ckpt-interval-s <n>` | no | Trigger a checkpoint after `n` seconds when `D0` has new writes (`>= 1`; default `600` s / `CKPT_MAX_INTERVAL_S`) |
| `--no-ttl-classes` | no | Admit all SSD cache records into class `C7` (measurement only) |
| `--wall-scale <k>` | no | Advance wall clock `k` times faster (`>= 1`, default `1`; measurement only; do not reuse the store afterwards) |

Flags `--max-keys` and `--hash-seed` are rejected with `--dir` because those values come from the superblock.

Example:

```sh
target/release/emberkv-server run --dir target/doc-demo-2 --port 17210 --ram-gb 0.125 --pin --ckpt-d0-mb 1 --ckpt-interval-s 60
```

### Stopping and restarting

- **First `SIGINT` or `SIGTERM`:** every shard rejects new requests with `ERR_SHUTTING_DOWN`, finishes in-flight requests, commits pending durable writes, flushes open cache buffers to SSD, writes a clean checkpoint (`clean = 1`, `has_cache = 1`), and exits with code `0`.
- **Second `SIGINT` or `SIGTERM`:** exits immediately with code `128 + signal` without waiting for remaining shards. Shards that finished restart warm; unfinished shards recover via the crash path.
- **Fatal shard error:** if any shard hits a fatal I/O error or panic, the whole process prints `emberkv-server: shard <id>: <reason>` to stderr and exits with code `1` immediately.
- **Warm start vs crash recovery:** restarting after a clean stop loads the checkpoint and keeps SSD cache slots warm (`recover_replayed=0`). Restarting after a crash loads the latest checkpoint, drops cache slots, and replays `D0` from the checkpoint's replay point.

## `emberkv-bench`

Exit codes: `0` on success, `1` on runtime failure, `2` on bad arguments.

Usage (`USAGE` in `crates/emberkv-bench/src/lib.rs`):

```text
usage:
  emberkv-bench fill --port <base port> [--host <host>] --keys <n> --key-size <bytes> --value-size <bytes> [--class cache|durable]
  emberkv-bench stats --port <base port> [--host <host>] [--shard <id|all>]
  emberkv-bench mix  (--port <base port> [--host <host>] | --embedded [--ram-gb <gib>] [--shards <n>] [--max-keys <n>] [--hash-seed <s>] [--ram-only | --dir <path>] [--no-prefill])
                     --keys <n> --get-pct <0..100> --seconds <s> (--conns <c> | --threads <t>) --zipf <theta>
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>]
                     [--class cache|durable | --durable-pct <0..100>]
                     [--ttl <0|none|s|min..max|t:w,...>]
                     [--mode closed|open] [--rate <ops/s>]
                     [--pin-cores <c1,c2,...|a-b>] [--per-shard]
                     [--seed <u64>] [--out <path>]
  emberkv-bench ycsb --workload <a|b|c|d|f>
                     (--port <base port> [--host <host>] | --embedded [--ram-gb <gib>] [--shards <n>] [--max-keys <n>] [--hash-seed <s>] [--ram-only | --dir <path>] [--no-prefill])
                     --keys <n> --seconds <s> (--conns <c> | --threads <t>) [--zipf <theta, default 0.99>]
                     [--key-size <bytes, default 16>] [--value-size <bytes, default 16>]
                     [--class cache|durable | --durable-pct <0..100>]
                     [--ttl <0|none|s|min..max|t:w,...>]
                     [--mode closed|open] [--rate <ops/s>]
                     [--pin-cores <c1,c2,...|a-b>] [--per-shard]
                     [--seed <u64>] [--out <path>]
  emberkv-bench trace --file <path> --port <base port> [--host <host>]
                      [--speed <factor, default 1.0>] [--max-seconds <s, default 86400; 0=all>]
```

Key limits: `--key-size` is `1..=255` (and wide enough for decimal digits of `--keys - 1`), `--value-size` is `0..=8192`. `--host` defaults to `127.0.0.1`.

### `emberkv-bench fill`

Loads keys `0..keys` in pipelined batches of 512 using the routing client and prints `filled=<n>`.

```sh
target/release/emberkv-bench fill --port 17210 --keys 2000 --key-size 16 --value-size 512 --class durable
```

### `emberkv-bench stats`

Prints the 50 `name=value` counters (`crates/emberkv-core/src/stats.rs`, in the order of `docs/architecture.md` section 19), including checkpoint and recovery fields (`ckpt_count`, `ckpt_aborted`, `recover_replayed`, `recover_verify_reads`, `recover_ckpt_us`, `recover_replay_us`, `recover_total_us`).

Without `--shard`, prints shard 0. With `--shard <id>`, prints that shard. With `--shard all`, prints every shard under `[shard=<id>]` headers.

```sh
target/release/emberkv-bench stats --port 17210
target/release/emberkv-bench stats --port 17210 --shard all
```

### `emberkv-bench mix`

Runs a GET/PUT workload over TCP or in-process (`--embedded`) and prints `ops_per_s=<n>`, `p50_us=<us>`, `p99_us=<us>`, `p999_us=<us>` (plus `shard_<i>_ops_per_s=<n>` for each shard when `--per-shard` is set).

| Flag | Meaning |
|---|---|
| `--port <p>` `[--host <h>]` | Connect over TCP to `h:p` (base port of shard 0) |
| `--embedded` | Run `Shard` threads in-process without TCP (incompatible with `--host`/`--port`) |
| `--ram-only` / `--dir <path>` | Embedded mode backend: RAM-only (default; cache class only) or formatted store directory (1 shard only) |
| `--ram-gb`, `--shards`, `--max-keys`, `--hash-seed` | Embedded settings (`--shards`, `--max-keys`, `--hash-seed` are refused with `--dir`, which reads them from the superblock) |
| `--no-prefill` | Embedded mode: skip loading `0..keys` before measuring |
| `--keys <n>` | Key space size (`>= 1`) |
| `--get-pct <0..100>` | Percentage of GET operations (`mix` only) |
| `--seconds <s>` | Run duration (`> 0`, up to `1e6`) |
| `--conns <c>` \| `--threads <t>` | Concurrent worker threads (`1..=4096`; mutually exclusive); each worker keeps its own `Client` connected to every shard |
| `--zipf <theta>` | Key skew (`0` = uniform, `0.99` = hot-key skew) |
| `--key-size`, `--value-size` | Key and value sizes in bytes (default `16` each) |
| `--class cache\|durable` | Single key class (default `cache`; mutually exclusive with `--durable-pct`) |
| `--durable-pct <0..100>` | Percentage of operations sent to the durable class |
| `--ttl <spec>` | PUT TTL in seconds: `0` or `none`, fixed `<s>`, uniform `<min>..<max>`, or weighted `<t1>:<w1>,<t2>:<w2>` |
| `--mode closed\|open` | Closed loop (default) or open loop (requires `--rate`) |
| `--rate <ops/s>` | Arrival rate in ops/s (`1e-6..=1e9`; implies `--mode open`; latency measured from scheduled send time) |
| `--pin-cores <c1,c2,...\|a-b>` | Pin worker threads round-robin to the listed CPU core IDs or ranges (up to 4,096 cores) |
| `--per-shard` | Print per-shard `shard_<i>_ops_per_s=<n>` lines to stdout |
| `--seed <u64>` | RNG seed for reproducible workloads |
| `--out <path>` | Write `[params]`, `[result]` (including cache/durable hit rates), `[per_shard]`, `[stats_before:shard=i]` and `[stats_after:shard=i]` for every shard |

Example (open-loop, mixed classes, TTL range, per-shard rates, `--out` report, multi-shard TCP store):

```sh
target/release/emberkv-bench mix --port 17210 --keys 2000 --get-pct 80 --seconds 2 --threads 4 \
  --zipf 0.99 --key-size 16 --value-size 512 --durable-pct 50 --ttl 600..3600 \
  --mode open --rate 1000 --per-shard --seed 7 --out target/doc-out.txt
```

Example (embedded file-backed, 1-shard store):

```sh
target/release/emberkv-bench mix --embedded --dir target/doc-demo-1 --ram-gb 0.0625 \
  --keys 500 --get-pct 80 --seconds 1 --conns 2 --zipf 0.99 \
  --key-size 16 --value-size 64 --class durable --no-prefill
```

### `emberkv-bench ycsb`

Runs YCSB workloads: `a` (50% GET / 50% overwrite), `b` (95% GET / 5% overwrite), `c` (100% GET), `d` (95% latest-biased GET / 5% insert), `f` (50% GET / 50% read-modify-write as GET then PUT). Workload `e` is rejected because range scans are not supported. Accepts the same target, worker (`--conns` or `--threads`), class, TTL, pacing, `--pin-cores`, `--per-shard`, seed and `--out` flags as `mix`; `--zipf` defaults to `0.99`.

Example (embedded RAM-only, 2 shards):

```sh
target/release/emberkv-bench ycsb --workload c --embedded --ram-only --shards 2 \
  --ram-gb 0.125 --max-keys 2000 --hash-seed 7 --keys 1000 --seconds 1 --threads 2 --zipf 0.99
```

### `emberkv-bench trace`

Streams an uncompressed 7-column Twitter cache-trace CSV (`timestamp,key,key_size,value_size,client_id,operation,ttl`) to the cache class in pipelined batches of 256. Maps `get`/`gets`, `set`, and `delete`; skips malformed, oversized or unsupported operations. Prints `total`, `sent`, `skipped`, `skipped_pct`, and `err_full`.

| Flag | Required | Meaning |
|---|---|---|
| `--file <path>` | yes | Path to uncompressed CSV trace |
| `--port <base port>` | yes | Base TCP port of shard 0 |
| `--host <host>` | no | Hostname or IP (default `127.0.0.1`) |
| `--speed <factor>` | no | Timestamp speedup factor (`> 0`, default `1.0`) |
| `--max-seconds <s>` | no | Virtual trace time limit in seconds (default `86400`; `0` = whole file) |

Example:

```sh
target/release/emberkv-bench trace --file target/doc-trace.csv --port 17200 --speed 10 --max-seconds 60
```

## `emberkv-client` (Rust library)

`emberkv-client` is a synchronous Rust library crate (`crates/emberkv-client`) with no command-line binary.

- `Client::connect(host, port_base)` connects to `host:port_base`, sends `HELLO` to learn `nshards` and `hash_seed`, verifies `proto_ver`, `key_max`, `val_max` and `shard_id == 0`, then opens one TCP connection to each remaining shard (`port_base + 1` .. `port_base + nshards - 1`) and verifies every shard agrees on `nshards`, `hash_seed` and its own `shard_id`.
- Every keyed call (`get`, `put`, `delete`, and `Pipeline` methods) hashes `(hash_seed, class, key)` with `emberkv_hash::KeyHash::shard(nshards)` and sends directly to the owning shard. `Client::nshards()` and `Client::shard_for(class, key)` expose the shard count and routing function.
- `Pipeline::finish()` sends queued requests per shard and returns replies in the exact order they were queued, regardless of shard completion order. Keep each pipeline batch below `CONN_PENDING_MAX` (`1024`) per shard.
- If a connection encounters a framing error, unexpected `req_id`, unsolicited trailing bytes, or I/O error, that connection is marked broken and refuses further use; open a new `Client` to reconnect.

Public types and methods (`crates/emberkv-client/src/lib.rs`):

```rust
use emberkv_client::{Class, Client, Reply, Status};

let mut client = Client::connect("127.0.0.1", 17210)?;

// Single operations: io::Result<Result<..., Status>>
client.put(Class::Durable, b"session:1", b"alice", 3600)??;
let val: Option<Vec<u8>> = client.get(Class::Durable, b"session:1")??;
client.delete(Class::Durable, b"session:1")??;

// Per-shard STATS text (0..client.nshards())
let shard0_stats: String = client.stats(0)?;

// Multi-shard pipeline (replies match queued order)
let mut pipe = client.pipeline();
pipe.put(Class::Cache, b"k1", b"v1", 600);
pipe.put(Class::Durable, b"k2", b"v2", 0);
pipe.get(Class::Cache, b"k1");
let replies: Vec<Reply> = pipe.finish()?;
assert_eq!(replies[2].status, Status::Ok);
assert_eq!(replies[2].payload, b"v1");
```

## `emberkv-sim` and scripts

### `emberkv-sim`

Usage (`USAGE` in `crates/emberkv-sim/src/cli.rs`):

```text
usage: emberkv-sim --seed <n> [--steps <steps>] [--scenario <name>]
       emberkv-sim --seeds <a>..<b> [--scenario <name>] [--jobs <n>]
       emberkv-sim --regressions
```

There are 13 scenarios (`SCENARIOS` in `crates/emberkv-sim/src/scenario.rs`):

- **7 shard scenarios:** `ckpt` (default), `cache-ssd`, `cache-ram`, `durable-basic`, `cold-read`, `burst`, `burst-fast`.
- **6 stage-1 toy scenarios:** `toy`, `toy-StaleRead`, `toy-WrongKey`, `toy-AckBeforeSync`, `toy-IgnoreTtl`, `toy-NonDeterministic`.

The stage-7 scenarios (`cleaner` and `all`) are not added yet.

On success, `emberkv-sim` prints `durable puts ok: <a>, after a reopen: <b>` followed by `PASS <count>` (exit code `0`). Examples:

```sh
target/release/emberkv-sim --seed 0 --scenario ckpt
target/release/emberkv-sim --seeds 0..200 --scenario ckpt --jobs 4
target/release/emberkv-sim --regressions
```

### `scripts/bench.sh`

Usage (`scripts/bench.sh`):

```text
usage: scripts/bench.sh h1|cold|h2|h3|h7|h8
```

Subcommands currently implemented:

- `h1`: fills a `--ram-only` store (`H1_KEYS`, default `10000000`; `H1_RAM_GB`, default `4`) and prints `index_used_slots`, `index_bytes`, and `H1 = index_bytes / index_used_slots`.
- `cold`: fills a durable store (`COLD_KEYS`, default `160000`; `COLD_SECONDS`, default `30`; `COLD_WARMUP_SECONDS`, default `5`; `COLD_CONNS`, default `16`; optional `BENCH_BIN_DIR`) and prints `ram_hit` and `reads_per_cold_get`.
- `h2` / `h3`: replays an external uncompressed Twitter cache-trace CSV (`TRACE_FILE` required; `TRACE_SPEED`, default `60`; `TRACE_SECONDS`, default `86400`; `TRACE_RAM_GB`, default `1`; `TRACE_SSD_GB`, default `8`; `TRACE_MAX_KEYS`, default `4000000`) with TTL classes on and with `--no-ttl-classes`. Without `TRACE_FILE`, prints `H2=INCONCLUSIVE reason=...` (or `H3=INCONCLUSIVE`) and exits with code `3`.
- `h7`: formats and runs 8 shards (plus 4 shards when physical cores < 16, and 1 shard when physical cores >= 8) with cache data in RAM and 95% GET under uniform (`--zipf 0`) and skewed (`--zipf 0.99`) load, pinning server shards and generator threads to separate physical cores when available. Prints throughput, latency, per-shard Zipf rates, bottleneck shard, `H7_RATIO`, `H7_PCT`, and 8-vs-1 uniform scaling. Variables: `H7_KEYS` (default `100000`), `H7_KEY_SIZE` (`16`), `H7_VALUE_SIZE` (`16`), `H7_SECONDS` (`15`), `H7_WARMUP_SECONDS` (`2`), `H7_THREADS` (`32`), `H7_RAM_GB` (`1`), `H7_SHARD_GB` (`0.0625`), `H7_DIR` (`target/`), `H7_READY_TIMEOUT_S` (`60`), `H7_ALLOW_BUFFERED` (`0`), `H7_OUT_DIR` (unset), `BENCH_BIN_DIR` (unset).
- `h8`: formats a store, fills durable 1 KiB records (`H8_GB`, default `80`; `H8_ROUNDS`, default `10`; `H8_RAM_GB`, default `4`; `H8_DIR`, default `target/`; `H8_SEED`; `H8_KILL_MIN_S`, default `5`; `H8_KILL_MAX_S`, default `30`; `H8_WRITE_MBS`, default `300`; `H8_READY_TIMEOUT_S`, default `600`; optional `H8_CKPT_D0_MB`, `H8_CKPT_INTERVAL_S`), runs a 50/50 Zipf 0.99 load with 64 connections, sends `kill -9`, restarts and times recovery until `STATS` succeeds, printing per-round lines, `H8_MEDIAN_S`, `H8_MAX_S`, and `CKPT_PER_D0`.

Example invocations:

```sh
scripts/bench.sh h1
scripts/bench.sh cold
TRACE_FILE=<path-to-csv> scripts/bench.sh h2
TRACE_FILE=<path-to-csv> scripts/bench.sh h3
scripts/bench.sh h7
scripts/bench.sh h8
```

Subcommand `h4` (stage 7), `emberkv-bench fsync-floor` (H6, stage 9), `scripts/bench-env.sh`, and stage 9 comparison runbooks are not in the repository yet.

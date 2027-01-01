# Redis and the three-way in-memory comparison (T-9.8)

`scripts/bench-compare-ram.sh` compares emberkv, Redis `8.12.2` and Valkey
`9.2.2` as in-memory caches over loopback TCP. Valkey is described in
[valkey.md](valkey.md). No results are recorded here.

## Build (outside the repo, rule R5)

```bash
git clone --depth 1 --branch 8.12.2 https://github.com/redis/redis ~/src/redis
git clone --depth 1 --branch 9.2.2 https://github.com/valkey-io/valkey ~/src/valkey
make -C ~/src/redis -j"$(nproc)"
make -C ~/src/valkey -j"$(nproc)"
CARGO_BUILD_JOBS=4 cargo build --release -p emberkv-server -p emberkv-bench
```

- Commits: Redis `048c952b2e2625af56ed152431a18556804a322d`, Valkey
  `c949477343c6fcdd984530d905f8b73f35951da8`.
- A plain `make` of the Redis git checkout builds the core server without the
  bundled modules. The comparison uses only `GET` and `SET`.
- License: Redis 8 is offered under RSALv2, SSPLv1 or AGPLv3
  (`LICENSE.txt`); Valkey is BSD-3-Clause (`COPYING`).

## Run

```bash
export REDIS_SERVER=~/src/redis/src/redis-server
export VALKEY_SERVER=~/src/valkey/src/valkey-server
scripts/bench-compare-ram.sh plan                  # prints every command
scripts/bench-compare-ram.sh run --out <dir> --server-cores 0-3 --gen-cores 4-7
scripts/bench-compare-ram.sh table --out <dir>
```

Choose the core lists from `lscpu -e`: two logical CPUs of one physical core
are not independent. The script writes the sibling lists of the chosen CPUs to
`cpu-topology.txt`.

`--out` holds `matrix.txt` (execution order), `params.txt`, `versions.txt`,
`env.json` (`scripts/bench-env.sh`), and per run `commands.txt`, `report.txt`
(raw), `server.log`, `fill.log`, `mix.log`, the server state after the load and
after the run, `rss.txt` and `result.tsv`.

## Server configuration

Redis and Valkey get the same command line:

| Directive | Value | Default in the source | Reason |
|---|---|---|---|
| `save` | `""` | snapshot rules set | no RDB snapshots |
| `appendonly` | `no` | `no` | no log |
| `maxmemory` | `--memory-mb` | `0` (no limit) | same budget as emberkv `--ram-gb` |
| `maxmemory-policy` | `allkeys-lru` | `noeviction` | cache behaviour |
| `io-threads` | `1` or `--threads` | `1` | see below |
| `bind`, `port` | `127.0.0.1`, `--base-port` | port `6379` | loopback only |
| `daemonize`, `dir` | `no`, temporary directory | | the script owns the PID |

| Config | emberkv | Redis and Valkey | Pinned to |
|---|---|---|---|
| single | `run --ram-only` | `io-threads 1` | first server core |
| multi | `format --shards N`, `run --dir --pin` | `io-threads N` | all server cores |

## Fairness rules the script applies

- One load generator (`emberkv-bench`) for all systems, `--proto resp` for
  Redis and Valkey: same keys, values, random streams, connections, pipeline
  depth, Zipf sampler, value check and latency histogram.
- Same server cores; generator on other cores; one server at a time.
- The order of the systems rotates per run.
- A fresh server and a full load for every run; warm-up before the window.
- The memory budget is at least twice the data size.
- A run is `FAILED` if the key count differs from `--keys` after the load or
  after the window (`DBSIZE`; `index_used_slots` for emberkv), if a key was
  evicted or left RAM, or if there is a miss or an error.
- RSS is read from `/proc/<pid>/status` after the load.

## What is not equivalent

1. **Threads.** Redis and Valkey execute commands on one thread. `io-threads`
   (which counts the main thread) moves socket reads, writes and parsing to
   other threads. Valkey starts with only the main thread active and adds
   IO threads according to load (`src/io_threads.c`). emberkv shards execute
   commands in parallel, each on its own part of the keys.
2. **emberkv multi is not `--ram-only`.** RAM-only mode has one shard. The
   multi config uses the store with a file per shard and cache-class keys; a
   run in which a record goes to the SSD is `FAILED`. The store still writes
   superblocks and checkpoints.
3. **Memory budget.** `maxmemory` covers keys, values and server overhead.
   emberkv `--ram-gb` covers record segments; the index comes on top. Compare
   RSS, not the budget.
4. **Overwrites.** emberkv appends a new record for every `SET` and reclaims
   the oldest segment first. A live record that was not read since it was
   written can leave RAM when its segment is reclaimed, even if the live data
   is much smaller than the budget. Redis and Valkey free the old value. Write
   heavy runs of emberkv can therefore be `FAILED` on the key count; a larger
   `--memory-mb` or a shorter `--seconds` changes that, and both must be the
   same for all three systems.
5. **Protocol.** emberkv uses its binary protocol (`docs/protocol.md`), Redis
   and Valkey use RESP2.
6. **RSS per key** is the whole process divided by the number of keys. It
   includes fixed allocations, which weigh more with few keys.
7. **Loopback only.** Client and server share one machine.

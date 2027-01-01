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
scripts/bench-compare-ram.sh plan                  # every command and an estimate
scripts/bench-compare-ram.sh run --out <dir>       # again on <dir>: resumes
scripts/bench-compare-ram.sh table --out <dir>
```

The default machine has 16 physical cores (32 vCPU). Without `--server-cores`
and `--gen-cores` the script reads `lscpu`: the server gets one logical CPU of
each of `--threads` physical cores, the generator every logical CPU of the other
cores, both on one NUMA node when it has enough cores. No physical core is
shared. With fewer than twice `--threads` physical cores the script refuses.
The choice is written to `params.txt` and `cpu-topology.txt`.

Default matrix: 1M keys, values 100 B and 1 KB, GET 100, 95 and 0 percent, Zipf
0.99, pipeline 1 and 16, single and multi, 3 runs of 3 s warm-up and 10 s
window; uniform keys only for GET 100 percent with 1 KB. These are 252 runs.
`plan` estimates the duration from the load times seen on a small VM
(`FILL_*` in the script): about 79 minutes for the defaults. It is an
estimate, not a measurement.

A resumed `run` needs the same parameters and binaries. It skips every run that
has a `result.tsv`, failed ones included; delete that file to repeat a run.

`--out` holds `matrix.txt` (execution order), `params.txt`, `versions.txt`,
`env.json` (`scripts/bench-env.sh`), and per run `commands.txt`, `report.txt`
(raw), `server.log`, `fill.log`, `warmup.log`, `mix.log`, the server state after the load and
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
- A run is `FAILED` on an error, a dead server or an incomplete load.
- Lost keys and misses are results. The table shows the keys kept after the load
  and after the window (`DBSIZE`; `index_used_slots` for emberkv), the GET hit
  ratio of the window and the evicted or dropped keys. A row below 100 percent
  has a footnote: a miss transfers no value, so its throughput is not directly
  comparable.
- RSS is read from `/proc/<pid>/status` after the load and divided by the keys
  stored then.

## What is not equivalent

1. **Threads.** Redis and Valkey execute commands on one thread. `io-threads`
   (which counts the main thread) moves socket reads, writes and parsing to
   other threads. Valkey starts with only the main thread active and adds
   IO threads according to load (`src/io_threads.c`). emberkv shards execute
   commands in parallel, each on its own part of the keys.
2. **emberkv multi is not `--ram-only`.** RAM-only mode has one shard. The
   multi config uses the store with a file per shard and cache-class keys. A
   row in which a record went to the SSD has a footnote. The store still writes
   superblocks and checkpoints.
3. **Memory budget.** `maxmemory` covers keys, values and server overhead.
   emberkv `--ram-gb` covers record segments; the index comes on top. Compare
   RSS, not the budget.
4. **Overwrites: a known weakness of emberkv.** See the next section.
5. **Protocol.** emberkv uses its binary protocol (`docs/protocol.md`), Redis
   and Valkey use RESP2.
6. **RSS per key** is the whole process divided by the number of keys. It
   includes fixed allocations, which weigh more with few keys.
7. **Loopback only.** Client and server share one machine.

## Known weakness: emberkv loses live keys under heavy overwrite

Seen in `--ram-only` runs with only `SET` on 1 KB values: emberkv kept fewer
keys than were loaded, with a budget several times the data size. Redis and
Valkey kept all of them.

Why (`docs/architecture.md` section 8):

- A record is never changed in place. Every `SET` appends a new copy to the
  open RAM segment. The old copy is dead space that cannot be used again yet.
- Memory comes back only by evicting a whole segment, oldest first.
- A live record in the evicted segment is copied on only if it was read at
  least twice since it was written. Otherwise it is dropped. Without SSD there
  is no other place for it.

So a key that was written once and then not read or overwritten disappears when
its turn comes, although much of the memory around it held dead copies of other
keys. The more writes per live key and the fewer reads, the more keys are lost.
A later `GET` of such a key is a miss.

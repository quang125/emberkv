# Measurements

The design makes eight claims that can be measured. Each has a threshold written down before the measurement, and the result is published as `MET`, `MISSED` or `INCONCLUSIVE`. A missed threshold is not adjusted afterwards.

No official performance measurement exists yet. Stages 6 to 9 are open; only the H1 memory count (`docs/reports/stage-2-close.md`) and the exact cold-read count (`docs/reports/stage-4-close.md`) have published numbers so far.

*Write amplification* is the number of bytes written to the SSD for each byte the client sent. *p99* is the time within which 99% of the requests finish.

| ID | Claim | Threshold | Result | Source |
|---|---|---|---|---|
| H1 | Index RAM per key | at most 13 bytes | **MET**, 12.8665 bytes with 10,000,000 keys (`index_bytes=128665344`, `index_used_slots=10000000`) | `docs/reports/stage-2-close.md` (WSL2 guest; memory count does not depend on disk speed) |
| H2 | SSD bytes written per client byte, cache class | at most 0.6 | **INCONCLUSIVE**, script ready (`scripts/bench.sh h2`), no public trace replayed yet | `docs/reports/stage-5-close.md` |
| H3 | Cache space reclaimed by expiry instead of eviction | at least 70% | **INCONCLUSIVE**, script ready (`scripts/bench.sh h3`), no public trace replayed yet | `docs/reports/stage-5-close.md` |
| H4 | Write amplification of the durable class at 75% full | at most 2 | not built yet (requires stage 7 cleaner) | `docs/stages/stage-7.md` |
| H5 | Throughput against RocksDB, data ten times RAM | at least 3 times | not measured yet (stage 9 comparison campaign) | `docs/stages/stage-9.md` |
| H6 | p99 of a durable write against a bare sync | at most 2 times | not measured yet (stage 9 comparison campaign) | `docs/stages/stage-9.md` |
| H7 | Throughput under skew, 8 shards | at least 80% of uniform | not measured yet; script ready (`scripts/bench.sh h7`) and report skeleton exists | `docs/reports/h7.md`, `scripts/bench.sh` |
| H8 | Recovery after a crash with 80 GB | at most 10 seconds | not measured yet; script ready (`scripts/bench.sh h8`), full 80 GB measurement open (T-6.6 part B) | `docs/stages/stage-6.md`, `scripts/bench.sh` |

## Reads per cold key

With ten times more durable data than RAM (160,000 durable keys of 4 KiB over 64 MiB of RAM segments, Zipf 0.99, measured on a WSL2 guest), a GET of a key that is not in RAM cost **1.0000 reads** of the SSD (`gets=401185`, `cold_gets=100724`, `ram_hit=0.7489`, `read_retries=0`, source: `docs/reports/stage-4-close.md`). Counts are exact; latency and throughput on a WSL2 guest say nothing about a real SSD.

## Stage-2 WSL2 loopback note

In `docs/reports/stage-2-close.md` (RAM only, one shard, 16 connections, 90% reads, Zipf 0.99, on a WSL2 guest), `emberkv-bench mix` reached 33,226 operations per second (p50 461.8 microseconds, p99 755.7 microseconds, p999 1069.1 microseconds), below the 100,000 milestone. A minimal single-thread echo server on the same WSL2 guest reached 34,675 operations per second right afterwards, showing that WSL2 TCP loopback was the bottleneck rather than the store; batched `fill` sent 1,000,000 PUTs in 2.47 seconds (about 400,000 commands per second). None of these are real hardware numbers; throughput and latency will be measured on native Linux.

## Measurement scripts available today

`scripts/bench.sh` provides six subcommands (`h1`, `cold`, `h2`, `h3`, `h7`, `h8`):

```sh
scripts/bench.sh h1
scripts/bench.sh cold
TRACE_FILE=<path-to-csv> scripts/bench.sh h2
TRACE_FILE=<path-to-csv> scripts/bench.sh h3
scripts/bench.sh h7
scripts/bench.sh h8
```

`scripts/bench.sh h4` (stage 7), `emberkv-bench fsync-floor` (H6, stage 9), `scripts/bench-env.sh`, and the comparison runbooks for H5 and H6 (stage 9) are not in the repository yet. See [Commands and client](usage.md) for all environment variables and flags.

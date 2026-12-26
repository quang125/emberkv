# Measurements

The design makes eight claims that can be measured. Each has a threshold written down before the measurement, and the result is published as `MET`, `MISSED` or `INCONCLUSIVE`. A missed threshold is not adjusted afterwards.

*Write amplification* is the number of bytes written to the SSD for each byte the client sent. *p99* is the time within which 99% of the requests finish.

| ID | Claim | Threshold | Result |
|---|---|---|---|
| H1 | Index RAM per key | at most 13 bytes | **MET**, 12.87 bytes with 10 million keys |
| H2 | SSD bytes written per client byte, cache class | at most 0.6 | **INCONCLUSIVE**, no public trace replayed yet |
| H3 | Cache space reclaimed by expiry instead of eviction | at least 70% | **INCONCLUSIVE**, no public trace replayed yet |
| H4 | Write amplification of the durable class at 75% full | at most 2 | stage 7 |
| H5 | Throughput against RocksDB, data ten times RAM | at least 3 times | stage 9 |
| H6 | p99 of a durable write against a bare sync | at most 2 times | stage 9 |
| H7 | Throughput under skew, 8 shards | at least 80% of uniform | stage 8 |
| H8 | Recovery after a crash with 80 GB | at most 10 seconds | stage 6 |

## Reads per cold key

With ten times more durable data than RAM, a GET of a key that is not in RAM costs exactly **1.00 reads** of the SSD (stage 4, counted over 100,724 such GETs).

## Throughput so far

RAM only, one shard, 16 connections, 90% reads, on a machine with an AMD Ryzen AI 9 365 under WSL2: **33,226 operations per second**, p99 756 microseconds.

That is below the 100,000 the plan had hoped for. A minimal echo server on the same machine reached 34,675, so the limit there is the TCP loopback of WSL2 and not the store. Batched writes reached about 400,000 commands per second. These numbers say little about real hardware and will be measured again on native Linux.

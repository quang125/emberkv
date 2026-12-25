# Overall design

This file answers "what do we build and why". Detail down to the byte is in `architecture.md` and `formats.md`. When the two disagree, the detailed document wins and a `D-n` must record it.

## 1. The problem

A key-value store that runs on one machine, spread across RAM and SSD. RAM filters new data and holds the hot part. SSD holds the rest as a log divided into segments.

| Workload assumption | Value |
|---|---|
| Operations | GET, PUT, DELETE, with TTL |
| Key | 1 to 255 bytes, typically 16 to 64 bytes |
| Value | 0 to 8192 bytes, typically 100 bytes to 4 KB |
| Access distribution | Skewed (Zipf): a small share of keys receives most of the reads |
| Data size | About 10 times RAM, for example 8 GB of RAM and 80 GB of SSD |
| Machine | Linux x86-64, 4 to 16 cores, NVMe SSD |

Out of scope: range scans by key, multiple machines, multi-key transactions, billions of records under 64 bytes.

## 2. Two key classes

The client chooses the class in each command. The same key string in the two classes is two different keys.

| | Cache class | Durable class |
|---|---|---|
| Examples | Copies of data from a database, precomputed results | Sessions, idempotency locks, counters |
| A write is acknowledged when | It is in RAM | It has been fsynced to SSD |
| When RAM is full | Goes to SSD if worth it, otherwise dropped | Only the RAM copy is dropped |
| When SSD is full | Drops the oldest segment | Returns an out-of-space error |
| After a crash | Everything is lost | Nothing acknowledged is lost |
| After a clean shutdown | Keeps what was already on SSD | Keeps everything |

Both classes can use TTL. An expired durable record is treated as deleted.

## 3. Architecture

```
client ──hash key──▶ pick shard ──▶ one connection to that shard

┌──────────────────────────── one shard = one thread ───────────────────────────┐
│ RAM                                                                           │
│   hash index       new region          hot region          D0 log tail        │
│   (8-byte slots,   (cache records      (often-read records,(buffer of the     │
│    hold no key)     just written, FIFO) FIFO with retention) open D0 segment) │
│        │                │                    ▲                   │            │
│        │ checkpoint     │ read again         │ second read       │ each commit│
│        ▼                ▼                    │                   ▼            │
│ SSD (one preallocated file, divided into 1 MiB segments)                      │
│   checkpoint       cache streams C0..C7  ────┘            durable streams     │
│   index            by TTL class                           D0→D1→D2            │
│                                                           D0 is the write-    │
│                                                           ahead log           │
└───────────────────────────────────────────────────────────────────────────────┘
```

Five decisions shape the design:

| Decision | Choice | Cost |
|---|---|---|
| Threads | One shard per core, nothing shared; the client hashes the key to choose the shard | Loses when load concentrates on one shard |
| Index | Hash table in RAM, 8-byte slots, no key stored | The record must be read to be sure of the key |
| SSD layout | Log divided into segments, several write streams separated by class and lifetime | 25% of the SSD must be left for sweeping |
| Data path | Cache goes into RAM first and goes to SSD only when read again. Durable is written straight to the log, once | After a crash the cache class is empty |
| I/O and durability | io_uring with O_DIRECT; each shard commits its own log | fsync is slow on commodity drives |

## 4. Three places where the two classes reinforce each other

1. **Writes need no prior read.** Overwriting a cold cache key does not have to read the SSD to compare keys, because the cache class is allowed to lose data.
2. **Reclaiming needs no copying.** Cache-class space is returned by dropping whole segments. The cleaner spends effort only on the durable class.
3. **RAM flows to where it is hot.** Hot copies of the durable class and cache records share the hot region.

## 5. Accepted limits

- "Durable" means durable on one SSD of one machine. There is no replication to another machine.
- After a crash, the cache class is empty.
- Overwriting or deleting a cold durable key costs one SSD read to compare keys.
- A hot shard cannot borrow CPU from another shard.
- No range scans. When the average record is under about 300 bytes, the index takes too much RAM.
- No atomic operations across multiple keys.
- Live durable data should stay under 75% of the SSD. Above that, the cleaner copies more and more, and from about 80% durable PUT may receive `ERR_FULL` in bursts.
- No defense against a malicious client that deliberately builds bytes in a value to forge a log record after a torn write.

## 6. Hypotheses to measure

The design stands or falls on these eight hypotheses. The thresholds are initial proposals.

| ID | Hypothesis | Threshold | Measured at stage |
|---|---|---|---|
| H1 | RAM of the index per key, when the store holds a full `max_keys` keys | ≤ 13 bytes | 2 |
| H2 | SSD bytes written divided by client bytes written, cache class | ≤ 0.6 | 5 |
| H3 | Share of cache-class space reclaimed through expiry, not through copying | ≥ 70% | 5 |
| H4 | Write amplification of the durable class when the SSD is 75% full | ≤ 2 | 7 |
| H5 | Throughput when data is 10 times RAM, compared with RocksDB | ≥ 3 times | 9 |
| H6 | p99 latency of durable PUT compared with the bare fsync of the drive | ≤ 2 times | 9 |
| H7 | Throughput at Zipf 0.99 compared with uniform load, 8 shards | ≥ 80% | 8 |
| H8 | Recovery time after a crash with 80 GB | ≤ 10 seconds | 6 |

How H1 to H4 are computed, using the counter names in `architecture.md` section 19:

- H1 = `index_bytes / index_used_slots`.
- H2 = `ssd_bytes_c / client_bytes_cache`.
- H3 = `cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)`.
- H4 = `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable`, computed on the difference of the counters over the measurement period.

H5 is met when the geometric mean of the throughput ratios over the three workloads A, B, C is not less than 3; each workload is also reported separately. H8 compares the median of the measurements with the threshold.

## 7. Adjustments to the original design

The original design (written before this package) differs in nine places. The full reasons are in `decisions.md`. The original design is not in the package and is not needed to do the work.

| Original | This version | Decision |
|---|---|---|
| The index grows by splitting pages | A fixed-size table with overflow buckets | D-9 |
| The index costs about 12 bytes per key | About 13 bytes, because random hashing forces some of the buckets to have overflow buckets | D-9 |
| The new region in RAM is split by TTL class | RAM has no TTL classes in the first version; SSD still has them | D-10 |
| The cleaner (stage 6) before the checkpoint (stage 7) | Checkpoint first, cleaner after | D-11 |
| The checkpoint writes only changed pages | The first version writes the whole index each time | D-12 |
| When replaying the log, a record is accepted by CRC and consecutive LSN | Each record also carries the epoch number of the run, to reject records left behind past the log tail | D-16 |
| One shared reserve for the durable streams | Four stacked reserve levels: checkpoint, cleaner, durable DELETE, durable PUT | D-17 |
| Background work is not constrained by operations waiting for I/O | Background work skips records whose per-key lock is held | D-18 |
| The checkpoint copies the index page by page | Each primary page is copied together with all of its overflow slots in one step | D-19 |

## 8. Sources

The design combines ideas from the following systems and papers.

| Idea | Taken from |
|---|---|
| 8-byte index slot that holds no key, 64-byte bucket | FASTER (SIGMOD 2018) |
| Splitting hot and cold logs, hot copies, sweeping by index lookup | F2 (2023) |
| TTL-based segments, whole-block drop on expiry | Segcache (NSDI 2021), BigKV (EuroSys 2023) |
| Write to flash only what is read again | S3-FIFO (SOSP 2023), Flashield |
| Liveness rules and choosing segments to sweep | RAMCloud (FAST 2014) |
| Separating data by lifetime | SepBIT (FAST 2022) |
| The durable log is itself where the data lives | Tidehunter (2026) |
| Each worker commits on its own | Autonomous commit (SIGMOD 2025) |
| One worker per core does its own I/O, O_DIRECT | Haas and Leis (VLDB 2023), KVell (SOSP 2019) |
| Testing by deterministic simulation | TigerBeetle |

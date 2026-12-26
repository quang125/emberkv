# Architecture

Words used on this page: a record is **cold** when it is only on the SSD and **hot** when it is read often. A **group commit** writes many records with one sync, the call that makes the SSD keep them for good.

## One shard

A server is a set of shards. A shard has one thread, one file on the SSD and its own index, and shares nothing with the others. The client hashes the key and talks directly to the right shard. (Up to stage 7 the server runs one shard.)

```mermaid
flowchart TB
    C[Client] -->|hash of the key picks the shard| N[Network loop]
    subgraph Shard [One shard, one thread]
        N --> CORE[Core state machine]
        CORE --> IDX[Hash index<br/>8 bytes per slot]
        CORE --> NEW[New region<br/>just written]
        CORE --> HOT[Hot region<br/>read often]
        CORE --> TAIL[Open log segment]
    end
    TAIL -->|group commit| SSD[(SSD file<br/>1 MiB segments)]
    SSD -->|cold read| CORE
    SSD -->|second read| HOT
```

- **Index.** Every key costs one 8-byte slot: a tag, a class, a read counter, the number of blocks it spans and an address. The key itself is not stored, so a slot is only a *candidate* until the record has been read and its key compared.
- **RAM.** New cache records enter the new region, a first-in first-out queue. Images of full log segments wait in the same queue. Records that are read often move to the hot region.
- **SSD.** One preallocated file: a 1 MiB superblock area, then 1 MiB segments. Durable writes are appended to a log, and that log is also where the data lives, so there is no second copy to write.
- **Hot copies.** A durable record that is read often gets a copy in RAM that remembers its home on the SSD. Evicting the copy points the slot back home, with no write.

## A pure core

The most important decision is where I/O happens.

```mermaid
flowchart LR
    E[Events<br/>request, read done, write done, tick] --> CORE[emberkv-core<br/>no I/O, clock, threads or randomness]
    CORE --> A[Actions<br/>reply, read, write, sync, trim]
    A --> U[emberkv-uring<br/>io_uring, real SSD, TCP]
    A --> S[emberkv-sim<br/>fake disk, fake time, crashes]
    U --> E
    S --> E
```

The core receives events and returns actions. It never touches a disk, a clock or a socket. In production the driver executes the actions with `io_uring`. In tests the simulator executes the same actions on a fake disk. The code that is crash-tested is therefore the code that ships, and a run is fully determined by its seed.

`scripts/lint-core.sh` enforces the rule: no `unsafe`, no standard hash maps with random order, no I/O, clock, threads or randomness in that crate.

## Decisions and what they cost

| Decision | Benefit | Cost |
|---|---|---|
| One thread per shard, nothing shared | No locks between cores | One hot shard cannot borrow CPU from another |
| No keys in the index | About 13 bytes of RAM per key | A read is needed to be sure of a key |
| The log is the data | A durable write reaches the SSD once | Space must be reclaimed by copying live records (stage 7) |
| Direct I/O and own caching | Full control over what stays in RAM | The kernel page cache gives no help |
| Cache class empty after a crash | Cache writes never wait for the SSD | A cold cache after a crash |

All decisions, with the options that were rejected, are in `docs/decisions.md`.

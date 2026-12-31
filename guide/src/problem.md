# The problem

Services usually keep two kinds of small data:

- **Data that can be recomputed**, such as cached query results. Losing it costs time.
- **Data that must not be lost**, such as sessions, idempotency keys and counters.

A common setup runs two systems, a RAM cache and a durable store. Each has its own memory, tuning and failure modes, and hot data is often held twice. RAM is also the expensive part: once data is ten times larger than RAM, keeping everything in memory stops being an option.

emberkv puts both kinds in one process, with one index and one pool of RAM and SSD.

| | Cache class | Durable class |
|---|---|---|
| Acknowledged when | It is in RAM | It is on the SSD and synced (`fdatasync`), so a power loss cannot undo it |
| RAM is full | Moves to the SSD if it is worth it, otherwise dropped | Only the RAM copy is dropped |
| SSD is full | The oldest cache segment is dropped | The write is refused with an error |
| After a crash | Empty | Every acknowledged write is there |
| After a clean shutdown | Keeps what was already on the SSD | Keeps everything |

The client chooses the class per command.

## Current limit: no durable space reclamation yet

The durable-class cleaner (stage 7) is not built yet. Cache space on the SSD is reclaimed by expiry and eviction, but overwritten and deleted durable records are not reclaimed yet. Until stage 7 is built, a store of durable data fills up and then refuses durable writes with `ERR_FULL`.

## Target workload

Keys of 1 to 255 bytes, values up to 8 KiB, reads concentrated on a few hot keys, data around ten times the size of RAM, one Linux machine with an NVMe drive.

## Not a goal

Range scans, replication to other machines, transactions over several keys, and billions of tiny records. There is no authentication or encryption either.

## Why both classes together

- Overwriting a cache key that is only on the SSD needs no read, because the cache class may lose data.
- Cache space on the SSD is reclaimed by dropping whole segments. Expired ones need no copying at all; when a segment is dropped early, at most a limited amount of its hot records is kept.
- Hot durable records and hot cache records compete for the same RAM, so RAM goes where the reads are.

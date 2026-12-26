# The life of a write

What happens to `PUT session:42 = ...` in the durable class.

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Core
    participant D as SSD
    C->>S: PUT (durable)
    S->>S: lock the key, append to the open log segment, assign an LSN
    par Commit
        S->>D: write the batch
        D-->>S: write done
        S->>D: sync
        D-->>S: sync done
    and Verify
        S->>D: read candidates of the same tag, if they are cold
        D-->>S: records
        S->>S: compare keys, remember the old version
    end
    S->>S: install: point the slot at the new record
    S-->>C: OK
```

1. **Append.** The record goes to the end of the open log segment in RAM and receives a log sequence number (LSN).
2. **Commit.** (Also called a group commit.) All records that arrived while the previous commit was running are written together and synced once. More load means larger batches, not more syncs.
3. **Verify.** The index holds no keys, so an existing slot with the same tag may belong to another key. If that record is only on the SSD, it is read and compared.
4. **Install.** The slot changes only after the record is durable. Until then readers see the old value.
5. **Reply.** `OK` is sent last. A client that has seen `OK` can rely on it.

## After a crash

The shard rebuilds its state from the log. Two superblocks, written in turn, say where it starts. The shard walks the segments in order and accepts a valid durable record only if its LSN is the next one, its run number (epoch) fits and its checksum is right.

The difficult part is deciding where the log ends:

- **A torn last batch is normal.** Power failed in the middle of a write that was never acknowledged. The log ends there.
- **Damage in the middle is not.** If a later batch proves that the damaged record was already durable, the shard refuses to open instead of silently dropping acknowledged data (decision D-25).
- **Bytes can lie.** A value may contain bytes that look like a record. The checksum therefore covers a secret of the store that clients never see (decision D-24, found as [BUG-1](bugs.md)).

One kind of damage still goes unnoticed, and D-25 says so: when nothing readable after the damaged spot proves that later commits happened, it looks exactly like a torn write. This is mostly damage in the last one or two commits.

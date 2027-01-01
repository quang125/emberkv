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

## Checkpoints and crash recovery

Each shard writes periodic checkpoints of its hash index and segment table to the `CKPT` stream while requests keep running. The shard writes the checkpoint segments, syncs them, writes the older of the two superblock copies to point at the new checkpoint chain, and syncs the superblock. Only after that second sync does the checkpoint take effect and free the previous checkpoint's segments.

After a crash, the shard opens the newest valid superblock copy. If it points to a checkpoint, the shard loads the checkpoint chain, strips all cache-class slots (so no pre-crash cache data survives), and replays only the durable `D0` log from the checkpoint's replay point onward. Without a checkpoint, it replays `D0` from the start. In both cases it accepts a valid durable record only if its LSN is the next one, its run number (epoch) fits and its checksum is right.

The difficult part is deciding where the log ends:

- **A torn last batch is normal.** Power failed in the middle of a write that was never acknowledged. The log ends there.
- **Damage in the middle is not.** If a later batch proves that the damaged record was already durable, the shard refuses to open instead of silently dropping acknowledged data (decision D-25). Likewise, if a checkpoint's replay point is past the start of its segment and that segment's header is unreadable, the shard refuses to open (D-33).
- **Bytes can lie.** A value may contain bytes that look like a record. The checksum therefore covers a secret of the store that clients never see (decision D-24, found as [BUG-1](bugs.md)).

One kind of damage still goes unnoticed, and D-25 says so: when nothing readable after the damaged spot proves that later commits happened, it looks exactly like a torn write. This is mostly damage in the last one or two commits.

## Clean shutdown and warm start

Sending `SIGTERM` or `SIGINT` stops the whole store cleanly:

1. Every shard rejects new requests with `ERR_SHUTTING_DOWN` and finishes all requests that already arrived.
2. Each shard runs a final durable commit and waits for any periodic checkpoint in progress.
3. Each shard writes its open cache-stream (`C`) buffers to the SSD and writes a shutdown checkpoint marked `clean = 1` and `has_cache = 1`, then exits with status `0`. (If no free SSD segment is available for that checkpoint, the shard still stops cleanly without it and recovers via the crash path next time, per D-31.)

Sending a second `SIGTERM` or `SIGINT` while shutting down exits the process immediately with a non-zero status (`128 + signal`). Any shard that finished before the second signal restarts warm; the rest recover via the crash path.

On restart, a shard takes the warm path only when both superblock copies are valid, the newer copy has `clean = 1`, the checkpoint has `has_cache = 1`, and the `D0` tail check finds no newer records (D-32). It keeps the cached SSD slots, writes and syncs a new superblock with `clean = 0` before accepting requests (INV-20), and becomes ready without replaying `D0`.

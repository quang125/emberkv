# Deterministic simulator

The simulator runs the real code of `emberkv-core` with a fake disk, a fake clock, and fake clients. One seed determines an entire run. It is the main verification gate of the project.

Implementation: the skeleton in stage 1; extended in each later stage. The code is in `crates/emberkv-sim/`: `src/lib.rs` contains all modules, and `src/main.rs` only takes command-line arguments and calls into the library.

In this file, "machine" means anything that implements the trait `Machine` (`architecture.md` section 4.1): the real shard, or the toy store of stage 1.

## 1. Components

| Component | What it does |
|---|---|
| `Rng` | A hand-written pseudo-random number generator (xoshiro256**), initialized from the seed. The only source of randomness |
| `Clock` | Virtual clock: `mono_ns` and `wall_s`. Advances only when the simulator advances it, never goes backward |
| `SimDisk` | The fake disk of one shard: remembers which writes are durable, loses and tears writes on a crash, checks the I/O contract of the core |
| `Workload` | Generates requests from many virtual connections |
| `Model` | The reference model: a store that is "correct by definition", written as simply as possible |
| `Checker` | Compares the machine's answers with the model; calls `check_quick` and `check_invariants` (section 6.4) |
| `Runner` | The loop: picks the next event, feeds it to the machine, carries out the actions |
| `Harness` | Runs one machine with a fake disk and no workload. Used by tests in `crates/emberkv-sim/tests/` |
| `ToyStore` | The toy store of stage 1, to prove that the checks catch bugs before a real shard exists |

The signatures of each component are in `docs/stages/stage-1.md`.

## 2. The Runner loop

`Runner` takes a scenario, a seed, and a function that opens a machine, of the form `FnMut(Time, &mut Vec<Action>) -> M`. It calls this function at the start, and calls it again to open a new machine after each crash or clean shutdown. A machine is considered ready when `phase()` returns `Phase::Ready`.

After each reopen (after a crash or after a clean shutdown), `Runner` calls `check_invariants` as soon as the machine moves to `Ready`, before GET of every key (sections 6.2, 6.3). If the machine emits `Fatal` during the reopen, the run fails with ID `INV-19`: the store must be able to reopen from what is durable.

The event queue is a tree ordered by (virtual time, creation sequence number). Loop; each iteration is one step:

1. Take the event with the smallest key. Set the clock to its time.
2. If it is a client request: record it in the model as "sent", then call `handle`. If it is a connection close: tell `Checker`, then call `handle` with `ConnClosed`.
3. If it is an I/O completion: update `SimDisk`, then call `handle` with `ReadDone`, `WriteDone`, or `SyncDone`.
4. Call `tick`. By default (`batch_max = 1`) the simulator calls `tick` after each event; when a scenario sets `batch_max > 1`, `Runner` draws a batch limit uniformly from `1..=batch_max` from a separate random stream (`batch_rng`, forked after `read_rng`) and feeds up to that many ready events through `handle` before one `tick`. Unlike the real driver (which passes one `now` to the whole batch and carries out actions after `tick`), the simulator carries out the actions after each `handle`, lets virtual time advance inside a batch, and may take events that are not yet ready, so an I/O submitted in a batch may complete in the same batch with no `tick` between and `wall_s` can jump inside a batch. `Checker::after_step`, crash checks, and clock jumps run after every event. A `Wake`, a phase change, leaving `Mode::Running`, reaching `steps`, or emptying the queue ends the batch and calls `tick` once; a crash mid-batch skips `tick` and the rest of the batch.
5. Carry out each action in order, and feed each action into the run's `digest` (section 6.5):
   - `Reply`: give it to `Checker`.
   - `Read`, `Write`, `Sync`: submit to `SimDisk`, then put a completion event in the queue, after a delay taken from `Rng`. If `SimDisk` rejects the command, the run fails.
   - `Trim`: call `SimDisk::trim`, or `trim_noop` under fault injection (section 4). Takes effect immediately, with no completion event.
   - `WakeAt`: put an empty event at that time.
   - `Stopped`: the machine has stopped. `Runner` feeds no more events into this machine. If the scenario is doing a clean shutdown followed by a reopen (section 4), `Runner` opens a new machine.
   - `Fatal`: stop. The run fails. During a reopen, the ID of the failure is `INV-19`.
6. Call `Checker::after_step` (section 6.4). Then, according to the scenario's probabilities: cause a crash (section 4), or make `wall_s` jump forward.

There are no threads, no real time, and no standard `HashMap` in the simulator. The only exception: `ToyStore`, when the `NonDeterministic` bug (section 8) is enabled, uses a standard `HashMap` to deliberately break determinism.

## 3. SimDisk

State:

- `stable`: the bytes that are durable. A region that has never been written reads as 0 bytes.
- The list of non-durable writes, in submission order. Each write is in one of two stages: submitted but not completed, or completed but not yet fsynced.
- The set of blocks that carry the INV-10 mark.

Behavior:

| Operation | Behavior |
|---|---|
| `Write` | At submission: check alignment, file bounds, and INV-10, then mark the region. At completion: from then on `Read` sees the data |
| `Read` | Returns `stable` overlaid by the completed writes, in submission order |
| `Sync` | On completion, makes durable every write that completed **before the `Sync` was submitted** |
| `Trim` | The region reads as 0 bytes and is durable immediately. The part of any non-durable write that lies in the region is dropped. The region's INV-10 mark is removed. No other write is made durable |

The `SimDisk` API for the operations above (the full contract is in `docs/stages/stage-1.md`, T-1.6):

```rust
pub fn submit_write(&mut self, offset: u64, data: &[u8]) -> Result<WriteToken, String>;   // checks alignment, file bounds, and INV-10; marks the region immediately
pub fn complete_write(&mut self, token: WriteToken);                                       // from now on Read sees the data
pub fn submit_sync(&mut self) -> SyncToken;
pub fn complete_sync(&mut self, token: SyncToken);                                         // makes durable every write completed before submit_sync
pub fn read(&self, offset: u64, len: u32) -> Vec<u8>;                                      // stable overlaid by the completed writes
pub fn trim(&mut self, offset: u64, len: u64);                                             // the region reads as 0 bytes and is durable immediately; removes the region's INV-10 mark; makes nothing else durable
pub fn crash(&mut self, rng: &mut Rng, profile: &CrashProfile) -> CrashFates;              // see below
```

**Checking the core's contract.** `SimDisk` and `Runner` also check three things. A violation fails the run immediately.

- `offset` and `len` of `Read`, `Write`, `Trim` are multiples of `BLOCK` and lie within the file.
- INV-10: within one run (from open to stop or crash), a block with an offset from `SEG_BASE` that has had a write submitted must not have a write submitted again until the region containing it is `Trim`med. `SimDisk` marks every write with an offset from `SEG_BASE` by itself at submission. `Runner` does not need to know which stream a write belongs to. The superblock region (offsets below `SEG_BASE`) may be rewritten freely.
- A `Trim`, with or without effect, or a `Write` must not share a byte with a `Read` that has been submitted and has not completed (`architecture.md` sections 6.3 and 7.3). `Runner` checks this, because it knows which reads are in flight. A violation has the label `IO`.

The INV-10 mark is removed only by `trim` and `trim_noop` (for that region) and by `crash` (entirely).

`trim_noop` (from T-3.5) simulates a `Trim` that has no effect: it only removes the INV-10 mark of the region; the contents and the list of non-durable writes do not change. On a real disk, `Trim` errors are ignored and a `Trim` can be lost in a power loss, so the core must be correct even when the old contents remain intact.

**On a crash.** Each non-durable write (submitted but not completed, or completed but not fsynced) independently receives one of four fates, according to `Rng`:

| Fate | What happens |
|---|---|
| Lost entirely | No byte is applied |
| Applied in full | The whole write goes into `stable` |
| Prefix tear | Only a prefix is applied, cut at a multiple of 512 bytes |
| Tear with holes | A random subset of the 512-byte chunks is applied |

Writes are applied in submission order. The probability of each fate comes from the scenario's `CrashProfile`. After that the list of non-durable writes is empty, every pending `Sync` is dropped, and **every INV-10 mark is cleared**: INV-10 is checked within each run. Because of this, after recovery the core may rewrite blocks from the D0 tail onward.

**Superblock check (INV-19, from stage 3).** Before each crash and after each `SyncDone`, `Runner` decodes the two superblocks (offsets 0 and 4096, `formats.md` section 8.1) on the durable part, and requires at least one to be valid. A copy counts as valid when all 4096 of its bytes are durable (`is_stable`) and it decodes correctly. Having no valid copy is a violation of INV-19. The check starts once the store has been fully created, that is, once the two superblocks of `format` are durable. Two more checks, also INV-19: when the machine submits a `Write` that touches one copy, the other copy must already be durable, valid, and have the largest `sb_seq` among the copies that are durable and valid (a `Write` that touches both copies is also a violation); and when the machine moves to `Ready` after opening, the copy with the largest `sb_seq` on the disk (as a read would see it) must already be durable. While the fault of section 4 makes the reads of a copy fail, that copy does not count as valid, until the machine writes all of it again: a `Write` over the other copy is a violation, and so is `Ready`. The only exemption is that a `Write` over the unreadable copy alone is not compared with its `sb_seq`. A machine that mirrors its superblock (D-38) must also have both copies durable and valid when it becomes `Ready`, with the same `epoch`, `ckpt_first_seg` and `ckpt_lsn`, and `clean` false. A genuinely damaged copy, a copy torn by a crash, and the first open after `format` are not falsely reported, because only a copy that is durable and decodes correctly is counted.

**Building a damaged disk in tests.** `SimDisk::poke` writes directly into `stable` without going through any check. Only tests use it, to create genuinely corrupt bytes on the fake disk.

**Memory.** The fake disk stores data sparsely by block: a region never written costs no memory. For a run with no `Sync` (cache class only), `SimDisk` may merge the completed writes into one overlay by block instead of keeping an endlessly long list; the observable behavior does not change.

## 4. Injected faults

| Fault | How it is simulated | From stage |
|---|---|---|
| Crash | Drop the machine, drop every event in the queue. Each non-durable write receives one of the four fates in section 3. Then open a new machine on that disk and check per section 6.2 | 1 (toy store), 3 (real shard) |
| Torn write | Prefix tear: only a prefix of the write is applied, cut at a multiple of 512 bytes | 1 (toy store), 3 (real shard) |
| Tear with holes | A random subset of the 512-byte chunks of the write is applied | 1 (toy store), 3 (real shard) |
| Loss of an unfsynced write | A non-durable write is dropped at a crash | 1 (toy store), 3 (real shard) |
| Bit flip on read | One bit in the returned buffer is flipped, with a small probability | 4 |
| Read error | `ReadDone` returns an error | 4 |
| Slow read | An unusually large delay for one `Read` | 4 |
| `Trim` with no effect | For a `Trim` of the machine, with some probability, `Runner` calls `SimDisk::trim_noop` instead of `trim` | 3 |
| Lost superblock copy | Scenarios `ckpt`, `cleaner` and `all`: at a reopen where the newest durable copy names a checkpoint, with probability 1/4 one copy (either) gets one bit flipped on the disk, or its reads fail for that boot; only while the other copy is durable and valid. The store must open with every confirmed record, and cold: the cache class must be empty | 7 |
| Clock jump | `wall_s` advances a large amount, to test expiry | 1 (toy store), 2 (real shard) |
| Crash in the middle of a checkpoint | Crash at each step of `architecture.md` section 12.3 | 6 |
| Crash in the middle of a sweep | Crash at each step of `architecture.md` section 14.3, and right before a sweep pass | 7 |
| Clean shutdown then reopen | Send `Shutdown`, wait for `Stopped`, drop every write that no completed `Sync` covers (whatever the crash profile of the scenario), open a new machine, then check per section 6.3 | 6 |

Read faults are **transient**: the data on the fake disk does not change, only the result of one read is corrupted (a bit flip or an error). The simulator never corrupts the repetition of a read. Specifically: the simulator remembers which blocks have been read by a `Read` command of the machine, and a `Read` may be corrupted only if at least one of its blocks has not been read that way before. A `Read` marks all its blocks when it is submitted, so the same range read again is never corrupted. The core therefore always repeats a read with the same offset and length. A block may be hit twice in a row by reads of different ranges; each of them is then repeated on its own (D-30). A block returns to the not-yet-read state when a write to it completes, when it is `Trim`med, and at a crash. The reads of `check_invariants` through `DiskView` are not corrupted and are not counted. The "block has been read" state lives in `Runner`, next to the random stream of the injected faults; `SimDisk::read` always returns correct data and `Runner` corrupts the result before feeding `ReadDone` to the machine. This lets `SimDisk::read` keep `&self`. The state is kept only in scenarios that inject read faults. The random stream of the read faults also decides whether a read is slow and for how long; the latency stream is still drawn for every completion. In the trace, the `ReadDone` line of a corrupted read ends with `fault: Flip { bit: N }` or `fault: Err(EIO)`.

Because of this, a re-read (`architecture.md` section 18) is never corrupted: it returns exactly the data on the fake disk. This holds even when two operations read the same block, and even when the first read was bad because the data on disk is genuinely invalid (the tear of a non-durable write after a crash) and not because of an injected fault. Therefore `ERR_CORRUPT` is never valid in simulation (section 6.7), and an injected read fault is never a reason for the machine to emit `Fatal`. Read faults are injected even when the machine is `Booting`.

A tear after a crash is genuinely invalid data. During recovery, the core reads that region again once and then handles it by the D0 replay rule; `read_retries` increases there, but `err_corrupt` does not (`architecture.md` section 13.2). The simulator does not check the values of the error counters.

Write errors and fsync errors are not injected in the first version: the core treats them as fatal errors.

## 5. Workload

- A small set of keys (by default 64 to 4096 keys) so that commands collide often.
- The ratio of commands, the ratio of the two classes, the distribution of value sizes, and the distribution of TTL come from the scenario.
- Values carry a signature: the first 8 bytes are the sequence number of the PUT command, little-endian. The rest comes from `Rng`. A value is always at least 8 bytes long. This lets `Checker` know exactly which version a GET returned.
- Scenarios use large values (mostly 2 to 8 KiB) so that segments fill quickly. The number of steps of a seed is a scenario parameter, chosen so that RAM turns over at least three times.
- The shard configuration used in simulation is very small so that eviction, sweeping, and running out of space happen continually: `cache-ram` uses `ram_segs = 16`; `cold-read`, `cache-ssd`, `ckpt`, `cleaner` use `ram_segs = 32`; `all` uses `ram_segs` not below `RAM_SEGS_MIN_SSD`. The number of SSD segments and the number of buckets are also small, for example 256 SSD segments and 64 buckets.
- Before stage 7, the space of the durable class on SSD only grows and is never reclaimed. The scenarios of stages 3 to 6 choose the number of SSD segments and the ratio of durable-class commands so that by the end of the seed the durable class has not used up the part above `LOW_WATER + LOW_WATER_SLACK`, and in a scenario with cache streams on SSD, the C streams still have at least 16 segments. Otherwise the rest of the seed would see only `ERR_FULL`, and the SSD cache stream would have no room left to be exercised. `cache-ssd` has only 64 SSD segments, so its durable-class commands take only a few percent.
- Virtual connections are closed and newly opened according to the scenario's probabilities. After a crash or clean shutdown, all old connections count as closed.
- When the scenario enables it, the workload deliberately sends bad commands (empty key, a key or value over the limit, a key of another shard) and marks them for the model (section 6.7).
- Forced tag collision mode: the scenario fixes `hash_seed` and uses a precomputed table of keys, with at least 8 sets, each of 3 keys that collide on (main bucket, tag) within the same key class, with the scenario's `nbuckets`. The table is generated once by a test marked `#[ignore]` (exhaustive search) and then copied into the code as constants.

## 6. The model and the checking rules

The shard processes requests sequentially in arrival order. For each key, the order of application is the arrival order (the per-key lock guarantees this). The model relies on that order.

For each (class, key), the model keeps a list of write commands in arrival order. Each command is in one of three states:

| State | Meaning |
|---|---|
| Sent | Has reached the machine, no reply yet |
| Acknowledged | Has received `OK` |
| Unknown | Will never receive a reply: the machine crashed while the command was waiting (6.2), or the command's connection closed (6.7) |

A write that receives an error code is removed from the list (6.7).

The result of a write is: its value, for a PUT that has not expired; `NOT_FOUND`, for a DELETE and for an expired PUT. A key with no write yet also gives `NOT_FOUND`.

Expiry is judged by the time at which the `Reply` is emitted. The expiry of a PUT counts from the moment it reaches the shard: `wall_s` at arrival plus `ttl_s` (saturating addition); `ttl_s` equal to 0 means no expiry. A record has expired when its expiry is not greater than `wall_s` at the time of the reply. The virtual clock does not go backward, so the model does not need to know about `wall_floor`.

### 6.1 Checking the reply to a GET

Let `W` be the last write in the key's list that arrived before the GET. The candidate set contains `W`. If `W` is in the unknown state, also add: the unknown commands immediately before it, and the command right before that run. If no command lies before that run, add the state "no write yet".

| Class | Permitted replies |
|---|---|
| Durable | The result of a candidate. When there is no unknown command: if `W` is a PUT that has not expired, exactly the value of `W`; if `W` is a DELETE, has expired, or there is no `W`, then `NOT_FOUND` |
| Cache | Same as the durable class, or `NOT_FOUND` |

Returning the value of a write older than `W` is a violation of INV-3. Returning the value of another key is a violation of INV-2. Returning an expired record is a violation of INV-5. Returning the value of a write that arrived after the GET is a violation of INV-6.

So that a reply always leads to the same verdict, the model looks for the PUT command that carries the signature of the returned value, then considers the following rows from top to bottom. The first row that holds decides the result:

| Condition | Result |
|---|---|
| No PUT command carries that signature, or the value does not match that command's value completely (comparing length and CRC32C is enough), or that command belongs to another key or another class | Violation of INV-2 |
| That command belongs to the cache class and arrived before the most recent crash | Violation of INV-4 |
| That command arrived after the GET, or has been removed from the list | Violation of INV-6 |
| That command is older than every candidate | Violation of INV-3 |
| That command has expired | Violation of INV-5 |
| Otherwise: that command is a candidate | Valid |

If the durable class returns `NOT_FOUND` when no candidate has the result `NOT_FOUND`: violation of INV-3.

Error codes in a reply are judged per section 6.7. `ERR_CORRUPT` is never valid in simulation, even when the scenario has bit flips or read errors.

### 6.2 Checking after a crash

At a crash, every write in the sent state moves to unknown, and every request without a reply is no longer waited for. From the crash until observation is complete, the workload generates no requests.

After the new machine moves to `Ready`, the simulator calls `check_invariants` (6.4), then does GET of every key and waits for all replies.

- **Durable class:** let `A` be the most recent acknowledged write on the key. The state of the key must equal the result of `A`, or of some write that arrived after `A` (that write was not yet acknowledged at the crash, that is, it is in the unknown state). This is exactly the candidate set in 6.1. A state older than `A` is a violation of INV-1. A state that matches no permitted write, for example the value of a command that was removed from the list, is a violation of INV-6. After the check, the model takes the observed state as the current state (how it is pinned is in 6.7).
- **Cache class:** the simulator checks the stable disk image independently after applying the crash. If both superblock copies are valid, the selected copy is clean, its checkpoint state has `has_cache = 1`, and D0 replay would accept no record (including at `next_seg`), the disk permits a warm start (D-32, D-36). A GET can return `NOT_FOUND` or a value allowed by the model's candidate set in 6.1. A wrong, stale, expired, or deleted value violates INV-4. In every other case each cache key must be `NOT_FOUND` (INV-4). The write lists of all cache keys are then cleared, and any value from a cache-class write before that cold crash violates INV-4.

A value observed in the durable class goes through the same table as in 6.1, with one difference: the row "older than every candidate" gives INV-1 instead of INV-3. `NOT_FOUND` when no candidate has the result `NOT_FOUND` is also INV-1.

### 6.3 Checking after a clean shutdown

After the machine emits `Stopped`, `Runner` opens a new machine, waits for `Ready`, then does as in 6.2: calls `check_invariants` and does GET of every key.

- **Durable class:** exactly equal to the state in the model, that is, the result of a candidate. Anything else is a violation of INV-1.
- **Cache class:** exactly the newest version, or `NOT_FOUND`. An older version is a violation of INV-3.

### 6.4 Structure checks

The machine has two levels of checking:

| Function | What it checks | When it is called |
|---|---|---|
| `check_quick(disk)` | All structural invariants, but for each record reads only the header and the key: does not read the value, does not compute the CRC | After every `check_every` steps of the scenario |
| `check_invariants(disk)` | Same as above, plus every validity condition in `formats.md` section 6, CRC included | After every `check_full_every` steps of the scenario; before every crash; and after every reopen, as soon as the machine moves to `Ready`, before GET of every key |

`check_every` is 64 (`CHECK_EVERY`) and `check_full_every` is 4096 (`CHECK_FULL_EVERY`), unless the scenario says otherwise. A scenario with long runs sets both higher: `cold-read` uses 2048 and 32,768, because the full check is the largest single cost of a step. A step that is due for both calls only `check_invariants`. When the machine is `Booting` or already `Stopped`, the checks by step count and before a crash are skipped.

The two levels must be separate because the full version reads and computes the CRC of every live record, up to tens of MB each time. Calling it every 64 steps would make one seed cost tens of seconds, and the 100,000-seed gate could not run.

The two functions check the invariants marked "structure" in `invariants.md` (INV-7, 8, 9, 11, 12, 15, 16, 17, 18, 20, 23, 24) by reading the RAM image and the fake disk directly. For INV-7 they also compare `rec_live` of every cache segment with the number of slots that point into it (T-5.5). The fake disk is read through `DiskView`: `read_at` for contents, `is_stable` to tell whether a region is durable yet (used for INV-17 and INV-18). The returned error string begins with the invariant ID, for example `INV-7: ...`.

Each stage adds checks for the invariants that come into force in that stage:

| Task | Added to the two check functions |
|---|---|
| T-2.6 | INV-7, INV-8, INV-15 |
| T-3.3 | INV-11, INV-16, INV-17, INV-18 |
| T-4.3 | INV-9, INV-24; INV-7 and INV-8 read cold records through `DiskView` |
| T-4.4 | INV-23: a command refused for lack of RAM although a segment could be evicted |
| T-5.4 | INV-16 extended to the C streams |
| T-6.1 | The clause `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` of INV-11 |
| T-6.5 | INV-20 |
| T-7.5 | INV-12; INV-18 when there are cleaner copies |

INV-19 is not in the structure checks: `Runner` checks it on the fake disk (section 3). The toy store has no structure to check: its `check_invariants` always returns `Ok(())`, and it uses the default `check_quick`.

### 6.5 Determinism check

The `digest` of a run is the CRC32C of every action in the order emitted (`Action::digest`). A seed is checked by running it twice: the two `digest` values must be the same (INV-13). Which runs are doubled: section 7.

### 6.6 Complete-replies check

At two moments, every request sent must have exactly one reply (INV-22):

- when the machine emits `Stopped`;
- at the end of each run. At that point `Runner` stops generating requests and keeps processing the events left in the queue, until every request has a reply, or the queue is empty, or as many extra steps have been taken as the scenario has steps. The steps of opening a machine and the steps of sending the observation GET after a reopen (section 6.2) do not count toward this number of extra steps. Each machine opening has its own limit of `OPEN_STEPS` steps: if the machine is not `Ready` after that many, the run fails with `INV-19`.

Requests of closed connections and requests waiting at the moment of a crash are not counted. A request that receives two replies, or a `Reply` that matches no waiting request on a connection that is still open, is also a violation of INV-22. A `Reply` for a request of a closed connection is ignored.

### 6.7 Error replies and commands with no reply

- A write that receives a code other than `OK` has no effect and is removed from the key's write list. From then on, its effect showing up anywhere, even after a crash, is a violation of INV-6.
- A write that receives no reply because the connection closed has an unknown result: the model keeps both possibilities (took effect, did not take effect) until a GET observes it, then pins the result by the observation. This is the same mechanism as pinning the state after a crash in 6.2.
- Pinning by observation: the candidate that matches the reply becomes acknowledged, and the unknown commands after it in the candidate set are removed from the list. If several candidates match, take the one that arrived last. If the reply matches the state "no write yet", every unknown command of the candidate set is removed. A `NOT_FOUND` from the cache class during a run (6.1) pins nothing, because the cache class is allowed to lose records.

Error codes by the circumstances in which they are valid:

| Code | Valid only when |
|---|---|
| `ERR_NOT_READY` | Before the shard moves to `Ready` |
| `ERR_SHUTTING_DOWN` | After `Shutdown` |
| `ERR_FULL` | For PUT, and for durable-class DELETE. Refused for lack of RAM while a segment could have been evicted: the shard records it, and both structure checks report `INV-23` |
| `ERR_BAD_REQUEST`, `ERR_TOO_LARGE`, `ERR_WRONG_SHARD` | The workload deliberately sent a bad command |
| `ERR_CORRUPT` | Never |

An error code outside these cases is a violation of INV-23.

The model judges the first two rows of the table by the machine's `phase()`, read just before the request is fed in: `ERR_NOT_READY` is valid when it is `Booting`; `ERR_SHUTTING_DOWN` is valid when it is `Draining` or `Stopped`.

Each command may receive only the kind of reply that belongs to it: GET receives a value or `NOT_FOUND`; PUT and DELETE receive `OK`; `STATS` receives the counter text; plus the valid error codes in the table above. A reply of another kind, for example `NOT_FOUND` for a PUT, is also a violation of INV-23.

## 7. Command line

```
emberkv-sim --seed <n> [--steps <steps>] [--scenario <name>]      one seed, prints the trace on failure
emberkv-sim --seeds <a>..<b> [--scenario <name>] [--jobs <n>]      many seeds
emberkv-sim --regressions                                          runs every seed in regressions.txt
```

- The range `<a>..<b>` consists of the seeds from `a` to `b - 1`.
- If `--scenario` is not given, the default scenario is used (see below).
- The number of steps of a seed is a scenario parameter. `--steps` replaces it for one `--seed` run, for debugging.
- Determinism check (run each seed twice, compare `digest`, section 6.5): `--seed` and `--regressions` run every seed twice; `--seeds` runs the first 1,000 seeds of the range twice and runs the remaining seeds once.
- `--jobs` runs many seeds in parallel in multiple processes. Each run is still one thread. The result does not depend on `--jobs`.
- `--seeds` prints a progress line every 1,000 seeds, with the average time of one seed: the real time elapsed times `--jobs` divided by the number of seeds run. Only the command-line part measures this time; the result of a seed does not depend on it.
- Speed is part of the gate: 100,000 seeds at 2 seconds per seed on 8 cores took about 7 hours. A scenario whose average is over 2 seconds per seed (release build) must be profiled to see where the time goes, and that must be fixed before running the stage gate. Do not reduce the number of seeds of the gate to compensate. The two most expensive places are usually: the number of calls to `check_invariants`, and the speed of `crc32c`.
- `--regressions` reads `crates/emberkv-sim/regressions.txt`. Each line has the form `<seed> <scenario> # <BUG-n or note>`; blank lines and lines starting with `#` are ignored.
- When every seed passes: before the last line, it prints `durable puts ok: <a>, after a reopen: <b>` (the total number of durable-class PUT commands that received `OK`, and separately the number of commands that received `OK` after the first reopen within the same seed; these two numbers are also compared in the determinism check and summed across `--jobs`); the last line is still `PASS <number of seeds>`, exit code 0. For `--seeds` running 100 seeds or more on a scenario that sends durable-class PUT and reopens the machine, if either of the two numbers is 0, the run fails with an error message and exit code 1 (the errors of each seed are still reported first). Runs with fewer seeds, `--regressions`, and scenarios that do not have both of the conditions above are not subject to this check.
- When a seed fails: print the report of the smallest failing seed and exit with code 1. The report consists of one line `FAIL seed=<n> scenario=<name> step=<step> inv=<ID> <detail>`, followed by the last 50 events, one per line, each shorter than 300 characters.
- `<ID>` is the ID of the violated invariant. A machine that emits `Fatal` during a reopen is reported as `inv=INV-19` (section 2).
- Four kinds of failure not tied to any invariant use their own labels: `FATAL` (the machine emits `Fatal` outside a reopen), `IO` (an I/O command that is misaligned, outside the file, or a `Trim` or `Write` over a `Read` in flight), `PANIC` (the machine panics), `SHUTDOWN` (the machine received `Shutdown` and never emitted `Stopped`, within `OPEN_STEPS` steps of the shutdown or before the end of the run, while no request is missing its reply; if some request is missing its reply as well, the failure is `INV-22`).
- Wrong arguments or a scenario name that does not exist: print the usage, exit code 2.

The default scenario is the constant `DEFAULT_SCENARIO` in `crates/emberkv-sim/src/scenario.rs`. The task that creates a stage's scenario changes `DEFAULT_SCENARIO` in the same commit:

| Task | `DEFAULT_SCENARIO` becomes |
|---|---|
| T-1.8 | `toy` |
| T-2.6 | `cache-ram` |
| T-3.5 | `durable-basic` |
| T-4.4 | `cold-read` |
| T-5.5 | `cache-ssd` |
| T-6.5 | `ckpt` |
| T-7.5 | `all` |

A seed that made a scenario fail because of a bug is copied into `crates/emberkv-sim/regressions.txt` and stays there forever (`process/PROCESS.md` section 3). Seeds of `toy-*` scenarios and of planted bugs (section 10) must not be put in this file.

**`scripts/sim.sh quick`** runs `emberkv-sim --seeds 0..200 --jobs $(nproc)` (without `--scenario`), then `emberkv-sim --regressions`.

**`scripts/sim.sh full`** does three steps:

1. Read the open stage number from `docs/STATE.md`.
2. In `docs/stages/stage-<N>.md` of that stage, take every line matching `^- sim-full: [0-9]+ [a-z0-9-]+$`. For each line, in file order, run `emberkv-sim --seeds 0..<number> --scenario <name> --jobs $(nproc)`.
3. Run `emberkv-sim --regressions`.

If no line matches, only `--regressions` runs. The environment variables `SIM_FULL_SEEDS` and `SIM_SCENARIO` (both must be set) replace all the lines with one pair; if only one of the two is set, the script exits with code 2. `full` writes all its output to `target/sim-full.log`, including the progress lines every 1,000 seeds.

Common rules of the two commands:

- Stop at the first `emberkv-sim` call that fails and exit with a code other than 0.
- The last line on success: `SIM OK <total number of seeds run>`. This total is the sum of the numbers on the `PASS` lines; a seed run twice still counts once.
- In stage 0 there is no simulator yet: `emberkv-sim` understands only `--regressions`, and both commands run only `--regressions`. The full version per this section exists from T-1.10 (`docs/stages/stage-1.md`).

In a stage spec, each line of the form `- sim-full: <number of seeds> <scenario>` is in the "Stage gates" section: one line for the stage's own scenario, plus one line for each older scenario that must still pass. The string `- sim-full:` at the start of a line must not appear anywhere else in the spec. A sentence that mentions it must write it in the middle of the line.

## 8. Scenarios

Each scenario is a named set of parameters, declared in `crates/emberkv-sim/src/scenario.rs`. Each stage adds its own scenario:

| Scenario | What it enables | From stage |
|---|---|---|
| `toy` | Toy store without bugs; the gate of stage 1 | 1 |
| `toy-<bug name>` | Toy store with one of the five planted bugs enabled; must fail | 1 |
| `cache-ram` | Cache class only, no SSD, `ram_segs = 16`, clock jumps, forced tag collision mode | 2 |
| `durable-basic` | Adds the durable class, crashes, torn writes, tears with holes. Large values so D0 segments turn over often. Has a mode that forces a batch to span two segments and then crashes at exactly that moment, and a double-crash mode: after that crash only a few durable commands run and then it crashes again | 3 |
| `cold-read` | `ram_segs = 32`, RAM smaller than the data, cold reads, bit flips and read errors (also while `Booting`), slow reads, crashes, forced tag collision mode. 200,000 steps, so that the RAM turns over at least three times. A tenth of the writes go to a few keys, so that hot copies of the others live long enough to be sent back to `home` | 4 |
| `burst` | Batched write-heavy workload (`batch_max = 1536`, `close_conn = 1/2000`, `ram_segs = 32`, `ssd_segs = 256`, 65,000 steps, `io_lat` 100-400 us, up to 4,096 keys per class, mixed 256 B and 6-8 KiB values, hot reads on the durable class, 1-3 crashes, no read faults). Exercises emergency eviction (`Urgent::Cursor`, `Urgent::Parked` on D0, `Urgent::Queued` on `RAM_NEW`/`RAM_HOT`) inside `handle` and hot copies returning `home`; does not reach queued D0 segments | 4 (T-4.4) |
| `burst-fast` | Companion to `burst` with `io_lat` 10-90 us, up to 8,192 keys per class, and `hot.keys_min = 6000`. Fewer uncommitted durable writes remain in flight during emergency eviction, reaching queued D0 segments, D0 cursors, and cursor rechecks after `walk_cursor` (queued `RAM_HOT` and hot copies sent home drop to 0/24) | 4 (T-4.4) |
| `cache-ssd` | Cache streams on SSD, 64 SSD segments, `ram_segs = 32`, 5,024 to 6,024 keys per class (`hot.recent = 4500`, D-44, so the working set exceeds the RAM fit budget), TTL from 1 second to 2 days, large clock jumps, bit flips, read errors, crashes, forced tag collision mode | 5 |
| `ckpt` | `ram_segs = 32`. Frequent checkpoints, crashes in the middle of a checkpoint, clean shutdowns. Index of 16 pages or more (`nbuckets` of 1024 or more), `ckpt_pages_per_tick = 1`, RAM smaller than the data, slow reads, cache streams on SSD enabled with remaining lifetime from 600 seconds, a workload with DELETE and re-PUT on the cache class, bit flips and read errors (also while `Booting`) | 6 |
| `cleaner` | 64 SSD segments, `ram_segs = 32`, SSD nearly full, RAM smaller than the data, slow reads, bit flips and read errors, continuous sweeping, crashes in the middle of a sweep, forced crash right before a sweep pass | 7 |
| `all` | Everything at once; `ram_segs` not below `RAM_SEGS_MIN_SSD` | 7 |
| `keep-live` | `cache-ram` with at most 1,024 keys, mostly overwrites and `batch_max = 1536`, so the live data always fits in RAM (D-43): a GET that loses a cache record is a violation | D-43 |

The full parameters of each scenario are in the task that creates it in the stage spec.

The five `toy-<bug name>` scenarios:

| Scenario | Bug of the toy store | Invariant that must be reported |
|---|---|---|
| `toy-StaleRead` | Sometimes GET returns a version that was overwritten in the same run | INV-3 |
| `toy-WrongKey` | Sometimes GET returns the unexpired value of another key | INV-2 |
| `toy-AckBeforeSync` | Returns `OK` for a durable command before `SyncDone` | INV-1 |
| `toy-IgnoreTtl` | GET returns an expired record | INV-5 |
| `toy-NonDeterministic` | The order of actions depends on the iteration order of a standard `HashMap` | INV-13 |

## 9. What the simulator cannot prove

- The real behavior of the SSD and of the kernel. This is left to the tests on a real disk from stage 4.
- Performance. This is left to `emberkv-bench`.
- Bugs in the `emberkv-uring` layer. This layer is kept thin and has its own integration tests.
- Durable data that is genuinely corrupt on disk, that is, still corrupt when read again. In simulation, the only genuinely corrupt things are non-durable writes torn by a crash; injected read faults are transient. The branch "a durable record is still corrupt after being read again" is covered by unit tests with a hand-built fake disk.

## 10. Planted bugs

A planted bug is a bug deliberately put into the code to prove that the simulator catches it. There are two forms.

**Stage 1: flags in the code.** The five bugs of the toy store are the five values of `ToyBug`, run with the scenario `toy-<bug name>` (section 8). They are not patch files.

**From stage 2: patch files.**

- Each planted bug is a patch file `crates/emberkv-sim/mutants/<T-N.x>-<letter>.patch`: the output of `git diff`, where `<letter>` is the letter of the bug in the task's spec (for example `T-2.6-a.patch`).
- The first three lines of the file are comments: `# scenario: <name>`, `# seeds: <maximum number of seeds>`, `# expect: <INV-a>[, INV-b]`. The `expect` line names one invariant ID, or several IDs separated by commas.
- `scripts/mutants.sh <T-N.x>|all` processes each patch file of that task, or every patch file with `all`:
  1. Make a copy of the working directory at a fixed path outside the repo, `${TMPDIR:-/tmp}/emberkv-mutants/src`, wiped before each bug. The copy contains every file that `git ls-files --cached --others --exclude-standard` lists and that exists, with its current contents, uncommitted changes included. Do not use `git worktree`: it has only the last commit, while the gate runs before the task is committed. The copy does not preserve file modification times (do not use `cp -p`): cargo looks at those times to decide whether to rebuild, so preserving them could let the next run reuse the code of the previous planted bug.
  2. Apply the patch file to the copy with `git apply`, require at least one file of the copy to have changed, then build with `CARGO_TARGET_DIR` set to `${TMPDIR:-/tmp}/emberkv-mutants/target`. The build directory is kept between bugs, so external libraries do not have to be rebuilt. The copy must be outside the repo: `git apply` run in a subdirectory of a repo may skip the patch file without reporting an error.
  3. Run `emberkv-sim --seeds 0..<seeds> --scenario <scenario>` in the copy.
  4. Require the run to exit with a code other than 0 with one of the invariants on the `expect` line in the failure message, that is, in `inv=` of the `FAIL` line (section 7).
  5. Delete the copy (keep the build directory).
- The working directory is not changed.
- The last line when every bug is caught: `MUTANTS OK <n>/<n>`. If a bug is not caught, or a patch file cannot be applied: print that file's name and exit with a code other than 0.
- A planted bug breaks many things at once, so the first failing seed may name an ID different from the `expect` line in the spec. In that case read the trace of that seed. If the violation is indeed a consequence of the planted bug, add that ID (or the label from section 7) to the `expect` line, and write one explanatory sentence in the task report; this does not need a `D-n`. If it cannot be explained, it is a bug, per `process/PROCESS.md` section 10.2.
- `scripts/mutants.sh` is created in T-2.6, the first task that uses it.
- The stage gate is written in the form: "`scripts/mutants.sh T-2.6` prints `MUTANTS OK 4/4`", with the number of bugs of each task.
- When closing a stage: run `scripts/mutants.sh all`. If a patch file no longer applies, refresh it, keeping the intent of the bug, in the commit `stage-N: close`.

Seeds of `toy-*` scenarios and of planted bugs must not be put in `crates/emberkv-sim/regressions.txt`.

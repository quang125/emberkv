# Stage 8: Multiple shards

Spec status: DRAFT. When the stage opens, the agent adds "Files touched" and "Contract" for each task.

## Goal

One process runs several shards, each with its own thread, file and port. The client hashes keys itself and sends each command straight to the right shard. The core does not change: all work in this stage is in `emberkv-server`, `emberkv-client`, `emberkv-bench` and the startup part of `emberkv-uring`.

## Scope

- In: create a multi-shard store, threads and core pinning, per-shard ports, routing in the client, graceful shutdown of all shards, a load generator with multiple connections, the H7 measurement.
- Out: moving data between shards, changing the shard count of an existing store, sharing any state between shards.

`HELLO` has existed since stage 2 (`protocol.md` section 4). This stage only adds the multi-shard routing.

## Tasks

### T-8.1 Create and open a multi-shard store

- **Goal:** `format` creates `n` files; `run` opens all `n` files and rejects an inconsistent store.
- **Read first:** `architecture.md` section 17; `formats.md` section 8.
- **Files touched:** `crates/emberkv-server/src/lib.rs`, `crates/emberkv-server/src/store.rs`, `crates/emberkv-server/tests/store.rs`.
- **Contract:**

```rust
// lib.rs, argument types unchanged from T-4.6
pub fn parse_args(args: &[String]) -> Result<Command, UsageError>;
pub fn execute(cmd: &Command) -> i32;

// store.rs
pub fn shard_path(dir: &Path, shard_id: u16) -> PathBuf;
pub fn format_store(args: &FormatArgs) -> Result<(), String>;
pub struct OpenedShard { pub file: File, pub cfg: ShardConfig, pub hello: Hello }
pub fn open_store(args: &StoreArgs) -> Result<Vec<OpenedShard>, String>;  // locked, in shard_id order
pub(crate) fn open_store_until(args: &StoreArgs, deadline: Instant) -> Result<Vec<OpenedShard>, String>;
pub fn run_store(args: &StoreArgs) -> i32;
```

  - **Command line:** drop the one-shard limit that `format` had in T-4.6. A file name has exactly three digits (`formats.md` section 8), so `--shards` is from 1 to 1 000 and shard numbers run from 000 to 999. A value outside this range is a usage error, code 2. `--shard-gb` and `--max-keys` are **per shard**; `--ram-gb` is for **the whole store**. `run --ram-only` is unchanged.
  - **`format`, in order:**
    1. Check the shard count and call `plan_format` as in T-4.6, before anything in the directory changes. Call `draw_ids` exactly once for the whole store, reading the 16 bytes of `store_id` and the 8 bytes of `hash_seed` separately from `/dev/urandom`. A failed read stops the command. Never print, log or send `store_id` or any value derived from it, not even in an error message (D-24).
    2. Create the directory if it is missing. Lock the directory until the command is done, so that two `format` commands never see each other's half-made file list. List every `shard-*.dat`. If old files exist and `--force` is missing, refuse. With `--force`, lock every old file in name order, within the same `RETRY_FOR` (5 seconds) as the directory lock, and check that each locked file is still the one its name points to. If any lock is missing, delete nothing. Then delete all the locked files, even when the shard count shrinks, and leave every other name alone. Delete the leftover temporary files of a killed `format` that can be locked.
    3. For each `i` from 0 to `n - 1`, build the shard file as in T-4.6 (temporary name, `create_new` with mode `0600`, lock, allocate, write, `sync_all`, `std::fs::hard_link` to `shard_path(dir, i)`, remove the temporary name), with `FormatConfig { shard_id: i, nshards: n, ssd_segs, nbuckets }` and the one pair of ids just drawn. Keep all the locks until every shard is done. The two superblock copies have `sb_seq` 1 and 2. Do not write the segment area.
    4. `sync_all` the directory after the last shard is linked, before reporting success. An error while creating, allocating, writing, syncing or linking stops the command at once: remove the temporary file and every shard file made in this run (while their locks are still held), return the first error, code 1 (D-15).
  - **`run --dir`, in order:**
    1. List and sort the `shard-*.dat` names; the number of files is `n`. An empty directory is reported as needing `format`. For each file, use `lock_and_read` as in T-4.6, within one 5-second limit shared by all locks and the port. The lock is taken on the very file that goes to the `Driver`; the first 8 192 bytes are read through another `std::fs::File` whose device and inode were compared with the locked file.
    2. Pick the copy with `pick_superblock` and check **each file** as in T-4.6 (including `seg_size`, `block` and the file length). The name must be `shard_path(dir, i)`, `shard_id == i` and `nshards == n`. Compare the full 16 bytes of `store_id` and the `hash_seed` with those of the first shard. On an error, release every lock, give the reason on stderr, return code 1, and open no port and start no shard thread.
    3. Divide `floor(ram_gb × GiB / SEG_SIZE)` by `n`, dropping the remainder. If a shard would get fewer than `RAM_SEGS_MIN_SSD` segments, report an error, code 1. Build `ShardConfig` and `Hello` from the superblock of each shard as in T-4.6, with the same `ram_segs`. Return all `n` elements, each holding its lock through its `File`. Every `ShardConfig` field that stage 5 added (for example `no_ttl_classes`) is set to the value T-4.6 gives it.
    4. A store of one shard runs on as in T-4.6. Until T-8.2, a valid store of several shards cannot be served: report that it is not supported yet and return code 2 **after** the whole store is checked, before any port is opened. `--pin` is still a usage error.
- **Acceptance:**
  1. `format --shards 4` creates four files `shard-000.dat` to `shard-003.dat`, with the same `store_id`, the same `hash_seed`, the same `nshards`, and different `shard_id`.
  2. `run` reads the superblock of each file with `std::fs` before spawning the shard threads, and refuses to start when: a file is missing; two files differ in `store_id` or `hash_seed`; the `shard_id` in a superblock does not match the file name; `nshards` does not match the number of files; `seg_size` or `block` is wrong.
  3. `--ram-gb` is divided equally among the shards; each shard gets at least `RAM_SEGS_MIN_SSD` RAM segments. If that is not possible, `run` reports an error and exits with a non-zero code.
  4. `format --force` on a directory that already holds a store with a different shard count: all old `shard-*.dat` files are deleted, leaving only the files of the new store.
- **Invariants:** INV-21.
- **Review:** not needed.

### T-8.2 One thread per shard

- **Goal:** The shards run independently and share nothing.
- **Read first:** `architecture.md` sections 1, 3 (module `emberkv_uring::sys`), 16.
- **Acceptance:**
  1. Each shard has its own thread, its own ring, its own file, and listens on port `port_base + shard_id`. `Driver::new` and `Driver::run` of a shard are called on that shard's own thread.
  2. `--pin` pins the thread of shard `i` to the `i`-th core in the list of cores the process is allowed to use; if the shard count is larger than the core count, it is an error when `--pin` is given. Pinning goes through a safe function of `emberkv_uring::sys`; `emberkv-server` does not call `libc` and keeps `#![forbid(unsafe_code)]`.
  3. Between the shard threads there is no `Mutex`, `RwLock`, channel or atomic variable on the request path. The only shared thing is the stop flag. This is checked by a script that searches `crates/emberkv-uring/src` and `crates/emberkv-core/src` for `Mutex`, `RwLock`, `mpsc`, `Atomic`; only the stop flag is allowed. This script is an added step in `scripts/lint-core.sh`, so `scripts/check.sh` runs it before every commit.
  4. When one shard emits `Fatal`: the whole process writes the error to stderr and exits with a non-zero code, without trying a graceful shutdown.
  5. Each shard goes through `Booting` independently; whichever shard finishes first serves first.
- **Invariants:** none.
- **Review:** required.
- **Depends on:** T-8.1.

### T-8.3 Routing in the client

- **Goal:** The client computes the hash exactly as the server does and sends each command to the right shard.
- **Read first:** `formats.md` section 2; `protocol.md` sections 4, 5.
- **Acceptance:**
  1. `Client::connect` calls `HELLO` on the base port, then opens one connection to each shard.
  2. The client and the server use one shared function to choose the shard, `KeyHash::shard` of `emberkv-hash`; no crate rewrites that computation. Integration test: with 1 million random keys sent as GET through the client to an 8-shard store, no command receives `ERR_WRONG_SHARD`. There is also a hand-written table of fixed values for `KeyHash::shard`.
  3. Deliberately sending a key to the wrong shard: it receives `ERR_WRONG_SHARD`; that shard creates no slot for the key.
  4. `HELLO` from every shard returns the same `nshards` and `hash_seed`, and each shard returns its own correct `shard_id`.
  5. Sending in bulk through `Pipeline` with keys that belong to several shards: all replies come back in full and match `req_id`.
  6. Keys are distributed evenly: with 1 million random keys and 8 shards, no shard deviates by more than 1% from the average.
- **Invariants:** INV-21, INV-22.
- **Review:** not needed.
- **Depends on:** T-8.2.

### T-8.4 Graceful shutdown and restart of the whole store

- **Goal:** A stop signal makes every shard shut down gracefully; on restart every shard is warm.
- **Read first:** `architecture.md` sections 13.3, 13.4.
- **Acceptance:**
  1. `SIGTERM`: every shard receives `Shutdown`, and the process exits with code 0 after the last shard emits `Stopped`.
  2. A second `SIGTERM` while shutting down: exit immediately with a non-zero code. At the next open, any shard that had not finished shutting down takes the crash recovery path, and a shard that had finished takes the warm path.
  3. Integration test with 4 shards: write to both classes, `SIGTERM`, reopen, and check that every durable key is present and every cache key is already on the SSD.
  4. `kill -9` test, 100 rounds with 4 shards: no acknowledged durable key is lost at any shard. The 100-round version is a test marked `#[ignore]`, as in `stage-4.md` section "Scope".
- **Invariants:** INV-1, INV-4, INV-20.
- **Review:** not needed.
- **Depends on:** T-8.3.

### T-8.5 Multi-shard load generator and the H7 measurement

- **Goal:** Measure the effect of skewed load on the one-shard-per-core architecture.
- **Read first:** `design.md` sections 5, 6.
- **Acceptance:**
  1. `emberkv-bench mix` gains `--threads`: each generator thread keeps its own connection to every shard. The generator runs on different cores from the server when there are enough cores; if not, the report says so explicitly.
  2. `scripts/bench.sh h7`: 8 shards, data fits entirely in RAM, 95% GET, run twice with a uniform distribution and with Zipf 0.99, printing the throughput of each run and the ratio. H7 is the throughput of the Zipf 0.99 run divided by the throughput of the uniform run.
  3. Also print the throughput of each shard in the Zipf run, to show which shard is the bottleneck.
  4. The report states the number of physical cores of the machine. If the machine has fewer than 16 cores, H7 is recorded as `INCONCLUSIVE` and a 4-shard configuration is run in addition.
  5. Applies only when the machine has 8 or more physical cores: the throughput of 8 shards under uniform load is not lower than 5 times the throughput of 1 shard on the same machine (this checks that nothing is shared); if it is lower, find the cause before closing the stage. A machine with fewer cores skips this acceptance item and the reason is written in the report.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-8.4.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below (the core does not change, so this is a rerun to make sure there is no regression).
- sim-full: 200000 all
- The multi-shard integration tests of T-8.3 and T-8.4 pass.
- The H7 measurement has been run and is in the stage close report (threshold: not less than 80%).
- Review of T-8.2 is PASS.

## Risks and decisions for the human

- **H7 almost certainly needs a machine with many cores.** On an 8-core machine, the server and the load generator compete for CPU and the number says nothing. In that case H7 is recorded as `INCONCLUSIVE`; this result does not block closing the stage.
- **One hot shard.** With Zipf 0.99, the hottest key concentrates on one shard. This is a limit accepted in `design.md` section 5; H7 measures how costly it is. H7 `MISSED` is not a bug and does not block closing the stage; the human records the decision in the stage close report.
- **The temptation to add shared state** (a global counter, a shared allocator). Anything like that needs a `D-n`.

# Valkey benchmark runbook (chosen over Redis)

## Why Valkey instead of Redis

Stage 9 task T-9.3 calls for "Valkey or Redis as a pure-RAM reference point",
and T-9.5 acceptance item 3 explicitly defines the mixed-workload baseline as
**"Valkey as the cache plus RocksDB as the durable store"**. Valkey is open
source (BSD-3-Clause) and is the system researched in
`docs/bench/research.md` (`9.2.2`, 2026-12-09).

Because Valkey is a network server, it is compared over loopback TCP
(`127.0.0.1`) on the same machine against `emberkv-server` (T-9.3 item 3).

## Version

- **Release:** `9.2.2` (released 2026-12-09).
- **Repository:** `valkey-io/valkey` on GitHub (`TO VERIFY` exact clone URL
  and tag spelling `9.2.2` vs `v9.2.2`).
- **Commit SHA:** `TO VERIFY` -- after checking out `9.2.2`, record
  `git rev-parse HEAD`.
- **Version command for `scripts/bench-env.sh`:**
  `valkey="$BENCH_ROOT/valkey/install/bin/valkey-server --version"`
  (`TO VERIFY` exact first-line output format of `valkey-server --version` at
  `9.2.2` against `scripts/bench-env.sh`'s release regex).

## Install outside the repo

Install Valkey outside the emberkv repository (for example under
`BENCH_ROOT=/opt/bench-systems`). Never add Valkey libraries or sources to
emberkv's workspace (rule R5).

```bash
export BENCH_ROOT=/opt/bench-systems
mkdir -p "$BENCH_ROOT"
# TO VERIFY: exact git URL, tag name (9.2.2), and build dependencies
# (gcc, make, pkg-config) in valkey-io/valkey README at 9.2.2.
git clone https://github.com/valkey-io/valkey.git "$BENCH_ROOT/valkey/src"
cd "$BENCH_ROOT/valkey/src"
git checkout 9.2.2
make -j"$(nproc)"
make PREFIX="$BENCH_ROOT/valkey/install" install
```

## Durability setting

- **Primary comparison role (pure-RAM cache reference and cache half of the
  T-9.5 mixed pair):** Durability is **disabled** (`appendonly no`, RDB
  snapshots disabled via `save ""`). Writes are acknowledged in RAM and lost
  on crash, matching emberkv's cache class.
- **Durable-class rule check (T-9.3 item 4):**
  - Valkey is **RAM-only** (`docs/bench/research.md`): its working set must
    fit in RAM, so it **cannot** run the 10x-RAM durable SSD workload (H5).
  - Valkey does support `appendonly yes` with `appendfsync always`, which
    `docs/bench/research.md` notes is documented as replying after `fsync`
    with group commit (`from the docs, NOT checked` -- `TO VERIFY` in Valkey
    `9.2.2` `src/aof.c` and `src/server.c` if ever used for a RAM-sized
    durable sanity check).
  - **Comparison scope:** Because Valkey cannot spill durable data to SSD, it
    is compared only in the **cache / pure-RAM reference part** and as the
    **cache half** of the T-9.5 item 3 mixed pair (with RocksDB providing the
    durable half).

## Configuration

Every non-default parameter and its reason (T-9.2 item 6). Directives not
explicitly verified in `docs/bench/research.md` are marked `TO VERIFY`
against `valkey.conf` at release `9.2.2`:

| Directive | Value | Default | Reason / status |
|---|---|---|---|
| `appendonly` | `no` (cache / pure-RAM); `yes` only for optional RAM-sized AOF note | `no` | Pure-RAM cache reference and cache half of mixed pair. From the docs, `TO VERIFY` in the `9.2.2` source. |
| `appendfsync` | n/a when `appendonly no` (`always` if AOF enabled) | `everysec` (`TO VERIFY`) | Only `always` meets per-write fsync (`TO VERIFY` group commit in `9.2.2` source). From the docs only. |
| `save` | `""` | periodic RDB (`TO VERIFY`) | Disable background RDB forks and SSD writes during pure-RAM cache measurements. `TO VERIFY` syntax in `valkey.conf` at `9.2.2`. |
| `maxmemory` | `<bytes>` (below cgroup `--mem-limit`) | `0` (unlimited) (`TO VERIFY`) | Cap Valkey cache memory inside the cgroup v2 `MemoryMax` (and leave room for RocksDB in the T-9.5 mixed pair). `TO VERIFY` allocator headroom. |
| `maxmemory-policy` | `allkeys-lru` (or `allkeys-lfu`) | `noeviction` (`TO VERIFY`) | Evict keys when full rather than failing cache PUTs, matching cache semantics. `TO VERIFY` exact policy names in `9.2.2`. |
| `bind`, `port` | `127.0.0.1`, `<port>` | `127.0.0.1`, `6379` (`TO VERIFY`) | Loopback TCP on the same machine as `emberkv-server`. `TO VERIFY` defaults in `9.2.2`. |
| `dir` | `$MOUNT/valkey` | `./` (`TO VERIFY`) | Working directory on benchmark mount. `TO VERIFY`. |
| `io-threads` | `1` (default) | `1` (`TO VERIFY`) | Match single-shard `emberkv-server` (`--shards 1` until Stage 8); record if changed. `TO VERIFY` exact directive name in `9.2.2`. |

Example `valkey-cache.conf` (verify non-AOF directives against `valkey.conf`
at `9.2.2`):

```text
bind 127.0.0.1
port 6379
daemonize no
dir /mnt/bench-ssd/valkey
save ""
appendonly no
maxmemory <TO_VERIFY_BYTES>
maxmemory-policy allkeys-lru
```

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Built-in tool:** `valkey-benchmark` (shipped with Valkey `9.2.2`).
- **CRITICAL Zipf limitation (checked in `docs/bench/research.md`):**
  `valkey-benchmark.c` has **no Zipf option**.
  - For **uniform-random** (`--zipf 0`) pure-RAM reference runs, use
    `valkey-benchmark` with uniform keyspace (`-r <keys>`) and pipeline depth
    `1` (`-P 1`, matching `emberkv-bench`'s 1 in-flight request per connection).
    `TO VERIFY` exact `valkey-benchmark` CLI flags (`-h`, `-p`, `-c`, `-n`,
    `-d`, `-r`, `-t`, `-P`, `--csv`, `--threads`) and output format at `9.2.2`.
  - For **Zipf 0.99** cache workloads and for the **T-9.5 item 3 mixed pair**
    (Valkey as cache + RocksDB as durable under one shared cgroup v2 RAM cap),
    an external Zipf-capable client installed outside the repo (implementing
    `1 / (rank + 1)^0.99` over RESP and routing durable keys to RocksDB) is
    required (`TO VERIFY` tool selection and CLI flags).

### Valkey pure-RAM reference command (uniform, wrapped in `scripts/bench-run.sh`)

The command below defaults to `--dry-run`; pass `--execute` to run. Start
`valkey-server` inside `--load-cmd` so it stays in the run's cgroup v2, and
stop it cleanly by saved PID at the end of `--measure-cmd` (never `pkill` or
`killall`).

```bash
VALKEY_SRV="$BENCH_ROOT/valkey/install/bin/valkey-server"
VALKEY_CLI="$BENCH_ROOT/valkey/install/bin/valkey-cli"
VALKEY_BENCH="$BENCH_ROOT/valkey/install/bin/valkey-benchmark"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/valkey-ram-uniform
PID_FILE="$OUT/valkey-bench.pid"
PORT=6379
CONF="$OUT/valkey-cache.conf"

# Start valkey-server inside the cgroup, wait for PING -> PONG, and prefill
# keys. TO VERIFY exact valkey-benchmark flags (-r, -d, -n, -c, -P, -t, --csv)
# and stdout parser at Valkey 9.2.2.
LOAD_CMD="mkdir -p $MOUNT/valkey $OUT && \
  cp /path/to/verified-valkey-cache.conf $CONF && \
  $VALKEY_SRV $CONF </dev/null >$OUT/valkey-server.log 2>&1 & \
  echo \$! > $PID_FILE && \
  for _ in \$(seq 1 200); do \
    [ \"\$($VALKEY_CLI -h 127.0.0.1 -p $PORT ping 2>/dev/null)\" = PONG ] && break; \
    sleep 0.05; \
  done && \
  $VALKEY_BENCH -h 127.0.0.1 -p $PORT -t set -n <keys> -r <keys> \
    -d <val_bytes> -c <conns> -P 1"

WARMUP_CMD="$VALKEY_BENCH -h 127.0.0.1 -p $PORT -t get,set -n <warmup_ops> \
  -r <keys> -d <val_bytes> -c <conns> -P 1 --csv | \
  awk '<TO_VERIFY_PARSE_OPS_PER_S>'"

MEASURE_CMD="rc=0; \
  $VALKEY_BENCH -h 127.0.0.1 -p $PORT -t get,set -n <measure_ops> \
    -r <keys> -d <val_bytes> -c <conns> -P 1 --csv | \
    tee $OUT/valkey-raw.csv | awk '<TO_VERIFY_PARSE_OPS_AND_LAT>' || rc=\$?; \
  if [ -f $PID_FILE ]; then \
    pid=\$(cat $PID_FILE); \
    kill -TERM \"\$pid\" 2>/dev/null || true; \
    while kill -0 \"\$pid\" 2>/dev/null; do sleep 0.05; done; \
    rm -f $PID_FILE; \
  fi; \
  exit \$rc"

scripts/bench-run.sh \
  --name valkey-ram-uniform \
  --drive /dev/<nvme_dev> \
  --mem-limit 8G \
  --runs 3 \
  --wipe /dev/<nvme_dev> \
  --i-know-this-erases /dev/<nvme_dev> \
  --prepare-mode both \
  --fs ext4 \
  --mount-opts noatime \
  --mount-point "$MOUNT" \
  --out-dir "$OUT" \
  --load-cmd "$LOAD_CMD" \
  --warmup-cmd "$WARMUP_CMD" \
  --measure-cmd "$MEASURE_CMD"
```

### Paired emberkv command (pure-RAM TCP reference)

All `emberkv-server` and `emberkv-bench` flags below are checked against
`crates/emberkv-server/src/lib.rs` and `crates/emberkv-bench/src/lib.rs`.
Use `--zipf 0` when matching `valkey-benchmark` (uniform), or `--zipf 0.99`
when matching an external Zipf-capable RESP client.

```bash
EMBER_SRV=./target/release/emberkv-server
EMBER_BENCH=./target/release/emberkv-bench
MOUNT=/mnt/bench-ssd
OUT=./bench-results/emberkv-ram-uniform
PID_FILE="$OUT/emberkv-ram.pid"
PORT=7000

LOAD_CMD="mkdir -p $OUT && \
  $EMBER_SRV run --ram-only --port $PORT --ram-gb <ram_gb> \
    --max-keys <keys> </dev/null >$OUT/emberkv-server.log 2>&1 & \
  echo \$! > $PID_FILE && \
  for _ in \$(seq 1 500); do \
    $EMBER_BENCH stats --port $PORT >/dev/null 2>&1 && break; \
    sleep 0.05; \
  done && \
  $EMBER_BENCH fill --port $PORT --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class cache"

WARMUP_CMD="$EMBER_BENCH mix --port $PORT --keys <keys> --get-pct 50 \
  --seconds <warmup_sec> --conns <conns> --zipf 0 \
  --key-size <key_bytes> --value-size <val_bytes> --class cache"

MEASURE_CMD="rc=0; \
  $EMBER_BENCH mix --port $PORT --keys <keys> --get-pct 50 \
    --seconds <measure_sec> --conns <conns> --zipf 0 \
    --key-size <key_bytes> --value-size <val_bytes> --class cache \
    --out $OUT/emberkv-report.txt || rc=\$?; \
  if [ -f $PID_FILE ]; then \
    pid=\$(cat $PID_FILE); \
    kill -TERM \"\$pid\" 2>/dev/null || true; \
    while kill -0 \"\$pid\" 2>/dev/null; do sleep 0.05; done; \
    rm -f $PID_FILE; \
  fi; \
  exit \$rc"

scripts/bench-run.sh \
  --name emberkv-ram-uniform \
  --drive /dev/<nvme_dev> \
  --mem-limit 8G \
  --runs 3 \
  --wipe /dev/<nvme_dev> \
  --i-know-this-erases /dev/<nvme_dev> \
  --prepare-mode both \
  --fs ext4 \
  --mount-opts noatime \
  --mount-point "$MOUNT" \
  --out-dir "$OUT" \
  --load-cmd "$LOAD_CMD" \
  --warmup-cmd "$WARMUP_CMD" \
  --measure-cmd "$MEASURE_CMD"
```

### T-9.5 item 3 mixed pair note (Valkey + RocksDB vs emberkv)

For the two-class mixed workload (T-9.5 item 3), run `valkey-server` (cache
class) and RocksDB (durable class, durable settings from
[rocksdb.md](rocksdb.md)) inside the **same** cgroup v2 `--mem-limit` as one
`emberkv-server` running `emberkv-bench mix --port <port> --durable-pct <p>
--ttl <spec> ...`. Partition the RAM budget statically between Valkey
`maxmemory` and RocksDB `--cache_size` + memtables (`TO VERIFY` split and
external dual-backend driver that generates identical Zipf `0.99`,
`--durable-pct`, and `--ttl` distributions).

## Points where the workload is not equivalent

1. **RAM-only vs RAM+SSD hybrid:** Valkey holds all data in RAM and evicts
   records when `maxmemory` is reached; emberkv spills read-again cache keys
   to SSD and persists durable keys on SSD. Valkey cannot run 10x-RAM durable
   workloads.
2. **No Zipf support in `valkey-benchmark`:** `valkey-benchmark.c` has no Zipf
   option (`docs/bench/research.md`). Using `valkey-benchmark` limits the
   comparison to uniform random (`--zipf 0`) and fixed operation counts (`-n`)
   rather than fixed time windows (`--seconds`); Zipf `0.99` requires an
   external RESP driver.
3. **Read/write mix semantics in `valkey-benchmark`:** `valkey-benchmark -t
   get,set` runs `get` and `set` tests sequentially rather than interleaving
   them in a single mixed window (`TO VERIFY` in `valkey-benchmark.c` at
   `9.2.2`). An interleaved mixed ratio (like YCSB A/B or `emberkv-bench mix`)
   requires an external RESP load generator.
4. **Protocol and key/value encoding:** Valkey uses RESP over TCP; emberkv uses
   its binary protocol (`docs/protocol.md`). Ensure pipeline depth is `1` on
   both sides (`-P 1` vs `emberkv-bench mix`/`ycsb`), and note that
   `emberkv-bench` verifies returned values while `valkey-benchmark` does not
   (`TO VERIFY`).
5. **Memory management and eviction:** Valkey allocates per-key objects in
   jemalloc and evicts with approximated LRU/LFU (`maxmemory-policy`); emberkv
   uses fixed 8-byte hash slots and 1 MiB FIFO segments (`RAM_NEW` /
   `RAM_HOT`).
6. **Mixed-pair static RAM split (T-9.5 item 3):** Pairing Valkey (cache) +
   RocksDB (durable) splits RAM statically across two engines (and mixes TCP
   for Valkey with embedded or RPC access for RocksDB), whereas emberkv shares
   one hot RAM region dynamically across both classes over one protocol.
7. **Drive stat counter on pure-RAM runs:** With `appendonly no` and `save ""`,
   Valkey writes 0 bytes to the SSD; `scripts/bench-run.sh` still records
   `/sys/block/<drive>/stat` (expected 0 bytes during `--measure-cmd`).

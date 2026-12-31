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

**Sizing and cgroup notes:**

- **Client RSS inside cgroup (`scripts/bench-run.sh`):** Because
  `scripts/bench-run.sh` places `--load-cmd`, `--warmup-cmd`, and
  `--measure-cmd` inside the same `MemoryMax` cgroup, running a TCP load
  generator inside `bench-run.sh` charges client RSS (including
  `emberkv-bench`'s `8 * keys` bytes `Zipf` CDF when `theta > 0`) against the
  server's `MemoryMax`. For large key counts where client RSS is significant,
  either run the server in its own capped cgroup with the TCP client outside
  (matching `scripts/bench-h6.sh`), or subtract client RSS identically on both
  sides and confirm `memory.peak < MemoryMax`.
- **emberkv RAM sizing:** In `--ram-only` mode, `--ram-gb` sizes record-image
  segments only; the hash index adds `~13 * max_keys` bytes outside `--ram-gb`.
  Set `ram_gb = (mem_limit_bytes - 13 * keys - client_rss_bytes - overhead_bytes) / 1073741824`.

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Built-in tool:** `valkey-benchmark` (shipped with Valkey `9.2.2`).
- **Keyspace population and key-size parity (CRITICAL):**
  - Do **NOT** populate Valkey with `valkey-benchmark -t set -n <keys> -r
    <keys>`: uniform random writes over `<keys>` distinct keys populate only
    `1 - e^-1 ~= 63.2%` of the keyspace, leaving ~36.8% of keys missing so
    subsequent `GET`s return short `nil` misses (inflating throughput compared
    with `emberkv-bench fill`, which populates 100% of `0..<keys>`).
  - `valkey-benchmark -r <keys>` uses fixed 16-byte keys (`key:000000000000`
    through `key:<keys-1>`, `TO VERIFY` exact key template in
    `valkey-benchmark.c` at `9.2.2`) and ignores `<key_bytes>` if
    `<key_bytes> != 16`.
  - Therefore, when using `valkey-benchmark`, constrain `<key_bytes>=16` on
    both Valkey and emberkv, populate 100% of keys deterministically (for
    example via `valkey-cli --pipe` emitting `SET key:%012d <val>` for every
    `0..<keys>`, `TO VERIFY` at `9.2.2`), and assert `DBSIZE == <keys>` before
    warming up.
- **Read-only vs write-only vs mixed throughput formula:**
  - `valkey-benchmark -t get,set -n <N> --csv` runs `SET` and `GET`
    **sequentially** (emitting two separate CSV rows of `<N>` ops each, `TO
    VERIFY` at `9.2.2`), NOT an interleaved 50/50 mix like `emberkv-bench mix
    --get-pct 50`.
  - Prefer comparing separate **read-only** (`-t get` vs `--get-pct 100`) and
    **write-only** (`-t set` vs `--get-pct 0`) runs when using
    `valkey-benchmark`.
  - If combining equal-count sequential `get` and `set` phases (`-n <N>` each),
    never take the arithmetic mean `(rps_get + rps_set) / 2`; total throughput
    over `2N` ops is the **harmonic mean**:
    `ops_per_s = 2 / (1 / rps_get + 1 / rps_set)`.
- **CRITICAL Zipf limitation (checked in `docs/bench/research.md`):**
  `valkey-benchmark.c` has **no Zipf option**.
  - For **uniform-random** (`--zipf 0`) pure-RAM reference runs, use
    `valkey-benchmark` with `-P 1` (matching `emberkv-bench`'s 1 in-flight
    request per connection). `TO VERIFY` exact `valkey-benchmark` CLI flags
    (`-h`, `-p`, `-c`, `-n`, `-d`, `-r`, `-t`, `-P`, `--csv`, `--threads`) and
    output format at `9.2.2`.
  - For **Zipf 0.99** cache workloads and for the **T-9.5 item 3 mixed pair**
    (Valkey as cache + RocksDB as durable under one shared cgroup v2 RAM cap),
    use an external Zipf-capable client installed outside the repo
    (implementing `1 / (rank + 1)^0.99`, exact `<key_bytes>`, `--durable-pct`,
    and `--ttl` distributions; `TO VERIFY` tool selection and CLI flags).

### Valkey pure-RAM reference command (uniform read-only template, wrapped in `scripts/bench-run.sh`)

The command below runs a uniform read-only (`-t get`, paired with
`emberkv-bench mix --get-pct 100 --zipf 0 --key-size 16`) comparison and
defaults to `--dry-run`; pass `--execute` to run. For uniform write-only,
change `-t get` to `-t set` and pair with `--get-pct 0`. Per-run outputs use
`$BENCH_RUN_INDEX` exported by `scripts/bench-run.sh`.

```bash
VALKEY_SRV="$BENCH_ROOT/valkey/install/bin/valkey-server"
VALKEY_CLI="$BENCH_ROOT/valkey/install/bin/valkey-cli"
VALKEY_BENCH="$BENCH_ROOT/valkey/install/bin/valkey-benchmark"
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/valkey-ram-uniform-get
PID_FILE="$OUT/valkey-bench.pid"
PORT=6379
CONF="$OUT/valkey-cache.conf"

# Start valkey-server inside the cgroup, fail if readiness times out or server
# exits early, populate 100% of 0..<keys> deterministically with 16-byte keys
# matching valkey-benchmark (key:%012d, TO VERIFY at 9.2.2), and assert
# DBSIZE == <keys>.
LOAD_CMD="mkdir -p $MOUNT/valkey $OUT && \
  cp /path/to/verified-valkey-cache.conf $CONF && \
  $VALKEY_SRV $CONF </dev/null >$OUT/valkey-server-run-\$BENCH_RUN_INDEX.log 2>&1 & \
  pid=\$!; echo \$pid > $PID_FILE; \
  ready=0; \
  for _ in \$(seq 1 200); do \
    kill -0 \"\$pid\" 2>/dev/null || break; \
    [ \"\$($VALKEY_CLI -h 127.0.0.1 -p $PORT ping 2>/dev/null)\" = PONG ] && { ready=1; break; }; \
    sleep 0.05; \
  done; \
  [ \"\$ready\" -eq 1 ] && \
  awk -v n=<keys> -v vs=<val_bytes> 'BEGIN { \
    val = sprintf(\"%0*d\", vs, 0); \
    for (i = 0; i < n; i++) printf \"SET key:%012d %s\\r\\n\", i, val \
  }' | $VALKEY_CLI -h 127.0.0.1 -p $PORT --pipe && \
  [ \"\$($VALKEY_CLI -h 127.0.0.1 -p $PORT dbsize)\" = \"<keys>\" ]"

# TO VERIFY exact valkey-benchmark flags (-t get, -r, -d, -n, -c, -P, --csv)
# and CSV column layout at Valkey 9.2.2.
WARMUP_CMD="set -o pipefail; \
  $VALKEY_BENCH -h 127.0.0.1 -p $PORT -t get -n <warmup_ops> \
    -r <keys> -d <val_bytes> -c <conns> -P 1 --csv | \
  awk '<TO_VERIFY_PARSE_OPS_PER_S>'"

MEASURE_CMD="set -o pipefail; rc=0; \
  $VALKEY_BENCH -h 127.0.0.1 -p $PORT -t get -n <measure_ops> \
    -r <keys> -d <val_bytes> -c <conns> -P 1 --csv | \
    tee $OUT/valkey-raw-run-\$BENCH_RUN_INDEX.csv | \
    awk '<TO_VERIFY_PARSE_OPS_AND_LAT>' || rc=\$?; \
  sync -f $MOUNT 2>/dev/null || true; \
  awk '{print \$7}' /sys/block/$DEV_NAME/stat \
    > $OUT/valkey-sectors-before-stop-run-\$BENCH_RUN_INDEX.txt 2>/dev/null || true; \
  if [ -f $PID_FILE ]; then \
    pid=\$(cat $PID_FILE); \
    kill -TERM \"\$pid\" 2>/dev/null || true; \
    t=0; while kill -0 \"\$pid\" 2>/dev/null && [ \"\$t\" -lt 600 ]; do \
      sleep 0.05; t=\$((t+1)); \
    done; \
    if kill -0 \"\$pid\" 2>/dev/null; then kill -KILL \"\$pid\" 2>/dev/null || true; fi; \
    rm -f $PID_FILE; \
  fi; \
  exit \$rc"

./scripts/bench-run.sh \
  --name valkey-ram-uniform-get \
  --drive "/dev/$DEV_NAME" \
  --mem-limit 8G \
  --runs 3 \
  --wipe "/dev/$DEV_NAME" \
  --i-know-this-erases "/dev/$DEV_NAME" \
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
Use `--get-pct 100` (read-only) or `--get-pct 0` (write-only) with `--zipf 0`
and `--key-size 16` when matching `valkey-benchmark`, or `--zipf 0.99` with
arbitrary `--get-pct` when matching an external Zipf-capable RESP client.

```bash
EMBER_SRV=./target/release/emberkv-server
EMBER_BENCH=./target/release/emberkv-bench
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/emberkv-ram-uniform-get
PID_FILE="$OUT/emberkv-ram.pid"
PORT=7000

LOAD_CMD="mkdir -p $OUT && \
  $EMBER_SRV run --ram-only --port $PORT --ram-gb <ram_gb> \
    --max-keys <keys> </dev/null >$OUT/emberkv-server-run-\$BENCH_RUN_INDEX.log 2>&1 & \
  pid=\$!; echo \$pid > $PID_FILE; \
  ready=0; \
  for _ in \$(seq 1 500); do \
    kill -0 \"\$pid\" 2>/dev/null || break; \
    $EMBER_BENCH stats --port $PORT >/dev/null 2>&1 && { ready=1; break; }; \
    sleep 0.05; \
  done; \
  [ \"\$ready\" -eq 1 ] && \
  $EMBER_BENCH fill --port $PORT --keys <keys> --key-size 16 \
    --value-size <val_bytes> --class cache"

WARMUP_CMD="$EMBER_BENCH mix --port $PORT --keys <keys> --get-pct 100 \
  --seconds <warmup_sec> --conns <conns> --zipf 0 \
  --key-size 16 --value-size <val_bytes> --class cache"

MEASURE_CMD="rc=0; \
  $EMBER_BENCH mix --port $PORT --keys <keys> --get-pct 100 \
    --seconds <measure_sec> --conns <conns> --zipf 0 \
    --key-size 16 --value-size <val_bytes> --class cache \
    --out $OUT/emberkv-report-run-\$BENCH_RUN_INDEX.txt || rc=\$?; \
  sync -f $MOUNT 2>/dev/null || true; \
  awk '{print \$7}' /sys/block/$DEV_NAME/stat \
    > $OUT/emberkv-sectors-before-stop-run-\$BENCH_RUN_INDEX.txt 2>/dev/null || true; \
  if [ -f $PID_FILE ]; then \
    pid=\$(cat $PID_FILE); \
    kill -TERM \"\$pid\" 2>/dev/null || true; \
    t=0; while kill -0 \"\$pid\" 2>/dev/null && [ \"\$t\" -lt 600 ]; do \
      sleep 0.05; t=\$((t+1)); \
    done; \
    if kill -0 \"\$pid\" 2>/dev/null; then kill -KILL \"\$pid\" 2>/dev/null || true; fi; \
    rm -f $PID_FILE; \
  fi; \
  exit \$rc"

./scripts/bench-run.sh \
  --name emberkv-ram-uniform-get \
  --drive "/dev/$DEV_NAME" \
  --mem-limit 8G \
  --runs 3 \
  --wipe "/dev/$DEV_NAME" \
  --i-know-this-erases "/dev/$DEV_NAME" \
  --prepare-mode both \
  --fs ext4 \
  --mount-opts noatime \
  --mount-point "$MOUNT" \
  --out-dir "$OUT" \
  --load-cmd "$LOAD_CMD" \
  --warmup-cmd "$WARMUP_CMD" \
  --measure-cmd "$MEASURE_CMD"
```

## T-9.5 item 3 mixed workload: Valkey (cache) + RocksDB (durable) vs emberkv

T-9.5 item 3 runs the same two-class mixed workload (both cache keys with TTL
and durable keys with `fdatasync` durability, Zipf `0.99`) under **one shared
total RAM cap** (`--mem-limit`, e.g. `8G`) on:

1. **emberkv** (single `emberkv-server --dir` sharing one hot RAM region
   dynamically across both classes), and
2. **Valkey + RocksDB** running together inside the same `--mem-limit` cgroup
   (Valkey serving cache keys with `EX <ttl_s>`, RocksDB serving durable keys
   with `--sync=1 --use_fsync=0` as in [rocksdb.md](rocksdb.md)).

### Static RAM-partitioning protocol (fair comparison)

Because Valkey and RocksDB cannot share a single dynamic RAM pool, a static
split of the usable RAM budget (`usable_ram = mem_limit - overhead`) must be
chosen before the run:

- **Primary split:** Match the workload's cache vs durable working-set/traffic
  share: `valkey_maxmemory = floor((1 - durable_pct / 100) * usable_ram)` and
  `rocksdb_ram_budget = usable_ram - valkey_maxmemory` (split between RocksDB
  `block_cache` and memtables as in [rocksdb.md](rocksdb.md)).
- **Sensitivity sweep (required for fairness):** Also test at least two
  alternative static splits (e.g., `25/75`, `50/50`, `75/25` cache/durable) and
  report the best static split alongside the primary split, so a poor static
  guess does not unfairly handicap the Valkey + RocksDB pair. Record the exact
  split in every run's configuration and report.

### Paired emberkv mixed-workload command (`--dir` + `--durable-pct` + `--ttl`)

All flags below are checked against `crates/emberkv-server/src/lib.rs` and
`crates/emberkv-bench/src/lib.rs`. Size `<ssd_gb>` so live durable data stays
`< 75%` of SSD capacity plus cache SSD capacity, and size `<ram_gb>` after
subtracting `~13 * max_keys` (index) and `8 * keys` (Zipf CDF if client runs
in-cgroup). Add `--force` to `format` for non-wipe diagnostic re-runs.

```bash
EMBER_SRV=./target/release/emberkv-server
EMBER_BENCH=./target/release/emberkv-bench
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/emberkv-mixed-d30
PID_FILE="$OUT/emberkv-mixed.pid"
PORT=7000
DURABLE_PCT=30
TTL_SPEC="60:2,3600:5,0:3"

LOAD_CMD="mkdir -p $OUT && \
  $EMBER_SRV format --dir $MOUNT/emberkv --shards 1 \
    --shard-gb <ssd_gb> --max-keys <max_keys> && \
  $EMBER_SRV run --dir $MOUNT/emberkv --port $PORT --ram-gb <ram_gb> \
    </dev/null >$OUT/emberkv-server-run-\$BENCH_RUN_INDEX.log 2>&1 & \
  pid=\$!; echo \$pid > $PID_FILE; \
  ready=0; \
  for _ in \$(seq 1 500); do \
    kill -0 \"\$pid\" 2>/dev/null || break; \
    $EMBER_BENCH stats --port $PORT >/dev/null 2>&1 && { ready=1; break; }; \
    sleep 0.05; \
  done; \
  [ \"\$ready\" -eq 1 ] && \
  $EMBER_BENCH fill --port $PORT --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class durable && \
  $EMBER_BENCH fill --port $PORT --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class cache"

WARMUP_CMD="$EMBER_BENCH mix --port $PORT --keys <keys> --get-pct 80 \
  --durable-pct $DURABLE_PCT --ttl $TTL_SPEC --zipf 0.99 \
  --key-size <key_bytes> --value-size <val_bytes> \
  --seconds <warmup_sec> --conns <conns>"

MEASURE_CMD="rc=0; \
  $EMBER_BENCH mix --port $PORT --keys <keys> --get-pct 80 \
    --durable-pct $DURABLE_PCT --ttl $TTL_SPEC --zipf 0.99 \
    --key-size <key_bytes> --value-size <val_bytes> \
    --seconds <measure_sec> --conns <conns> \
    --out $OUT/emberkv-report-run-\$BENCH_RUN_INDEX.txt || rc=\$?; \
  sync -f $MOUNT 2>/dev/null || true; \
  awk '{print \$7}' /sys/block/$DEV_NAME/stat \
    > $OUT/emberkv-sectors-before-stop-run-\$BENCH_RUN_INDEX.txt 2>/dev/null || true; \
  if [ -f $PID_FILE ]; then \
    pid=\$(cat $PID_FILE); \
    kill -TERM \"\$pid\" 2>/dev/null || true; \
    t=0; while kill -0 \"\$pid\" 2>/dev/null && [ \"\$t\" -lt 600 ]; do \
      sleep 0.05; t=\$((t+1)); \
    done; \
    if kill -0 \"\$pid\" 2>/dev/null; then kill -KILL \"\$pid\" 2>/dev/null || true; fi; \
    rm -f $PID_FILE; \
  fi; \
  exit \$rc"

./scripts/bench-run.sh \
  --name emberkv-mixed-d30 \
  --drive "/dev/$DEV_NAME" \
  --mem-limit 8G \
  --runs 3 \
  --wipe "/dev/$DEV_NAME" \
  --i-know-this-erases "/dev/$DEV_NAME" \
  --prepare-mode both \
  --fs ext4 \
  --mount-opts noatime \
  --mount-point "$MOUNT" \
  --out-dir "$OUT" \
  --load-cmd "$LOAD_CMD" \
  --warmup-cmd "$WARMUP_CMD" \
  --measure-cmd "$MEASURE_CMD"
```

### Valkey + RocksDB shared-cgroup command template (`TO VERIFY` dual-backend driver)

Requires an external dual-backend load driver installed under `$BENCH_ROOT`
(`TO VERIFY` implementation and flags) that links RocksDB `v11.14.0` (durable
class with `sync=true`, `use_fsync=false`, `use_direct_reads=true`,
`use_direct_io_for_flush_and_compaction=true`, `bloom_bits=10`,
`compression=none`) and connects over loopback TCP to `valkey-server` (cache
class with `SET key val EX ttl_s`), generating identical Zipf `0.99`,
`--durable-pct`, and `--ttl` distributions and running an in-process warm-up
before the measured window so RocksDB's block cache is warm.

```bash
VALKEY_SRV="$BENCH_ROOT/valkey/install/bin/valkey-server"
VALKEY_CLI="$BENCH_ROOT/valkey/install/bin/valkey-cli"
DUAL_DRIVER="$BENCH_ROOT/<TO_VERIFY_DUAL_DRIVER_BIN>"
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/valkey-rocksdb-mixed-d30
PID_FILE="$OUT/valkey-mixed.pid"
PORT=6379
CONF="$OUT/valkey-mixed.conf"

# Start valkey-server inside the shared cgroup (with maxmemory set per the
# static RAM-partitioning rule), verify readiness, then populate both RocksDB
# ($MOUNT/rocksdb) and Valkey (127.0.0.1:$PORT).
LOAD_CMD="mkdir -p $MOUNT/valkey $MOUNT/rocksdb $OUT && \
  cp /path/to/verified-valkey-mixed.conf $CONF && \
  $VALKEY_SRV $CONF </dev/null >$OUT/valkey-server-run-\$BENCH_RUN_INDEX.log 2>&1 & \
  pid=\$!; echo \$pid > $PID_FILE; \
  ready=0; \
  for _ in \$(seq 1 200); do \
    kill -0 \"\$pid\" 2>/dev/null || break; \
    [ \"\$($VALKEY_CLI -h 127.0.0.1 -p $PORT ping 2>/dev/null)\" = PONG ] && { ready=1; break; }; \
    sleep 0.05; \
  done; \
  [ \"\$ready\" -eq 1 ] && \
  $DUAL_DRIVER load --valkey 127.0.0.1:$PORT --rocksdb $MOUNT/rocksdb \
    --keys <keys> --key-size <key_bytes> --value-size <val_bytes> \
    --rocksdb-cache-bytes <rocksdb_cache_bytes> <TO_VERIFY_DRIVER_FLAGS>"

WARMUP_CMD="set -o pipefail; \
  $DUAL_DRIVER run --valkey 127.0.0.1:$PORT --rocksdb $MOUNT/rocksdb \
    --keys <keys> --get-pct 80 --durable-pct 30 --ttl 60:2,3600:5,0:3 \
    --zipf 0.99 --seconds <ext_warmup_sec> --conns <conns> \
    --rocksdb-cache-bytes <rocksdb_cache_bytes> <TO_VERIFY_DRIVER_FLAGS>"

# Driver runs an in-process warm-up before measuring so RocksDB's block cache
# stays warm in-process while Valkey stays warm in the live server process.
MEASURE_CMD="set -o pipefail; rc=0; \
  $DUAL_DRIVER run --valkey 127.0.0.1:$PORT --rocksdb $MOUNT/rocksdb \
    --keys <keys> --get-pct 80 --durable-pct 30 --ttl 60:2,3600:5,0:3 \
    --zipf 0.99 --warmup-seconds <inproc_warmup_sec> --seconds <measure_sec> \
    --conns <conns> --rocksdb-cache-bytes <rocksdb_cache_bytes> \
    <TO_VERIFY_DRIVER_FLAGS> | \
    tee $OUT/valkey-rocksdb-raw-run-\$BENCH_RUN_INDEX.out || rc=\$?; \
  sync -f $MOUNT 2>/dev/null || true; \
  awk '{print \$7}' /sys/block/$DEV_NAME/stat \
    > $OUT/valkey-rocksdb-sectors-before-stop-run-\$BENCH_RUN_INDEX.txt 2>/dev/null || true; \
  if [ -f $PID_FILE ]; then \
    pid=\$(cat $PID_FILE); \
    kill -TERM \"\$pid\" 2>/dev/null || true; \
    t=0; while kill -0 \"\$pid\" 2>/dev/null && [ \"\$t\" -lt 600 ]; do \
      sleep 0.05; t=\$((t+1)); \
    done; \
    if kill -0 \"\$pid\" 2>/dev/null; then kill -KILL \"\$pid\" 2>/dev/null || true; fi; \
    rm -f $PID_FILE; \
  fi; \
  exit \$rc"

./scripts/bench-run.sh \
  --name valkey-rocksdb-mixed-d30 \
  --drive "/dev/$DEV_NAME" \
  --mem-limit 8G \
  --runs 3 \
  --wipe "/dev/$DEV_NAME" \
  --i-know-this-erases "/dev/$DEV_NAME" \
  --prepare-mode both \
  --fs ext4 \
  --mount-opts noatime \
  --mount-point "$MOUNT" \
  --out-dir "$OUT" \
  --load-cmd "$LOAD_CMD" \
  --warmup-cmd "$WARMUP_CMD" \
  --measure-cmd "$MEASURE_CMD"
```

## Points where the workload is not equivalent

1. **RAM-only vs RAM+SSD hybrid:** Valkey holds all data in RAM and evicts
   records when `maxmemory` is reached; emberkv spills read-again cache keys
   to SSD and persists durable keys on SSD. Valkey cannot run 10x-RAM durable
   workloads.
2. **No Zipf support in `valkey-benchmark`:** `valkey-benchmark.c` has no Zipf
   option (`docs/bench/research.md`). Using `valkey-benchmark` limits the
   comparison to uniform random (`--zipf 0`), fixed 16-byte keys, and fixed
   operation counts (`-n`) rather than fixed time windows (`--seconds`); Zipf
   `0.99` requires an external RESP driver.
3. **Read/write mix semantics in `valkey-benchmark`:** `valkey-benchmark -t
   get,set` runs `get` and `set` tests sequentially rather than interleaving
   them in a single mixed window (`TO VERIFY` in `valkey-benchmark.c` at
   `9.2.2`). Compare separate read-only (`-t get`) and write-only (`-t set`)
   runs, or combine equal-count sequential phases using the harmonic mean
   `2 / (1/rps_get + 1/rps_set)`. An interleaved mixed ratio requires an
   external RESP load generator.
4. **Protocol and key/value encoding:** Valkey uses RESP over TCP; emberkv uses
   its binary protocol (`docs/protocol.md`). Ensure pipeline depth is `1` on
   both sides (`-P 1` vs `emberkv-bench mix`/`ycsb`), and note that
   `emberkv-bench` verifies returned values while `valkey-benchmark` does not
   (`TO VERIFY`).
5. **Memory management and eviction:** Valkey allocates per-key objects in
   jemalloc and evicts with approximated LRU/LFU (`maxmemory-policy`); emberkv
   uses fixed 8-byte hash slots and 1 MiB FIFO segments (`RAM_NEW` /
   `RAM_HOT`).
6. **Mixed-pair static RAM split and transport asymmetry (T-9.5 item 3):**
   Pairing Valkey (cache, TCP) + RocksDB (durable, embedded) splits RAM
   statically across two engines and mixes TCP (cache) with embedded calls
   (durable), whereas `emberkv-server` shares one hot RAM region dynamically
   across both classes over one TCP protocol. Sweep static RAM splits so
   Valkey + RocksDB is not handicapped by a single guess, and state the
   transport difference explicitly in the report.
7. **Drive stat counter and shutdown flushes:** With `appendonly no` and
   `save ""`, pure-RAM Valkey writes 0 bytes to SSD. On disk-backed mixed-pair
   runs, stopping servers inside `--measure-cmd` can include shutdown flushes
   in `summary.json`'s `bytes_written`; compare against
   `*-sectors-before-stop-run-*.txt` and subtract shutdown flush bytes.

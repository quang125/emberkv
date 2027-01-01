# Garnet benchmark runbook (chosen over FASTER)

## Why Garnet instead of FASTER

Stage 9 task T-9.3 calls for "a hybrid log store from Microsoft (FASTER or
Garnet)". This runbook chooses **Garnet (`v2.2.15`, 2026-12-08)** over
standalone **FASTER (`v2.6.5`, 2024-05-07)** for four reasons:

1. Garnet is Microsoft's actively maintained server built directly on top of
   the FASTER/Tsavorite hybrid-log engine (the lineage cited in
   `docs/design.md` section 8 for 8-byte key-less hash slots and hot/cold
   hybrid logs), with a current release (`v2.2.15`, 2026-12-08), whereas
   standalone FASTER (`v2.6.5`, 2024-05-07) is older and its build and fsync
   behavior were not verified in `docs/bench/research.md`.
2. Garnet's Linux crash-durability behavior was specifically verified on
   GitHub (`microsoft/garnet#2281`), giving a concrete crash-safe
   configuration (`--device-type FileStream`) and exposing a critical bug in
   the default Linux native device.
3. Garnet is a network server speaking RESP over TCP, providing a clean
   same-machine loopback-TCP comparison against `emberkv-server` (while
   RocksDB and CacheLib cover the embedded comparisons).
4. Garnet provides an architectural reference point for hybrid-log performance
   on durable and cache workloads (there is no formal hypothesis threshold on
   Garnet in `docs/design.md` section 6).

Because Garnet is a server, it is compared over loopback TCP (`127.0.0.1`)
against `emberkv-server` (T-9.3 item 3).

## Version

- **Release tag:** `v2.2.15` (released 2026-12-08).
- **Repository:** `microsoft/garnet` on GitHub.
- **Commit SHA:** `TO VERIFY` -- after cloning `microsoft/garnet` and checking
  out tag `v2.2.15`, record `git rev-parse v2.2.15^{commit}`.
- **Version command for `scripts/bench-env.sh`:** `TO VERIFY` -- check whether
  `GarnetServer --version` prints a dotted release number on its first
  non-empty line; if not, pass
  `garnet="git -C $BENCH_ROOT/garnet describe --tags --exact-match"`.

## Install outside the repo

Install Garnet and its build toolchain outside the emberkv repository (for
example under `BENCH_ROOT=/opt/bench-systems`). Never add anything from Garnet
to emberkv's workspace (rule R5).

```bash
export BENCH_ROOT=/opt/bench-systems
mkdir -p "$BENCH_ROOT"
# TO VERIFY: check required .NET SDK version in global.json and
# main/GarnetServer/GarnetServer.csproj at tag v2.2.15 before building.
git clone https://github.com/microsoft/garnet.git "$BENCH_ROOT/garnet"
cd "$BENCH_ROOT/garnet"
git checkout v2.2.15
# TO VERIFY: exact dotnet publish / build command, target framework (e.g. net8.0
# or net9.0), output binary path for GarnetServer, and whether Resp.benchmark
# is built from benchmark/Resp.benchmark in the same repo at tag v2.2.15.
dotnet publish main/GarnetServer/GarnetServer.csproj -c Release -o "$BENCH_ROOT/garnet/bin"
```

## Durability setting

**Critical Linux durability finding (`microsoft/garnet#2281`, open 2026-10-22,
checked in `docs/bench/research.md`):**

- With `--aof --aof-commit-wait` on Garnet's **default Linux native device**,
  Garnet **never calls `fsync`** (it opens with `O_DIRECT` only). Acknowledged
  writes were lost in a power-cut test. Therefore, the default Linux native
  device **does NOT meet** the T-9.3 item 4 durability rule and must NOT be
  used for durable-class comparisons.
- Per the same issue (`microsoft/garnet#2281`), passing
  `--device-type FileStream` opens the device with `O_SYNC` and lost no
  acknowledged writes in the power-cut test.

Therefore:

- **Durable-class comparison:** MUST run with
  `--aof --aof-commit-wait --device-type FileStream`, and the report must
  state this explicitly.
- **Batching / group-commit check (`TO VERIFY`):** Verify in Garnet `v2.2.15`
  source (`--aof-commit-wait` and `FileStream` AOF commit loop) whether
  concurrent writes from multiple connections are batched into shared `O_SYNC`
  commits (group commit) or flushed one request at a time, and check whether
  any `--aof-commit-freq` flag interacts with `--aof-commit-wait`.
- **Cache-class comparison:** Run with AOF disabled (omit `--aof`,
  `--aof-commit-wait`, and `--device-type FileStream`) and configure SSD
  capacity / log compaction flags explicitly (see Configuration below).

## Configuration

Every non-default parameter and its reason (T-9.2 item 6):

| Parameter | Value | Default | Reason / status |
|---|---|---|---|
| `--aof` | enabled (durable only) | disabled (`TO VERIFY`) | Enable append-only log for crash durability. Checked in `docs/bench/research.md`. |
| `--aof-commit-wait` | enabled (durable only) | disabled (`TO VERIFY`) | Wait for AOF commit before replying to client. Checked in `docs/bench/research.md`. |
| `--device-type` | `FileStream` (durable only) | Linux native (`O_DIRECT`, no `fsync`) | Required on Linux for real crash durability (`O_SYNC`, per `microsoft/garnet#2281`). Checked in `docs/bench/research.md`. |
| `--bind`, `--port` | `127.0.0.1`, `<port>` | `TO VERIFY` | Loopback TCP on the same host, matching `emberkv-server`. `TO VERIFY` exact CLI flag names in `GarnetServer --help` at `v2.2.15`. |
| `--storage-tier` | enabled (`true`) | `TO VERIFY` | Enable SSD hybrid-log tiering for datasets larger than RAM. `TO VERIFY` exact flag name in `GarnetServer --help` at `v2.2.15`. |
| `--logdir`, `--checkpointdir` | `$MOUNT/garnet` | `TO VERIFY` | Place hybrid log, AOF, and checkpoints on the wiped benchmark SSD. `TO VERIFY` exact flag names at `v2.2.15`. |
| `--memory`, `--index`, `--page`, `--aof-memory` | sized inside `--mem-limit` | `TO VERIFY` | `docs/bench/research.md` marks Garnet's RAM caps as unanswered. `TO VERIFY` exact flag names, power-of-two constraints, and unmanaged + .NET GC heap overhead so Garnet stays under cgroup v2 `MemoryMax` with `MemorySwapMax=0`. |
| `--segment`, `--compaction-type`, `--compaction-freq`, `--compaction-max-segments` (or disk cap) | matched to emberkv `--shard-gb` (especially for cache-class runs) | `TO VERIFY` | Bound on-SSD hybrid-log growth and configure log eviction/compaction when `--storage-tier` runs without AOF so Garnet's SSD footprint matches emberkv's fixed `--shard-gb`. `TO VERIFY` exact flag names and defaults in `GarnetServer --help` at `v2.2.15`. |
| `--minthreads` / `--maxthreads` | matched to core budget | `TO VERIFY` | Control worker concurrency against emberkv. `TO VERIFY` exact threading flags in `GarnetServer --help` at `v2.2.15`. |
| Background checkpointing | disabled or matched | `TO VERIFY` | Avoid unrecorded checkpoint storms during short measure windows (or match emberkv's periodic index checkpoint). `TO VERIFY` exact flags in `v2.2.15`. |

**Sizing and cgroup notes:**

- **Client RSS inside cgroup (`scripts/bench-run.sh`):** Because
  `scripts/bench-run.sh` runs `--load-cmd`, `--warmup-cmd`, and `--measure-cmd`
  inside one `MemoryMax` cgroup, running the TCP benchmark client inside
  `bench-run.sh` charges client RSS (`.NET` `Resp.benchmark` CLR heap, or
  `emberkv-bench`'s `8 * keys` bytes `Zipf` CDF when `theta > 0`) against the
  server's `MemoryMax`. For large key counts where client RSS is material,
  either run the server inside its own capped cgroup with the TCP load
  generator outside (matching `scripts/bench-h6.sh`), or subtract client RSS
  from server RAM budgets identically on both sides and confirm
  `memory.peak < MemoryMax`.
- **emberkv sizing:** Set
  `ssd_gb >= ceil((keys * (key_bytes + val_bytes + 64)) / 0.75 / 1073741824)`
  (keeping live durable data `< 75%` of SSD capacity per `docs/design.md`
  section 5) and
  `ram_gb = (mem_limit_bytes - 13 * keys - client_rss_bytes - overhead_bytes) / 1073741824`
  (where `13 * keys` accounts for the hash index outside `--ram-gb` and
  `client_rss_bytes` includes `8 * keys` for `Zipf` if `emberkv-bench` runs
  inside the same cgroup). Pass `--force` to `emberkv-server format` when
  running non-wipe diagnostic re-runs.

## Load tool and commands wrapped in `scripts/bench-run.sh`

The commands below wipe the disk. `bench-run.sh` refuses a disk that carries an
on-disk signature, including the `ext4` left by the previous campaign: see
"On-disk signatures" in [README.md](README.md) for `--erase-signature`.

- **Load tool:** `Resp.benchmark` (from `microsoft/garnet`, `TO VERIFY` build
  and CLI flags) or an external Zipf-capable RESP benchmark client.
  - Note from `docs/bench/research.md`: `valkey-benchmark` has **no Zipf
    option**, so `valkey-benchmark` can only be used for uniform (`--zipf 0`)
    cross-checks, not for Zipf `0.99` YCSB workloads.
  - `TO VERIFY`: check whether Garnet's `Resp.benchmark` at `v2.2.15` supports
    Zipf `0.99` (`1 / (rank + 1)^0.99`) and YCSB A/B/C read/write mixes, and
    verify its exact CLI flags and stdout format (or choose an external
    Zipf-capable RESP load generator installed outside the repo).

### Garnet command (durable YCSB template)

The command below defaults to `--dry-run`; pass `--execute` to run. Run setup
steps (`mkdir`) in the foreground before starting `GarnetServer`, and manage
server startup, port-free checks, readiness, and shutdown via
`./scripts/bench-server.sh` (which saves `<pid> <starttime>` to a per-run
`run-$BENCH_RUN_INDEX-garnet.pid` file, verifies PID and `/proc/<pid>/stat`
start time before signaling, fails nonzero if the server died earlier or needs
`SIGKILL`, and refuses to start if `$PORT` is already in use; `PORT=16379`
avoids default `6379` collisions). All per-run outputs use
`run-$BENCH_RUN_INDEX-<kind>.<ext>` so `scripts/bench-run.sh` archives them on
re-runs. `MEASURE_CMD` snapshots `/sys/block/$DEV_NAME/stat` before measure,
before stop, and after stop so shutdown-flush bytes can be separated, and
records cgroup `memory.peak` before exiting.

```bash
GARNET_BIN="$BENCH_ROOT/garnet/bin/GarnetServer"
RESP_BENCH="<TO_VERIFY_RESP_BENCH_BIN>"
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/garnet-durable-ycsb-a
PORT=16379

# TO VERIFY: exact GarnetServer CLI flags for memory, index, storage-tier,
# logdir, bind, port, and FileStream AOF at v2.2.15.
SERVER_CMD="$GARNET_BIN --bind 127.0.0.1 --port $PORT \
  --storage-tier --logdir $MOUNT/garnet --checkpointdir $MOUNT/garnet \
  --memory <TO_VERIFY_MEM> --index <TO_VERIFY_INDEX> \
  --aof --aof-commit-wait --device-type FileStream"

# Run setup in foreground, verify $PORT is free and start GarnetServer directly
# (saving server PID + starttime), wait for readiness, then load keys.
LOAD_CMD="mkdir -p $MOUNT/garnet $OUT && \
  ./scripts/bench-server.sh start \
    --pid-file $OUT/run-\$BENCH_RUN_INDEX-garnet.pid \
    --log $OUT/run-\$BENCH_RUN_INDEX-garnet-server.log \
    --host 127.0.0.1 --port $PORT --ready-timeout 25 \
    -- $SERVER_CMD && \
  $RESP_BENCH <TO_VERIFY_LOAD_FLAGS_PORT_${PORT}_KEYS_SIZES>"

WARMUP_CMD="set -o pipefail; \
  $RESP_BENCH <TO_VERIFY_YCSB_A_ZIPF_099_WARMUP_FLAGS> | \
  awk '<TO_VERIFY_PARSE_OPS_PER_S>'"

# Snapshot sectors before measure, run measure window, snapshot sectors before
# stop, stop GarnetServer cleanly via bench-server.sh, snapshot sectors after
# stop, and capture cgroup memory.peak before exiting.
MEASURE_CMD="set -o pipefail; rc=0; \
  ./scripts/bench-server.sh sectors --drive $DEV_NAME \
    --out $OUT/run-\$BENCH_RUN_INDEX-sectors-before-measure.txt || rc=1; \
  if [ \"\$rc\" -eq 0 ]; then \
    $RESP_BENCH <TO_VERIFY_YCSB_A_ZIPF_099_MEASURE_FLAGS> | \
      tee $OUT/run-\$BENCH_RUN_INDEX-garnet-raw.out | \
      awk '<TO_VERIFY_PARSE_OPS_AND_LAT>' || rc=\$?; \
  fi; \
  ./scripts/bench-server.sh sectors --drive $DEV_NAME --sync-mount $MOUNT \
    --out $OUT/run-\$BENCH_RUN_INDEX-sectors-before-stop.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  ./scripts/bench-server.sh stop \
    --pid-file $OUT/run-\$BENCH_RUN_INDEX-garnet.pid --timeout 30 || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  ./scripts/bench-server.sh sectors --drive $DEV_NAME --sync-mount $MOUNT \
    --out $OUT/run-\$BENCH_RUN_INDEX-sectors-after-stop.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  ./scripts/bench-server.sh mem-peak \
    --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  exit \$rc"

./scripts/bench-run.sh \
  --name garnet-durable-ycsb-a \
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

**Cache-class runs:** Omit `--aof --aof-commit-wait --device-type FileStream`
from `SERVER_CMD` and add Garnet's SSD hybrid-log cap and compaction settings
(`--segment`, `--compaction-type`, `--compaction-freq`,
`--compaction-max-segments` or equivalent disk cap, `TO VERIFY` in
`GarnetServer --help` at `v2.2.15`) so Garnet bounds on-SSD storage similarly
to emberkv's fixed `--shard-gb`. On the paired emberkv command below, replace
`--class durable` with `--class cache` in `LOAD_CMD`, `WARMUP_CMD`, and
`MEASURE_CMD`.

### Paired emberkv command (TCP server)

All `emberkv-server` and `emberkv-bench` flags below are checked against
`crates/emberkv-server/src/lib.rs` and `crates/emberkv-bench/src/lib.rs`.
Add `--force` to `emberkv-server format` if running non-wipe diagnostic
re-runs. On YCSB C (`--workload c`), omitting `--allow-misses` causes any
miss to exit nonzero.

```bash
EMBER_SRV=./target/release/emberkv-server
EMBER_BENCH=./target/release/emberkv-bench
DEV_NAME="<nvme_dev>"
MOUNT=/mnt/bench-ssd
OUT=./bench-results/emberkv-tcp-durable-ycsb-a
PORT=17000

LOAD_CMD="mkdir -p $OUT && \
  $EMBER_SRV format --dir $MOUNT/emberkv --shards 1 \
    --shard-gb <ssd_gb> --max-keys <keys> && \
  ./scripts/bench-server.sh start \
    --pid-file $OUT/run-\$BENCH_RUN_INDEX-emberkv.pid \
    --log $OUT/run-\$BENCH_RUN_INDEX-emberkv-server.log \
    --host 127.0.0.1 --port $PORT --ready-timeout 25 \
    --ready-cmd '$EMBER_BENCH stats --port $PORT' \
    -- $EMBER_SRV run --dir $MOUNT/emberkv --port $PORT --ram-gb <ram_gb> && \
  $EMBER_BENCH fill --port $PORT --keys <keys> --key-size <key_bytes> \
    --value-size <val_bytes> --class durable"

WARMUP_CMD="$EMBER_BENCH ycsb --workload a --port $PORT --keys <keys> \
  --key-size <key_bytes> --value-size <val_bytes> --class durable \
  --zipf 0.99 --seconds <warmup_sec> --conns <conns>"

MEASURE_CMD="rc=0; \
  ./scripts/bench-server.sh sectors --drive $DEV_NAME \
    --out $OUT/run-\$BENCH_RUN_INDEX-sectors-before-measure.txt || rc=1; \
  if [ \"\$rc\" -eq 0 ]; then \
    $EMBER_BENCH ycsb --workload a --port $PORT --keys <keys> \
      --key-size <key_bytes> --value-size <val_bytes> --class durable \
      --zipf 0.99 --seconds <measure_sec> --conns <conns> \
      --out $OUT/run-\$BENCH_RUN_INDEX-emberkv-report.txt || rc=\$?; \
  fi; \
  ./scripts/bench-server.sh sectors --drive $DEV_NAME --sync-mount $MOUNT \
    --out $OUT/run-\$BENCH_RUN_INDEX-sectors-before-stop.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  ./scripts/bench-server.sh stop \
    --pid-file $OUT/run-\$BENCH_RUN_INDEX-emberkv.pid --timeout 30 || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  ./scripts/bench-server.sh sectors --drive $DEV_NAME --sync-mount $MOUNT \
    --out $OUT/run-\$BENCH_RUN_INDEX-sectors-after-stop.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  ./scripts/bench-server.sh mem-peak \
    --out $OUT/run-\$BENCH_RUN_INDEX-memory-peak.txt || { [ \"\$rc\" -eq 0 ] && rc=1; }; \
  exit \$rc"

./scripts/bench-run.sh \
  --name emberkv-tcp-durable-ycsb-a \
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

1. **Durability I/O backend (`FileStream` + `O_SYNC` vs `io_uring` + `O_DIRECT`
   + batched `fdatasync`):** Because `microsoft/garnet#2281` disqualifies
   Garnet's default Linux native device for durable writes, Garnet must run on
   `--device-type FileStream` (`O_SYNC`). `FileStream` has different I/O
   overhead, page-cache interaction, and batching behavior (`TO VERIFY`) than
   both Garnet's native Linux device and emberkv's `io_uring` + `O_DIRECT`
   group commit.
2. **Shutdown flushes inside `--measure-cmd`:** Because `scripts/bench-run.sh`
   reads `/sys/block/<drive>/stat` around `--measure-cmd` and the server is
   stopped at the end of `--measure-cmd`, any shutdown checkpoint or AOF flush
   is counted in `summary.json`'s `bytes_written`. Use the three saved sector
   files (`run-<i>-sectors-before-measure.txt`,
   `run-<i>-sectors-before-stop.txt`, `run-<i>-sectors-after-stop.txt`) to
   compute `measure_bytes_written = (before_stop - before_measure) * 512` and
   `shutdown_flush_bytes = (after_stop - before_stop) * 512` when reporting
   steady-state write amplification (especially on read-only YCSB C).
3. **Wire protocol and client routing:** Garnet uses RESP over TCP; emberkv
   uses its binary protocol (`docs/protocol.md`) with shard-routed connections.
   `emberkv-bench ycsb` uses pipeline depth 1 per connection; match the RESP
   client's concurrency and pipeline depth (`1`) explicitly.
4. **Key distribution (Zipf 0.99):** Verify whether `Resp.benchmark` or the
   chosen RESP client implements exact Zipf `1 / (rank + 1)^0.99` matching
   `emberkv-bench` (`TO VERIFY`).
5. **Single-class vs two-class store:** Garnet stores all keys in one Tsavorite
   hybrid log rather than separate cache and durable classes with shared hot
   RAM and TTL-banded cache segments dropped whole on expiry.
6. **Runtime and memory management:** Garnet runs on the .NET CLR (GC heap plus
   unmanaged Tsavorite log/index memory); emberkv is native Rust with fixed
   segment and index accounting.
7. **Threading / sharding:** `emberkv-server` currently runs 1 shard thread
   (`--shards 1` until Stage 8), whereas Garnet uses .NET thread-pool workers
   and Tsavorite epoch concurrency (`TO VERIFY` single-core vs multi-core
   parity).
8. **Server lifecycle on failed runs:** If `--load-cmd` or `--warmup-cmd`
   aborts before `--measure-cmd`, `bench-run.sh` stops the background
   `GarnetServer` or `emberkv-server` process (process group and cgroup) before
   it unmounts `$MOUNT`. If it reports that it cannot confirm the workload
   stopped, stop the process by its saved PID before retrying.

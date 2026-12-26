#!/usr/bin/env bash
# Measurement gate (process/PROCESS.md section 3): scripts/bench.sh <name>
# Each hypothesis measurement adds a name here. The script only prints the numbers
# it measured; comparing them with thresholds belongs in the stage close report.
#
#   scripts/bench.sh h1    index RAM per key (docs/design.md section 6, H1):
#                          fill a --ram-only server with H1_KEYS keys (default 10 000 000,
#                          16-byte keys and values), read STATS, print
#                          H1 = index_bytes / index_used_slots.
#                          Exits non-zero unless index_used_slots equals the number of keys.
#   scripts/bench.sh cold  cold durable GET read amplification (docs/stages/stage-4.md, T-4.7):
#                          fill a 64-segment RAM store with COLD_KEYS durable keys
#                          (default 160 000, 16-byte keys, 4 096-byte values), warm the hot
#                          area, run Zipf 0.99 GETs for COLD_SECONDS (default 30), and print
#                          ram_hit and reads_per_cold_get from STATS deltas.
#   scripts/bench.sh h2    cache write amplification (docs/stages/stage-5.md, T-5.6): replay
#   scripts/bench.sh h3    a public Twitter cache trace (unpacked CSV, never in the repo) twice,
#                          with TTL classes on and with --no-ttl-classes, each on a new
#                          temporary store, and print from STATS deltas over the replay
#                            H2 = ssd_bytes_c / client_bytes_cache
#                            H3 = 100 * cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)
#                          Both subcommands run the same measurement; they differ only in
#                          which line is first. Variables: TRACE_FILE (required), TRACE_SPEED
#                          (default 60, the server's --wall-scale and the replay's --speed),
#                          TRACE_SECONDS (default 86400, trace time replayed), TRACE_RAM_GB,
#                          TRACE_SSD_GB, TRACE_MAX_KEYS. Prints no verdict. A missing
#                          TRACE_FILE or a denominator of 0 prints H2=INCONCLUSIVE reason=...
#                          (H3=...) and exits with code 3.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SERVER_PID=""
STATS_FILE=""
DATA_DIR=""

cleanup() {
    # Stop only the server this script started, by its own PID.
    if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    if [[ -n "$STATS_FILE" ]]; then
        rm -f "$STATS_FILE"
    fi
    # Remove only the temporary store directory this script created.
    if [[ -n "$DATA_DIR" ]]; then
        rm -rf "$DATA_DIR"
    fi
}
trap cleanup EXIT

# A TCP port nothing accepts connections on right now.
free_port() {
    local port
    for port in $(shuf -i 20000-60000 -n 50); do
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
            echo "$port"
            return 0
        fi
    done
    echo "no free port found" >&2
    return 1
}

# Value of counter $1 in the STATS text in $2 (default $STATS_FILE).
counter() {
    local file="${2:-$STATS_FILE}"
    awk -F= -v name="$1" '$1 == name { print $2 }' "$file"
}

# Non-negative delta of counter $1 between STATS files $2 (before) and $3 (after).
delta() {
    local name="$1" before_file="$2" after_file="$3"
    local before after
    before="$(counter "$name" "$before_file")"
    after="$(counter "$name" "$after_file")"
    if [[ ! "$before" =~ ^[0-9]+$ || ! "$after" =~ ^[0-9]+$ ]]; then
        echo "cold: missing or invalid counter $name in STATS" >&2
        return 1
    fi
    if ((after < before)); then
        echo "cold: counter $name decreased ($before -> $after)" >&2
        return 1
    fi
    echo $((after - before))
}

bench_h1() {
    local keys="${H1_KEYS:-10000000}"
    local key_size=16 value_size=16
    local ram_gb="${H1_RAM_GB:-4}"

    cargo build --release -q -p emberkv-server -p emberkv-bench
    local server="$ROOT/target/release/emberkv-server"
    local bench="$ROOT/target/release/emberkv-bench"

    local port
    port="$(free_port)"
    echo "h1: keys=$keys key_size=$key_size value_size=$value_size ram_gb=$ram_gb port=$port"
    "$server" run --ram-only --port "$port" --ram-gb "$ram_gb" --max-keys "$keys" &
    SERVER_PID=$!

    # Wait until the server accepts connections (or died).
    local tries=0
    until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "h1: the server exited before listening" >&2
            exit 1
        fi
        tries=$((tries + 1))
        if ((tries > 500)); then
            echo "h1: the server never listened" >&2
            exit 1
        fi
        sleep 0.02
    done

    "$bench" fill --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class cache

    STATS_FILE="$(mktemp)"
    "$bench" stats --port "$port" >"$STATS_FILE"

    local used bytes
    used="$(counter index_used_slots)"
    bytes="$(counter index_bytes)"
    echo "index_used_slots=$used"
    echo "index_bytes=$bytes"
    if [[ "$used" != "$keys" ]]; then
        echo "h1: index_used_slots is $used, expected $keys; no H1 is printed" >&2
        exit 1
    fi
    awk -v b="$bytes" -v u="$used" 'BEGIN { printf "H1=%.4f bytes per key\n", b / u }'
}

bench_cold() {
    local keys="${COLD_KEYS:-160000}"
    local seconds="${COLD_SECONDS:-30}"
    local warmup="${COLD_WARMUP_SECONDS:-5}"
    local conns="${COLD_CONNS:-16}"
    local key_size=16 value_size=4096
    local shard_gb=2 ram_gb=0.0625

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    local server="$bin_dir/emberkv-server"
    local bench="$bin_dir/emberkv-bench"

    mkdir -p "$ROOT/target"
    DATA_DIR="$(mktemp -d "$ROOT/target/bench-cold.XXXXXX")"

    "$server" format --dir "$DATA_DIR" --shards 1 --shard-gb "$shard_gb" --max-keys "$keys"

    local port
    port="$(free_port)"
    "$server" run --dir "$DATA_DIR" --port "$port" --ram-gb "$ram_gb" &
    SERVER_PID=$!

    # Wait until STATS succeeds (an open port is not enough while Booting).
    local tries=0
    until "$bench" stats --port "$port" >/dev/null 2>&1; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "cold: the server exited before becoming ready" >&2
            exit 1
        fi
        tries=$((tries + 1))
        if ((tries > 500)); then
            echo "cold: the server never became ready" >&2
            exit 1
        fi
        sleep 0.05
    done

    "$bench" fill --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable

    # Short warmup to populate the hot area before taking the baseline STATS.
    "$bench" mix --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable --get-pct 100 \
        --seconds "$warmup" --conns "$conns" --zipf 0.99 >/dev/null

    local stats_before="$DATA_DIR/stats-before"
    local stats_after="$DATA_DIR/stats-after"
    "$bench" stats --port "$port" >"$stats_before"

    "$bench" mix --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable --get-pct 100 \
        --seconds "$seconds" --conns "$conns" --zipf 0.99 >/dev/null

    "$bench" stats --port "$port" >"$stats_after"

    local d_gets d_hit_ram d_hit_ssd d_miss d_ssd_reads d_retries d_corrupt d_err_read
    d_gets="$(delta get_durable "$stats_before" "$stats_after")"
    d_hit_ram="$(delta hit_ram_durable "$stats_before" "$stats_after")"
    d_hit_ssd="$(delta hit_ssd_durable "$stats_before" "$stats_after")"
    d_miss="$(delta miss_durable "$stats_before" "$stats_after")"
    d_ssd_reads="$(delta ssd_reads_get "$stats_before" "$stats_after")"
    d_retries="$(delta read_retries "$stats_before" "$stats_after")"
    d_corrupt="$(delta err_corrupt "$stats_before" "$stats_after")"
    d_err_read="$(delta err_read "$stats_before" "$stats_after")"

    if ((d_gets == 0)); then
        echo "cold: get_durable delta is 0" >&2
        exit 1
    fi
    if ((d_hit_ssd == 0)); then
        echo "cold: hit_ssd_durable delta is 0" >&2
        exit 1
    fi
    if ((d_miss != 0 || d_corrupt != 0 || d_err_read != 0)); then
        echo "cold: unexpected errors/misses (miss_durable=$d_miss err_corrupt=$d_corrupt err_read=$d_err_read)" >&2
        exit 1
    fi

    LC_ALL=C awk \
        -v ram="$d_hit_ram" \
        -v gets="$d_gets" \
        -v reads="$d_ssd_reads" \
        -v cold="$d_hit_ssd" \
        -v retries="$d_retries" \
        'BEGIN { printf "cold: ram_hit=%.4f reads_per_cold_get=%.4f gets=%s cold_gets=%s read_retries=%s\n", ram / gets, reads / cold, gets, cold, retries }'
}

# --- h2 and h3: replay of a public cache trace -----------------------------------

# Stops the server this script started, by its own PID, and waits for it.
stop_server() {
    if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    SERVER_PID=""
}

# Deletes the temporary store directory this script made with mktemp -d, and
# nothing else.
remove_data_dir() {
    if [[ -n "$DATA_DIR" ]]; then
        rm -rf "$DATA_DIR"
    fi
    DATA_DIR=""
}

# Value of "name=value" in the output text $2 (empty when absent).
field() {
    awk -F= -v name="$1" '$1 == name { print $2 }' <<<"$2"
}

# One replay on a new store: $1 = "on" (TTL classes on) or "off" (--no-ttl-classes).
# Sets RUN_* variables with the differences of the counters over the replay.
trace_run() {
    local mode="$1" sub="$2"
    local k="$TRACE_SPEED"
    local flags=()
    if [[ "$mode" == "off" ]]; then
        flags=(--no-ttl-classes)
    fi

    mkdir -p "$ROOT/target"
    DATA_DIR="$(mktemp -d "$ROOT/target/bench-trace.XXXXXX")"
    "$SERVER_BIN" format --dir "$DATA_DIR" --shards 1 --shard-gb "$TRACE_SSD_GB" \
        --max-keys "$TRACE_MAX_KEYS" >/dev/null

    local port
    port="$(free_port)"
    "$SERVER_BIN" run --dir "$DATA_DIR" --port "$port" --ram-gb "$TRACE_RAM_GB" \
        --wall-scale "$k" "${flags[@]}" &
    SERVER_PID=$!

    # Wait until STATS succeeds (an open port is not enough while Booting).
    local tries=0
    until "$BENCH_BIN" stats --port "$port" >/dev/null 2>&1; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "$sub: the server exited before becoming ready" >&2
            exit 1
        fi
        tries=$((tries + 1))
        if ((tries > 1000)); then
            echo "$sub: the server never became ready" >&2
            exit 1
        fi
        sleep 0.05
    done

    local before="$DATA_DIR/stats-before" after="$DATA_DIR/stats-after"
    "$BENCH_BIN" stats --port "$port" >"$before"
    local summary
    summary="$("$BENCH_BIN" trace --file "$TRACE_FILE" --port "$port" --speed "$k" \
        --max-seconds "$TRACE_SECONDS")"
    "$BENCH_BIN" stats --port "$port" >"$after"

    RUN_CLIENT_BYTES="$(delta client_bytes_cache "$before" "$after")"
    RUN_SSD_BYTES="$(delta ssd_bytes_c "$before" "$after")"
    RUN_EXPIRED="$(delta cseg_freed_expired "$before" "$after")"
    RUN_EVICTED="$(delta cseg_freed_evicted "$before" "$after")"
    RUN_CORRUPT="$(delta err_corrupt "$before" "$after")"
    RUN_ERR_READ="$(delta err_read "$before" "$after")"
    RUN_DROP="$(delta ram_drop_no_space "$before" "$after")"
    RUN_ERR_FULL="$(field err_full "$summary")"
    RUN_SKIPPED_PCT="$(field skipped_pct "$summary")"
    RUN_TOTAL="$(field total "$summary")"
    RUN_SENT="$(field sent "$summary")"

    stop_server
    remove_data_dir
}

# Prints "H2=... H3=..." style lines for one run; sets RUN_INCONCLUSIVE to 1
# when a denominator is 0.
trace_report() {
    local mode="$1" head="$2"
    local label="ttl_classes_$mode"
    local h2 h3
    if ((RUN_CLIENT_BYTES == 0)); then
        h2="INCONCLUSIVE reason=client_bytes_cache_delta_is_0"
        RUN_INCONCLUSIVE=1
    else
        h2="$(LC_ALL=C awk -v s="$RUN_SSD_BYTES" -v c="$RUN_CLIENT_BYTES" 'BEGIN { printf "%.4f", s / c }')"
    fi
    if ((RUN_EXPIRED + RUN_EVICTED == 0)); then
        h3="INCONCLUSIVE reason=cseg_freed_expired_plus_cseg_freed_evicted_is_0"
        RUN_INCONCLUSIVE=1
    else
        h3="$(LC_ALL=C awk -v e="$RUN_EXPIRED" -v v="$RUN_EVICTED" 'BEGIN { printf "%.2f", 100 * e / (e + v) }')"
    fi
    echo "run=$label"
    if [[ "$head" == "h2" ]]; then
        echo "H2=$h2"
        echo "H3=$h3"
    else
        echo "H3=$h3"
        echo "H2=$h2"
    fi
    echo "ssd_bytes_c=$RUN_SSD_BYTES client_bytes_cache=$RUN_CLIENT_BYTES"
    echo "cseg_freed_expired=$RUN_EXPIRED cseg_freed_evicted=$RUN_EVICTED"
    echo "err_corrupt=$RUN_CORRUPT err_read=$RUN_ERR_READ ram_drop_no_space=$RUN_DROP err_full=$RUN_ERR_FULL"
    echo "total=$RUN_TOTAL sent=$RUN_SENT skipped_pct=$RUN_SKIPPED_PCT"
}

bench_trace() {
    local sub="$1"
    local upper
    upper="$(tr '[:lower:]' '[:upper:]' <<<"$sub")"
    TRACE_SPEED="${TRACE_SPEED:-60}"
    TRACE_SECONDS="${TRACE_SECONDS:-86400}"
    TRACE_RAM_GB="${TRACE_RAM_GB:-1}"
    TRACE_SSD_GB="${TRACE_SSD_GB:-8}"
    TRACE_MAX_KEYS="${TRACE_MAX_KEYS:-4000000}"

    if [[ -z "${TRACE_FILE:-}" ]]; then
        echo "$upper=INCONCLUSIVE reason=TRACE_FILE is not set (no public trace available)"
        exit 3
    fi
    if [[ ! -f "$TRACE_FILE" ]]; then
        echo "$upper=INCONCLUSIVE reason=TRACE_FILE is not a file: $TRACE_FILE"
        exit 3
    fi
    if [[ ! "$TRACE_SPEED" =~ ^[1-9][0-9]*$ ]]; then
        echo "$sub: TRACE_SPEED must be a whole number of at least 1" >&2
        exit 2
    fi

    cargo build --release -q -p emberkv-server -p emberkv-bench
    SERVER_BIN="$ROOT/target/release/emberkv-server"
    BENCH_BIN="$ROOT/target/release/emberkv-bench"

    local platform="Linux"
    if grep -qi microsoft /proc/version 2>/dev/null; then
        platform="WSL2"
    fi
    echo "$sub: trace_file=$TRACE_FILE k=$TRACE_SPEED trace_seconds=$TRACE_SECONDS" \
        "ram_gb=$TRACE_RAM_GB ssd_gb=$TRACE_SSD_GB max_keys=$TRACE_MAX_KEYS platform=$platform"

    RUN_INCONCLUSIVE=0
    local mode
    for mode in on off; do
        trace_run "$mode" "$sub"
        trace_report "$mode" "$sub"
    done
    if ((RUN_INCONCLUSIVE != 0)); then
        exit 3
    fi
}

case "${1:-}" in
h1)
    bench_h1
    ;;
cold)
    bench_cold
    ;;
h2 | h3)
    bench_trace "$1"
    ;;
*)
    echo "usage: scripts/bench.sh h1|cold|h2|h3" >&2
    exit 2
    ;;
esac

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
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SERVER_PID=""
STATS_FILE=""

cleanup() {
    # Stop only the server this script started, by its own PID.
    if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    if [[ -n "$STATS_FILE" ]]; then
        rm -f "$STATS_FILE"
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

# Value of counter $1 in the STATS text in $STATS_FILE.
counter() {
    awk -F= -v name="$1" '$1 == name { print $2 }' "$STATS_FILE"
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

case "${1:-}" in
h1)
    bench_h1
    ;;
*)
    echo "usage: scripts/bench.sh h1" >&2
    exit 2
    ;;
esac

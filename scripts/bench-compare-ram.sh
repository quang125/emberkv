#!/usr/bin/env bash
# Compare emberkv, Redis and Valkey as in-memory caches over loopback TCP
# (docs/stages/stage-9.md T-9.8, docs/bench/redis.md).
#
# One load generator (emberkv-bench) drives all three systems: the emberkv
# binary protocol for emberkv, --proto resp for Redis and Valkey.
#
# One run of one system = fresh server, fill of all keys, check that all keys
# are stored, in-process warm-up plus measured window, check again, stop.
# Only one server runs at a time. The order of the systems rotates per run.
#
# SAFETY:
#   - Default subcommand is "plan" (prints commands only; starts nothing).
#   - Starts and stops only its own processes, by PID. Never pkill/killall.
#   - Writes only below --out, --store-dir and its own temporary directory.
#   - Never touches block devices, never needs root.
set -euo pipefail

LC_ALL=C
export LC_ALL

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT
readonly ENV_SCRIPT="$ROOT/scripts/bench-env.sh"
readonly KEY_SIZE=16
readonly HOST=127.0.0.1
readonly EXPECT_REDIS=8.12.2
readonly EXPECT_VALKEY=9.2.2

# --- Defaults (environment, overridden by flags) ---
REDIS_SERVER="${REDIS_SERVER:-redis-server}"
VALKEY_SERVER="${VALKEY_SERVER:-valkey-server}"
REDIS_CLI="${REDIS_CLI:-}"
VALKEY_CLI="${VALKEY_CLI:-}"
BENCH_BIN_DIR="${BENCH_BIN_DIR:-$ROOT/target/release}"
KEYS="${KEYS:-1000000}"
VALUE_SIZES="${VALUE_SIZES:-100 1024}"
GET_PCTS="${GET_PCTS:-100 95 0}"
ZIPFS="${ZIPFS:-0 0.99}"
PIPELINES="${PIPELINES:-1 16}"
CONFIGS="${CONFIGS:-single multi}"
SYSTEMS="${SYSTEMS:-emberkv redis valkey}"
CONNS="${CONNS:-32}"
SECONDS_MEASURE="${SECONDS_MEASURE:-30}"
WARMUP_SECONDS="${WARMUP_SECONDS:-5}"
RUNS="${RUNS:-3}"
MEMORY_MB="${MEMORY_MB:-4096}"
THREADS="${THREADS:-4}"
SERVER_CORES="${SERVER_CORES:-0-3}"
GEN_CORES="${GEN_CORES:-4-7}"
BASE_PORT="${BASE_PORT:-27100}"
STORE_DIR="${STORE_DIR:-}"
SHARD_GB="${SHARD_GB:-2}"
EMBER_ALLOW_BUFFERED="${EMBER_ALLOW_BUFFERED:-0}"
READY_TIMEOUT="${READY_TIMEOUT:-30}"
OUT=""

# --- Process and temporary state ---
SERVER_PID=""
CHILD_PID=""
TMP_DIR=""
STORE_TMP=""
REASON=""

usage() {
    cat <<EOF
usage: scripts/bench-compare-ram.sh [plan|run|table] [options]

  plan               Print every command of every run; start nothing (default)
  run --out <dir>    Execute the runs and write raw results to <dir>
  table --out <dir>  Print a Markdown table from the results in <dir>

Options (environment variable in brackets; lists are quoted and space separated):
  --redis-server <path>   [REDIS_SERVER]
  --valkey-server <path>  [VALKEY_SERVER]
  --redis-cli <path>      [REDIS_CLI]   default: redis-cli beside redis-server
  --valkey-cli <path>     [VALKEY_CLI]  default: valkey-cli beside valkey-server
  --bench-bin-dir <dir>   [BENCH_BIN_DIR] emberkv-server and emberkv-bench
  --keys <n>              [KEYS=$KEYS] keys of $KEY_SIZE bytes
  --value-sizes <list>    [VALUE_SIZES="$VALUE_SIZES"]
  --get-pcts <list>       [GET_PCTS="$GET_PCTS"]
  --zipfs <list>          [ZIPFS="$ZIPFS"] 0 is uniform
  --pipelines <list>      [PIPELINES="$PIPELINES"]
  --configs <list>        [CONFIGS="$CONFIGS"]
  --systems <list>        [SYSTEMS="$SYSTEMS"]
  --conns <n>             [CONNS=$CONNS]
  --seconds <s>           [SECONDS_MEASURE=$SECONDS_MEASURE] measured window
  --warmup-seconds <s>    [WARMUP_SECONDS=$WARMUP_SECONDS] warm-up window; 0 = none
  --runs <n>              [RUNS=$RUNS]
  --memory-mb <n>         [MEMORY_MB=$MEMORY_MB] maxmemory and emberkv --ram-gb
  --threads <n>           [THREADS=$THREADS] multi: emberkv shards, Redis/Valkey io-threads
  --server-cores <list>   [SERVER_CORES=$SERVER_CORES] single uses the first one
  --gen-cores <list>      [GEN_CORES=$GEN_CORES] load generator; disjoint from server cores
  --base-port <n>         [BASE_PORT=$BASE_PORT] emberkv shard i uses base+i
  --store-dir <dir>       [STORE_DIR] parent of the emberkv multi store (default: temp dir)
  --shard-gb <gib>        [SHARD_GB=$SHARD_GB] file size of one emberkv multi shard
  -h, --help
EMBER_ALLOW_BUFFERED=1 passes --allow-buffered to the emberkv multi server.
EOF
}

die() {
    echo "bench-compare-ram: error: $*" >&2
    exit 1
}

die_usage() {
    echo "bench-compare-ram: usage error: $*" >&2
    exit 2
}

# "0-2,5" -> "0,1,2,5"
expand_cores() {
    local part a b i out=""
    local -a parts
    [[ "$1" =~ ^[0-9]+(-[0-9]+)?(,[0-9]+(-[0-9]+)?)*$ ]] || return 1
    IFS=, read -r -a parts <<<"$1"
    for part in "${parts[@]}"; do
        a="${part%-*}"
        b="${part#*-}"
        ((10#$a <= 10#$b)) || return 1
        for ((i = 10#$a; i <= 10#$b; i++)); do
            out+="${out:+,}$i"
        done
    done
    printf '%s' "$out"
}

parse_args() {
    SUBCOMMAND=plan
    case "${1:-}" in
        plan | run | table)
            SUBCOMMAND="$1"
            shift
            ;;
    esac
    while (($# > 0)); do
        case "$1" in
            -h | --help)
                usage
                exit 0
                ;;
        esac
        (($# >= 2)) || die_usage "$1 needs a value or is unknown"
        case "$1" in
            --out) OUT="$2" ;;
            --redis-server) REDIS_SERVER="$2" ;;
            --valkey-server) VALKEY_SERVER="$2" ;;
            --redis-cli) REDIS_CLI="$2" ;;
            --valkey-cli) VALKEY_CLI="$2" ;;
            --bench-bin-dir) BENCH_BIN_DIR="$2" ;;
            --keys) KEYS="$2" ;;
            --value-sizes) VALUE_SIZES="$2" ;;
            --get-pcts) GET_PCTS="$2" ;;
            --zipfs) ZIPFS="$2" ;;
            --pipelines) PIPELINES="$2" ;;
            --configs) CONFIGS="$2" ;;
            --systems) SYSTEMS="$2" ;;
            --conns) CONNS="$2" ;;
            --seconds) SECONDS_MEASURE="$2" ;;
            --warmup-seconds) WARMUP_SECONDS="$2" ;;
            --runs) RUNS="$2" ;;
            --memory-mb) MEMORY_MB="$2" ;;
            --threads) THREADS="$2" ;;
            --server-cores) SERVER_CORES="$2" ;;
            --gen-cores) GEN_CORES="$2" ;;
            --base-port) BASE_PORT="$2" ;;
            --store-dir) STORE_DIR="$2" ;;
            --shard-gb) SHARD_GB="$2" ;;
            *) die_usage "unknown argument: $1" ;;
        esac
        shift 2
    done
}

validate() {
    local name v c largest=0
    for name in KEYS CONNS SECONDS_MEASURE RUNS MEMORY_MB THREADS BASE_PORT SHARD_GB READY_TIMEOUT; do
        [[ "${!name}" =~ ^[1-9][0-9]*$ ]] || die_usage "$name must be a positive integer: ${!name}"
    done
    [[ "$WARMUP_SECONDS" =~ ^(0|[1-9][0-9]*)$ ]] || die_usage "WARMUP_SECONDS must be an integer"
    for v in $VALUE_SIZES; do
        [[ "$v" =~ ^[1-9][0-9]*$ ]] || die_usage "bad value size: $v"
        ((v <= largest)) || largest="$v"
    done
    for v in $GET_PCTS; do
        [[ "$v" =~ ^(100|[1-9]?[0-9])$ ]] || die_usage "bad GET percentage: $v"
    done
    for v in $ZIPFS; do
        [[ "$v" =~ ^[0-9]+(\.[0-9]+)?$ ]] || die_usage "bad Zipf theta: $v"
    done
    for v in $PIPELINES; do
        [[ "$v" =~ ^[1-9][0-9]*$ ]] && ((v <= 1023)) || die_usage "bad pipeline depth: $v"
    done
    for v in $CONFIGS; do
        [[ "$v" == single || "$v" == multi ]] || die_usage "bad config: $v"
    done
    for v in $SYSTEMS; do
        [[ "$v" == emberkv || "$v" == redis || "$v" == valkey ]] || die_usage "bad system: $v"
    done
    for name in VALUE_SIZES GET_PCTS ZIPFS PIPELINES CONFIGS SYSTEMS; do
        [[ -n "${!name// /}" ]] || die_usage "$name is empty"
    done

    # The budget must stay above the data, or the systems would evict.
    local data=$((KEYS * (KEY_SIZE + largest + 100)))
    ((MEMORY_MB * 1048576 >= 2 * data)) \
        || die_usage "--memory-mb $MEMORY_MB is below twice the data size ($((2 * data / 1048576 + 1)) MB needed)"

    SERVER_LIST="$(expand_cores "$SERVER_CORES")" || die_usage "bad --server-cores: $SERVER_CORES"
    GEN_LIST="$(expand_cores "$GEN_CORES")" || die_usage "bad --gen-cores: $GEN_CORES"
    for c in ${GEN_LIST//,/ }; do
        [[ ",$SERVER_LIST," != *",$c,"* ]] || die_usage "core $c is in both core lists"
    done
    if [[ " $CONFIGS " == *" multi "* ]]; then
        local -a cores
        IFS=, read -r -a cores <<<"$SERVER_LIST"
        ((${#cores[@]} >= THREADS)) \
            || die_usage "--server-cores has fewer cores than --threads $THREADS"
    fi

    [[ -n "$REDIS_CLI" ]] || REDIS_CLI="$(sibling "$REDIS_SERVER" redis-cli)"
    [[ -n "$VALKEY_CLI" ]] || VALKEY_CLI="$(sibling "$VALKEY_SERVER" valkey-cli)"
}

sibling() {
    if [[ "$1" == */* ]]; then
        printf '%s/%s' "${1%/*}" "$2"
    else
        printf '%s' "$2"
    fi
}

# --- Matrix ---

# One line per run in execution order:
#   run cell config value_size get_pct zipf pipeline system
matrix() {
    local run config v g z p i n cell
    local -a systems
    read -r -a systems <<<"$SYSTEMS"
    n=${#systems[@]}
    for ((run = 1; run <= RUNS; run++)); do
        for config in $CONFIGS; do
            for v in $VALUE_SIZES; do
                for g in $GET_PCTS; do
                    for z in $ZIPFS; do
                        for p in $PIPELINES; do
                            cell="$config-v$v-g$g-z$z-p$p"
                            for ((i = 0; i < n; i++)); do
                                echo "$run $cell $config $v $g $z $p ${systems[(i + run - 1) % n]}"
                            done
                        done
                    done
                done
            done
        done
    done
}

# --- Commands (shared by plan and run) ---

server_cores_of() {
    if [[ "$1" == single ]]; then
        printf '%s' "${SERVER_LIST%%,*}"
    else
        printf '%s' "$SERVER_LIST"
    fi
}

shards_of() {
    if [[ "$1" == multi ]]; then echo "$THREADS"; else echo 1; fi
}

# Sets FORMAT_CMD (may be empty), SERVER_CMD and STORE for one system.
build_server() {
    local system="$1" config="$2" tmp="$3" store="$4" cores bin threads ram_gb
    cores="$(server_cores_of "$config")"
    threads="$(shards_of "$config")"
    FORMAT_CMD=()
    case "$system" in
        emberkv)
            ram_gb="$(awk -v m="$MEMORY_MB" 'BEGIN { printf "%.4f", m / 1024 }')"
            if [[ "$config" == single ]]; then
                SERVER_CMD=(taskset -c "$cores" "$BENCH_BIN_DIR/emberkv-server" run --ram-only
                    --port "$BASE_PORT" --ram-gb "$ram_gb" --max-keys "$KEYS")
            else
                FORMAT_CMD=("$BENCH_BIN_DIR/emberkv-server" format --dir "$store"
                    --shards "$threads" --shard-gb "$SHARD_GB"
                    --max-keys "$((KEYS * 5 / (4 * threads) + 1))")
                SERVER_CMD=(taskset -c "$cores" "$BENCH_BIN_DIR/emberkv-server" run --dir "$store"
                    --port "$BASE_PORT" --ram-gb "$ram_gb" --pin)
                [[ "$EMBER_ALLOW_BUFFERED" != 1 ]] || SERVER_CMD+=(--allow-buffered)
            fi
            ;;
        redis | valkey)
            if [[ "$system" == redis ]]; then bin="$REDIS_SERVER"; else bin="$VALKEY_SERVER"; fi
            SERVER_CMD=(taskset -c "$cores" "$bin" --bind "$HOST" --port "$BASE_PORT"
                --daemonize no --dir "$tmp" --save "" --appendonly no
                --maxmemory "$((MEMORY_MB * 1048576))" --maxmemory-policy allkeys-lru
                --io-threads "$threads")
            ;;
    esac
}

proto_args() {
    PROTO_ARGS=()
    [[ "$1" == emberkv ]] || PROTO_ARGS=(--proto resp)
}

build_fill() {
    local system="$1" v="$2"
    proto_args "$system"
    FILL_CMD=(taskset -c "$GEN_LIST" "$BENCH_BIN_DIR/emberkv-bench" fill --port "$BASE_PORT"
        "${PROTO_ARGS[@]+"${PROTO_ARGS[@]}"}" --keys "$KEYS" --key-size "$KEY_SIZE"
        --value-size "$v" --class cache)
}

build_mix() {
    local system="$1" v="$2" g="$3" z="$4" p="$5" report="$6" limit
    proto_args "$system"
    # Longest warm-up (20 windows) plus the measured window plus a margin.
    limit=$((20 * WARMUP_SECONDS + SECONDS_MEASURE + 60))
    MIX_CMD=(timeout "$limit" taskset -c "$GEN_LIST" "$BENCH_BIN_DIR/emberkv-bench" mix
        --port "$BASE_PORT" "${PROTO_ARGS[@]+"${PROTO_ARGS[@]}"}" --keys "$KEYS"
        --key-size "$KEY_SIZE" --value-size "$v" --class cache --get-pct "$g" --zipf "$z"
        --pipeline "$p" --conns "$CONNS" --seconds "$SECONDS_MEASURE"
        --warmup-seconds "$WARMUP_SECONDS" --pin-cores "$GEN_LIST" --out "$report")
}

quote_cmd() {
    local arg out=""
    for arg in "$@"; do
        out+="$(printf '%q' "$arg") "
    done
    printf '%s\n' "${out% }"
}

cmd_plan() {
    local run cell config v g z p system total
    total="$(matrix | wc -l)"
    echo "# plan: $total runs; nothing is executed"
    echo "# server cores: $SERVER_LIST (single: ${SERVER_LIST%%,*}); generator cores: $GEN_LIST"
    while read -r run cell config v g z p system; do
        echo "## run $run $cell $system"
        build_server "$system" "$config" "\$TMP" "\$STORE"
        build_fill "$system" "$v"
        build_mix "$system" "$v" "$g" "$z" "$p" "\$OUT/runs/$cell/$system/run-$run/report.txt"
        ((${#FORMAT_CMD[@]} == 0)) || quote_cmd "${FORMAT_CMD[@]}"
        quote_cmd "${SERVER_CMD[@]}"
        quote_cmd "${FILL_CMD[@]}"
        quote_cmd "${MIX_CMD[@]}"
        echo "stop server (SIGTERM to its PID)"
    done < <(matrix)
}

# --- Execution ---

# A zombie has exited: kill -0 still succeeds on it.
alive() {
    local state
    state="$(awk '/^State:/ { print $2 }' "/proc/$1/status" 2>/dev/null)" || return 1
    [[ -n "$state" && "$state" != Z ]]
}

stop_pid() {
    local pid="$1" i
    kill -TERM "$pid" 2>/dev/null || true
    for ((i = 0; i < 100; i++)); do
        alive "$pid" || break
        sleep 0.1
    done
    if alive "$pid"; then
        kill -KILL "$pid" 2>/dev/null || true
    fi
    wait "$pid" 2>/dev/null || true
}

cleanup() {
    [[ -z "$CHILD_PID" ]] || stop_pid "$CHILD_PID"
    CHILD_PID=""
    [[ -z "$SERVER_PID" ]] || stop_pid "$SERVER_PID"
    SERVER_PID=""
    [[ -z "$STORE_TMP" ]] || rm -rf -- "$STORE_TMP"
    STORE_TMP=""
    [[ -z "$TMP_DIR" ]] || rm -rf -- "$TMP_DIR"
    TMP_DIR=""
}

# Runs a command in the background and waits, so that a signal can stop it.
run_child() {
    local log="$1" rc=0
    shift
    "$@" >"$log" 2>&1 &
    CHILD_PID=$!
    wait "$CHILD_PID" || rc=$?
    CHILD_PID=""
    return "$rc"
}

port_busy() {
    (exec 3<>"/dev/tcp/$HOST/$1") 2>/dev/null
}

cli_of() {
    if [[ "$1" == redis ]]; then echo "$REDIS_CLI"; else echo "$VALKEY_CLI"; fi
}

server_ready() {
    local system="$1"
    if [[ "$system" == emberkv ]]; then
        timeout 5 "$BENCH_BIN_DIR/emberkv-bench" stats --port "$BASE_PORT" >/dev/null 2>&1
    else
        [[ "$(timeout 5 "$(cli_of "$system")" -h "$HOST" -p "$BASE_PORT" ping 2>/dev/null)" == PONG ]]
    fi
}

# Sum of the named STATS counters over all shards; fails if none is reported.
sum_counters() {
    local file="$1" names="$2"
    awk -F= -v names="$names" '
        BEGIN { split(names, a, " "); for (i in a) want[a[i]] = 1 }
        $1 in want { sum += $2; seen = 1 }
        END { if (!seen) exit 1; printf "%.0f\n", sum }
    ' "$file"
}

# All keys are stored, and none has left memory. Sets REASON on failure.
check_data() {
    local system="$1" config="$2" dir="$3" when="$4" count gone file
    file="$dir/server-state-$when.txt"
    if [[ "$system" == emberkv ]]; then
        timeout 30 "$BENCH_BIN_DIR/emberkv-bench" stats --port "$BASE_PORT" --shard all \
            >"$file" 2>&1 || { REASON="STATS failed $when"; return 1; }
        count="$(sum_counters "$file" index_used_slots)" \
            || { REASON="STATS has no index_used_slots $when"; return 1; }
        gone="$(sum_counters "$file" \
            "ram_drop_cold ram_drop_expired ram_drop_short_ttl ram_drop_no_space ram_to_ssd")" \
            || { REASON="STATS has no drop counters $when"; return 1; }
    else
        local cli
        cli="$(cli_of "$system")"
        count="$(timeout 30 "$cli" -h "$HOST" -p "$BASE_PORT" dbsize 2>>"$file")" \
            || { REASON="DBSIZE failed $when"; return 1; }
        count="${count%$'\r'}"
        timeout 30 "$cli" -h "$HOST" -p "$BASE_PORT" info >>"$file" 2>&1 \
            || { REASON="INFO failed $when"; return 1; }
        gone="$(tr -d '\r' <"$file" | awk -F: '$1 == "evicted_keys" { print $2 }')"
        printf 'dbsize=%s\n' "$count" >>"$file"
    fi
    [[ "$count" == "$KEYS" ]] || { REASON="key count $when is $count, not $KEYS"; return 1; }
    [[ "$gone" == 0 ]] || { REASON="keys left memory $when: ${gone:-unknown}"; return 1; }
}

# Value of one line of the [result] section of a report.
result_value() {
    awk -v k="$2" '
        /^\[/ { in_result = ($0 == "[result]"); next }
        in_result && index($0, k "=") == 1 { print substr($0, length(k) + 2); exit }
    ' "$1"
}

# One system once. Returns non-zero with REASON set; sets RESULT on success.
run_one() {
    local dir="$1" system="$2" config="$3" v="$4" g="$5" z="$6" p="$7"
    local store="" shards i rss ops p50 p99 p999 key value

    if [[ "$system" == emberkv && "$config" == multi ]]; then
        STORE_TMP="$(mktemp -d "${STORE_DIR:-$TMP_DIR}/store.XXXXXX")" \
            || { REASON="cannot create the store directory"; return 1; }
        store="$STORE_TMP/store"
    fi
    build_server "$system" "$config" "$TMP_DIR" "$store"
    build_fill "$system" "$v"
    build_mix "$system" "$v" "$g" "$z" "$p" "$dir/report.txt"
    {
        ((${#FORMAT_CMD[@]} == 0)) || quote_cmd "${FORMAT_CMD[@]}"
        quote_cmd "${SERVER_CMD[@]}"
        quote_cmd "${FILL_CMD[@]}"
        quote_cmd "${MIX_CMD[@]}"
    } >"$dir/commands.txt"

    shards=1
    [[ "$system" != emberkv ]] || shards="$(shards_of "$config")"
    for ((i = 0; i < shards; i++)); do
        ! port_busy "$((BASE_PORT + i))" \
            || { REASON="port $((BASE_PORT + i)) is already in use"; return 1; }
    done
    if ((${#FORMAT_CMD[@]} > 0)); then
        run_child "$dir/format.log" "${FORMAT_CMD[@]}" || { REASON="format failed"; return 1; }
    fi

    "${SERVER_CMD[@]}" >"$dir/server.log" 2>&1 &
    SERVER_PID=$!
    for ((i = 0; i < READY_TIMEOUT * 10; i++)); do
        alive "$SERVER_PID" || { REASON="server exited during start"; return 1; }
        ! server_ready "$system" || break
        sleep 0.1
    done
    ((i < READY_TIMEOUT * 10)) || { REASON="server not ready in ${READY_TIMEOUT}s"; return 1; }

    run_child "$dir/fill.log" "${FILL_CMD[@]}" || { REASON="fill failed"; return 1; }
    check_data "$system" "$config" "$dir" after-load || return 1
    rss="$(awk '/^VmRSS:/ { print $2 }' "/proc/$SERVER_PID/status")" || rss=""
    [[ "$rss" =~ ^[0-9]+$ ]] || { REASON="cannot read server RSS"; return 1; }
    printf 'rss_kib_after_load=%s\n' "$rss" >"$dir/rss.txt"

    run_child "$dir/mix.log" "${MIX_CMD[@]}" || { REASON="load generator failed"; return 1; }
    alive "$SERVER_PID" || { REASON="server exited during the run"; return 1; }
    [[ -s "$dir/report.txt" ]] || { REASON="no report"; return 1; }
    for key in miss_cache miss_durable err_full err_corrupt; do
        value="$(result_value "$dir/report.txt" "$key")"
        [[ "$value" == 0 ]] || { REASON="$key=${value:-missing}"; return 1; }
    done
    ops="$(result_value "$dir/report.txt" ops_per_s)"
    p50="$(result_value "$dir/report.txt" p50_us)"
    p99="$(result_value "$dir/report.txt" p99_us)"
    p999="$(result_value "$dir/report.txt" p999_us)"
    [[ "$ops" =~ ^[0-9]+(\.[0-9]+)?$ && "$ops" != 0 ]] || { REASON="bad ops_per_s: $ops"; return 1; }
    [[ -n "$p50" && -n "$p99" && -n "$p999" ]] || { REASON="report lacks latencies"; return 1; }
    check_data "$system" "$config" "$dir" after-run || return 1

    RESULT="$ops"$'\t'"$p50"$'\t'"$p99"$'\t'"$p999"$'\t'
    RESULT+="$(awk -v r="$rss" -v k="$KEYS" 'BEGIN { printf "%.1f", r * 1024 / k }')"
}

first_line() {
    "$@" 2>/dev/null | head -n 1 || true
}

record_environment() {
    local redis_v="" valkey_v=""
    local -a specs=()
    {
        if [[ " $SYSTEMS " == *" redis "* ]]; then
            redis_v="$(first_line "$REDIS_SERVER" --version)"
            echo "redis=$redis_v"
        fi
        if [[ " $SYSTEMS " == *" valkey "* ]]; then
            valkey_v="$(first_line "$VALKEY_SERVER" --version)"
            echo "valkey=$valkey_v"
        fi
        echo "emberkv=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
        sha256sum "$BENCH_BIN_DIR/emberkv-server" "$BENCH_BIN_DIR/emberkv-bench" \
            | awk '{ n = split($2, a, "/"); print "sha256_" a[n] "=" $1 }'
    } >"$OUT/versions.txt"
    if [[ -n "$redis_v" ]]; then
        [[ "$redis_v" == *"v=$EXPECT_REDIS "* ]] \
            || echo "bench-compare-ram: warning: Redis is not $EXPECT_REDIS: $redis_v" >&2
        specs+=("redis=$(quote_cmd "$REDIS_SERVER" --version)")
    fi
    if [[ -n "$valkey_v" ]]; then
        [[ "$valkey_v" == *"v=$EXPECT_VALKEY "* ]] \
            || echo "bench-compare-ram: warning: Valkey is not $EXPECT_VALKEY: $valkey_v" >&2
        specs+=("valkey=$(quote_cmd "$VALKEY_SERVER" --version)")
    fi
    "$ENV_SCRIPT" --out "$OUT/env.json" "${specs[@]+"${specs[@]}"}" \
        || die "scripts/bench-env.sh failed"
    {
        for c in ${SERVER_LIST//,/ } ${GEN_LIST//,/ }; do
            printf 'cpu%s_siblings=%s\n' "$c" \
                "$(cat "/sys/devices/system/cpu/cpu$c/topology/thread_siblings_list" 2>/dev/null || echo unknown)"
        done
    } >"$OUT/cpu-topology.txt"
}

write_params() {
    local name
    for name in KEYS KEY_SIZE VALUE_SIZES GET_PCTS ZIPFS PIPELINES CONFIGS SYSTEMS CONNS \
        SECONDS_MEASURE WARMUP_SECONDS RUNS MEMORY_MB THREADS SERVER_LIST GEN_LIST SHARD_GB \
        EMBER_ALLOW_BUFFERED; do
        printf '%s=%s\n' "$name" "${!name}"
    done >"$OUT/params.txt"
}

cmd_run() {
    [[ -n "$OUT" ]] || die_usage "run needs --out"
    local bin s
    [[ -x "$BENCH_BIN_DIR/emberkv-bench" ]] || die "no emberkv-bench in $BENCH_BIN_DIR"
    [[ -x "$BENCH_BIN_DIR/emberkv-server" ]] || die "no emberkv-server in $BENCH_BIN_DIR"
    for s in $SYSTEMS; do
        case "$s" in
            redis) for bin in "$REDIS_SERVER" "$REDIS_CLI"; do
                command -v "$bin" >/dev/null || die "not executable: $bin"
            done ;;
            valkey) for bin in "$VALKEY_SERVER" "$VALKEY_CLI"; do
                command -v "$bin" >/dev/null || die "not executable: $bin"
            done ;;
        esac
    done
    command -v taskset >/dev/null || die "taskset is missing"
    [[ ! -e "$OUT/matrix.txt" ]] || die "$OUT already holds a campaign; use a new --out"
    mkdir -p "$OUT"
    OUT="$(cd "$OUT" && pwd)"

    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    TMP_DIR="$(mktemp -d)"
    [[ -z "$STORE_DIR" ]] || mkdir -p "$STORE_DIR"

    matrix >"$OUT/matrix.txt"
    write_params
    record_environment

    local run cell config v g z p system dir failed=0 total done_n=0
    total="$(wc -l <"$OUT/matrix.txt")"
    # fd 3: the commands inside the loop must not read the matrix.
    while read -r run cell config v g z p system <&3; do
        done_n=$((done_n + 1))
        dir="$OUT/runs/$cell/$system/run-$run"
        mkdir -p "$dir"
        REASON=""
        RESULT=""
        if run_one "$dir" "$system" "$config" "$v" "$g" "$z" "$p"; then
            printf 'ok\t%s\n' "$RESULT" >"$dir/result.tsv"
            echo "[$done_n/$total] $cell $system run $run: ok"
        else
            printf 'failed\t%s\n' "$REASON" >"$dir/result.tsv"
            echo "[$done_n/$total] $cell $system run $run: FAILED: $REASON"
            failed=$((failed + 1))
        fi
        [[ -z "$SERVER_PID" ]] || stop_pid "$SERVER_PID"
        SERVER_PID=""
        [[ -z "$STORE_TMP" ]] || rm -rf -- "$STORE_TMP"
        STORE_TMP=""
    done 3<"$OUT/matrix.txt"

    echo "bench-compare-ram: $((total - failed)) of $total runs ok; results in $OUT"
    ((failed == 0))
}

# --- Table ---

# "median (min-max)" of the arguments; INCONCLUSIVE if one is not a number.
spread() {
    local v
    for v in "$@"; do
        [[ "$v" =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo INCONCLUSIVE; return; }
    done
    printf '%s\n' "$@" | sort -g | awk '
        { a[++n] = $1 }
        END {
            m = (n % 2) ? a[(n + 1) / 2] : sprintf("%.1f", (a[n / 2] + a[n / 2 + 1]) / 2)
            print m " (" a[1] "-" a[n] ")"
        }'
}

system_label() {
    case "$1-$2" in
        emberkv-single) echo "emberkv --ram-only, 1 thread" ;;
        emberkv-multi) echo "emberkv --dir store, $3 shards" ;;
        *-single) echo "$1, io-threads 1" ;;
        *) echo "$1, io-threads $3 (1 command thread)" ;;
    esac
}

cmd_table() {
    [[ -n "$OUT" ]] || die_usage "table needs --out"
    [[ -f "$OUT/matrix.txt" && -f "$OUT/params.txt" ]] || die "no campaign in $OUT"
    local threads
    threads="$(sed -n 's/^THREADS=//p' "$OUT/params.txt")"

    echo "# In-memory cache comparison over loopback TCP"
    echo
    sed 's/^/    /' "$OUT/params.txt"
    if [[ -f "$OUT/versions.txt" ]]; then
        sed 's/^/    /' "$OUT/versions.txt"
    fi
    echo
    echo "- Redis and Valkey execute commands on one thread; io-threads covers only network I/O and parsing."
    echo "- emberkv multi is the sharded --dir store with cache-class keys; --ram-only has one shard."
    echo "- Values are median (min-max) of the runs. Latencies are in microseconds."
    echo
    echo "| config | value B | GET % | zipf | pipeline | system | status | ops/s | p50 | p99 | p999 | RSS bytes/key |"
    echo "|---|---|---|---|---|---|---|---|---|---|---|---|"

    local cell config v g z p system run file line status reason
    local n ok bad ops p50 p99 p999 bpk
    local -a a_ops a_p50 a_p99 a_p999 a_bpk
    while read -r cell config v g z p system <&3; do
        n=0
        ok=0
        bad=0
        reason=""
        a_ops=() a_p50=() a_p99=() a_p999=() a_bpk=()
        while read -r run <&4; do
            n=$((n + 1))
            file="$OUT/runs/$cell/$system/run-$run/result.tsv"
            line=""
            [[ ! -f "$file" ]] || line="$(head -n 1 "$file")"
            case "$line" in
                ok$'\t'*)
                    IFS=$'\t' read -r status ops p50 p99 p999 bpk <<<"$line"
                    if [[ -n "$bpk" ]]; then
                        ok=$((ok + 1))
                        a_ops+=("$ops") a_p50+=("$p50") a_p99+=("$p99")
                        a_p999+=("$p999") a_bpk+=("$bpk")
                    fi
                    ;;
                failed$'\t'*)
                    bad=$((bad + 1))
                    [[ -n "$reason" ]] || reason="run $run: ${line#*$'\t'}"
                    ;;
            esac
        done 4< <(awk -v c="$cell" -v s="$system" '$2 == c && $8 == s { print $1 }' "$OUT/matrix.txt")

        printf '| %s | %s | %s | %s | %s | %s | ' \
            "$config" "$v" "$g" "$z" "$p" "$(system_label "$system" "$config" "$threads")"
        if ((bad > 0)); then
            printf 'FAILED %d of %d (%s) | - | - | - | - | - |\n' "$bad" "$n" "${reason//|//}"
        elif ((ok < n)); then
            printf 'INCOMPLETE %d of %d | - | - | - | - | - |\n' "$ok" "$n"
        else
            printf 'ok (%d runs) | %s | %s | %s | %s | %s |\n' "$n" \
                "$(spread "${a_ops[@]}")" "$(spread "${a_p50[@]}")" "$(spread "${a_p99[@]}")" \
                "$(spread "${a_p999[@]}")" "$(spread "${a_bpk[@]}")"
        fi
    # One row per cell and system, systems in the configured order.
    done 3< <(awk -v order="$(sed -n 's/^SYSTEMS=//p' "$OUT/params.txt")" '
        BEGIN { ns = split(order, sys, " ") }
        !($2 in seen) { seen[$2] = 1; cells[++nc] = $2; info[$2] = $3 " " $4 " " $5 " " $6 " " $7 }
        END {
            for (i = 1; i <= nc; i++)
                for (j = 1; j <= ns; j++) print cells[i], info[cells[i]], sys[j]
        }' "$OUT/matrix.txt")
}

main() {
    parse_args "$@"
    if [[ "$SUBCOMMAND" == table ]]; then
        cmd_table
        return
    fi
    validate
    "cmd_$SUBCOMMAND"
}

main "$@"

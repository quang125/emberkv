#!/usr/bin/env bash
# Compare emberkv, Redis and Valkey as in-memory caches over loopback TCP
# (docs/stages/stage-9.md T-9.8, docs/bench/redis.md).
#
# One load generator (emberkv-bench) drives all three systems: the emberkv
# binary protocol for emberkv, --proto resp for Redis and Valkey.
#
# One run of one system = fresh server, fill of all keys, count the keys kept,
# warm-up, measured window, count again, stop.
# Only one server runs at a time. The order of the systems rotates per run.
# Lost keys and GET misses are results. A run is FAILED only on an error, a
# dead server or an incomplete load. "run" on the same --out retries only
# failed or interrupted runs.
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
# For the estimate of "plan": seconds to load a million keys (fixed part, and
# per KiB of value) and seconds to start, check and stop in one run.
readonly FILL_BASE_S=2.3
readonly FILL_KIB_S=5
readonly RUN_EXTRA_S=0.5

# --- Defaults (environment, overridden by flags) ---
REDIS_SERVER="${REDIS_SERVER:-redis-server}"
VALKEY_SERVER="${VALKEY_SERVER:-valkey-server}"
REDIS_CLI="${REDIS_CLI:-}"
VALKEY_CLI="${VALKEY_CLI:-}"
BENCH_BIN_DIR="${BENCH_BIN_DIR:-$ROOT/target/release}"
KEYS="${KEYS:-1000000}"
VALUE_SIZES="${VALUE_SIZES:-100 1024}"
GET_PCTS="${GET_PCTS:-100 95 0}"
ZIPFS="${ZIPFS:-0.99}"
UNIFORM_VALUES="${UNIFORM_VALUES-1024}"
UNIFORM_GETS="${UNIFORM_GETS-100}"
PIPELINES="${PIPELINES:-1 16}"
CONFIGS="${CONFIGS:-single multi}"
SYSTEMS="${SYSTEMS:-emberkv redis valkey}"
CONNS="${CONNS:-32}"
SECONDS_MEASURE="${SECONDS_MEASURE:-10}"
WARMUP_SECONDS="${WARMUP_SECONDS:-3}"
RUNS="${RUNS:-3}"
MEMORY_MB="${MEMORY_MB:-4096}"
THREADS="${THREADS:-4}"
SERVER_CORES="${SERVER_CORES:-}"
GEN_CORES="${GEN_CORES:-}"
LSCPU="${LSCPU:-lscpu}"
BASE_PORT="${BASE_PORT:-27100}"
STORE_DIR="${STORE_DIR:-}"
SHARD_GB="${SHARD_GB:-2}"
EMBER_ALLOW_BUFFERED="${EMBER_ALLOW_BUFFERED:-0}"
READY_TIMEOUT="${READY_TIMEOUT:-30}"
OUT=""
REHEARSAL=0

# --- Process and temporary state ---
SERVER_PID=""
SCOPE_PID=""
CHILD_PID=""
TMP_DIR=""
STORE_TMP=""
REASON=""

usage() {
    cat <<EOF
usage: scripts/bench-compare-ram.sh [plan|run|table] [options]

  plan               Print every command of every run; start nothing (default)
  run --out <dir>    Execute the runs and write raw results to <dir>; on a <dir>
                     of the same campaign, skip successful runs
  table --out <dir>  Print a Markdown table from the results in <dir>

  --rehearsal        Script check only, on a machine too small for a result:
                     the server and the generator may share cores. Every
                     output says rehearsal=1; "table" and report.sh refuse it
                     as a result ("table --rehearsal" prints it, marked).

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
  --uniform-values <list> [UNIFORM_VALUES="$UNIFORM_VALUES"] and
  --uniform-gets <list>   [UNIFORM_GETS="$UNIFORM_GETS"] extra uniform cells for these
  --pipelines <list>      [PIPELINES="$PIPELINES"]
  --configs <list>        [CONFIGS="$CONFIGS"]
  --systems <list>        [SYSTEMS="$SYSTEMS"]
  --conns <n>             [CONNS=$CONNS]
  --seconds <s>           [SECONDS_MEASURE=$SECONDS_MEASURE] measured window
  --warmup-seconds <s>    [WARMUP_SECONDS=$WARMUP_SECONDS] stable warm-up window; 0 = none
  --runs <n>              [RUNS=$RUNS]
  --memory-mb <n>         [MEMORY_MB=$MEMORY_MB] server cgroup limit in MiB
  --threads <n>           [THREADS=$THREADS] multi: emberkv shards, Redis/Valkey io-threads
  --server-cores <list>   [SERVER_CORES] single uses the first one
  --gen-cores <list>      [GEN_CORES] load generator; disjoint from server cores
                          Without both lists they are chosen from lscpu so that
                          no physical core is shared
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

# Chooses SERVER_LIST and GEN_LIST so that no physical core is in both: one
# logical CPU of each server core, every logical CPU of the generator cores.
# Both stay on one NUMA node when one node has enough cores.
detect_cores() {
    local need="$1" allowed topology chosen
    allowed="${CPUS_ALLOWED:-$(awk '/^Cpus_allowed_list:/ { print $2 }' /proc/self/status)}"
    allowed="$(expand_cores "$allowed")" || die "cannot read the allowed CPUs"
    topology="$("$LSCPU" -p=CPU,CORE,SOCKET,NODE)" || die "lscpu failed; give --server-cores and --gen-cores"
    chosen="$(awk -F, -v need="$need" -v allowed="$allowed" '
        BEGIN { n = split(allowed, a, ","); for (i = 1; i <= n; i++) ok[a[i]] = 1 }
        /^#/ || !($1 in ok) { next }
        {
            node = ($4 == "") ? 0 : $4 + 0
            core = $3 ":" $2
            if (!(core in cpus)) {
                order[node] = order[node] " " core
                count[node]++
                total++
                first[core] = $1
                cpus[core] = $1
                if (node > last) last = node
            } else cpus[core] = cpus[core] "," $1
        }
        END {
            list = ""
            for (i = 0; i <= last; i++)
                if (count[i] >= 2 * need) { list = order[i]; where = "node " i; break }
            if (list == "") {
                if (total < 2 * need) { print "cores " total + 0; exit }
                for (i = 0; i <= last; i++) list = list order[i]
                where = "all nodes"
            }
            m = split(list, c, " ")
            for (i = 1; i <= need; i++) server = server (i > 1 ? "," : "") first[c[i]]
            for (i = need + 1; i <= m; i++) gen = gen (gen == "" ? "" : ",") cpus[c[i]]
            print "ok " server " " gen " " where
        }' <<<"$topology")"
    case "$chosen" in
        ok\ *)
            read -r _ SERVER_LIST GEN_LIST NUMA_PLACEMENT <<<"$chosen"
            ;;
        *)
            if ((REHEARSAL)); then
                rehearsal_cores "$need" "$allowed"
                return
            fi
            die "need $((2 * need)) physical cores ($need for the server, $need or more for the load generator), found ${chosen#cores }; use a larger machine, a smaller --threads, or give --server-cores and --gen-cores"
            ;;
    esac
}

# Rehearsal on a small machine: the first CPUs serve, the rest (or, if none are
# left, all of them) generate. Nothing is said about physical cores.
rehearsal_cores() {
    local need="$1"
    local -a cpus
    IFS=, read -r -a cpus <<<"${2// /,}"
    ((${#cpus[@]} >= need)) || die "need $need CPUs, found ${#cpus[@]}"
    SERVER_LIST="$(IFS=,; echo "${cpus[*]:0:need}")"
    GEN_LIST="$(IFS=,; echo "${cpus[*]:need}")"
    [[ -n "$GEN_LIST" ]] || GEN_LIST="$(IFS=,; echo "${cpus[*]}")"
    NUMA_PLACEMENT="rehearsal, cores may be shared"
    CORE_SOURCE=rehearsal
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
            --rehearsal)
                REHEARSAL=1
                shift
                continue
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
            --uniform-values) UNIFORM_VALUES="$2" ;;
            --uniform-gets) UNIFORM_GETS="$2" ;;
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
    ((largest <= 8192)) || die_usage "value size exceeds 8192 bytes"
    local data=$((KEYS * (KEY_SIZE + largest + 100)))
    ((MEMORY_MB * 1048576 >= 2 * data)) \
        || die_usage "--memory-mb $MEMORY_MB is below twice the data size ($((2 * data / 1048576 + 1)) MB needed)"

    for v in $UNIFORM_VALUES $UNIFORM_GETS; do
        [[ "$v" =~ ^[0-9]+$ ]] || die_usage "bad uniform value size or GET percentage: $v"
    done
    if [[ -z "$SERVER_CORES" && -z "$GEN_CORES" ]]; then
        local need=1
        [[ " $CONFIGS " != *" multi "* ]] || need="$THREADS"
        CORE_SOURCE=lscpu
        detect_cores "$need"
    else
        [[ -n "$SERVER_CORES" && -n "$GEN_CORES" ]] \
            || die_usage "give both --server-cores and --gen-cores, or neither"
        CORE_SOURCE=given
        NUMA_PLACEMENT=unknown
        SERVER_LIST="$(expand_cores "$SERVER_CORES")" || die_usage "bad --server-cores: $SERVER_CORES"
        GEN_LIST="$(expand_cores "$GEN_CORES")" || die_usage "bad --gen-cores: $GEN_CORES"
    fi
    local shared="${GEN_LIST//,/ }"
    ((REHEARSAL == 0)) || shared=""
    for c in $shared; do
        [[ ",$SERVER_LIST," != *",$c,"* ]] || die_usage "core $c is in both core lists"
    done
    if [[ " $CONFIGS " == *" multi "* ]]; then
        local -a cores
        IFS=, read -r -a cores <<<"$SERVER_LIST"
        ((${#cores[@]} == THREADS)) \
            || die_usage "--server-cores must contain exactly --threads $THREADS"
    fi

    if [[ "$CORE_SOURCE" == given ]] && ((REHEARSAL == 0)); then
        local allowed
        allowed="$(expand_cores "${CPUS_ALLOWED:-$(awk '/^Cpus_allowed_list:/ { print $2 }' /proc/self/status)}")" ||
            die "cannot read the allowed CPUs"
        "$LSCPU" -p=CPU,CORE,SOCKET,NODE | awk -F, -v server="$SERVER_LIST" -v gen="$GEN_LIST" -v allowed="$allowed" '
            BEGIN {
                ns = split(server, s, ","); ng = split(gen, g, ",")
                for (i in s) want[s[i]] = 1
                for (i in g) want[g[i]] = 2
                split(allowed, a, ",")
                for (i in a) enabled[a[i]] = 1
            }
            !/^#/ && ($1 in want) && ($1 in enabled) {
                core = $3 ":" $2
                if ($2 == "" || $3 == "" || (core in used && (want[$1] == 1 || used[core] == 1))) bad = 1
                used[core] = want[$1]
                n++
            }
            END { exit (bad || n != ns + ng) }
        ' || die_usage "server CPUs must be on distinct physical cores, separate from the generator"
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
    local run config v g z p i n cell zs
    local -a systems
    read -r -a systems <<<"$SYSTEMS"
    n=${#systems[@]}
    for ((run = 1; run <= RUNS; run++)); do
        for config in $CONFIGS; do
            for v in $VALUE_SIZES; do
                for g in $GET_PCTS; do
                    zs="$ZIPFS"
                    if [[ " $UNIFORM_VALUES " == *" $v "* && " $UNIFORM_GETS " == *" $g "* &&
                        " $ZIPFS " != *" 0 "* ]]; then
                        zs="0 $zs"
                    fi
                    for z in $zs; do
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
    local limit=$((MEMORY_MB * 1048576)) budget=$((MEMORY_MB * 1048576 * 9 / 10))
    local scope=(systemd-run --user --scope --quiet -p "MemoryMax=$limit" -p MemorySwapMax=0 --)
    FORMAT_CMD=()
    case "$system" in
        emberkv)
            ram_gb="$(awk -v m="$budget" -v k="$KEYS" 'BEGIN { printf "%.8f", (m - 13 * k) / 1073741824 }')"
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
                --maxmemory "$budget" --maxmemory-policy allkeys-lru
                --io-threads "$threads")
            ;;
    esac
    SERVER_CMD=("${scope[@]}" bash -c 'pid_file=$1; shift; printf "%s\n" "$$" >"$pid_file"; exec "$@"'
        ram-server "$tmp/server.pid" "${SERVER_CMD[@]}")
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

# Uses the same sessions for stabilization and the measured window.
build_mix() {
    local system="$1" v="$2" g="$3" z="$4" p="$5" report="$6"
    local -a load
    proto_args "$system"
    load=(taskset -c "$GEN_LIST" "$BENCH_BIN_DIR/emberkv-bench" mix
        --port "$BASE_PORT" "${PROTO_ARGS[@]+"${PROTO_ARGS[@]}"}" --keys "$KEYS"
        --key-size "$KEY_SIZE" --value-size "$v" --class cache --get-pct "$g" --zipf "$z"
        --pipeline "$p" --conns "$CONNS" --pin-cores "$GEN_LIST")
    # A miss is a result; only a read-only run refuses it without this flag.
    [[ "$g" != 100 ]] || load+=(--allow-misses)
    local warmup_max=$((10 * WARMUP_SECONDS))
    if ((WARMUP_SECONDS > 0)); then
        load+=(--warmup-seconds "$WARMUP_SECONDS" --warmup-max-seconds "$warmup_max")
    fi
    MIX_CMD=(timeout "$((SECONDS_MEASURE + warmup_max + 60))" "${load[@]}" --seconds "$SECONDS_MEASURE"
        --out "$report")
}

quote_cmd() {
    local out
    printf -v out '%q ' "$@"
    printf '%s\n' "${out% }"
}

# Seconds of one run: warm-up, window, load of the keys (FILL_* seconds per
# million keys, see docs/bench/redis.md) and start, checks and stop.
estimate_minutes() {
    matrix | awk -v k="$KEYS" -v w="$WARMUP_SECONDS" -v s="$SECONDS_MEASURE" \
        -v base="$FILL_BASE_S" -v kib="$FILL_KIB_S" -v extra="$RUN_EXTRA_S" '
        { t += 3 * w + s + extra + k / 1000000 * (base + kib * $4 / 1024) }
        END { printf "%.0f\n", t / 60 }'
}

cmd_plan() {
    local run cell config v g z p system total
    total="$(matrix | wc -l)"
    echo "# plan: $total runs; nothing is executed"
    ((REHEARSAL == 0)) || echo "# rehearsal=1: not a result"
    echo "# estimated duration: $(estimate_minutes) minutes"
    echo "# server cores: $SERVER_LIST (single: ${SERVER_LIST%%,*}); generator cores: $GEN_LIST"
    echo "# cores from: $CORE_SOURCE; placement: $NUMA_PLACEMENT"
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
    stop_server_scope
    [[ -z "$STORE_TMP" ]] || rm -rf -- "$STORE_TMP"
    STORE_TMP=""
    [[ -z "$TMP_DIR" ]] || rm -rf -- "$TMP_DIR"
    TMP_DIR=""
}

stop_server_scope() {
    if [[ -z "$SERVER_PID" && -n "$TMP_DIR" && -s "$TMP_DIR/server.pid" ]]; then
        read -r SERVER_PID <"$TMP_DIR/server.pid"
    fi
    if [[ "$SERVER_PID" =~ ^[1-9][0-9]*$ ]]; then stop_pid "$SERVER_PID"; fi
    if [[ -n "$SCOPE_PID" && "$SCOPE_PID" != "$SERVER_PID" ]]; then stop_pid "$SCOPE_PID"; fi
    SERVER_PID=""
    SCOPE_PID=""
    if [[ -n "$TMP_DIR" ]]; then rm -f -- "$TMP_DIR/server.pid"; fi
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

# Sets ST_COUNT (keys stored), ST_DROPPED (evicted or dropped so far) and
# ST_SSD (records emberkv moved to the SSD). Fails if the server cannot say.
read_state() {
    local system="$1" dir="$2" when="$3" file
    file="$dir/server-state-$when.txt"
    ST_SSD=0
    if [[ "$system" == emberkv ]]; then
        timeout 30 "$BENCH_BIN_DIR/emberkv-bench" stats --port "$BASE_PORT" --shard all \
            >"$file" 2>&1 || { REASON="STATS failed $when"; return 1; }
        ST_COUNT="$(sum_counters "$file" index_used_slots)" \
            || { REASON="STATS has no index_used_slots $when"; return 1; }
        ST_DROPPED="$(sum_counters "$file" \
            "ram_drop_cold ram_drop_expired ram_drop_short_ttl ram_drop_no_space")" \
            || { REASON="STATS has no drop counters $when"; return 1; }
        ST_SSD="$(sum_counters "$file" ram_to_ssd)" \
            || { REASON="STATS has no ram_to_ssd $when"; return 1; }
    else
        local cli
        cli="$(cli_of "$system")"
        ST_COUNT="$(timeout 30 "$cli" -h "$HOST" -p "$BASE_PORT" dbsize 2>>"$file")" \
            || { REASON="DBSIZE failed $when"; return 1; }
        ST_COUNT="${ST_COUNT%$'\r'}"
        timeout 30 "$cli" -h "$HOST" -p "$BASE_PORT" info >>"$file" 2>&1 \
            || { REASON="INFO failed $when"; return 1; }
        ST_DROPPED="$(tr -d '\r' <"$file" | awk -F: '$1 == "evicted_keys" { print $2 }')"
        printf 'dbsize=%s\n' "$ST_COUNT" >>"$file"
    fi
    [[ "$ST_COUNT" =~ ^[0-9]+$ ]] || { REASON="bad key count $when: $ST_COUNT"; return 1; }
    [[ "$ST_DROPPED" =~ ^[0-9]+$ ]] || { REASON="no eviction count $when"; return 1; }
}

# part of whole in percent, rounded down: below 100 never prints as 100.
percent() {
    awk -v p="$1" -v w="$2" 'BEGIN {
        if (w + 0 == 0) print "-"; else printf "%.2f\n", int(p * 10000 / w) / 100 }'
}

# Value of one line of the [result] section of a report.
result_value() {
    awk -v k="$2" '
        /^\[/ { in_result = ($0 == "[result]"); next }
        in_result && index($0, k "=") == 1 { print substr($0, length(k) + 2); exit }
    ' "$1"
}

# client_connections of the report, if it has that line; "-" otherwise.
client_connections() {
    awk -F= '
        /^\[/ { keep = ($0 == "[params]" || $0 == "[result]"); next }
        keep && $1 == "client_connections" && !n++ { v = $2 }
        END { print n ? v : "-" }
    ' "$1"
}

# One system once. Returns non-zero with REASON set; sets RESULT on success.
run_one() {
    local dir="$1" system="$2" config="$3" v="$4" g="$5" z="$6" p="$7"
    local store="" shards i rss ops p50 p99 p999 key value
    local load_count kept_load kept_run hit hits misses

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
    SCOPE_PID=$!
    for ((i = 0; i < READY_TIMEOUT * 10; i++)); do
        alive "$SCOPE_PID" || { REASON="server scope exited during start"; return 1; }
        if [[ -s "$TMP_DIR/server.pid" ]]; then
            read -r SERVER_PID <"$TMP_DIR/server.pid"
            alive "$SERVER_PID" || { REASON="server exited during start"; return 1; }
            if server_ready "$system"; then break; fi
        fi
        sleep 0.1
    done
    ((i < READY_TIMEOUT * 10)) || { REASON="server not ready in ${READY_TIMEOUT}s"; return 1; }

    run_child "$dir/fill.log" "${FILL_CMD[@]}" || { REASON="incomplete load: fill failed"; return 1; }
    grep -qx "filled=$KEYS" "$dir/fill.log" || { REASON="incomplete load"; return 1; }
    read_state "$system" "$dir" after-load || return 1
    load_count="$ST_COUNT"
    ((load_count > 0)) || { REASON="incomplete load: no key is stored"; return 1; }
    rss="$(awk '/^VmRSS:/ { print $2 }' "/proc/$SERVER_PID/status")" || rss=""
    [[ "$rss" =~ ^[0-9]+$ ]] || { REASON="cannot read server RSS"; return 1; }
    printf 'rss_kib_after_load=%s\n' "$rss" >"$dir/rss.txt"

    run_child "$dir/mix.log" "${MIX_CMD[@]}" || { REASON="load generator failed"; return 1; }
    alive "$SERVER_PID" || { REASON="server exited during the run"; return 1; }
    [[ -s "$dir/report.txt" ]] || { REASON="no report"; return 1; }
    value="$(result_value "$dir/report.txt" elapsed_s)"
    awk -v got="$value" -v want="$SECONDS_MEASURE" 'BEGIN {
        exit !(got ~ /^[0-9]+(\.[0-9]+)?$/ && got >= 0.9 * want && got <= 1.1 * want)
    }' || { REASON="measurement window elapsed_s=${value:-missing}, requested=${SECONDS_MEASURE}s"; return 1; }
    for key in err_full err_corrupt; do
        value="$(result_value "$dir/report.txt" "$key")"
        [[ "$value" == 0 ]] || { REASON="$key=${value:-missing}"; return 1; }
    done
    hits="$(result_value "$dir/report.txt" hit_cache)"
    misses="$(result_value "$dir/report.txt" miss_cache)"
    [[ "$hits" =~ ^[0-9]+$ && "$misses" =~ ^[0-9]+$ ]] || { REASON="report lacks hit counts"; return 1; }
    ops="$(result_value "$dir/report.txt" ops_per_s)"
    p50="$(result_value "$dir/report.txt" p50_us)"
    p99="$(result_value "$dir/report.txt" p99_us)"
    p999="$(result_value "$dir/report.txt" p999_us)"
    awk -v rate="$ops" -v p50="$p50" -v p99="$p99" -v p999="$p999" 'BEGIN {
        num = "^[0-9]+([.][0-9]+)?$"
        exit !(rate ~ num && rate > 0 && p50 ~ num && p99 ~ num &&
               p999 ~ num && p50 + 0 <= p99 + 0 && p99 + 0 <= p999 + 0)
    }' || { REASON="invalid throughput or latencies"; return 1; }
    read_state "$system" "$dir" after-run || return 1

    kept_load="$(percent "$load_count" "$KEYS")"
    kept_run="$(percent "$ST_COUNT" "$KEYS")"
    hit="$(percent "$hits" "$((hits + misses))")"
    # RSS per key that is stored, not per key that was sent.
    RESULT="$ops"$'\t'"$p50"$'\t'"$p99"$'\t'"$p999"$'\t'
    RESULT+="$(awk -v r="$rss" -v k="$load_count" 'BEGIN { printf "%.1f", r * 1024 / k }')"
    RESULT+=$'\t'"$kept_load"$'\t'"$kept_run"$'\t'"$hit"$'\t'"$ST_DROPPED"$'\t'"$ST_SSD"
    RESULT+=$'\t'"$(client_connections "$dir/report.txt")"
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
        printf '%s\n' "$EMBER_BUILD"
        local system role name
        for system in $SYSTEMS; do
            [[ "$system" != emberkv ]] || continue
            for role in SERVER CLI; do
                name="${system^^}_$role"
                sha256sum <"$(command -v "${!name}")" | awk -v name="$name" '{ print name "=" $1 }'
            done
        done
    } >"$OUT/versions.new"
    # A resumed campaign must use the same binaries.
    if [[ -f "$OUT/matrix.txt" ]]; then
        cmp -s "$OUT/versions.txt" "$OUT/versions.new" \
            || die "$OUT was measured with other binaries; use a new --out"
        rm -f -- "$OUT/versions.new"
        return
    fi
    mv -- "$OUT/versions.new" "$OUT/versions.txt"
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
    if ((REHEARSAL)); then
        python3 -I - "$OUT/env.json" <<'PY' || die "cannot mark rehearsal env.json"
import json
import sys
from pathlib import Path

path = Path(sys.argv[1])
data = json.loads(path.read_text(encoding="utf-8"))
data["rehearsal"] = True
path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY
    fi
    {
        "$LSCPU" -p=CPU,CORE,SOCKET,NODE 2>/dev/null || true
        for c in ${SERVER_LIST//,/ } ${GEN_LIST//,/ }; do
            printf 'cpu%s_siblings=%s\n' "$c" \
                "$(cat "/sys/devices/system/cpu/cpu$c/topology/thread_siblings_list" 2>/dev/null || echo unknown)"
        done
    } >"$OUT/cpu-topology.txt"
}

write_params() {
    local name
    for name in KEYS KEY_SIZE VALUE_SIZES GET_PCTS ZIPFS UNIFORM_VALUES UNIFORM_GETS PIPELINES CONFIGS SYSTEMS CONNS \
        SECONDS_MEASURE WARMUP_SECONDS RUNS MEMORY_MB THREADS SERVER_LIST GEN_LIST CORE_SOURCE \
        NUMA_PLACEMENT SHARD_GB BASE_PORT READY_TIMEOUT STORE_DIR MACHINE_HASH \
        EMBER_ALLOW_BUFFERED; do
        printf '%s=%s\n' "$name" "${!name}"
    done >"$1"
    ((REHEARSAL == 0)) || echo "rehearsal=1" >>"$1"
}

cmd_run() {
    [[ -n "$OUT" ]] || die_usage "run needs --out"
    local bin s
    [[ -x "$BENCH_BIN_DIR/emberkv-bench" ]] || die "no emberkv-bench in $BENCH_BIN_DIR"
    [[ -x "$BENCH_BIN_DIR/emberkv-server" ]] || die "no emberkv-server in $BENCH_BIN_DIR"
    local verification=verify
    ((REHEARSAL == 0)) || verification=fingerprint
    EMBER_BUILD="$(bash "$ROOT/scripts/bench-build.sh" "$verification" \
        "$BENCH_BIN_DIR/emberkv-server" "$BENCH_BIN_DIR/emberkv-bench")" || exit 1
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
    mkdir -p "$OUT"
    OUT="$(cd "$OUT" && pwd)"
    local lock
    exec {lock}>"$OUT/.ram-compare.lock"
    flock -n "$lock" || die "another RAM comparison is using $OUT"
    MACHINE_HASH="$( { hostname; if [[ -r /etc/machine-id ]]; then cat /etc/machine-id; fi; } | sha256sum)"
    MACHINE_HASH="${MACHINE_HASH%% *}"

    REHEARSAL_TAG=""
    ((REHEARSAL == 0)) || REHEARSAL_TAG=" rehearsal=1"
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    TMP_DIR="$(mktemp -d)"
    [[ -z "$STORE_DIR" ]] || mkdir -p "$STORE_DIR"

    # matrix.txt marks a campaign; it is written last.
    if [[ -f "$OUT/matrix.txt" ]]; then
        if ((REHEARSAL == 0)) && [[ -f "$OUT/env.json" ]] &&
            grep -Eq '"rehearsal"[[:space:]]*:[[:space:]]*true' "$OUT/env.json"; then
            die "$OUT holds a rehearsal (env.json); use a new --out"
        fi
        write_params "$TMP_DIR/params.txt"
        matrix >"$TMP_DIR/matrix.txt"
        cmp -s "$TMP_DIR/params.txt" "$OUT/params.txt" \
            && cmp -s "$TMP_DIR/matrix.txt" "$OUT/matrix.txt" \
            || die "$OUT holds a campaign with other parameters; use a new --out"
        record_environment
    else
        [[ ! -d "$OUT/runs" ]] || die "existing runs have no campaign matrix: $OUT"
        write_params "$OUT/params.txt"
        record_environment
        matrix >"$OUT/matrix.tmp"
        mv -fT -- "$OUT/matrix.tmp" "$OUT/matrix.txt"
    fi

    local run cell config v g z p system dir failed=0 total done_n=0
    total="$(wc -l <"$OUT/matrix.txt")"
    # fd 3: the commands inside the loop must not read the matrix.
    while read -r run cell config v g z p system <&3; do
        done_n=$((done_n + 1))
        dir="$OUT/runs/$cell/$system/run-$run"
        if [[ -s "$dir/result.tsv" && -s "$dir/report.txt" &&
            "$(head -c 3 "$dir/result.tsv")" == "ok"$'\t' ]]; then
            echo "[$done_n/$total] $cell $system run $run: skipped, has a result"
            continue
        fi
        if [[ -d "$dir" ]]; then
            local previous
            mkdir -p -- "$OUT/attempts/$cell/$system"
            previous="$(mktemp -d -- "$OUT/attempts/$cell/$system/run-$run.XXXXXXXX")"
            mv -T -- "$dir" "$previous/evidence"
        fi
        mkdir -p "$dir"
        REASON=""
        RESULT=""
        if run_one "$dir" "$system" "$config" "$v" "$g" "$z" "$p"; then
            ((REHEARSAL == 0)) || printf '\n[rehearsal]\nrehearsal=1\n' >>"$dir/report.txt"
            printf 'ok\t%s\n' "$RESULT" >"$dir/result.tmp"
            mv -- "$dir/result.tmp" "$dir/result.tsv"
            echo "[$done_n/$total] $cell $system run $run: ok${REHEARSAL_TAG}"
        else
            printf 'failed\t%s\n' "$REASON" >"$dir/result.tmp"
            mv -- "$dir/result.tmp" "$dir/result.tsv"
            echo "[$done_n/$total] $cell $system run $run: FAILED: $REASON"
            failed=$((failed + 1))
        fi
        stop_server_scope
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
            m = (n % 2) ? a[(n + 1) / 2] : sprintf("%.10g", (a[n / 2] + a[n / 2 + 1]) / 2)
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
    local rehearsed="" is_rehearsal=0
    if grep -qx 'rehearsal=1' "$OUT/params.txt"; then
        is_rehearsal=1
    elif [[ -f "$OUT/env.json" ]] &&
        grep -Eq '"rehearsal"[[:space:]]*:[[:space:]]*true' "$OUT/env.json"; then
        is_rehearsal=1
    elif [[ -d "$OUT/runs" ]] &&
        [[ -n "$(find "$OUT/runs" -type f -name report.txt -exec grep -lx 'rehearsal=1' {} +)" ]]; then
        is_rehearsal=1
    fi
    if ((is_rehearsal)); then
        ((REHEARSAL)) || die "$OUT is a rehearsal (rehearsal=1), not a result; 'table --rehearsal' prints it"
        rehearsed="rehearsal=1 "
    fi

    echo "# In-memory cache comparison over loopback TCP"
    echo
    [[ -z "$rehearsed" ]] || printf '**rehearsal=1: a script check, NOT A RESULT.**\n\n'
    sed 's/^/    /' "$OUT/params.txt"
    if [[ -f "$OUT/versions.txt" ]]; then
        sed 's/^/    /' "$OUT/versions.txt"
    fi
    echo
    echo "- Redis and Valkey execute commands on one thread; io-threads covers only network I/O and parsing."
    echo "- emberkv multi is the sharded --dir store with cache-class keys; --ram-only has one shard."
    echo "- Values are median (min-max) of the runs. Latencies are in microseconds."
    echo "- kept %: keys still stored, of the keys loaded, after the load and after the window."
    echo "- hit %: GETs of the window that returned a value. dropped: keys evicted or dropped."
    echo
    echo "| config | value B | GET % | zipf | pipeline | system | status | ops/s | p50 | p99 | p999 |" \
        "RSS bytes/key | kept % load | kept % run | hit % | dropped | client conns |"
    echo "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"

    local cell config v g z p system run file line status reason mark lossy=0 spilled=0
    local n ok bad ops p50 p99 p999 bpk kl kr hit dropped ssd conns
    local -a a_ops a_p50 a_p99 a_p999 a_bpk a_kl a_kr a_hit a_drop a_conns
    while read -r cell config v g z p system <&3; do
        n=0
        ok=0
        bad=0
        reason=""
        local low=0 ssd_used=0
        a_ops=() a_p50=() a_p99=() a_p999=() a_bpk=() a_kl=() a_kr=() a_hit=() a_drop=() a_conns=()
        while read -r run <&4; do
            n=$((n + 1))
            file="$OUT/runs/$cell/$system/run-$run/result.tsv"
            line=""
            [[ ! -f "$file" ]] || line="$(head -n 1 "$file")"
            case "$line" in
                ok$'\t'*)
                    IFS=$'\t' read -r status ops p50 p99 p999 bpk kl kr hit dropped ssd conns <<<"$line"
                    if [[ -n "$conns" ]]; then
                        ok=$((ok + 1))
                        a_ops+=("$ops") a_p50+=("$p50") a_p99+=("$p99")
                        a_p999+=("$p999") a_bpk+=("$bpk") a_kl+=("$kl") a_kr+=("$kr")
                        a_hit+=("$hit") a_drop+=("$dropped") a_conns+=("$conns")
                        [[ "$kl" == 100.00 && "$kr" == 100.00 && ("$hit" == 100.00 || "$hit" == -) ]] \
                            || low=1
                        [[ "$ssd" == 0 ]] || ssd_used=1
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
            printf '%sFAILED %d of %d (%s) | - | - | - | - | - | - | - | - | - | - |\n' \
                "$rehearsed" "$bad" "$n" "${reason//|//}"
        elif ((ok < n)); then
            printf '%sINCOMPLETE %d of %d | - | - | - | - | - | - | - | - | - | - |\n' "$rehearsed" "$ok" "$n"
        else
            mark=""
            if ((low)); then
                mark+=" [1]"
                lossy=1
            fi
            if ((ssd_used)); then
                mark+=" [2]"
                spilled=1
            fi
            printf '%sok (%d runs) | %s%s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' "$rehearsed" "$n" \
                "$(spread "${a_ops[@]}")" "$mark" "$(spread "${a_p50[@]}")" \
                "$(spread "${a_p99[@]}")" "$(spread "${a_p999[@]}")" "$(spread "${a_bpk[@]}")" \
                "$(spread "${a_kl[@]}")" "$(spread "${a_kr[@]}")" "$(spread_or_dash "${a_hit[@]}")" \
                "$(spread "${a_drop[@]}")" "$(printf '%s\n' "${a_conns[@]}" | sort -u | paste -sd, -)"
        fi
    # One row per cell and system, systems in the configured order.
    done 3< <(awk -v order="$(sed -n 's/^SYSTEMS=//p' "$OUT/params.txt")" '
        BEGIN { ns = split(order, sys, " ") }
        !($2 in seen) { seen[$2] = 1; cells[++nc] = $2; info[$2] = $3 " " $4 " " $5 " " $6 " " $7 }
        END {
            for (i = 1; i <= nc; i++)
                for (j = 1; j <= ns; j++) print cells[i], info[cells[i]], sys[j]
        }' "$OUT/matrix.txt")

    ((lossy == 0 && spilled == 0)) || echo
    ((lossy == 0)) || echo "[1] Keys were lost or GETs missed. A miss transfers no value, so the" \
        "throughput of this row is not directly comparable."
    ((spilled == 0)) || echo "[2] emberkv moved records to the SSD: this row is not in-memory only."
    echo
    echo "Workers and pipeline depth are per client session. Each emberkv session opens one socket per shard."
}

spread_or_dash() {
    if [[ "$1" == - ]]; then echo -; else spread "$@"; fi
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

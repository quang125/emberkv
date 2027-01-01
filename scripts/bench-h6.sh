#!/usr/bin/env bash
# Measure H6 (docs/stages/stage-9.md T-9.4, docs/design.md section 6):
#   Compare durable PUT p99 latency against the physical O_DIRECT + fdatasync
#   floor of the same drive.
#
# Steps performed per run (default 3 runs, matching T-9.2 acceptance item 5):
#   1. Physical drive floor (T-9.4 item 1):
#      `emberkv-bench fsync-floor --mode both` writes 4 KiB with O_DIRECT then
#      fdatasync 100,000 times on two areas:
#        - fallocate: newly allocated (fallocate), never written yet (like D0)
#        - overwrite: area written and synced before
#   2. Durable PUT latency at three load levels (T-9.4 item 2):
#        - Level 1: 1 connection (closed loop)
#        - Level 2: 64 connections (closed loop) -> measures max throughput
#        - Level 3: open loop at half of Level 2's throughput (64 workers)
#   3. Comparison (T-9.4 items 3 & 4):
#      Computes median/min/max/range across runs and prints:
#        H6 = median(put_half_max_p99_us) / median(fsync_floor_fallocate_p99_us)
#      alongside the drive Power Loss Protection (PLP) declaration.
#
# SAFETY:
#   - Default mode is --dry-run (prints planned commands only).
#   - Never touches block devices, never calls blkdiscard/mkfs/mount/sudo,
#     never calls pkill/killall. Operates only on regular files in --work-dir.
#   - Prepare/wipe a dedicated bare-metal SSD separately before running this
#     script (or wrap with scripts/bench-run.sh per docs/bench/README.md).
set -euo pipefail

LC_ALL=C
export LC_ALL

readonly ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ENV_SCRIPT="$ROOT/scripts/bench-env.sh"
readonly H6_THRESHOLD="2.0"
readonly MIN_FULL_RUNS=3
readonly STANDARD_FSYNC_ITERS=100000
readonly STANDARD_FSYNC_BLOCK_SIZE=4096
readonly STANDARD_CONNS_SAT=64

# --- CLI defaults ---
WORK_DIR=""
OUT_DIR="./bench-results/h6"
RUNS="$MIN_FULL_RUNS"
FSYNC_ITERS="$STANDARD_FSYNC_ITERS"
FSYNC_BLOCK_SIZE="$STANDARD_FSYNC_BLOCK_SIZE"
SECONDS_PER_LEVEL="30"
WARMUP_SECONDS="5"
CONNS_SAT="$STANDARD_CONNS_SAT"
OPEN_RATE=""
TRANSPORT="tcp"
KEYS="100000"
KEY_SIZE="16"
VALUE_SIZE="128"
RAM_GB="1"
SHARD_GB="8"
MEM_LIMIT=""
PLP="unknown"
ALLOW_BUFFERED=0
SMOKE=0
DRY_RUN=1
SUMMARIZE_DIR=""
BIN_DIR=""

# --- Process/temp cleanup state ---
SERVER_PID=""
ACTIVE_STORE_DIR=""

usage() {
    cat <<EOF
usage: scripts/bench-h6.sh [options]

Default mode is --dry-run (prints planned commands only; never executes).

Required for --dry-run / --execute:
  --work-dir <dir>              Directory on the target SSD mount (regular files only)

Summarize an existing output directory without running benchmarks:
  --summarize <out-dir>         Recompute medians, ranges, H6 ratio, and h6-summary.json

Protocol options:
  --out-dir <dir>               Output directory for raw logs & h6-summary.json (default: ./bench-results/h6)
  --runs <n>                    Repetitions >= $MIN_FULL_RUNS (default: $MIN_FULL_RUNS; 1-2 allowed with --smoke)
  --fsync-iters <n>             Iterations per fsync-floor pass (default: $STANDARD_FSYNC_ITERS)
  --fsync-block-size <bytes>    Write size, positive multiple of 4096 (default: $STANDARD_FSYNC_BLOCK_SIZE)
  --seconds <s>                 Measurement duration per durable PUT level (default: 30)
  --warmup-seconds <s>          Warm-up duration before each durable PUT level (default: 5; 0=none)
  --conns-sat <n>               Saturated connections for level 2 & open-loop workers (default: $STANDARD_CONNS_SAT)
  --open-rate <ops/s>           Override level 3 open-loop rate (default: level2 ops_per_s / 2)
  --transport <tcp|embedded>    Drive emberkv-server over TCP or embedded --dir (default: tcp)
  --keys <n>                    Key count for durable PUT mix (default: 100000)
  --key-size <bytes>            Key size in bytes (default: 16)
  --value-size <bytes>          Value size in bytes (default: 128)
  --ram-gb <gib>                Store RAM budget in GiB (default: 1)
  --shard-gb <gib>              Formatted shard file size in GiB (default: 8)
  --mem-limit <size>            Optional cgroup v2 MemoryMax via systemd-run --scope (e.g. 8G)
  --plp <yes|no|unknown>        Drive Power Loss Protection status (default: unknown)
  --bin-dir <dir>               Directory containing emberkv-bench and emberkv-server
  --smoke                       Diagnostic smoke mode (allows --runs < 3 and --allow-buffered)
  --allow-buffered              Allow buffered fallback if filesystem refuses O_DIRECT (requires --smoke)
  --dry-run                     Print planned commands only (DEFAULT)
  --execute                     Execute the measurement
  -h, --help                    Show this help
EOF
}

die() {
    echo "bench-h6: error: $*" >&2
    exit 1
}

die_usage() {
    echo "bench-h6: usage error: $*" >&2
    exit 2
}

trim() {
    local s="$1"
    s="${s#"${s%%[![:space:]]*}"}"
    s="${s%"${s##*[![:space:]]}"}"
    printf '%s' "$s"
}

json_escape() {
    local s="$1"
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    s="${s//$'\b'/\\b}"
    s="${s//$'\f'/\\f}"
    s="${s//$'\n'/\\n}"
    s="${s//$'\r'/\\r}"
    s="${s//$'\t'/\\t}"
    s="$(printf '%s' "$s" | iconv -c -f UTF-8 -t UTF-8 | tr -d '\001-\007\013\016-\037')"
    printf '"%s"' "$s"
}

# Extract the value of "<key>=<value>" from text on stdin or $1.
extract_kv() {
    local file="$1" key="$2"
    local val
    val="$(awk -v k="$key" '
        BEGIN { prefix = k "=" }
        index($0, prefix) == 1 { value = substr($0, length(prefix) + 1); found = 1 }
        END { if (found) print value }
    ' "$file")" || return 1
    trim "$val"
}

# Compute "median min max range" from one or more numeric arguments.
compute_median_range() {
    if (($# < 1)); then
        return 1
    fi
    local v
    for v in "$@"; do
        [[ "$v" =~ ^[0-9]+(\.[0-9]+)?$ ]] || return 1
    done
    printf '%s\n' "$@" | sort -g | awk '
        { a[++n] = $1 }
        END {
            if (n == 0) exit 1
            min = a[1]
            max = a[n]
            range = max - min
            if (n % 2 == 1) {
                med = a[(n + 1) / 2]
            } else {
                med = (a[n / 2] + a[n / 2 + 1]) / 2
            }
            printf "%.6g %.6g %.6g %.6g\n", med, min, max, range
        }
    '
}

# Compute half of max throughput (clamped to >= 1.0 so --rate is valid).
compute_half_rate() {
    local max_ops="$1"
    [[ "$max_ops" =~ ^[0-9]+(\.[0-9]+)?$ ]] || return 1
    awk -v m="$max_ops" 'BEGIN {
        if (m + 0 <= 0) exit 1
        h = m / 2.0
        if (h < 1.0) h = 1.0
        printf "%.2f\n", h
    }'
}

# Compute H6 = durable_put_p99_us / fsync_floor_p99_us.
# Fails with non-zero status if either input is non-numeric or denominator <= 0.
compute_h6_ratio() {
    local put_p99="$1" floor_p99="$2"
    [[ "$put_p99" =~ ^[0-9]+(\.[0-9]+)?$ && "$floor_p99" =~ ^[0-9]+(\.[0-9]+)?$ ]] || return 1
    awk -v p="$put_p99" -v f="$floor_p99" 'BEGIN {
        if (p + 0 <= 0 || f + 0 <= 0) exit 1
        printf "%.3f\n", p / f
    }'
}

format_cmd() {
    local out="" arg
    for arg in "$@"; do
        out+="$(printf '%q ' "$arg")"
    done
    printf '%s' "${out% }"
}

stop_server() {
    if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    SERVER_PID=""
}

cleanup_active_store() {
    if [[ -n "$ACTIVE_STORE_DIR" && -d "$ACTIVE_STORE_DIR" ]]; then
        rm -rf -- "$ACTIVE_STORE_DIR"
    fi
    ACTIVE_STORE_DIR=""
}

cleanup() {
    set +e
    stop_server
    cleanup_active_store
}

# Below 32768, where Linux starts to give ports to outgoing connections: one of those on
# the chosen port makes the listen fail.
free_port() {
    local port
    for port in $(shuf -i 20000-32000 -n 64); do
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
            printf '%s\n' "$port"
            return 0
        fi
    done
    die "no free loopback TCP port found"
}

validate_positive_int() {
    local name="$1" val="$2"
    [[ "$val" =~ ^[1-9][0-9]*$ ]] || die_usage "$name must be a positive integer (got: $val)"
}

validate_positive_num() {
    local name="$1" val="$2"
    [[ "$val" =~ ^[0-9]+(\.[0-9]+)?$ ]] || die_usage "$name must be a positive number (got: $val)"
    awk -v v="$val" 'BEGIN { exit (v + 0 > 0) ? 0 : 1 }' ||
        die_usage "$name must be > 0 (got: $val)"
}

validate_nonneg_num() {
    local name="$1" val="$2"
    [[ "$val" =~ ^[0-9]+(\.[0-9]+)?$ ]] || die_usage "$name must be a non-negative number (got: $val)"
}

parse_args() {
    while (($# > 0)); do
        case "$1" in
        --work-dir)
            (($# >= 2)) || die_usage "--work-dir requires a value"
            WORK_DIR="$2"; shift 2 ;;
        --out-dir)
            (($# >= 2)) || die_usage "--out-dir requires a value"
            OUT_DIR="$2"; shift 2 ;;
        --summarize)
            (($# >= 2)) || die_usage "--summarize requires a value"
            SUMMARIZE_DIR="$2"; shift 2 ;;
        --runs)
            (($# >= 2)) || die_usage "--runs requires a value"
            RUNS="$2"; shift 2 ;;
        --fsync-iters)
            (($# >= 2)) || die_usage "--fsync-iters requires a value"
            FSYNC_ITERS="$2"; shift 2 ;;
        --fsync-block-size)
            (($# >= 2)) || die_usage "--fsync-block-size requires a value"
            FSYNC_BLOCK_SIZE="$2"; shift 2 ;;
        --seconds)
            (($# >= 2)) || die_usage "--seconds requires a value"
            SECONDS_PER_LEVEL="$2"; shift 2 ;;
        --warmup-seconds)
            (($# >= 2)) || die_usage "--warmup-seconds requires a value"
            WARMUP_SECONDS="$2"; shift 2 ;;
        --conns-sat)
            (($# >= 2)) || die_usage "--conns-sat requires a value"
            CONNS_SAT="$2"; shift 2 ;;
        --open-rate)
            (($# >= 2)) || die_usage "--open-rate requires a value"
            OPEN_RATE="$2"; shift 2 ;;
        --transport)
            (($# >= 2)) || die_usage "--transport requires a value"
            TRANSPORT="$2"; shift 2 ;;
        --keys)
            (($# >= 2)) || die_usage "--keys requires a value"
            KEYS="$2"; shift 2 ;;
        --key-size)
            (($# >= 2)) || die_usage "--key-size requires a value"
            KEY_SIZE="$2"; shift 2 ;;
        --value-size)
            (($# >= 2)) || die_usage "--value-size requires a value"
            VALUE_SIZE="$2"; shift 2 ;;
        --ram-gb)
            (($# >= 2)) || die_usage "--ram-gb requires a value"
            RAM_GB="$2"; shift 2 ;;
        --shard-gb)
            (($# >= 2)) || die_usage "--shard-gb requires a value"
            SHARD_GB="$2"; shift 2 ;;
        --mem-limit)
            (($# >= 2)) || die_usage "--mem-limit requires a value"
            MEM_LIMIT="$2"; shift 2 ;;
        --plp)
            (($# >= 2)) || die_usage "--plp requires a value"
            PLP="$2"; shift 2 ;;
        --bin-dir)
            (($# >= 2)) || die_usage "--bin-dir requires a value"
            BIN_DIR="$2"; shift 2 ;;
        --smoke)
            SMOKE=1; shift ;;
        --allow-buffered)
            ALLOW_BUFFERED=1; shift ;;
        --dry-run)
            DRY_RUN=1; shift ;;
        --execute)
            DRY_RUN=0; shift ;;
        -h | --help)
            usage; exit 0 ;;
        *)
            die_usage "unknown argument: $1" ;;
        esac
    done

    case "$PLP" in
    yes | no | unknown) ;;
    *) die_usage "--plp must be yes, no, or unknown (got: $PLP)" ;;
    esac

    case "$TRANSPORT" in
    tcp | embedded) ;;
    *) die_usage "--transport must be tcp or embedded (got: $TRANSPORT)" ;;
    esac

    if [[ -n "$SUMMARIZE_DIR" ]]; then
        [[ -d "$SUMMARIZE_DIR" ]] || die "--summarize directory does not exist: $SUMMARIZE_DIR"
        return 0
    fi

    [[ -n "$WORK_DIR" ]] || die_usage "--work-dir is required"
    if [[ -b "$WORK_DIR" ]]; then
        die_usage "--work-dir must be a directory on a mounted filesystem, never a block device"
    fi

    validate_positive_int "--runs" "$RUNS"
    if ((RUNS < MIN_FULL_RUNS && SMOKE == 0)); then
        die_usage "--runs must be >= $MIN_FULL_RUNS (or pass --smoke for diagnostic runs)"
    fi
    if ((ALLOW_BUFFERED == 1 && SMOKE == 0)); then
        die_usage "--allow-buffered requires --smoke (O_DIRECT is mandatory for real H6 runs)"
    fi

    validate_positive_int "--fsync-iters" "$FSYNC_ITERS"
    validate_positive_int "--fsync-block-size" "$FSYNC_BLOCK_SIZE"
    if ((FSYNC_BLOCK_SIZE % 4096 != 0)); then
        die_usage "--fsync-block-size must be a multiple of 4096 (got: $FSYNC_BLOCK_SIZE)"
    fi
    validate_positive_num "--seconds" "$SECONDS_PER_LEVEL"
    validate_nonneg_num "--warmup-seconds" "$WARMUP_SECONDS"
    validate_positive_int "--conns-sat" "$CONNS_SAT"
    if [[ -n "$OPEN_RATE" ]]; then
        validate_positive_num "--open-rate" "$OPEN_RATE"
    fi
    validate_positive_int "--keys" "$KEYS"
    validate_positive_int "--key-size" "$KEY_SIZE"
    validate_positive_int "--value-size" "$VALUE_SIZE"
    validate_positive_num "--ram-gb" "$RAM_GB"
    validate_positive_num "--shard-gb" "$SHARD_GB"
}

resolve_bins() {
    local dir="${BIN_DIR:-$ROOT/target/release}"
    BENCH_BIN="$dir/emberkv-bench"
    SERVER_BIN="$dir/emberkv-server"
    if [[ -z "$BIN_DIR" ]] && { [[ ! -x "$BENCH_BIN" ]] || [[ ! -x "$SERVER_BIN" ]]; }; then
        echo "==> building release binaries (emberkv-server, emberkv-bench)"
        CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-3}" cargo build --release -q \
            -p emberkv-server -p emberkv-bench
    fi
    [[ -x "$BENCH_BIN" ]] || die "emberkv-bench binary not executable: $BENCH_BIN"
    [[ -x "$SERVER_BIN" ]] || die "emberkv-server binary not executable: $SERVER_BIN"
}

print_dry_run_plan() {
    local bench_cmd="${BIN_DIR:-$ROOT/target/release}/emberkv-bench"
    local server_cmd="${BIN_DIR:-$ROOT/target/release}/emberkv-server"
    local cg_prefix=""
    if [[ -n "$MEM_LIMIT" ]]; then
        cg_prefix="systemd-run --scope -p MemoryMax=$MEM_LIMIT -p MemorySwapMax=0 -- "
    fi
    local buf_flag=""
    if ((ALLOW_BUFFERED == 1)); then
        buf_flag=" --allow-buffered"
    fi

    echo "# dry-run: no commands will be executed (pass --execute to run)"
    echo "# work_dir=$WORK_DIR out_dir=$OUT_DIR runs=$RUNS transport=$TRANSPORT plp=$PLP smoke=$SMOKE"
    echo "# fsync_iters=$FSYNC_ITERS fsync_block_size=$FSYNC_BLOCK_SIZE seconds=$SECONDS_PER_LEVEL warmup_seconds=$WARMUP_SECONDS conns_sat=$CONNS_SAT"
    echo "scripts/bench-env.sh --path $(printf '%q' "$WORK_DIR") --out $(printf '%q' "$OUT_DIR/env.json")"
    local i
    for ((i = 1; i <= RUNS; i++)); do
        echo "# --- run $i/$RUNS ---"
        echo "${cg_prefix}$(format_cmd "$bench_cmd" fsync-floor --file "$WORK_DIR/fsync-floor-run-$i.bin" --mode both --iters "$FSYNC_ITERS" --block-size "$FSYNC_BLOCK_SIZE" --out "$OUT_DIR/fsync-floor-run-$i.txt")${buf_flag}"
        echo "$(format_cmd "$server_cmd" format --dir "$WORK_DIR/store-run-$i" --shards 1 --shard-gb "$SHARD_GB" --max-keys "$KEYS" --force)"
        if [[ "$TRANSPORT" == tcp ]]; then
            echo "${cg_prefix}$(format_cmd "$server_cmd" run --dir "$WORK_DIR/store-run-$i" --port "<free-port>" --ram-gb "$RAM_GB")${buf_flag} &"
            echo "# level 1 (1 conn, closed): $(format_cmd "$bench_cmd" mix --port "<free-port>" --keys "$KEYS" --key-size "$KEY_SIZE" --value-size "$VALUE_SIZE" --class durable --get-pct 0 --seconds "$SECONDS_PER_LEVEL" --conns 1 --mode closed --zipf 0 --out "$OUT_DIR/put-c1-run-$i.txt")"
            echo "# level 2 ($CONNS_SAT conns, closed): $(format_cmd "$bench_cmd" mix --port "<free-port>" --keys "$KEYS" --key-size "$KEY_SIZE" --value-size "$VALUE_SIZE" --class durable --get-pct 0 --seconds "$SECONDS_PER_LEVEL" --conns "$CONNS_SAT" --mode closed --zipf 0 --out "$OUT_DIR/put-c64-run-$i.txt")"
            echo "# level 3 (half max, open): $(format_cmd "$bench_cmd" mix --port "<free-port>" --keys "$KEYS" --key-size "$KEY_SIZE" --value-size "$VALUE_SIZE" --class durable --get-pct 0 --seconds "$SECONDS_PER_LEVEL" --conns "$CONNS_SAT" --mode open --rate "${OPEN_RATE:-<level2_ops_per_s / 2>}" --zipf 0 --out "$OUT_DIR/put-half-run-$i.txt")"
            echo "# stop server PID cleanly and remove $WORK_DIR/store-run-$i"
        else
            echo "# level 1 (1 conn, embedded): ${cg_prefix}$(format_cmd "$bench_cmd" mix --embedded --dir "$WORK_DIR/store-run-$i" --ram-gb "$RAM_GB" --no-prefill --keys "$KEYS" --key-size "$KEY_SIZE" --value-size "$VALUE_SIZE" --class durable --get-pct 0 --seconds "$SECONDS_PER_LEVEL" --conns 1 --mode closed --zipf 0 --out "$OUT_DIR/put-c1-run-$i.txt")"
            echo "# level 2 ($CONNS_SAT conns, embedded): ${cg_prefix}$(format_cmd "$bench_cmd" mix --embedded --dir "$WORK_DIR/store-run-$i" --ram-gb "$RAM_GB" --no-prefill --keys "$KEYS" --key-size "$KEY_SIZE" --value-size "$VALUE_SIZE" --class durable --get-pct 0 --seconds "$SECONDS_PER_LEVEL" --conns "$CONNS_SAT" --mode closed --zipf 0 --out "$OUT_DIR/put-c64-run-$i.txt")"
            echo "# level 3 (half max, open, embedded): ${cg_prefix}$(format_cmd "$bench_cmd" mix --embedded --dir "$WORK_DIR/store-run-$i" --ram-gb "$RAM_GB" --no-prefill --keys "$KEYS" --key-size "$KEY_SIZE" --value-size "$VALUE_SIZE" --class durable --get-pct 0 --seconds "$SECONDS_PER_LEVEL" --conns "$CONNS_SAT" --mode open --rate "${OPEN_RATE:-<level2_ops_per_s / 2>}" --zipf 0 --out "$OUT_DIR/put-half-run-$i.txt")"
        fi
    done
    echo "# compute medians/ranges and H6 = median(put_half_p99_us) / median(fsync_fallocate_p99_us) -> $OUT_DIR/h6-summary.json"
}

run_with_mem_limit() {
    if [[ -n "$MEM_LIMIT" ]]; then
        systemd-run --scope -p "MemoryMax=$MEM_LIMIT" -p "MemorySwapMax=0" -- "$@"
    else
        "$@"
    fi
}

wait_for_server() {
    local port="$1"
    local tries=0
    until "$BENCH_BIN" stats --port "$port" >/dev/null 2>&1; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            die "emberkv-server exited before becoming ready"
        fi
        tries=$((tries + 1))
        if ((tries > 600)); then
            die "emberkv-server did not become ready on port $port"
        fi
        sleep 0.05
    done
}

run_put_level() {
    local transport="$1" port="$2" store_dir="$3" conns="$4" mode="$5" rate="$6" out_file="$7"
    local common=(
        mix
        --keys "$KEYS"
        --key-size "$KEY_SIZE"
        --value-size "$VALUE_SIZE"
        --class durable
        --get-pct 0
        --conns "$conns"
        --mode "$mode"
        --zipf 0
    )
    if [[ "$mode" == open ]]; then
        common+=(--rate "$rate")
    fi
    if [[ "$transport" == tcp ]]; then
        common+=(--port "$port")
    else
        common+=(--embedded --dir "$store_dir" --ram-gb "$RAM_GB" --no-prefill)
    fi

    if awk -v w="$WARMUP_SECONDS" 'BEGIN { exit (w + 0 > 0) ? 0 : 1 }'; then
        if [[ "$transport" == tcp ]]; then
            "$BENCH_BIN" "${common[@]}" --seconds "$WARMUP_SECONDS" >/dev/null
        else
            run_with_mem_limit "$BENCH_BIN" "${common[@]}" --seconds "$WARMUP_SECONDS" >/dev/null
        fi
    fi

    if [[ "$transport" == tcp ]]; then
        "$BENCH_BIN" "${common[@]}" --seconds "$SECONDS_PER_LEVEL" --out "$out_file"
    else
        run_with_mem_limit "$BENCH_BIN" "${common[@]}" --seconds "$SECONDS_PER_LEVEL" --out "$out_file"
    fi
}

# Summarize all completed runs in $1 and write $1/h6-summary.json.
summarize_results() {
    local dir="$1"
    local floor_files=()
    local f
    shopt -s nullglob
    floor_files=("$dir"/fsync-floor-run-*.txt)
    shopt -u nullglob
    ((${#floor_files[@]} > 0)) || die "no fsync-floor-run-*.txt files found in $dir"

    # Sort run files by numeric run index.
    local run_ids=()
    for f in "${floor_files[@]}"; do
        local base="${f##*/}"
        local num="${base#fsync-floor-run-}"
        num="${num%.txt}"
        [[ "$num" =~ ^[0-9]+$ ]] || continue
        run_ids+=("$num")
    done
    ((${#run_ids[@]} > 0)) || die "no numbered fsync-floor-run-<n>.txt files found in $dir"
    mapfile -t run_ids < <(printf '%s\n' "${run_ids[@]}" | sort -n)

    local fa_p50s=() fa_p99s=() fa_p999s=()
    local ow_p50s=() ow_p99s=() ow_p999s=()
    local c1_ops=() c1_p50s=() c1_p99s=() c1_p999s=()
    local c64_ops=() c64_p50s=() c64_p99s=() c64_p999s=()
    local half_rates=() half_ops=() half_p50s=() half_p99s=() half_p999s=()
    local all_o_direct=1
    local seen_iters="" seen_block_size="" seen_conns_sat=""

    local i ff c1f c64f hf v
    for i in "${run_ids[@]}"; do
        ff="$dir/fsync-floor-run-$i.txt"
        c1f="$dir/put-c1-run-$i.txt"
        c64f="$dir/put-c64-run-$i.txt"
        hf="$dir/put-half-run-$i.txt"
        for req in "$ff" "$c1f" "$c64f" "$hf"; do
            [[ -r "$req" ]] || die "missing run $i result file: $req"
        done

        v="$(extract_kv "$ff" o_direct)"; [[ "$v" == true ]] || all_o_direct=0
        seen_iters="$(extract_kv "$ff" iters)"
        seen_block_size="$(extract_kv "$ff" block_size)"
        seen_conns_sat="$(extract_kv "$c64f" conns)"

        fa_p50s+=("$(extract_kv "$ff" fallocate_p50_us)")
        fa_p99s+=("$(extract_kv "$ff" fallocate_p99_us)")
        fa_p999s+=("$(extract_kv "$ff" fallocate_p999_us)")
        ow_p50s+=("$(extract_kv "$ff" overwrite_p50_us)")
        ow_p99s+=("$(extract_kv "$ff" overwrite_p99_us)")
        ow_p999s+=("$(extract_kv "$ff" overwrite_p999_us)")

        c1_ops+=("$(extract_kv "$c1f" ops_per_s)")
        c1_p50s+=("$(extract_kv "$c1f" p50_us)")
        c1_p99s+=("$(extract_kv "$c1f" p99_us)")
        c1_p999s+=("$(extract_kv "$c1f" p999_us)")

        c64_ops+=("$(extract_kv "$c64f" ops_per_s)")
        c64_p50s+=("$(extract_kv "$c64f" p50_us)")
        c64_p99s+=("$(extract_kv "$c64f" p99_us)")
        c64_p999s+=("$(extract_kv "$c64f" p999_us)")

        half_rates+=("$(extract_kv "$hf" rate)")
        half_ops+=("$(extract_kv "$hf" ops_per_s)")
        half_p50s+=("$(extract_kv "$hf" p50_us)")
        half_p99s+=("$(extract_kv "$hf" p99_us)")
        half_p999s+=("$(extract_kv "$hf" p999_us)")
    done

    local fa_p50_st fa_p99_st fa_p999_st ow_p50_st ow_p99_st ow_p999_st
    local c1_ops_st c1_p50_st c1_p99_st c1_p999_st
    local c64_ops_st c64_p50_st c64_p99_st c64_p999_st
    local half_rate_st half_ops_st half_p50_st half_p99_st half_p999_st

    fa_p50_st="$(compute_median_range "${fa_p50s[@]}")" || die "invalid fallocate_p50_us values"
    fa_p99_st="$(compute_median_range "${fa_p99s[@]}")" || die "invalid fallocate_p99_us values"
    fa_p999_st="$(compute_median_range "${fa_p999s[@]}")" || die "invalid fallocate_p999_us values"
    ow_p50_st="$(compute_median_range "${ow_p50s[@]}")" || die "invalid overwrite_p50_us values"
    ow_p99_st="$(compute_median_range "${ow_p99s[@]}")" || die "invalid overwrite_p99_us values"
    ow_p999_st="$(compute_median_range "${ow_p999s[@]}")" || die "invalid overwrite_p999_us values"

    c1_ops_st="$(compute_median_range "${c1_ops[@]}")" || die "invalid c1 ops_per_s values"
    c1_p50_st="$(compute_median_range "${c1_p50s[@]}")" || die "invalid c1 p50_us values"
    c1_p99_st="$(compute_median_range "${c1_p99s[@]}")" || die "invalid c1 p99_us values"
    c1_p999_st="$(compute_median_range "${c1_p999s[@]}")" || die "invalid c1 p999_us values"

    c64_ops_st="$(compute_median_range "${c64_ops[@]}")" || die "invalid c64 ops_per_s values"
    c64_p50_st="$(compute_median_range "${c64_p50s[@]}")" || die "invalid c64 p50_us values"
    c64_p99_st="$(compute_median_range "${c64_p99s[@]}")" || die "invalid c64 p99_us values"
    c64_p999_st="$(compute_median_range "${c64_p999s[@]}")" || die "invalid c64 p999_us values"

    half_rate_st="$(compute_median_range "${half_rates[@]}")" || die "invalid half-max target rate values"
    half_ops_st="$(compute_median_range "${half_ops[@]}")" || die "invalid half-max ops_per_s values"
    half_p50_st="$(compute_median_range "${half_p50s[@]}")" || die "invalid half-max p50_us values"
    half_p99_st="$(compute_median_range "${half_p99s[@]}")" || die "invalid half-max p99_us values"
    half_p999_st="$(compute_median_range "${half_p999s[@]}")" || die "invalid half-max p999_us values"

    local fa_p50_med fa_p99_med fa_p99_min fa_p99_max fa_p99_rng fa_p999_med
    local ow_p50_med ow_p99_med ow_p99_min ow_p99_max ow_p99_rng ow_p999_med
    local c1_ops_med c1_p50_med c1_p99_med c1_p99_min c1_p99_max c1_p99_rng c1_p999_med
    local c64_ops_med c64_p50_med c64_p99_med c64_p99_min c64_p99_max c64_p99_rng c64_p999_med
    local half_rate_med half_ops_med half_p50_med half_p99_med half_p99_min half_p99_max half_p99_rng half_p999_med

    read -r fa_p50_med _ <<<"$fa_p50_st"
    read -r fa_p99_med fa_p99_min fa_p99_max fa_p99_rng <<<"$fa_p99_st"
    read -r fa_p999_med _ <<<"$fa_p999_st"
    read -r ow_p50_med _ <<<"$ow_p50_st"
    read -r ow_p99_med ow_p99_min ow_p99_max ow_p99_rng <<<"$ow_p99_st"
    read -r ow_p999_med _ <<<"$ow_p999_st"

    read -r c1_ops_med _ <<<"$c1_ops_st"
    read -r c1_p50_med _ <<<"$c1_p50_st"
    read -r c1_p99_med c1_p99_min c1_p99_max c1_p99_rng <<<"$c1_p99_st"
    read -r c1_p999_med _ <<<"$c1_p999_st"

    read -r c64_ops_med _ <<<"$c64_ops_st"
    read -r c64_p50_med _ <<<"$c64_p50_st"
    read -r c64_p99_med c64_p99_min c64_p99_max c64_p99_rng <<<"$c64_p99_st"
    read -r c64_p999_med _ <<<"$c64_p999_st"

    read -r half_rate_med _ <<<"$half_rate_st"
    read -r half_ops_med _ <<<"$half_ops_st"
    read -r half_p50_med _ <<<"$half_p50_st"
    read -r half_p99_med half_p99_min half_p99_max half_p99_rng <<<"$half_p99_st"
    read -r half_p999_med _ <<<"$half_p999_st"

    local h6_ratio h6_vs_overwrite
    if ! h6_ratio="$(compute_h6_ratio "$half_p99_med" "$fa_p99_med")"; then
        echo "H6=INCONCLUSIVE reason=non_positive_p99"
        exit 3
    fi
    if ! h6_vs_overwrite="$(compute_h6_ratio "$half_p99_med" "$ow_p99_med")"; then
        h6_vs_overwrite="null"
    fi

    local diag_reasons=() is_vm=0
    if ((SMOKE == 1)); then diag_reasons+=("smoke_mode"); fi
    if ((${#run_ids[@]} < MIN_FULL_RUNS)); then diag_reasons+=("runs_below_${MIN_FULL_RUNS}"); fi
    if ((all_o_direct == 0)); then diag_reasons+=("buffered_io_used"); fi
    if [[ "$seen_iters" != "$STANDARD_FSYNC_ITERS" ]]; then diag_reasons+=("fsync_iters_not_${STANDARD_FSYNC_ITERS}"); fi
    if [[ "$seen_block_size" != "$STANDARD_FSYNC_BLOCK_SIZE" ]]; then diag_reasons+=("fsync_block_size_not_${STANDARD_FSYNC_BLOCK_SIZE}"); fi
    if [[ "$seen_conns_sat" != "$STANDARD_CONNS_SAT" ]]; then diag_reasons+=("conns_sat_not_${STANDARD_CONNS_SAT}"); fi
    if [[ -r "$dir/env.json" ]]; then
        if grep -Eq '"is_wsl"[[:space:]]*:[[:space:]]*true' "$dir/env.json"; then diag_reasons+=("wsl_guest"); fi
        if grep -Eq '"is_vm"[[:space:]]*:[[:space:]]*true' "$dir/env.json"; then is_vm=1; fi
    fi

    local validity="bare_metal_ready"
    if ((${#diag_reasons[@]} > 0)); then
        validity="diagnostic_only"
    elif ((is_vm)); then
        validity="vm"
    fi
    if ((is_vm)); then diag_reasons+=("virtual_machine"); fi

    local reasons_json=""
    local r
    for r in "${diag_reasons[@]+"${diag_reasons[@]}"}"; do
        reasons_json+="${reasons_json:+, }$(json_escape "$r")"
    done

    local o_direct_json="true"
    ((all_o_direct == 1)) || o_direct_json="false"

    local tmp_json
    tmp_json="$(mktemp -- "$dir/.h6-summary.XXXXXX")"
    {
        printf '{\n'
        printf '  "schema_version": 1,\n'
        printf '  "runs": %s,\n' "${#run_ids[@]}"
        printf '  "validity": %s,\n' "$(json_escape "$validity")"
        printf '  "diagnostic_reasons": [%s],\n' "$reasons_json"
        printf '  "plp": %s,\n' "$(json_escape "$PLP")"
        printf '  "o_direct": %s,\n' "$o_direct_json"
        printf '  "h6_threshold": %s,\n' "$H6_THRESHOLD"
        printf '  "h6_ratio": %s,\n' "$h6_ratio"
        printf '  "h6_ratio_vs_overwrite": %s,\n' "$h6_vs_overwrite"
        printf '  "fsync_floor": {\n'
        printf '    "iters": %s,\n' "${seen_iters:-null}"
        printf '    "block_size": %s,\n' "${seen_block_size:-null}"
        printf '    "fallocate": {\n'
        printf '      "p50_us_median": %s,\n' "$fa_p50_med"
        printf '      "p99_us_median": %s,\n' "$fa_p99_med"
        printf '      "p99_us_min": %s,\n' "$fa_p99_min"
        printf '      "p99_us_max": %s,\n' "$fa_p99_max"
        printf '      "p99_us_range": %s,\n' "$fa_p99_rng"
        printf '      "p999_us_median": %s\n' "$fa_p999_med"
        printf '    },\n'
        printf '    "overwrite": {\n'
        printf '      "p50_us_median": %s,\n' "$ow_p50_med"
        printf '      "p99_us_median": %s,\n' "$ow_p99_med"
        printf '      "p99_us_min": %s,\n' "$ow_p99_min"
        printf '      "p99_us_max": %s,\n' "$ow_p99_max"
        printf '      "p99_us_range": %s,\n' "$ow_p99_rng"
        printf '      "p999_us_median": %s\n' "$ow_p999_med"
        printf '    }\n'
        printf '  },\n'
        printf '  "durable_put": {\n'
        printf '    "conns_1": {\n'
        printf '      "ops_per_s_median": %s,\n' "$c1_ops_med"
        printf '      "p50_us_median": %s,\n' "$c1_p50_med"
        printf '      "p99_us_median": %s,\n' "$c1_p99_med"
        printf '      "p99_us_min": %s,\n' "$c1_p99_min"
        printf '      "p99_us_max": %s,\n' "$c1_p99_max"
        printf '      "p99_us_range": %s,\n' "$c1_p99_rng"
        printf '      "p999_us_median": %s\n' "$c1_p999_med"
        printf '    },\n'
        printf '    "conns_sat": {\n'
        printf '      "conns": %s,\n' "${seen_conns_sat:-null}"
        printf '      "ops_per_s_median": %s,\n' "$c64_ops_med"
        printf '      "p50_us_median": %s,\n' "$c64_p50_med"
        printf '      "p99_us_median": %s,\n' "$c64_p99_med"
        printf '      "p99_us_min": %s,\n' "$c64_p99_min"
        printf '      "p99_us_max": %s,\n' "$c64_p99_max"
        printf '      "p99_us_range": %s,\n' "$c64_p99_rng"
        printf '      "p999_us_median": %s\n' "$c64_p999_med"
        printf '    },\n'
        printf '    "half_max_open": {\n'
        printf '      "target_rate_median": %s,\n' "$half_rate_med"
        printf '      "ops_per_s_median": %s,\n' "$half_ops_med"
        printf '      "p50_us_median": %s,\n' "$half_p50_med"
        printf '      "p99_us_median": %s,\n' "$half_p99_med"
        printf '      "p99_us_min": %s,\n' "$half_p99_min"
        printf '      "p99_us_max": %s,\n' "$half_p99_max"
        printf '      "p99_us_range": %s,\n' "$half_p99_rng"
        printf '      "p999_us_median": %s\n' "$half_p999_med"
        printf '    }\n'
        printf '  }\n'
        printf '}\n'
    } >"$tmp_json"
    mv -fT -- "$tmp_json" "$dir/h6-summary.json"

    echo "=== H6 comparison summary (runs=${#run_ids[@]}, validity=$validity) ==="
    if ((${#diag_reasons[@]} > 0)); then
        echo "diagnostic_reasons=$(IFS=,; echo "${diag_reasons[*]}")"
    fi
    echo "plp=$PLP"
    echo "o_direct=$o_direct_json"
    echo "fsync_floor_fallocate_p50_us=$fa_p50_med"
    echo "fsync_floor_fallocate_p99_us=$fa_p99_med (range ${fa_p99_min}..${fa_p99_max})"
    echo "fsync_floor_fallocate_p999_us=$fa_p999_med"
    echo "fsync_floor_overwrite_p50_us=$ow_p50_med"
    echo "fsync_floor_overwrite_p99_us=$ow_p99_med (range ${ow_p99_min}..${ow_p99_max})"
    echo "fsync_floor_overwrite_p999_us=$ow_p999_med"
    echo "put_c1_ops_per_s=$c1_ops_med"
    echo "put_c1_p99_us=$c1_p99_med (range ${c1_p99_min}..${c1_p99_max})"
    echo "put_c64_ops_per_s=$c64_ops_med"
    echo "put_c64_p99_us=$c64_p99_med (range ${c64_p99_min}..${c64_p99_max})"
    echo "put_half_max_rate=$half_rate_med"
    echo "put_half_max_ops_per_s=$half_ops_med"
    echo "put_half_max_p99_us=$half_p99_med (range ${half_p99_min}..${half_p99_max})"
    echo "H6_ratio=$h6_ratio"
    echo "H6_ratio_vs_overwrite=$h6_vs_overwrite"
    echo "H6_threshold=$H6_THRESHOLD"
    echo "summary_json=$dir/h6-summary.json"
}

execute_campaign() {
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    resolve_bins

    mkdir -p -- "$WORK_DIR" "$OUT_DIR"
    [[ ! -b "$WORK_DIR" ]] || die "--work-dir must not be a block device"

    if [[ -x "$ENV_SCRIPT" ]]; then
        "$ENV_SCRIPT" --path "$WORK_DIR" --out "$OUT_DIR/env.json" || true
    fi

    local buf_args=()
    if ((ALLOW_BUFFERED == 1)); then
        buf_args=(--allow-buffered)
    fi

    local i
    for ((i = 1; i <= RUNS; i++)); do
        echo "=== H6 run $i/$RUNS ==="
        if [[ -x "$ENV_SCRIPT" ]]; then
            "$ENV_SCRIPT" --path "$WORK_DIR" --out "$OUT_DIR/run-$i-env.json" || true
        fi

        local floor_file="$WORK_DIR/fsync-floor-run-$i-$$.bin"
        local floor_out="$OUT_DIR/fsync-floor-run-$i.txt"
        echo "==> fsync-floor (mode=both, iters=$FSYNC_ITERS, block_size=$FSYNC_BLOCK_SIZE)"
        run_with_mem_limit "$BENCH_BIN" fsync-floor \
            --file "$floor_file" \
            --mode both \
            --iters "$FSYNC_ITERS" \
            --block-size "$FSYNC_BLOCK_SIZE" \
            --out "$floor_out" \
            "${buf_args[@]}"

        ACTIVE_STORE_DIR="$WORK_DIR/store-run-$i-$$"
        rm -rf -- "$ACTIVE_STORE_DIR"
        mkdir -p -- "$ACTIVE_STORE_DIR"
        echo "==> format store ($ACTIVE_STORE_DIR, shard_gb=$SHARD_GB, max_keys=$KEYS)"
        "$SERVER_BIN" format \
            --dir "$ACTIVE_STORE_DIR" \
            --shards 1 \
            --shard-gb "$SHARD_GB" \
            --max-keys "$KEYS" \
            --force

        local port=""
        if [[ "$TRANSPORT" == tcp ]]; then
            port="$(free_port)"
            echo "==> start emberkv-server (port=$port, ram_gb=$RAM_GB)"
            run_with_mem_limit "$SERVER_BIN" run \
                --dir "$ACTIVE_STORE_DIR" \
                --port "$port" \
                --ram-gb "$RAM_GB" \
                "${buf_args[@]}" \
                >"$OUT_DIR/server-run-$i.log" 2>&1 &
            SERVER_PID=$!
            wait_for_server "$port"
        fi

        echo "==> level 1: durable PUT (conns=1, closed)"
        run_put_level "$TRANSPORT" "$port" "$ACTIVE_STORE_DIR" 1 closed "" \
            "$OUT_DIR/put-c1-run-$i.txt"

        echo "==> level 2: durable PUT (conns=$CONNS_SAT, closed)"
        run_put_level "$TRANSPORT" "$port" "$ACTIVE_STORE_DIR" "$CONNS_SAT" closed "" \
            "$OUT_DIR/put-c64-run-$i.txt"

        local target_rate
        if [[ -n "$OPEN_RATE" ]]; then
            target_rate="$OPEN_RATE"
        else
            local sat_ops
            sat_ops="$(extract_kv "$OUT_DIR/put-c64-run-$i.txt" ops_per_s)"
            target_rate="$(compute_half_rate "$sat_ops")" ||
                die "run $i: cannot compute half rate from level 2 ops_per_s='$sat_ops'"
        fi

        echo "==> level 3: durable PUT (conns=$CONNS_SAT, open, rate=$target_rate)"
        run_put_level "$TRANSPORT" "$port" "$ACTIVE_STORE_DIR" "$CONNS_SAT" open "$target_rate" \
            "$OUT_DIR/put-half-run-$i.txt"

        stop_server
        cleanup_active_store
    done

    summarize_results "$OUT_DIR"
}

main() {
    parse_args "$@"
    if [[ -n "$SUMMARIZE_DIR" ]]; then
        summarize_results "$SUMMARIZE_DIR"
        exit 0
    fi
    if ((DRY_RUN == 1)); then
        print_dry_run_plan
        exit 0
    fi
    execute_campaign
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi

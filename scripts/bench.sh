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
#                          COLD_DIR selects the temporary store parent (default target/).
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
#                          TRACE_SSD_GB, TRACE_MAX_KEYS, TRACE_DIR (default target/).
#                          Prints no verdict. A missing
#                          TRACE_FILE or a denominator of 0 prints H2=INCONCLUSIVE reason=...
#                          (H3=...) and exits with code 3; so do err_corrupt, err_read or
#                          err_full, a trace that covers under 95% of TRACE_SECONDS, and a
#                          replay that ends late by over 5% of it.
#   scripts/bench.sh h4    durable write amplification (docs/design.md section 6, H4;
#                          docs/stages/stage-7.md, T-7.6): load durable keys to 75% of SSD
#                          capacity, then overwrite 3x SSD capacity for Zipf 0.99 and uniform
#                          workloads, each on a fresh temporary store. Prints both ratios from
#                          counter differences over the overwrite phase only:
#                            data_waf  = (ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2) / client_bytes_durable
#                            total_waf = (ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable
#                          Checks required disk space before starting. Detects ERR_FULL and
#                          prints H4=INCONCLUSIVE reason=ERR_FULL (exit 3) without printing a
#                          ratio as if complete. Variables: H4_SHARD_GB (default 8), H4_RAM_GB
#                          (1), H4_FILL_PCT (75), H4_OVERWRITE_MULT (3), H4_KEY_SIZE (16),
#                          H4_VALUE_SIZE (1024), H4_CONNS (16), H4_SEED (1), H4_DIR (target/),
#                          H4_READY_TIMEOUT_S (120), H4_ALLOW_BUFFERED (0), H4_CKPT_D0_MB,
#                          H4_CKPT_INTERVAL_S, H4_SETTLE_S (2), H4_SETTLE_TIMEOUT_S (300),
#                          BENCH_BIN_DIR. STATS are taken once the SSD write counters have
#                          stood still for 3 x H4_SETTLE_S. A missing counter, err_corrupt,
#                          err_read or a server that never gets quiet prints
#                          H4=INCONCLUSIVE and exits with code 3.
#   scripts/bench.sh h7    skewed-load scaling on multiple shards (docs/design.md section 6, H7;
#                          docs/stages/stage-8.md, T-8.5): 8 shards, cache data fits entirely
#                          in RAM, 95% GET, uniform and Zipf 0.99, each twice: in batches
#                          (mix --pipeline H7_DEPTH * shards, so every shard count has the same
#                          H7_THREADS * H7_DEPTH requests in flight per shard) and one request at
#                          a time per thread (depth 1). Prints throughput, batch latency, the
#                          Zipf/uniform ratio of both (which one is H7 is an open question, see
#                          docs/reports/h7.md), per-shard throughput, the CPU use of the generator
#                          and of every server thread, and limit=server or INCONCLUSIVE per run:
#                          a run measures the server only if its busiest thread (Zipf) or every
#                          thread (uniform) uses H7_SATURATED of a CPU. Server shards get one
#                          logical CPU each of the first physical cores, the generator all logical
#                          CPUs of the others, the same set for every shard count. If
#                          physical_cores < 16, marks H7 as INCONCLUSIVE and also runs a 4-shard
#                          configuration. Set H7_SHARDS=4 to run only that configuration
#                          on these hosts. It is also the default on 5 to 8 physical cores
#                          so the generator has its own cores. Any miss, SSD hit, spill or
#                          eviction, or a shard that does not report those counters, prints
#                          H7=INCONCLUSIVE and exits with code 3. If running eight shards on
#                          at least eight physical cores, also runs a 1-shard uniform
#                          configuration and prints the 8-shard / 1-shard uniform scaling ratio
#                          (batched). Variables: H7_KEYS (default 100000), H7_KEY_SIZE (16),
#                          H7_VALUE_SIZE (16), H7_SECONDS (15), H7_WARMUP_SECONDS (2),
#                          H7_THREADS (32), H7_DEPTH (32, 1..127), H7_SATURATED (0.90),
#                          H7_RAM_GB (1), H7_SHARD_GB (0.0625), H7_DIR (target/),
#                          H7_READY_TIMEOUT_S (60), H7_ALLOW_BUFFERED (0), H7_OUT_DIR (unset),
#                          BENCH_BIN_DIR (unset -> cargo build --release).
#   scripts/bench.sh h8    time to Ready after kill -9 (docs/stages/stage-6.md, T-6.6): format a
#                          store, fill it with durable 1 KiB values, then H8_ROUNDS times: run a
#                          50% read / 50% overwrite Zipf 0.99 closed loop with 64 connections,
#                          kill -9 the server at a random moment, start it again and time it from
#                          just before its start through the first successful durable GET
#                          after STATS reports readiness. Prints one line a round, then
#                          H8_MEDIAN_S, H8_MAX_S and CKPT_PER_D0 (ssd_bytes_ckpt / ssd_bytes_d0
#                          over the load phases). Counters the server does not have yet print as
#                          "absent". Variables: H8_GB (data, default 80, 1 GB = 10^9 bytes),
#                          H8_ROUNDS (10), H8_RAM_GB (4), H8_DIR (where the temporary store goes,
#                          default target/), H8_OWNER (set by cloud-run to identify temporary
#                          stores from this campaign), H8_SEED (printed; the kill moments come from it),
#                          H8_KILL_MIN_S and H8_KILL_MAX_S (the kill moment in seconds after the
#                          load starts, 5 and 30), H8_WRITE_MBS (assumed highest write rate in MB/s,
#                          300: sizes the store, which holds the data plus every overwrite of every
#                          round), H8_CKPT_D0_MB and H8_CKPT_INTERVAL_S (passed to the server only
#                          when set), H8_READY_TIMEOUT_S (600). Prints no verdict. A disk that is
#                          too small, or a run without a completed checkpoint under load,
#                          prints H8=INCONCLUSIVE reason=... and exits with code 3. So does any
#                          round whose load was not running at the kill or had failed, that
#                          wrote nothing, or whose recovery replayed nothing. BENCH_BIN_DIR.
set -euo pipefail

LC_ALL=C
export LC_ALL

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SERVER_PID=""
LOAD_PID=""
STATS_FILE=""
DATA_DIR=""

cleanup() {
    # Stop only the load generator this script started (h8), by its own PID.
    if [[ -n "$LOAD_PID" ]] && kill -0 "$LOAD_PID" 2>/dev/null; then
        kill -TERM "$LOAD_PID" 2>/dev/null || true
        wait "$LOAD_PID" 2>/dev/null || true
    fi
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
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# A TCP port nothing accepts connections on right now.
# Below 32768, where Linux starts to give ports to outgoing connections: one of those on
# the chosen port makes the listen fail.
free_port() {
    local port
    for port in $(shuf -i 20000-32000 -n 50); do
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
            echo "$port"
            return 0
        fi
    done
    echo "no free port found" >&2
    return 1
}

# $1 consecutive TCP ports (base .. base + $1 - 1) nothing accepts connections on right now.
free_port_range() {
    local n="$1"
    local max_base=$((32000 - n))
    local base offset busy
    for base in $(shuf -i "20000-$max_base" -n 80); do
        busy=0
        for ((offset = 0; offset < n; offset++)); do
            if (exec 3<>"/dev/tcp/127.0.0.1/$((base + offset))") 2>/dev/null; then
                exec 3>&- 2>/dev/null || true
                busy=1
                break
            fi
        done
        if ((busy == 0)); then
            echo "$base"
            return 0
        fi
    done
    echo "no free range of $n consecutive ports found" >&2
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
        echo "bench.sh: missing or invalid counter $name in STATS" >&2
        return 1
    fi
    if ((after < before)); then
        echo "bench.sh: counter $name decreased ($before -> $after)" >&2
        return 1
    fi
    echo $((after - before))
}

bench_h1() {
    local keys="${H1_KEYS:-10000000}"
    local key_size=16 value_size=16
    local ram_gb="${H1_RAM_GB:-4}"

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    local server="$bin_dir/emberkv-server"
    local bench="$bin_dir/emberkv-bench"

    local port
    port="$(free_port)"
    echo "h1: keys=$keys key_size=$key_size value_size=$value_size ram_gb=$ram_gb port=$port"
    "$server" run --ram-only --port "$port" --ram-gb "$ram_gb" --max-keys "$keys" &
    SERVER_PID=$!

    # Wait until STATS succeeds (or the server exits).
    local tries=0
    until "$bench" stats --port "$port" >/dev/null 2>&1; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "h1: the server exited before becoming ready" >&2
            exit 1
        fi
        tries=$((tries + 1))
        if ((tries > 500)); then
            echo "h1: the server never became ready" >&2
            exit 1
        fi
        sleep 0.02
    done

    local fill_out filled
    fill_out="$("$bench" fill --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class cache)"
    printf '%s\n' "$fill_out"
    filled="$(field filled "$fill_out")"
    if [[ "$filled" != "$keys" ]]; then
        echo "h1: fill stored ${filled:-absent}, expected $keys; no H1 is printed" >&2
        exit 1
    fi

    STATS_FILE="$(mktemp)"
    "$bench" stats --port "$port" >"$STATS_FILE"

    local used bytes
    used="$(counter index_used_slots)"
    bytes="$(counter index_bytes)"
    echo "index_used_slots=${used:-absent}"
    echo "index_bytes=${bytes:-absent}"
    if [[ ! "$used" =~ ^[0-9]+$ || "$used" != "$keys" ]]; then
        echo "h1: index_used_slots is ${used:-absent}, expected $keys; no H1 is printed" >&2
        exit 1
    fi
    if [[ ! "$bytes" =~ ^[0-9]+$ ]] || ((bytes == 0)); then
        echo "h1: index_bytes is ${bytes:-absent}; no H1 is printed" >&2
        exit 1
    fi
    if ! stop_server_checked; then
        echo "h1: server failed during shutdown (exit $SERVER_STOP_RC); no H1 is printed" >&2
        exit 1
    fi
    LC_ALL=C awk -v b="$bytes" -v u="$used" 'BEGIN { printf "H1=%.4f bytes per key\n", b / u }'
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

    local parent="${COLD_DIR:-$ROOT/target}"
    mkdir -p -- "$parent"
    DATA_DIR="$(mktemp -d -- "$parent/bench-cold.XXXXXX")"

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

    local fill_out filled
    fill_out="$("$bench" fill --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable)"
    printf '%s\n' "$fill_out"
    filled="$(field filled "$fill_out")"
    if [[ "$filled" != "$keys" ]]; then
        echo "cold: fill stored ${filled:-absent}, expected $keys" >&2
        exit 1
    fi

    # Short warmup to populate the hot area before taking the baseline STATS.
    "$bench" mix --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable --get-pct 100 \
        --seconds "$warmup" --conns "$conns" --zipf 0.99 --seed 1000003 >/dev/null

    local stats_before="$DATA_DIR/stats-before"
    local stats_after="$DATA_DIR/stats-after"
    "$bench" stats --port "$port" >"$stats_before"

    local pre_corrupt pre_err_read
    pre_corrupt="$(counter err_corrupt "$stats_before")"
    pre_err_read="$(counter err_read "$stats_before")"
    if [[ ! "$pre_corrupt" =~ ^[0-9]+$ || ! "$pre_err_read" =~ ^[0-9]+$ ]]; then
        echo "cold: missing err_corrupt or err_read in baseline STATS" >&2
        exit 1
    fi
    if ((pre_corrupt != 0 || pre_err_read != 0)); then
        echo "cold: unexpected errors during fill/warmup (err_corrupt=$pre_corrupt err_read=$pre_err_read)" >&2
        exit 1
    fi

    local report="$DATA_DIR/cold.report" elapsed
    "$bench" mix --port "$port" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable --get-pct 100 \
        --seconds "$seconds" --conns "$conns" --zipf 0.99 --out "$report" >/dev/null
    elapsed="$(awk -F= '/^\[/ { result = ($0 == "[result]") } result && $1 == "elapsed_s" { print $2; exit }' "$report")"
    if ! LC_ALL=C awk -v e="$elapsed" -v s="$seconds" 'BEGIN {
        exit !(e ~ /^[0-9]+(\.[0-9]+)?$/ && e >= .9 * s && e <= 1.1 * s)
    }'; then
        echo "cold: invalid measurement window elapsed_s=${elapsed:-absent} requested_s=$seconds" >&2
        exit 1
    fi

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
    if ((d_gets != d_hit_ram + d_hit_ssd || d_ssd_reads < d_hit_ssd)); then
        echo "cold: inconsistent GET or SSD-read counters" >&2
        exit 1
    fi
    if ! stop_server_checked; then
        echo "cold: server failed during shutdown (exit $SERVER_STOP_RC)" >&2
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

# Stops the server this script started, by its own PID, and waits for it (best effort).
stop_server() {
    if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    SERVER_PID=""
}

# Stops the server this script started and checks that it exits cleanly with 0.
# Sets SERVER_STOP_RC.
stop_server_checked() {
    SERVER_STOP_RC=0
    local pid="$SERVER_PID"
    SERVER_PID=""
    [[ -n "$pid" ]] || return 0
    if ! is_running "$pid"; then
        wait "$pid" 2>/dev/null || SERVER_STOP_RC=$?
        if ((SERVER_STOP_RC == 0)); then
            SERVER_STOP_RC=1
        fi
        return 1
    fi
    kill -TERM "$pid" 2>/dev/null || true
    local tries=0
    while is_running "$pid"; do
        tries=$((tries + 1))
        if ((tries > 600)); then
            kill -KILL "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
            SERVER_STOP_RC=137
            return 1
        fi
        sleep 0.05
    done
    wait "$pid" 2>/dev/null || SERVER_STOP_RC=$?
    return "$SERVER_STOP_RC"
}

server_log_has_fatal() {
    local log_file="$1"
    [[ -f "$log_file" ]] && grep -Eqi '(^|[^a-z])(fatal|panicked)([^a-z]|$)' "$log_file"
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

    mkdir -p -- "$TRACE_DIR"
    DATA_DIR="$(mktemp -d -- "$TRACE_DIR/bench-trace.XXXXXX")"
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
    local before_rc=0 summary="" trace_rc=0 stats_rc=0
    "$BENCH_BIN" stats --port "$port" >"$before" || before_rc=$?
    if ((before_rc == 0)); then
        summary="$("$BENCH_BIN" trace --file "$TRACE_FILE" --port "$port" --speed "$k" \
            --max-seconds "$TRACE_SECONDS")" || trace_rc=$?
        "$BENCH_BIN" stats --port "$port" >"$after" || stats_rc=$?
    else
        stats_rc="$before_rc"
    fi

    RUN_BEFORE_RC="$before_rc"
    RUN_TRACE_RC="$trace_rc"
    RUN_STATS_RC="$stats_rc"
    if ((before_rc == 0 && stats_rc == 0)); then
        RUN_CLIENT_BYTES="$(delta_or_absent client_bytes_cache "$before" "$after")" || RUN_CLIENT_BYTES="invalid"
        RUN_SSD_BYTES="$(delta_or_absent ssd_bytes_c "$before" "$after")" || RUN_SSD_BYTES="invalid"
        RUN_EXPIRED="$(delta_or_absent cseg_freed_expired "$before" "$after")" || RUN_EXPIRED="invalid"
        RUN_EVICTED="$(delta_or_absent cseg_freed_evicted "$before" "$after")" || RUN_EVICTED="invalid"
        RUN_CORRUPT="$(delta_or_absent err_corrupt "$before" "$after")" || RUN_CORRUPT="invalid"
        RUN_ERR_READ="$(delta_or_absent err_read "$before" "$after")" || RUN_ERR_READ="invalid"
        RUN_DROP="$(delta_or_absent ram_drop_no_space "$before" "$after")" || RUN_DROP="invalid"
    else
        RUN_CLIENT_BYTES="absent"
        RUN_SSD_BYTES="absent"
        RUN_EXPIRED="absent"
        RUN_EVICTED="absent"
        RUN_CORRUPT="absent"
        RUN_ERR_READ="absent"
        RUN_DROP="absent"
    fi
    RUN_ERR_FULL="$(field err_full "$summary")"
    RUN_SKIPPED_PCT="$(field skipped_pct "$summary")"
    RUN_TOTAL="$(field total "$summary")"
    RUN_SENT="$(field sent "$summary")"
    RUN_SPAN="$(field replayed_s "$summary")"
    RUN_BEHIND="$(field behind_s "$summary")"

    RUN_SERVER_STOP_RC=0
    stop_server_checked || RUN_SERVER_STOP_RC="$SERVER_STOP_RC"
    remove_data_dir
}

# Prints "H2=... H3=..." style lines for one run. A diagnostic trace may
# complete without reclaiming any segments, leaving the H3 ratio undefined.
trace_report() {
    local mode="$1" head="$2"
    local label="ttl_classes_$mode"
    local h2 h3
    # What makes both numbers of this run worthless.
    local why=""
    if ((RUN_BEFORE_RC != 0)); then
        why="stats_failed_before_replay(exit=$RUN_BEFORE_RC)"
    elif ((RUN_TRACE_RC != 0)); then
        why="trace_command_failed(exit=$RUN_TRACE_RC)"
    elif ((RUN_STATS_RC != 0)); then
        why="stats_failed_after_replay(exit=$RUN_STATS_RC)"
    elif ((RUN_SERVER_STOP_RC != 0)); then
        why="server_shutdown_failed(exit=$RUN_SERVER_STOP_RC)"
    elif [[ ! "$RUN_CLIENT_BYTES" =~ ^[0-9]+$ || ! "$RUN_SSD_BYTES" =~ ^[0-9]+$ || \
            ! "$RUN_EXPIRED" =~ ^[0-9]+$ || ! "$RUN_EVICTED" =~ ^[0-9]+$ || \
            ! "$RUN_CORRUPT" =~ ^[0-9]+$ || ! "$RUN_ERR_READ" =~ ^[0-9]+$ || \
            ! "$RUN_DROP" =~ ^[0-9]+$ ]]; then
        why="missing_or_invalid_counter"
    elif [[ ! "$RUN_SPAN" =~ ^[0-9]+$ || ! "$RUN_BEHIND" =~ ^[0-9]+(\.[0-9]+)?$ || \
            ! "$RUN_ERR_FULL" =~ ^[0-9]+$ || ! "$RUN_SENT" =~ ^[0-9]+$ || \
            ! "$RUN_TOTAL" =~ ^[0-9]+$ || ! "$RUN_SKIPPED_PCT" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
        why="trace_summary_lacks_required_fields"
    elif ((RUN_CORRUPT != 0 || RUN_ERR_READ != 0 || RUN_ERR_FULL != 0)); then
        why="errors_during_the_replay(err_corrupt=$RUN_CORRUPT,err_read=$RUN_ERR_READ,err_full=$RUN_ERR_FULL)"
    elif ((RUN_SENT == 0 || (RUN_SPAN + 1) * 100 < TRACE_SECONDS * 95)); then
        why="trace_ended_early(replayed_s=$RUN_SPAN,asked=$TRACE_SECONDS)"
    elif LC_ALL=C awk -v b="$RUN_BEHIND" -v s="$TRACE_SPEED" -v t="$TRACE_SECONDS" \
        'BEGIN { exit !(b * s * 100 > t * 5) }'; then
        why="replay_fell_behind_the_server_clock(behind_s=$RUN_BEHIND)"
    fi
    if [[ -n "$why" ]]; then
        h2="INCONCLUSIVE reason=$why"
        h3="INCONCLUSIVE reason=$why"
        RUN_INCONCLUSIVE=1
    else
        if ((RUN_CLIENT_BYTES == 0)); then
            h2="INCONCLUSIVE reason=client_bytes_cache_delta_is_0"
            RUN_INCONCLUSIVE=1
        else
            h2="$(LC_ALL=C awk -v s="$RUN_SSD_BYTES" -v c="$RUN_CLIENT_BYTES" 'BEGIN { printf "%.4f", s / c }')"
        fi
        if ((RUN_EXPIRED + RUN_EVICTED == 0)); then
            h3="INCONCLUSIVE reason=cseg_freed_expired_plus_cseg_freed_evicted_is_0"
            if [[ "${TRACE_SMOKE:-0}" != 1 ]]; then RUN_INCONCLUSIVE=1; fi
        else
            h3="$(LC_ALL=C awk -v e="$RUN_EXPIRED" -v v="$RUN_EVICTED" 'BEGIN { printf "%.2f", 100 * e / (e + v) }')"
        fi
    fi
    echo "run=$label"
    echo "replayed_s=$RUN_SPAN behind_s=$RUN_BEHIND"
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
    TRACE_DIR="${TRACE_DIR:-$ROOT/target}"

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

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    SERVER_BIN="$bin_dir/emberkv-server"
    BENCH_BIN="$bin_dir/emberkv-bench"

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

# --- h8: time to Ready after kill -9 ----------------------------------------------

# Record size in bytes of a 16-byte key and a 1 024-byte value (REC_HDR 32, aligned to 8).
H8_REC_BYTES=1072

# Value of counter $1 in STATS file $2, or "absent" when the server has no such counter.
counter_or_absent() {
    local v
    v="$(counter "$1" "$2")"
    echo "${v:-absent}"
}

# Nanoseconds of a clock that never steps (CLOCK_BOOTTIME, 10 ms resolution).
monotonic_ns() {
    local up _
    read -r up _ </proc/uptime
    echo $((10#${up%.*} * 1000000000 + 10#${up#*.} * 10000000))
}

# True while process $1 runs (a zombie has ended).
is_running() {
    local stat
    { read -r stat <"/proc/$1/stat"; } 2>/dev/null || return 1
    stat="${stat##*) }"
    [[ "${stat%% *}" != "Z" ]]
}

# Save the first ready STATS in $1. A recovered store must also serve a durable
# GET from its filled key range ($2) before stopping the recovery clock.
h8_start() {
    local stats_out="$1" probe_keys="${2:-}"
    local t0 t1 deadline=$((SECONDS + H8_READY_TIMEOUT_S))
    H8_PORT="$(free_port)"
    t0="$(monotonic_ns)"
    "$SERVER_BIN" run --dir "$DATA_DIR" --port "$H8_PORT" --ram-gb "$H8_RAM_GB" \
        "${H8_SERVER_FLAGS[@]}" &
    SERVER_PID=$!
    until timeout 5 "$BENCH_BIN" stats --port "$H8_PORT" >"$stats_out" 2>/dev/null; do
        if ! is_running "$SERVER_PID"; then
            echo "h8: the server exited before becoming ready" >&2
            SERVER_PID=""
            exit 1
        fi
        if ((SECONDS >= deadline)); then
            echo "h8: the server was not ready after $H8_READY_TIMEOUT_S s" >&2
            exit 1
        fi
        sleep 0.01
    done
    if [[ -n "$probe_keys" ]]; then
        timeout 30 "$BENCH_BIN" mix --port "$H8_PORT" --keys "$probe_keys" \
            --key-size 16 --value-size 1024 --class durable --get-pct 100 \
            --zipf 0 --conns 1 --ops 1 >/dev/null ||
            h8_inconclusive "recovered_store_failed_GET"
    fi
    t1="$(monotonic_ns)"
    H8_READY_NS=$((t1 - t0))
}

# Random kill moment of round $1 in seconds, from H8_SEED.
h8_delay() {
    LC_ALL=C awk -v seed="$H8_SEED" -v round="$1" -v lo="$H8_KILL_MIN_S" -v hi="$H8_KILL_MAX_S" \
        'BEGIN { srand(seed * 1000 + round); printf "%.3f", lo + rand() * (hi - lo) }'
}

h8_inconclusive() {
    echo "H8=INCONCLUSIVE reason=$1"
    exit 3
}

# Validates the exit status ($2) and stderr file ($3) of the h8 load generator
# after the server was killed with kill -9 and the load generator was sent TERM.
# Acceptable outcomes:
# - exit 0 or 143 (stopped on SIGTERM) with no error/panic lines in stderr;
# - exit 1 where stderr contains only emberkv-bench worker connection-drop
#   errors caused by killing the server.
# Any crash (SIGSEGV/SIGABRT/panic/etc.) or non-disconnect error fails the run.
h8_check_load_exit() {
    local round="$1" rc="$2" err_file="$3"
    if ((rc == 0 || rc == 143)); then
        if [[ -s "$err_file" ]]; then
            cat "$err_file" >&2
            h8_inconclusive "round_${round}_load_reported_errors(exit=${rc})"
        fi
        return 0
    fi
    if ((rc != 1)); then
        cat "$err_file" >&2 2>/dev/null || true
        h8_inconclusive "round_${round}_load_crashed(exit=${rc})"
    fi
    if [[ ! -s "$err_file" ]]; then
        h8_inconclusive "round_${round}_load_failed_without_diagnostic(exit=1)"
    fi
    if ! LC_ALL=C awk '
        BEGIN { ok = 1; lines = 0 }
        {
            lines++
            if ($0 !~ /^emberkv-bench: [0-9]+ error\(s\) during the run, first: /) {
                ok = 0
                exit
            }
            rest = $0
            sub(/^emberkv-bench: [0-9]+ error\(s\) during the run, first: /, "", rest)
            n = split(rest, items, "; ")
            if (n < 1) {
                ok = 0
                exit
            }
            for (i = 1; i <= n; i++) {
                item = items[i]
                low = tolower(item)
                if (item !~ /^(GET|PUT) of key [0-9]+: /) {
                    ok = 0
                    exit
                }
                if (low ~ /(answered |wrong value|errfull|errcorrupt|panicked|cannot connect|invalid)/) {
                    ok = 0
                    exit
                }
                if (low !~ /(server closed the connection|connection reset|broken pipe|unexpected end of file|failed to fill whole buffer|connection aborted|early eof)/) {
                    ok = 0
                    exit
                }
            }
        }
        END { exit !(ok && lines > 0) }
    ' "$err_file"; then
        cat "$err_file" >&2
        h8_inconclusive "round_${round}_load_failed_before_the_kill(exit=1)"
    fi
}

bench_h8() {
    H8_GB="${H8_GB:-80}"
    local rounds="${H8_ROUNDS:-10}"
    H8_RAM_GB="${H8_RAM_GB:-4}"
    H8_SEED="${H8_SEED:-$(date +%s)}"
    H8_KILL_MIN_S="${H8_KILL_MIN_S:-5}"
    H8_KILL_MAX_S="${H8_KILL_MAX_S:-30}"
    H8_READY_TIMEOUT_S="${H8_READY_TIMEOUT_S:-600}"
    local write_mbs="${H8_WRITE_MBS:-300}"
    local parent="${H8_DIR:-$ROOT/target}"
    local owner="${H8_OWNER:-}"
    local key_size=16 value_size=1024 conns=64

    if [[ ! "$rounds" =~ ^[1-9][0-9]*$ || ! "$H8_SEED" =~ ^[0-9]+$ ]]; then
        echo "h8: H8_ROUNDS must be a whole number of at least 1 and H8_SEED a whole number" >&2
        exit 2
    fi
    local var
    for var in "$H8_GB" "$write_mbs" "$H8_KILL_MIN_S" "$H8_KILL_MAX_S" "$H8_RAM_GB"; do
        if [[ ! "$var" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
            echo "h8: H8_GB, H8_RAM_GB, H8_WRITE_MBS and the kill times must be positive numbers" >&2
            exit 2
        fi
    done
    if [[ ! "$H8_READY_TIMEOUT_S" =~ ^[1-9][0-9]*$ ]]; then
        echo "h8: H8_READY_TIMEOUT_S must be a whole number of at least 1" >&2
        exit 2
    fi
    if ! LC_ALL=C awk -v lo="$H8_KILL_MIN_S" -v hi="$H8_KILL_MAX_S" -v gb="$H8_GB" \
        'BEGIN { exit !(lo > 0 && hi >= lo && gb > 0) }'; then
        echo "h8: need 0 < H8_KILL_MIN_S <= H8_KILL_MAX_S and H8_GB > 0" >&2
        exit 2
    fi
    H8_SERVER_FLAGS=()
    if [[ -n "${H8_CKPT_D0_MB:-}" ]]; then
        H8_SERVER_FLAGS+=(--ckpt-d0-mb "$H8_CKPT_D0_MB")
    fi
    if [[ -n "${H8_CKPT_INTERVAL_S:-}" ]]; then
        H8_SERVER_FLAGS+=(--ckpt-interval-s "$H8_CKPT_INTERVAL_S")
    fi

    # Size of the store: the data, plus every overwrite of every round at the assumed
    # highest write rate (without a cleaner D0 only grows), plus 20% and 0.1 GiB.
    local keys max_keys shard_gb need_bytes
    keys="$(LC_ALL=C awk -v gb="$H8_GB" -v rec="$H8_REC_BYTES" 'BEGIN { printf "%d", gb * 1e9 / rec }')"
    if ((keys < 1)); then
        echo "h8: H8_GB is too small for one key" >&2
        exit 2
    fi
    max_keys=$((keys + keys / 10 + 1000))
    shard_gb="$(LC_ALL=C awk -v keys="$keys" -v rec="$H8_REC_BYTES" -v rounds="$rounds" \
        -v kmax="$H8_KILL_MAX_S" -v mbs="$write_mbs" \
        'BEGIN { b = (keys * rec + rounds * kmax * mbs * 1e6) * 1.2; g = b / 1073741824 + 0.1;
                 printf "%.2f", int(g * 100 + 0.99) / 100 }')"
    need_bytes="$(LC_ALL=C awk -v g="$shard_gb" 'BEGIN { printf "%.0f", g * 1073741824 + 1073741824 }')"

    mkdir -p "$parent"
    # Cloud-run holds its data lock. A matching marker identifies this
    # campaign's own temporary store, including one left by a killed attempt.
    if [[ -n "$owner" ]]; then
        local store marker
        for store in "$parent"/bench-h8.??????; do
            marker="$store/.cloud-h8-owner"
            if [[ -d "$store" && ! -L "$store" && -O "$store" &&
                  -f "$marker" && ! -L "$marker" && -O "$marker" &&
                  "$(<"$marker")" == "$owner" ]]; then
                rm -rf --one-file-system -- "$store"
            fi
        done
    fi
    local free_bytes
    free_bytes="$(df -PB1 "$parent" | awk 'NR == 2 { print $4 }')"
    local platform="Linux"
    if grep -qi microsoft /proc/version 2>/dev/null; then
        platform="WSL2"
    fi
    echo "h8: gb=$H8_GB keys=$keys rounds=$rounds seed=$H8_SEED ram_gb=$H8_RAM_GB" \
        "shard_gb=$shard_gb kill_s=$H8_KILL_MIN_S..$H8_KILL_MAX_S write_mbs=$write_mbs" \
        "free_bytes=$free_bytes platform=$platform"
    if [[ ! "$free_bytes" =~ ^[0-9]+$ ]] || ((free_bytes < need_bytes)); then
        h8_inconclusive "disk_too_small need_bytes=$need_bytes free_bytes=$free_bytes dir=$parent"
    fi

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    SERVER_BIN="$bin_dir/emberkv-server"
    BENCH_BIN="$bin_dir/emberkv-bench"

    DATA_DIR="$(mktemp -d "$parent/bench-h8.XXXXXX")"
    if [[ -n "$owner" ]]; then
        printf '%s\n' "$owner" >"$DATA_DIR/.cloud-h8-owner"
    fi
    "$SERVER_BIN" format --dir "$DATA_DIR" --shards 1 --shard-gb "$shard_gb" \
        --max-keys "$max_keys" >/dev/null

    local before="$DATA_DIR/stats-before" pre="$DATA_DIR/stats-pre" ready="$DATA_DIR/stats-ready"
    h8_start "$ready"
    local fill_out filled
    fill_out="$("$BENCH_BIN" fill --port "$H8_PORT" --keys "$keys" --key-size "$key_size" \
        --value-size "$value_size" --class durable)"
    filled="$(field filled "$fill_out")"
    if [[ "$filled" != "$keys" ]]; then
        h8_inconclusive "fill_ops_mismatch(filled=${filled:-absent},expected=${keys})"
    fi

    local load_s=$(((${H8_KILL_MAX_S%.*}) + 60))
    local round delay secs times=() sum_d0=0 sum_ckpt=0 sum_ckpts=0 d0 ckpt ckpts name d replayed
    local load_err="$DATA_DIR/load.err"
    for ((round = 1; round <= rounds; round++)); do
        # The baseline of the load phase is the STATS of the server as it stands now.
        "$BENCH_BIN" stats --port "$H8_PORT" >"$before"
        if ((round == 1)); then
            for name in full_ssd err_corrupt err_read; do
                d="$(counter "$name" "$before")"
                if [[ ! "$d" =~ ^[0-9]+$ ]]; then
                    h8_inconclusive "fill_missing_counter_${name}"
                fi
                if ((d != 0)); then
                    h8_inconclusive "fill_${name}=${d}"
                fi
            done
        fi
        "$BENCH_BIN" mix --port "$H8_PORT" --keys "$keys" --key-size "$key_size" \
            --value-size "$value_size" --class durable --get-pct 50 --zipf 0.99 \
            --conns "$conns" --seconds "$load_s" >/dev/null 2>"$load_err" &
        LOAD_PID=$!
        delay="$(h8_delay "$round")"
        sleep "$delay"
        "$BENCH_BIN" stats --port "$H8_PORT" >"$pre"
        if ! is_running "$LOAD_PID"; then
            local early_rc=0
            wait "$LOAD_PID" 2>/dev/null || early_rc=$?
            LOAD_PID=""
            cat "$load_err" >&2
            h8_inconclusive "round_${round}_load_not_running_at_the_kill(exit=${early_rc})"
        fi
        # kill -9 of the server's own PID, then wait until it is gone.
        kill -KILL "$SERVER_PID"
        wait "$SERVER_PID" 2>/dev/null || true
        SERVER_PID=""
        if kill -0 "$LOAD_PID" 2>/dev/null; then
            kill -TERM "$LOAD_PID" 2>/dev/null || true
        fi
        local load_rc=0
        wait "$LOAD_PID" 2>/dev/null || load_rc=$?
        LOAD_PID=""
        h8_check_load_exit "$round" "$load_rc" "$load_err"
        for name in full_ssd err_corrupt err_read; do
            d="$(delta_or_absent "$name" "$before" "$pre")" || h8_inconclusive "round_${round}_invalid_counter_${name}"
            if [[ "$d" == "absent" ]]; then
                h8_inconclusive "round_${round}_missing_counter_${name}"
            fi
            if ((d != 0)); then
                h8_inconclusive "round_${round}_${name}=${d}_during_the_load"
            fi
        done

        d0="$(delta_or_absent ssd_bytes_d0 "$before" "$pre")" || h8_inconclusive "round_${round}_invalid_counter_ssd_bytes_d0"
        ckpt="$(delta_or_absent ssd_bytes_ckpt "$before" "$pre")" || h8_inconclusive "round_${round}_invalid_counter_ssd_bytes_ckpt"
        ckpts="$(delta_or_absent ckpt_count "$before" "$pre")" || h8_inconclusive "round_${round}_invalid_counter_ckpt_count"
        if [[ "$d0" == "absent" || "$ckpt" == "absent" || "$ckpts" == "absent" ]]; then
            h8_inconclusive "round_${round}_missing_counter(d0=${d0},ckpt=${ckpt},ckpts=${ckpts})"
        fi
        if ((d0 == 0)); then
            h8_inconclusive "round_${round}_no_new_writes_before_the_kill"
        fi
        sum_ckpts=$((sum_ckpts + ckpts))
        sum_d0=$((sum_d0 + d0))
        sum_ckpt=$((sum_ckpt + ckpt))

        h8_start "$ready" "$keys"
        replayed="$(counter recover_replayed "$ready")"
        if [[ ! "$replayed" =~ ^[0-9]+$ ]] || ((replayed == 0)); then
            h8_inconclusive "round_${round}_recover_replayed=${replayed:-absent}"
        fi
        local c_us r_us t_us v_reads r_ckpts r_corrupt r_err_read rest
        c_us="$(counter recover_ckpt_us "$ready")"
        r_us="$(counter recover_replay_us "$ready")"
        t_us="$(counter recover_total_us "$ready")"
        v_reads="$(counter recover_verify_reads "$ready")"
        r_ckpts="$(counter ckpt_count "$ready")"
        r_corrupt="$(counter err_corrupt "$ready")"
        r_err_read="$(counter err_read "$ready")"
        if [[ ! "$c_us" =~ ^[0-9]+$ || ! "$r_us" =~ ^[0-9]+$ || ! "$t_us" =~ ^[0-9]+$ || \
              ! "$v_reads" =~ ^[0-9]+$ || ! "$r_ckpts" =~ ^[0-9]+$ || \
              ! "$r_corrupt" =~ ^[0-9]+$ || ! "$r_err_read" =~ ^[0-9]+$ ]]; then
            h8_inconclusive "round_${round}_missing_recovery_field(ckpt_us=${c_us:-absent},replay_us=${r_us:-absent},total_us=${t_us:-absent},verify_reads=${v_reads:-absent},ckpt_count=${r_ckpts:-absent},err_corrupt=${r_corrupt:-absent},err_read=${r_err_read:-absent})"
        fi
        if ((r_corrupt != 0 || r_err_read != 0)); then
            h8_inconclusive "round_${round}_recovery_errors(err_corrupt=${r_corrupt},err_read=${r_err_read})"
        fi
        secs="$(LC_ALL=C awk -v ns="$H8_READY_NS" 'BEGIN { printf "%.3f", ns / 1e9 }')"
        times+=("$secs")
        rest="$(LC_ALL=C awk -v ns="$H8_READY_NS" -v c="$c_us" -v r="$r_us" \
            'BEGIN { printf "%.3f", (ns / 1e3 - c - r) / 1e6 }')"
        echo "round=$round kill_after_s=$delay recovery_s=$secs" \
            "recover_ckpt_us=$c_us recover_replay_us=$r_us recover_total_us=$t_us rest_s=$rest" \
            "recover_replayed=$replayed" \
            "recover_verify_reads=$v_reads" \
            "ckpt_count=$r_ckpts" \
            "load_ssd_bytes_d0=$d0 load_ssd_bytes_ckpt=$ckpt"
    done

    if ! stop_server_checked; then
        h8_inconclusive "server_shutdown_failed(exit=${SERVER_STOP_RC})"
    fi

    local sorted median max
    sorted="$(printf '%s\n' "${times[@]}" | LC_ALL=C sort -n)"
    median="$(LC_ALL=C awk '{ v[NR] = $1 } END { if (NR % 2) printf "%.3f", v[(NR + 1) / 2]; else printf "%.3f", (v[NR / 2] + v[NR / 2 + 1]) / 2 }' <<<"$sorted")"
    max="$(tail -n 1 <<<"$sorted")"
    # No median unless a checkpoint completed under load at least once.
    if ((sum_ckpts == 0)); then
        h8_inconclusive "no_checkpoint_completed_during_the_load"
    fi
    echo "H8_MEDIAN_S=$median"
    echo "H8_MAX_S=$max"
    echo "CKPT_PER_D0=$(LC_ALL=C awk -v c="$sum_ckpt" -v d="$sum_d0" 'BEGIN { printf "%.4f", c / d }')"
    echo "ssd_bytes_ckpt=$sum_ckpt ssd_bytes_d0=$sum_d0 ckpt_count=$sum_ckpts"
    remove_data_dir
}

# --- h7: multi-shard skew and uniform scaling (T-8.5) -----------------------------

# Populates PHYS_CPUS (one allowed online logical CPU per unique (socket, core))
# and LOGICAL_CPUS (all allowed online logical CPUs), both in ascending order, and
# CORE_CPUS (for each entry of PHYS_CPUS, every logical CPU of its core, comma separated).
detect_cpus() {
    local allowed_list
    allowed_list="$(awk '/^Cpus_allowed_list:/ { print $2 }' /proc/self/status 2>/dev/null || true)"
    PHYS_CPUS=()
    LOGICAL_CPUS=()
    CORE_CPUS=()

    if command -v lscpu >/dev/null 2>&1; then
        local topo
        topo="$(lscpu -p=CPU,CORE,SOCKET,ONLINE 2>/dev/null || true)"
        if [[ -n "$topo" ]]; then
            local phys_out log_out
            phys_out="$(LC_ALL=C awk -F, -v allowed="$allowed_list" '
                BEGIN {
                    has_allowed = (allowed != "")
                    if (has_allowed) {
                        n = split(allowed, parts, ",")
                        for (i = 1; i <= n; i++) {
                            if (index(parts[i], "-") > 0) {
                                split(parts[i], r, "-")
                                for (c = r[1] + 0; c <= r[2] + 0; c++) ok[c] = 1
                            } else if (parts[i] != "") {
                                ok[parts[i] + 0] = 1
                            }
                        }
                    }
                }
                /^#/ || NF < 3 { next }
                NF >= 4 && $4 != "" && $4 != "Y" && $4 != "y" && $4 != "1" { next }
                {
                    cpu = $1 + 0
                    if (has_allowed && !(cpu in ok)) next
                    key = $3 ":" $2
                    if (!(key in seen)) {
                        seen[key] = 1
                        print cpu
                    }
                }
            ' <<<"$topo" | sort -n)"
            log_out="$(LC_ALL=C awk -F, -v allowed="$allowed_list" '
                BEGIN {
                    has_allowed = (allowed != "")
                    if (has_allowed) {
                        n = split(allowed, parts, ",")
                        for (i = 1; i <= n; i++) {
                            if (index(parts[i], "-") > 0) {
                                split(parts[i], r, "-")
                                for (c = r[1] + 0; c <= r[2] + 0; c++) ok[c] = 1
                            } else if (parts[i] != "") {
                                ok[parts[i] + 0] = 1
                            }
                        }
                    }
                }
                /^#/ || NF < 1 { next }
                NF >= 4 && $4 != "" && $4 != "Y" && $4 != "y" && $4 != "1" { next }
                {
                    cpu = $1 + 0
                    if (has_allowed && !(cpu in ok)) next
                    print cpu
                }
            ' <<<"$topo" | sort -n)"
            if [[ -n "$phys_out" && -n "$log_out" ]]; then
                mapfile -t PHYS_CPUS <<<"$phys_out"
                mapfile -t LOGICAL_CPUS <<<"$log_out"
                local p key cpu
                for p in "${PHYS_CPUS[@]}"; do
                    key="$(awk -F, -v c="$p" '!/^#/ && $1 == c { print $3 ":" $2 }' <<<"$topo")"
                    local siblings=()
                    for cpu in "${LOGICAL_CPUS[@]}"; do
                        if [[ "$(awk -F, -v c="$cpu" '!/^#/ && $1 == c { print $3 ":" $2 }' <<<"$topo")" == "$key" ]]; then
                            siblings+=("$cpu")
                        fi
                    done
                    CORE_CPUS+=("$(join_csv "${siblings[@]}")")
                done
                return 0
            fi
        fi
    fi

    # Fallback when lscpu is unavailable: assume nproc logical/physical cores 0..N-1.
    local n
    n="$(nproc 2>/dev/null || echo 1)"
    local i
    for ((i = 0; i < n; i++)); do
        PHYS_CPUS+=("$i")
        LOGICAL_CPUS+=("$i")
        CORE_CPUS+=("$i")
    done
}

# Joins arguments with commas.
join_csv() {
    local IFS=,
    echo "$*"
}

# Sums counter $1 across every shard block in a `stats --shard all` output text $2.
# "absent" unless each of the $3 shards reports counter $1 in the text $2.
sum_all_shards_counter() {
    awk -F= -v name="$1" -v shards="$3" '
        $1 == name && $2 ~ /^[0-9]+$/ { sum += $2; seen++ }
        END { if (seen == shards) printf "%d", sum; else printf "absent" }' <<<"$2"
}

# "shard-N ticks" for every shard thread of the server this script started.
h7_server_ticks() {
    local t name stat
    for t in /proc/"$SERVER_PID"/task/*; do
        name="$(cat "$t/comm" 2>/dev/null)" || continue
        [[ "$name" == shard-* ]] || continue
        stat="$(cat "$t/stat" 2>/dev/null)" || continue
        # Fields 14 and 15 (utime, stime), counted after the ")" of the name.
        awk -v n="${name#shard-}" '{ sub(/^.*\) /, ""); print n, $12 + $13 }' <<<"$stat"
    done | sort -n
}

# One measured run. $1 = label, $2 = name, $3 = zipf theta, $4 = pipeline depth,
# $5 = shards. Uses port, gen_prefix, gen_pin_flags and gen_ncpus of the caller.
# Sets H7_OPS, H7_RES (the generator output) and H7_LIMIT.
h7_measure() {
    local label="$1" name="$2" zipf="$3" depth="$4" shards="$5"
    local out_flags=()
    if [[ -n "$H7_OUT_DIR" ]]; then
        mkdir -p "$H7_OUT_DIR"
        out_flags=(--out "$H7_OUT_DIR/${label}-${name}.txt")
    fi

    local res_file="$DATA_DIR/gen-out" time_file="$DATA_DIR/gen-time" err_file="$DATA_DIR/gen-err"
    local before after
    before="$(h7_server_ticks)"
    local t0 t1 TIMEFORMAT='%R %U %S'
    t0="$(monotonic_ns)"
    if ! { time "${gen_prefix[@]}" "$BENCH_BIN" mix --port "$port" --keys "$H7_KEYS" \
        --key-size "$H7_KEY_SIZE" --value-size "$H7_VALUE_SIZE" --class cache \
        --get-pct 95 --zipf "$zipf" --threads "$H7_THREADS" --seconds "$H7_SECONDS" \
        --pipeline "$depth" --per-shard "${gen_pin_flags[@]}" "${out_flags[@]}" \
        >"$res_file" 2>"$err_file"; } 2>"$time_file"; then
        cat "$err_file" >&2
        echo "h7: the generator failed in $label $name" >&2
        exit 1
    fi
    t1="$(monotonic_ns)"
    after="$(h7_server_ticks)"

    H7_RES="$(cat "$res_file")"
    H7_OPS="$(field ops_per_s "$H7_RES")"
    if [[ ! "$H7_OPS" =~ ^[0-9]+$ ]] || ((H7_OPS == 0)); then
        echo "h7: throughput for $label $name was 0 or invalid ($H7_OPS)" >&2
        exit 1
    fi
    local p50 p99 p999
    p50="$(field p50_us "$H7_RES")"
    p99="$(field p99_us "$H7_RES")"
    p999="$(field p999_us "$H7_RES")"
    if [[ ! "$p50" =~ ^[0-9]+(\.[0-9]+)?$ || ! "$p99" =~ ^[0-9]+(\.[0-9]+)?$ || ! "$p999" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
        echo "H7=INCONCLUSIVE reason=missing_or_invalid_latency config=$label run=$name p50_us=${p50:-absent} p99_us=${p99:-absent} p999_us=${p999:-absent}"
        exit 3
    fi
    echo "${label}_${name}_ops_per_s=$H7_OPS depth=$depth p50_us=$p50" \
        "p99_us=$p99 p999_us=$p999"

    # CPU use in CPUs: 1.00 is one logical CPU busy for the whole run.
    local wall user sys gen_cores gen_util
    read -r wall user sys < <(tail -n 1 "$time_file")
    gen_cores="$(LC_ALL=C awk -v u="$user" -v s="$sys" -v w="$wall" 'BEGIN { printf "%.2f", (w > 0 ? (u + s) / w : 0) }')"
    gen_util="$(LC_ALL=C awk -v c="$gen_cores" -v n="$gen_ncpus" 'BEGIN { printf "%.2f", c / n }')"

    local hz elapsed cpus
    hz="$(getconf CLK_TCK)"
    elapsed="$(LC_ALL=C awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.3f", (b - a) / 1e9 }')"
    cpus="$(LC_ALL=C awk -v hz="$hz" -v w="$elapsed" '
        NR == FNR { if (NF >= 2) was[$1] = $2; next }
        NF >= 2 && w > 0 { printf "%s %.2f\n", $1, ($2 - was[$1]) / hz / w }
    ' <(echo "$before") <(echo "$after"))"
    local shard cpu line="" min="" max=""
    while read -r shard cpu; do
        [[ -n "$shard" && -n "$cpu" ]] || continue
        line+=" shard_${shard}=$cpu"
        if [[ -z "$min" ]] || LC_ALL=C awk -v a="$cpu" -v b="$min" 'BEGIN { exit !(a < b) }'; then
            min="$cpu"
        fi
        if [[ -z "$max" ]] || LC_ALL=C awk -v a="$cpu" -v b="$max" 'BEGIN { exit !(a > b) }'; then
            max="$cpu"
        fi
    done <<<"$cpus"
    echo "${label}_${name}_cpu gen=$gen_cores gen_cpus=$gen_ncpus gen_util=$gen_util server:$line"

    # Skewed load saturates only the hot shard; uniform load must fill them all.
    local busy="$min"
    if [[ "$zipf" != "0" ]]; then
        busy="$max"
    fi
    if LC_ALL=C awk -v b="$busy" -v t="$H7_SATURATED" 'BEGIN { exit !(b >= t) }'; then
        H7_LIMIT="server"
        echo "${label}_${name}_limit=server server_cpu=$busy"
    else
        local reason="server_and_generator_not_saturated"
        if LC_ALL=C awk -v g="$gen_util" -v t="$H7_SATURATED" 'BEGIN { exit !(g >= t) }'; then
            reason="generator_saturated"
        fi
        H7_LIMIT="INCONCLUSIVE"
        echo "${label}_${name}_limit=INCONCLUSIVE reason=$reason server_cpu=$busy gen_util=$gen_util"
    fi
    if ((shards > 0)) && [[ "$zipf" != "0" ]]; then
        h7_bottleneck "$label" "$name" "$shards" "$H7_RES"
    fi
}

# Per-shard throughput of the run output $4 and the busiest shard.
h7_bottleneck() {
    local label="$1" name="$2" shards="$3" res="$4"
    local i s_ops max_shard=0 max_ops=-1 sum_ops=0
    for ((i = 0; i < shards; i++)); do
        s_ops="$(field "shard_${i}_ops_per_s" "$res")"
        if [[ ! "$s_ops" =~ ^[0-9]+$ ]]; then
            echo "H7=INCONCLUSIVE reason=missing_per_shard_ops config=$label run=$name shard=$i"
            exit 3
        fi
        echo "${label}_${name}_shard_${i}_ops_per_s=$s_ops"
        sum_ops=$((sum_ops + s_ops))
        if ((s_ops > max_ops)); then
            max_ops="$s_ops"
            max_shard="$i"
        fi
    done
    if ((sum_ops > 0)); then
        local share_pct
        share_pct="$(LC_ALL=C awk -v m="$max_ops" -v s="$sum_ops" 'BEGIN { printf "%.2f", 100 * m / s }')"
        echo "${label}_${name}_bottleneck_shard=$max_shard bottleneck_ops_per_s=$max_ops bottleneck_share_pct=$share_pct"
    fi
}

h7_ratio() {
    LC_ALL=C awk -v a="$1" -v b="$2" 'BEGIN { printf "%.4f", a / b }'
}

# "server" only if both runs were limited by the server.
h7_both_limits() {
    if [[ "$1" == "server" && "$2" == "server" ]]; then
        echo "server"
    else
        echo "INCONCLUSIVE"
    fi
}

# Runs one shard-count configuration for H7.
# Args: $1 = shards, $2 = label (e.g. "h7_8shards"), $3 = run_zipf (1 or 0).
# Sets H7_LAST_UNIFORM, H7_LAST_ZIPF, H7_LAST_RATIO, H7_LAST_LIMIT (batched) and
# H7_LAST_D1_UNIFORM, H7_LAST_D1_ZIPF, H7_LAST_D1_RATIO, H7_LAST_D1_LIMIT (depth 1).
h7_run_config() {
    local shards="$1" label="$2" run_zipf="$3"
    local phys_count="${#PHYS_CPUS[@]}"
    local logical_count="${#LOGICAL_CPUS[@]}"

    local max_keys_per_shard
    if ((shards == 1)); then
        max_keys_per_shard=$((H7_KEYS + H7_KEYS / 4 + 1000))
    else
        max_keys_per_shard=$(((H7_KEYS * 3) / (2 * shards) + 1000))
    fi

    mkdir -p "$H7_DIR"
    DATA_DIR="$(mktemp -d "$H7_DIR/bench-h7-s${shards}.XXXXXX")"
    "$SERVER_BIN" format --dir "$DATA_DIR" --shards "$shards" \
        --shard-gb "$H7_SHARD_GB" --max-keys "$max_keys_per_shard" >/dev/null

    local port
    port="$(free_port_range "$shards")"

    local server_flags=()
    if [[ "$H7_ALLOW_BUFFERED" == "1" ]]; then
        server_flags+=(--allow-buffered)
    fi

    # The same generator CPUs for every shard count: the logical CPUs of the
    # physical cores that the largest configuration leaves free.
    local reserve=8
    if ((phys_count < 8 || H7_FOUR_ONLY)); then
        reserve=4
    fi
    local cores_separated="no" server_cpus="unpinned" gen_cpus="shared"
    local gen_ncpus="$logical_count"
    local server_prefix=() gen_prefix=() gen_pin_flags=()
    local have_taskset=0
    if command -v taskset >/dev/null 2>&1; then
        have_taskset=1
    fi

    if ((phys_count > reserve && shards <= reserve)); then
        cores_separated="yes"
        server_cpus="$(join_csv "${PHYS_CPUS[@]:0:shards}")"
        gen_cpus="$(join_csv "${CORE_CPUS[@]:reserve}")"
        local gen_list=()
        IFS=, read -r -a gen_list <<<"$gen_cpus"
        gen_ncpus="${#gen_list[@]}"
        if ((have_taskset == 1)); then
            server_prefix=(taskset -c "$server_cpus")
            gen_prefix=(taskset -c "$gen_cpus")
        fi
        server_flags+=(--pin)
        gen_pin_flags=(--pin-cores "$gen_cpus")
    elif ((logical_count >= shards)); then
        local -a candidates=("${PHYS_CPUS[@]}")
        if ((phys_count < shards)); then candidates=("${LOGICAL_CPUS[@]}"); fi
        server_cpus="$(join_csv "${candidates[@]:0:shards}")"
        if ((have_taskset == 1)); then
            server_prefix=(taskset -c "$server_cpus")
        fi
        server_flags+=(--pin)
    fi

    echo "h7_config=$label shards=$shards port=$port cores_separated=$cores_separated" \
        "server_cores=$server_cpus gen_cores=$gen_cpus threads=$H7_THREADS" \
        "keys=$H7_KEYS seconds=$H7_SECONDS depth=$((H7_DEPTH * shards))" \
        "inflight_per_shard=$((H7_THREADS * H7_DEPTH))"

    "${server_prefix[@]}" "$SERVER_BIN" run --dir "$DATA_DIR" --port "$port" \
        --ram-gb "$H7_RAM_GB" "${server_flags[@]}" &
    SERVER_PID=$!

    # Wait until every shard answers STATS (all shards past Booting).
    local tries=0 limit=$((H7_READY_TIMEOUT_S * 20))
    until "$BENCH_BIN" stats --port "$port" --shard all >/dev/null 2>&1; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "h7: the server exited before all $shards shards became ready" >&2
            exit 1
        fi
        tries=$((tries + 1))
        if ((tries > limit)); then
            echo "h7: not all $shards shards became ready within ${H7_READY_TIMEOUT_S}s" >&2
            exit 1
        fi
        sleep 0.05
    done

    local fill_out filled
    fill_out="$("${gen_prefix[@]}" "$BENCH_BIN" fill --port "$port" --keys "$H7_KEYS" \
        --key-size "$H7_KEY_SIZE" --value-size "$H7_VALUE_SIZE" --class cache)"
    filled="$(field filled "$fill_out")"
    if [[ "$filled" != "$H7_KEYS" ]]; then
        echo "H7=INCONCLUSIVE reason=fill_ops_mismatch config=$label filled=${filled:-absent} expected=$H7_KEYS"
        exit 3
    fi

    if LC_ALL=C awk -v w="$H7_WARMUP_SECONDS" 'BEGIN { exit !(w > 0) }'; then
        "${gen_prefix[@]}" "$BENCH_BIN" mix --port "$port" --keys "$H7_KEYS" \
            --key-size "$H7_KEY_SIZE" --value-size "$H7_VALUE_SIZE" --class cache \
            --get-pct 95 --zipf 0 --threads "$H7_THREADS" --seconds "$H7_WARMUP_SECONDS" \
            --pipeline "$((H7_DEPTH * shards))" \
            "${gen_pin_flags[@]}" >/dev/null
    fi

    local depth=$((H7_DEPTH * shards))
    h7_measure "$label" uniform 0 "$depth" "$shards"
    H7_LAST_UNIFORM="$H7_OPS"
    local uni_limit="$H7_LIMIT"
    H7_UNIFORM_LIMIT="$uni_limit"
    H7_LAST_LIMIT="$uni_limit"

    H7_LAST_ZIPF="" H7_LAST_RATIO="" H7_LAST_D1_UNIFORM="" H7_LAST_D1_ZIPF="" H7_LAST_D1_RATIO=""
    H7_LAST_D1_LIMIT=""
    if ((run_zipf == 1)); then
        h7_measure "$label" zipf099 0.99 "$depth" "$shards"
        H7_LAST_ZIPF="$H7_OPS"
        H7_LAST_LIMIT="$(h7_both_limits "$uni_limit" "$H7_LIMIT")"
        H7_LAST_RATIO="$(h7_ratio "$H7_LAST_ZIPF" "$H7_LAST_UNIFORM")"

        h7_measure "$label" depth1_uniform 0 1 "$shards"
        H7_LAST_D1_UNIFORM="$H7_OPS"
        local d1_limit="$H7_LIMIT"
        h7_measure "$label" depth1_zipf099 0.99 1 "$shards"
        H7_LAST_D1_ZIPF="$H7_OPS"
        H7_LAST_D1_LIMIT="$(h7_both_limits "$d1_limit" "$H7_LIMIT")"
        H7_LAST_D1_RATIO="$(h7_ratio "$H7_LAST_D1_ZIPF" "$H7_LAST_D1_UNIFORM")"
    fi

    local all_stats hit_ssd to_ssd drop_cold missed err_corrupt err_read
    all_stats="$("$BENCH_BIN" stats --port "$port" --shard all)"
    hit_ssd="$(sum_all_shards_counter hit_ssd_cache "$all_stats" "$shards")"
    to_ssd="$(sum_all_shards_counter ram_to_ssd "$all_stats" "$shards")"
    drop_cold="$(sum_all_shards_counter ram_drop_cold "$all_stats" "$shards")"
    missed="$(sum_all_shards_counter miss_cache "$all_stats" "$shards")"
    err_corrupt="$(sum_all_shards_counter err_corrupt "$all_stats" "$shards")"
    err_read="$(sum_all_shards_counter err_read "$all_stats" "$shards")"
    local check="hit_ssd_cache=$hit_ssd ram_to_ssd=$to_ssd ram_drop_cold=$drop_cold miss_cache=$missed"
    echo "${label}_in_ram_check $check"
    if [[ "$hit_ssd $to_ssd $drop_cold $missed" != "0 0 0 0" ]]; then
        echo "H7=INCONCLUSIVE reason=data_not_all_in_ram config=$label ${check// /,}"
        exit 3
    fi
    if [[ "$err_corrupt $err_read" != "0 0" ]]; then
        echo "H7=INCONCLUSIVE reason=errors_during_run config=$label err_corrupt=$err_corrupt err_read=$err_read"
        exit 3
    fi
    if ! stop_server_checked; then
        echo "H7=INCONCLUSIVE reason=server_shutdown_failed config=$label exit=$SERVER_STOP_RC"
        exit 3
    fi
    if ((run_zipf == 1)); then
        echo "${label}_batched_ratio=$H7_LAST_RATIO limit=$H7_LAST_LIMIT"
        echo "${label}_depth1_ratio=$H7_LAST_D1_RATIO limit=$H7_LAST_D1_LIMIT"
    fi

    remove_data_dir
}

bench_h7() {
    H7_KEYS="${H7_KEYS:-100000}"
    H7_KEY_SIZE="${H7_KEY_SIZE:-16}"
    H7_VALUE_SIZE="${H7_VALUE_SIZE:-16}"
    H7_SECONDS="${H7_SECONDS:-15}"
    H7_WARMUP_SECONDS="${H7_WARMUP_SECONDS:-2}"
    H7_THREADS="${H7_THREADS:-32}"
    H7_DEPTH="${H7_DEPTH:-32}"
    H7_SATURATED="${H7_SATURATED:-0.90}"
    H7_RAM_GB="${H7_RAM_GB:-1}"
    H7_SHARD_GB="${H7_SHARD_GB:-0.0625}"
    H7_DIR="${H7_DIR:-$ROOT/target}"
    H7_READY_TIMEOUT_S="${H7_READY_TIMEOUT_S:-60}"
    H7_ALLOW_BUFFERED="${H7_ALLOW_BUFFERED:-0}"
    H7_OUT_DIR="${H7_OUT_DIR:-}"

    local var
    for var in "$H7_KEYS" "$H7_KEY_SIZE" "$H7_THREADS" "$H7_READY_TIMEOUT_S"; do
        if [[ ! "$var" =~ ^[1-9][0-9]*$ ]]; then
            echo "h7: H7_KEYS, H7_KEY_SIZE, H7_THREADS and H7_READY_TIMEOUT_S must be positive integers" >&2
            exit 2
        fi
    done
    if [[ ! "$H7_DEPTH" =~ ^[1-9][0-9]*$ ]] || ((H7_DEPTH > 127)); then
        echo "h7: H7_DEPTH must be 1..127 (8 shards times the depth is one batch of at most 1023)" >&2
        exit 2
    fi
    if [[ ! "$H7_SATURATED" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
        echo "h7: H7_SATURATED must be a number" >&2
        exit 2
    fi
    if [[ ! "$H7_VALUE_SIZE" =~ ^[0-9]+$ ]]; then
        echo "h7: H7_VALUE_SIZE must be a non-negative integer" >&2
        exit 2
    fi
    for var in "$H7_SECONDS" "$H7_WARMUP_SECONDS" "$H7_RAM_GB" "$H7_SHARD_GB"; do
        if [[ ! "$var" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
            echo "h7: H7_SECONDS, H7_WARMUP_SECONDS, H7_RAM_GB and H7_SHARD_GB must be numbers" >&2
            exit 2
        fi
    done
    if ! LC_ALL=C awk -v s="$H7_SECONDS" -v r="$H7_RAM_GB" -v g="$H7_SHARD_GB" \
        'BEGIN { exit !(s > 0 && r >= 0.25 && g > 0) }'; then
        echo "h7: need H7_SECONDS > 0, H7_RAM_GB >= 0.25 (32 MiB/shard for 8 shards), and H7_SHARD_GB > 0" >&2
        exit 2
    fi

    detect_cpus
    local phys_count="${#PHYS_CPUS[@]}"
    local logical_count="${#LOGICAL_CPUS[@]}"
    local H7_FOUR_ONLY=0
    if ((phys_count < 4)); then
        echo "H7=INCONCLUSIVE reason=physical_cores_below_4 physical_cores=$phys_count"
        return 3
    fi
    case "${H7_SHARDS:-}" in
    "")
        if ((phys_count <= 8)); then H7_FOUR_ONLY=1; fi
        ;;
    4)
        if ((phys_count < 16)); then H7_FOUR_ONLY=1; fi
        ;;
    *)
        echo "h7: H7_SHARDS must be unset or 4" >&2
        exit 2
        ;;
    esac
    local platform="Linux"
    if grep -qi microsoft /proc/version 2>/dev/null; then
        platform="WSL2"
    fi

    echo "h7: physical_cores=$phys_count logical_cpus=$logical_count keys=$H7_KEYS" \
        "key_size=$H7_KEY_SIZE value_size=$H7_VALUE_SIZE seconds=$H7_SECONDS" \
        "warmup_s=$H7_WARMUP_SECONDS threads=$H7_THREADS depth_per_shard_per_thread=$H7_DEPTH" \
        "inflight_per_shard=$((H7_THREADS * H7_DEPTH)) ram_gb=$H7_RAM_GB" \
        "shard_gb=$H7_SHARD_GB platform=$platform"

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    SERVER_BIN="$bin_dir/emberkv-server"
    BENCH_BIN="$bin_dir/emberkv-bench"

    local u8="" z8="" r8="" l8="" du8="" dz8="" dr8="" dl8="" scale_limit8=""
    if ((H7_FOUR_ONLY == 0)); then
        h7_run_config 8 h7_8shards 1
        u8="$H7_LAST_UNIFORM" z8="$H7_LAST_ZIPF" r8="$H7_LAST_RATIO" l8="$H7_LAST_LIMIT"
        du8="$H7_LAST_D1_UNIFORM" dz8="$H7_LAST_D1_ZIPF" dr8="$H7_LAST_D1_RATIO" dl8="$H7_LAST_D1_LIMIT"
        scale_limit8="$H7_UNIFORM_LIMIT"
    fi

    local u4="" z4="" r4="" l4="" dr4="" dl4=""
    if ((phys_count < 16)); then
        h7_run_config 4 h7_4shards 1
        u4="$H7_LAST_UNIFORM" z4="$H7_LAST_ZIPF" r4="$H7_LAST_RATIO" l4="$H7_LAST_LIMIT"
        dr4="$H7_LAST_D1_RATIO" dl4="$H7_LAST_D1_LIMIT"
    fi

    local u1="" scaling="" scale_limit=""
    if ((phys_count >= 8 && H7_FOUR_ONLY == 0)); then
        h7_run_config 1 h7_1shard 0
        u1="$H7_LAST_UNIFORM"
        scaling="$(LC_ALL=C awk -v a="$u8" -v b="$u1" 'BEGIN { printf "%.2f", a / b }')"
        scale_limit="$(h7_both_limits "$scale_limit8" "$H7_UNIFORM_LIMIT")"
    fi

    # Which of the two ratios is H7 is an open question (docs/reports/h7.md).
    if ((H7_FOUR_ONLY == 0)); then
        echo "H7_8SHARDS_BATCHED_UNIFORM_OPS_PER_S=$u8"
        echo "H7_8SHARDS_BATCHED_ZIPF_OPS_PER_S=$z8"
        echo "H7_BATCHED_RATIO=$r8 limit=$l8"
        echo "H7_8SHARDS_DEPTH1_UNIFORM_OPS_PER_S=$du8"
        echo "H7_8SHARDS_DEPTH1_ZIPF_OPS_PER_S=$dz8"
        echo "H7_DEPTH1_RATIO=$dr8 limit=$dl8"
    fi
    if ((phys_count < 16)); then
        echo "H7_NOTE=INCONCLUSIVE reason=physical_cores_below_16 physical_cores=$phys_count"
        echo "H7_4SHARDS_BATCHED_UNIFORM_OPS_PER_S=$u4"
        echo "H7_4SHARDS_BATCHED_ZIPF_OPS_PER_S=$z4"
        echo "H7_4SHARDS_BATCHED_RATIO=$r4 limit=$l4"
        echo "H7_4SHARDS_DEPTH1_RATIO=$dr4 limit=$dl4"
    else
        echo "H7_NOTE=physical_cores=$phys_count"
    fi
    if ((H7_FOUR_ONLY)); then
        return 0
    elif ((phys_count >= 8)); then
        echo "H7_1SHARD_BATCHED_UNIFORM_OPS_PER_S=$u1"
        echo "H7_SCALING_8_VS_1=${scaling}x limit=$scale_limit"
    else
        echo "H7_SCALING_8_VS_1=SKIPPED reason=physical_cores_below_8 physical_cores=$phys_count"
    fi
}

# --- h4: durable write amplification at 75% SSD fill (T-7.6) ----------------------

# Non-negative delta of counter $1 between STATS files $2 and $3, or "absent"
# when the server does not report that counter yet.
delta_or_absent() {
    local name="$1" before_file="$2" after_file="$3"
    local before after
    before="$(counter "$name" "$before_file")"
    after="$(counter "$name" "$after_file")"
    if [[ -z "$before" || -z "$after" ]]; then
        echo "absent"
        return 0
    fi
    if [[ ! "$before" =~ ^[0-9]+$ || ! "$after" =~ ^[0-9]+$ ]]; then
        echo "h4: invalid counter $name in STATS ($before -> $after)" >&2
        return 1
    fi
    if ((after < before)); then
        echo "h4: counter $name decreased ($before -> $after)" >&2
        return 1
    fi
    echo $((after - before))
}

# Waits until the SSD write counters of the server on port $1 stand still, so
# that no checkpoint or cleaner write is half counted, and leaves the last STATS
# in $2. Fails if STATS is not answered or the server keeps writing.
h4_settle() {
    local port="$1" out="$2" seen="" now same=0 tries=0
    local limit
    limit="$(LC_ALL=C awk -v t="$H4_SETTLE_TIMEOUT_S" -v s="$H4_SETTLE_S" 'BEGIN { printf "%d", int(t / s + 1e-9) }')"
    while true; do
        "$BENCH_BIN" stats --port "$port" >"$out" 2>/dev/null || return 1
        now="$(grep -E '^(ssd_bytes_(d0|d1|d2|ckpt)|ckpt_count)=' "$out" || true)"
        if [[ "$now" == "$seen" ]]; then
            same=$((same + 1))
        else
            same=0
            seen="$now"
        fi
        if ((same >= 3)); then
            return 0
        fi
        tries=$((tries + 1))
        if ((tries > limit)); then
            return 1
        fi
        sleep "$H4_SETTLE_S"
    done
}

# Runs one H4 workload ($1 = label, $2 = zipf theta) on a fresh temporary store.
# Sets H4_RUN_STATUS ("COMPLETE", "ERR_FULL", or "ZERO_CLIENT"),
# H4_LAST_DATA_WAF, and H4_LAST_TOTAL_WAF.
h4_run_workload() {
    local label="$1" zipf="$2"
    H4_RUN_STATUS=""
    H4_LAST_DATA_WAF=""
    H4_LAST_TOTAL_WAF=""

    mkdir -p "$H4_DIR"
    DATA_DIR="$(mktemp -d "$H4_DIR/bench-h4-${label}.XXXXXX")"
    "$SERVER_BIN" format --dir "$DATA_DIR" --shards 1 --shard-gb "$H4_SHARD_GB" \
        --max-keys "$H4_MAX_KEYS" >/dev/null

    local port
    port="$(free_port)"
    local server_log="$DATA_DIR/server.log"
    "$SERVER_BIN" run --dir "$DATA_DIR" --port "$port" --ram-gb "$H4_RAM_GB" \
        "${H4_SERVER_FLAGS[@]}" >"$server_log" 2>&1 &
    SERVER_PID=$!

    local tries=0 limit=$((H4_READY_TIMEOUT_S * 20))
    until "$BENCH_BIN" stats --port "$port" >/dev/null 2>&1; do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "h4 ($label): the server exited before becoming ready" >&2
            cat "$server_log" >&2 || true
            exit 1
        fi
        tries=$((tries + 1))
        if ((tries > limit)); then
            echo "h4 ($label): the server was not ready after ${H4_READY_TIMEOUT_S}s" >&2
            exit 1
        fi
        sleep 0.05
    done

    # Phase 1: fill durable keys to H4_FILL_PCT% of SSD capacity.
    local fill_out="$DATA_DIR/fill.out"
    local fill_err="$DATA_DIR/fill.err"
    local fill_rc=0
    "$BENCH_BIN" fill --port "$port" --keys "$H4_FILL_KEYS" \
        --key-size "$H4_KEY_SIZE" --value-size "$H4_VALUE_SIZE" \
        --class durable >"$fill_out" 2>"$fill_err" || fill_rc=$?

    local stats_before="$DATA_DIR/stats-before"
    local fill_full_ssd="absent"
    if h4_settle "$port" "$stats_before"; then
        fill_full_ssd="$(counter full_ssd "$stats_before")"
        fill_full_ssd="${fill_full_ssd:-absent}"
    elif ((fill_rc == 0)); then
        echo "H4=INCONCLUSIVE reason=server_did_not_answer_or_never_became_quiet phase=fill"
        exit 3
    fi

    if ((fill_rc != 0)); then
        if grep -qi 'ErrFull' "$fill_err" || [[ "$fill_full_ssd" =~ ^[1-9] ]]; then
            echo "h4_run=$label status=INCOMPLETE reason=ERR_FULL phase=fill full_ssd=$fill_full_ssd"
            H4_RUN_STATUS="ERR_FULL"
            stop_server
            remove_data_dir
            return 0
        fi
        echo "h4 ($label): fill failed (exit $fill_rc)" >&2
        cat "$fill_err" >&2 || true
        exit 1
    fi
    local filled_keys
    filled_keys="$(counter filled "$fill_out")"
    if [[ "$filled_keys" != "$H4_FILL_KEYS" ]]; then
        echo "H4=INCONCLUSIVE reason=fill_ops_mismatch filled=${filled_keys:-absent} expected=$H4_FILL_KEYS"
        exit 3
    fi
    if [[ "$fill_full_ssd" == "absent" ]]; then
        echo "H4=INCONCLUSIVE reason=missing_counter full_ssd"
        exit 3
    fi
    if ((fill_full_ssd > 0)); then
        echo "h4_run=$label status=INCOMPLETE reason=ERR_FULL phase=fill full_ssd=$fill_full_ssd"
        H4_RUN_STATUS="ERR_FULL"
        stop_server
        remove_data_dir
        return 0
    fi
    local fill_corrupt fill_err_read fill_puts fill_client_bytes expected_fill_bytes
    fill_corrupt="$(counter err_corrupt "$stats_before")"
    fill_err_read="$(counter err_read "$stats_before")"
    fill_puts="$(counter put_durable "$stats_before")"
    fill_client_bytes="$(counter client_bytes_durable "$stats_before")"
    if [[ ! "$fill_corrupt" =~ ^[0-9]+$ || ! "$fill_err_read" =~ ^[0-9]+$ || \
          ! "$fill_puts" =~ ^[0-9]+$ || ! "$fill_client_bytes" =~ ^[0-9]+$ ]]; then
        echo "H4=INCONCLUSIVE reason=missing_counter phase=fill err_corrupt=${fill_corrupt:-absent} err_read=${fill_err_read:-absent} put_durable=${fill_puts:-absent} client_bytes_durable=${fill_client_bytes:-absent}"
        exit 3
    fi
    if ((fill_corrupt != 0 || fill_err_read != 0)); then
        echo "H4=INCONCLUSIVE reason=errors_during_the_fill err_corrupt=$fill_corrupt err_read=$fill_err_read"
        exit 3
    fi
    expected_fill_bytes=$((H4_FILL_KEYS * (H4_KEY_SIZE + H4_VALUE_SIZE)))
    if ((fill_puts != H4_FILL_KEYS || fill_client_bytes != expected_fill_bytes)); then
        echo "H4=INCONCLUSIVE reason=fill_counter_mismatch put_durable=$fill_puts expected_puts=$H4_FILL_KEYS client_bytes_durable=$fill_client_bytes expected_bytes=$expected_fill_bytes"
        exit 3
    fi

    # Phase 2: overwrite H4_OVERWRITE_MULT * SSD capacity (stats baseline is right here).
    local mix_out="$DATA_DIR/mix.out"
    local mix_err="$DATA_DIR/mix.err"
    local mix_report="$DATA_DIR/mix.report"
    local mix_rc=0
    "$BENCH_BIN" mix --port "$port" --keys "$H4_FILL_KEYS" \
        --key-size "$H4_KEY_SIZE" --value-size "$H4_VALUE_SIZE" \
        --class durable --get-pct 0 --zipf "$zipf" \
        --conns "$H4_CONNS" --ops "$H4_OVERWRITE_OPS" \
        --seed "$H4_SEED" --out "$mix_report" >"$mix_out" 2>"$mix_err" || mix_rc=$?

    local stats_after="$DATA_DIR/stats-after"
    if ! h4_settle "$port" "$stats_after"; then
        echo "H4=INCONCLUSIVE reason=server_stopped_or_never_became_quiet_after_the_overwrite mix_rc=$mix_rc"
        echo "h4 ($label): server stopped, refused STATS or kept writing after overwrite (mix_rc=$mix_rc)" >&2
        cat "$mix_err" >&2 || true
        cat "$server_log" >&2 || true
        exit 3
    fi

    local d_full_ssd
    d_full_ssd="$(delta_or_absent full_ssd "$stats_before" "$stats_after")" || {
        echo "H4=INCONCLUSIVE reason=invalid_counter full_ssd"
        exit 3
    }
    if [[ "$d_full_ssd" == "absent" ]]; then
        echo "H4=INCONCLUSIVE reason=missing_counter full_ssd"
        exit 3
    fi
    if ((mix_rc != 0)); then
        if grep -qi 'ErrFull' "$mix_err" || ((d_full_ssd > 0)); then
            echo "h4_run=$label status=INCOMPLETE reason=ERR_FULL phase=overwrite full_ssd_delta=$d_full_ssd"
            H4_RUN_STATUS="ERR_FULL"
            stop_server
            remove_data_dir
            return 0
        fi
        echo "h4 ($label): overwrite failed (exit $mix_rc)" >&2
        cat "$mix_err" >&2 || true
        exit 1
    fi
    if ((d_full_ssd > 0)); then
        echo "h4_run=$label status=INCOMPLETE reason=ERR_FULL phase=overwrite full_ssd_delta=$d_full_ssd"
        H4_RUN_STATUS="ERR_FULL"
        stop_server
        remove_data_dir
        return 0
    fi
    if [[ ! -f "$mix_report" ]]; then
        echo "H4=INCONCLUSIVE reason=missing_overwrite_report"
        exit 3
    fi
    local mix_ops
    mix_ops="$(awk '/^\[/ { on = ($0 == "[result]") } on && /^ops=/ { sub(/^ops=/, ""); print; exit }' "$mix_report")"
    if [[ ! "$mix_ops" =~ ^[0-9]+$ ]] || ((mix_ops != H4_OVERWRITE_OPS)); then
        echo "H4=INCONCLUSIVE reason=overwrite_ops_mismatch ops=${mix_ops:-absent} expected=$H4_OVERWRITE_OPS"
        exit 3
    fi

    local d_puts d_client d_d0 d_d1 d_d2 d_ckpt d_corrupt d_err_read d_clean_segs
    d_puts="$(delta_or_absent put_durable "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter put_durable"; exit 3; }
    d_client="$(delta_or_absent client_bytes_durable "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter client_bytes_durable"; exit 3; }
    d_d0="$(delta_or_absent ssd_bytes_d0 "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter ssd_bytes_d0"; exit 3; }
    d_d1="$(delta_or_absent ssd_bytes_d1 "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter ssd_bytes_d1"; exit 3; }
    d_d2="$(delta_or_absent ssd_bytes_d2 "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter ssd_bytes_d2"; exit 3; }
    d_ckpt="$(delta_or_absent ssd_bytes_ckpt "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter ssd_bytes_ckpt"; exit 3; }
    d_corrupt="$(delta_or_absent err_corrupt "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter err_corrupt"; exit 3; }
    d_err_read="$(delta_or_absent err_read "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter err_read"; exit 3; }
    d_clean_segs="$(delta_or_absent clean_segs "$stats_before" "$stats_after")" || { echo "H4=INCONCLUSIVE reason=invalid_counter clean_segs"; exit 3; }

    # A counter the server does not report is unknown, not 0.
    if [[ "$d_puts" == "absent" || "$d_client" == "absent" || "$d_d0" == "absent" || \
          "$d_d1" == "absent" || "$d_d2" == "absent" || "$d_ckpt" == "absent" || \
          "$d_corrupt" == "absent" || "$d_err_read" == "absent" ]]; then
        echo "H4=INCONCLUSIVE reason=missing_counter put_durable=$d_puts client_bytes_durable=$d_client ssd_bytes_d0=$d_d0 ssd_bytes_d1=$d_d1 ssd_bytes_d2=$d_d2 ssd_bytes_ckpt=$d_ckpt err_corrupt=$d_corrupt err_read=$d_err_read"
        exit 3
    fi
    if ((d_corrupt != 0 || d_err_read != 0)); then
        echo "H4=INCONCLUSIVE reason=errors_during_the_overwrite err_corrupt=$d_corrupt err_read=$d_err_read"
        exit 3
    fi
    if ((d_puts != H4_OVERWRITE_OPS)); then
        echo "H4=INCONCLUSIVE reason=put_durable_mismatch put_durable=$d_puts expected=$H4_OVERWRITE_OPS"
        exit 3
    fi
    local expected_client_bytes=$((H4_OVERWRITE_OPS * (H4_KEY_SIZE + H4_VALUE_SIZE)))
    if ((d_client == 0 || d_client != expected_client_bytes)); then
        echo "H4=INCONCLUSIVE reason=client_bytes_mismatch client_bytes_durable=$d_client expected=$expected_client_bytes"
        exit 3
    fi

    if ! stop_server_checked; then
        echo "H4=INCONCLUSIVE reason=server_shutdown_failed exit=$SERVER_STOP_RC"
        cat "$server_log" >&2 || true
        exit 3
    fi
    if server_log_has_fatal "$server_log"; then
        echo "H4=INCONCLUSIVE reason=server_fatal_log"
        cat "$server_log" >&2 || true
        exit 3
    fi

    H4_LAST_DATA_WAF="$(LC_ALL=C awk -v d0="$d_d0" -v d1="$d_d1" -v d2="$d_d2" -v c="$d_client" \
        'BEGIN { printf "%.4f", (d0 + d1 + d2) / c }')"
    H4_LAST_TOTAL_WAF="$(LC_ALL=C awk -v d0="$d_d0" -v d1="$d_d1" -v d2="$d_d2" -v ck="$d_ckpt" -v c="$d_client" \
        'BEGIN { printf "%.4f", (d0 + d1 + d2 + ck) / c }')"
    H4_RUN_STATUS="COMPLETE"

    echo "h4_run=$label status=COMPLETE"
    echo "${label}_data_waf=$H4_LAST_DATA_WAF"
    echo "${label}_total_waf=$H4_LAST_TOTAL_WAF"
    echo "${label}_ssd_bytes_d0=$d_d0 ssd_bytes_d1=$d_d1 ssd_bytes_d2=$d_d2 ssd_bytes_ckpt=$d_ckpt" \
        "client_bytes_durable=$d_client put_durable=$d_puts full_ssd=$d_full_ssd err_corrupt=$d_corrupt" \
        "err_read=$d_err_read clean_segs=$d_clean_segs"

    remove_data_dir
}

bench_h4() {
    H4_SHARD_GB="${H4_SHARD_GB:-8}"
    H4_RAM_GB="${H4_RAM_GB:-1}"
    H4_FILL_PCT="${H4_FILL_PCT:-75}"
    H4_OVERWRITE_MULT="${H4_OVERWRITE_MULT:-3}"
    H4_KEY_SIZE="${H4_KEY_SIZE:-16}"
    H4_VALUE_SIZE="${H4_VALUE_SIZE:-1024}"
    H4_CONNS="${H4_CONNS:-16}"
    H4_SEED="${H4_SEED:-1}"
    H4_DIR="${H4_DIR:-$ROOT/target}"
    H4_READY_TIMEOUT_S="${H4_READY_TIMEOUT_S:-120}"
    H4_ALLOW_BUFFERED="${H4_ALLOW_BUFFERED:-0}"
    H4_SETTLE_S="${H4_SETTLE_S:-2}"
    H4_SETTLE_TIMEOUT_S="${H4_SETTLE_TIMEOUT_S:-300}"

    local var
    for var in "$H4_KEY_SIZE" "$H4_CONNS" "$H4_READY_TIMEOUT_S"; do
        if [[ ! "$var" =~ ^[1-9][0-9]*$ ]]; then
            echo "h4: H4_KEY_SIZE, H4_CONNS and H4_READY_TIMEOUT_S must be positive integers" >&2
            exit 2
        fi
    done
    if [[ ! "$H4_VALUE_SIZE" =~ ^[0-9]+$ || ! "$H4_SEED" =~ ^[0-9]+$ ]]; then
        echo "h4: H4_VALUE_SIZE and H4_SEED must be non-negative integers" >&2
        exit 2
    fi
    for var in "$H4_SHARD_GB" "$H4_RAM_GB" "$H4_FILL_PCT" "$H4_OVERWRITE_MULT" "$H4_SETTLE_S" "$H4_SETTLE_TIMEOUT_S"; do
        if [[ ! "$var" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
            echo "h4: H4_SHARD_GB, H4_RAM_GB, H4_FILL_PCT, H4_OVERWRITE_MULT, H4_SETTLE_S and H4_SETTLE_TIMEOUT_S must be positive numbers" >&2
            exit 2
        fi
    done
    if ! LC_ALL=C awk -v sg="$H4_SHARD_GB" -v rg="$H4_RAM_GB" -v fp="$H4_FILL_PCT" -v om="$H4_OVERWRITE_MULT" -v ss="$H4_SETTLE_S" -v st="$H4_SETTLE_TIMEOUT_S" \
        'BEGIN { exit !(sg > 0 && rg > 0 && fp > 0 && fp < 100 && om > 0 && ss > 0 && st > 0) }'; then
        echo "h4: need H4_SHARD_GB > 0, H4_RAM_GB > 0, 0 < H4_FILL_PCT < 100, H4_OVERWRITE_MULT > 0, H4_SETTLE_S > 0 and H4_SETTLE_TIMEOUT_S > 0" >&2
        exit 2
    fi

    H4_SERVER_FLAGS=()
    if [[ "$H4_ALLOW_BUFFERED" == "1" ]]; then
        H4_SERVER_FLAGS+=(--allow-buffered)
    fi
    if [[ -n "${H4_CKPT_D0_MB:-}" ]]; then
        H4_SERVER_FLAGS+=(--ckpt-d0-mb "$H4_CKPT_D0_MB")
    fi
    if [[ -n "${H4_CKPT_INTERVAL_S:-}" ]]; then
        H4_SERVER_FLAGS+=(--ckpt-interval-s "$H4_CKPT_INTERVAL_S")
    fi

    # Geometry: 1 MiB segments, 32-byte record header, 8-byte record alignment.
    local ssd_segs ssd_bytes rec_bytes need_bytes
    ssd_segs="$(LC_ALL=C awk -v g="$H4_SHARD_GB" 'BEGIN { printf "%d", int(g * 1073741824 / 1048576) }')"
    if ((ssd_segs < 32)); then
        echo "h4: H4_SHARD_GB=$H4_SHARD_GB yields only $ssd_segs segments (need at least 32)" >&2
        exit 2
    fi
    ssd_bytes=$((ssd_segs * 1048576))
    rec_bytes=$((((32 + H4_KEY_SIZE + H4_VALUE_SIZE + 7) / 8) * 8))
    H4_FILL_KEYS="$(LC_ALL=C awk -v b="$ssd_bytes" -v pct="$H4_FILL_PCT" -v r="$rec_bytes" \
        'BEGIN { printf "%d", int((b * pct / 100.0) / r) }')"
    if ((H4_FILL_KEYS < 1)); then
        echo "h4: store is too small for one key" >&2
        exit 2
    fi
    H4_MAX_KEYS=$((H4_FILL_KEYS + H4_FILL_KEYS / 10 + 1000))
    H4_OVERWRITE_OPS="$(LC_ALL=C awk -v b="$ssd_bytes" -v mult="$H4_OVERWRITE_MULT" -v r="$rec_bytes" \
        'BEGIN { v = (b * mult) / r; n = int(v); if (v > n) n++; printf "%d", n }')"
    # One active shard file (1 MiB superblock area + ssd_bytes) plus 1 GiB headroom.
    need_bytes=$((ssd_bytes + 1048576 + 1073741824))

    mkdir -p "$H4_DIR"
    local free_bytes
    free_bytes="$(df -PB1 "$H4_DIR" | awk 'NR == 2 { print $4 }')"
    local platform="Linux"
    if grep -qi microsoft /proc/version 2>/dev/null; then
        platform="WSL2"
    fi
    echo "h4: shard_gb=$H4_SHARD_GB ssd_segs=$ssd_segs ram_gb=$H4_RAM_GB fill_pct=$H4_FILL_PCT" \
        "overwrite_mult=$H4_OVERWRITE_MULT fill_keys=$H4_FILL_KEYS overwrite_ops=$H4_OVERWRITE_OPS" \
        "key_size=$H4_KEY_SIZE value_size=$H4_VALUE_SIZE rec_bytes=$rec_bytes conns=$H4_CONNS" \
        "seed=$H4_SEED need_bytes=$need_bytes free_bytes=$free_bytes platform=$platform"

    if [[ ! "$free_bytes" =~ ^[0-9]+$ ]] || ((free_bytes < need_bytes)); then
        echo "H4=INCONCLUSIVE reason=disk_too_small need_bytes=$need_bytes free_bytes=$free_bytes dir=$H4_DIR"
        exit 3
    fi

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    SERVER_BIN="$bin_dir/emberkv-server"
    BENCH_BIN="$bin_dir/emberkv-bench"

    h4_run_workload zipf099 0.99
    local zipf_status="$H4_RUN_STATUS" zipf_data="$H4_LAST_DATA_WAF" zipf_total="$H4_LAST_TOTAL_WAF"

    h4_run_workload uniform 0
    local uni_status="$H4_RUN_STATUS" uni_data="$H4_LAST_DATA_WAF" uni_total="$H4_LAST_TOTAL_WAF"

    if [[ "$zipf_status" == "ERR_FULL" || "$uni_status" == "ERR_FULL" ]]; then
        echo "H4=INCONCLUSIVE reason=ERR_FULL zipf099=$zipf_status uniform=$uni_status"
        exit 3
    fi
    if [[ "$zipf_status" != "COMPLETE" || "$uni_status" != "COMPLETE" ]]; then
        echo "H4=INCONCLUSIVE reason=incomplete_overwrite zipf099=$zipf_status uniform=$uni_status"
        exit 3
    fi

    echo "H4_ZIPF099_DATA_WAF=$zipf_data"
    echo "H4_ZIPF099_TOTAL_WAF=$zipf_total"
    echo "H4_UNIFORM_DATA_WAF=$uni_data"
    echo "H4_UNIFORM_TOTAL_WAF=$uni_total"
    echo "H4=$zipf_total"
}

[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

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
h4)
    bench_h4
    ;;
h7)
    bench_h7
    ;;
h8)
    bench_h8
    ;;
*)
    echo "usage: scripts/bench.sh h1|cold|h2|h3|h4|h7|h8" >&2
    exit 2
    ;;
esac

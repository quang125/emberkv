#!/usr/bin/env bash
# Long-running soak harness and CSV evaluator (docs/stages/stage-7.md, T-7.6
# acceptance 4 and 5).
#
# Subcommands:
#   scripts/soak.sh run [--dir <dir>]
#       A slice, a fill or the verification that fails (lost, old or wrong value,
#       connection error, dead server) ends the run as failed: the CSV gets a
#       "#FAILED" line, "check" fails on it, and the run cannot be resumed.
#       Elapsed time is the time the load generator measured, not the slice asked
#       for. Ctrl-C, TERM or "stop" interrupts the run; it can be resumed (the
#       CSV marks the server restart with "#RESTART"). A load generator that is
#       killed leaves its record marked stale, and the run then fails.
#       Run (or resume) the mixed phase (default 24 h: 40% SSD durable live data,
#       cache filling the rest), followed by kill -9, restart, verification of a
#       sample of 1 000 000 durable keys against the client's record, and a
#       durable-only phase on a fresh store (default 2 h: 75% SSD durable live
#       data). Progress lives in <dir>/state.env, <dir>/soak.csv, and
#       <dir>/durable.rec; a second start resumes an interrupted run and refuses
#       to clobber an active or already-completed run.
#   scripts/soak.sh check <csv_or_dir> [options]
#       Evaluate a soak CSV against every T-7.6 acceptance 4 threshold (and
#       optionally a verify output file against acceptance 5), naming every
#       threshold that fails. Exits 0 on PASS, 1 on FAIL, 2 on usage error.
#       Options:
#         --mixed-hours <H>       minimum mixed duration in hours (default 24)
#         --durable-hours <H>     minimum durable-only duration in hours (default 2)
#         --mixed-min-s <S>       override minimum mixed elapsed seconds
#         --durable-min-s <S>     override minimum durable elapsed seconds
#         --rss-base-s <S>        hour-2 RSS baseline time in seconds (default 7200)
#         --full-ssd-window-s <S> trailing steady-state window in seconds (default 43200)
#         --verify <file>         also check verify output (lost=0 old=0 wrong=0 ...)
#         --max-gap-s <S>         largest time between two samples of a phase
#                                 (default 3600)
#         --min-verify-keys <N>   minimum checked keys in --verify (default 1000000)
#   scripts/soak.sh status [--dir <dir>]
#       Print the saved progress of <dir>.
#   scripts/soak.sh stop [--dir <dir>]
#       Stop only the server PID recorded in <dir>/state.env, if still running.
#
# Environment variables for `run`:
#   SOAK_DIR                  run state directory (default target/soak-run)
#   SOAK_MIXED_HOURS          mixed phase duration in hours (default 24)
#   SOAK_MIXED_SECONDS        exact mixed duration in seconds (overrides SOAK_MIXED_HOURS)
#   SOAK_DURABLE_HOURS        durable-only phase duration in hours (default 2)
#   SOAK_DURABLE_SECONDS      exact durable duration in seconds (overrides SOAK_DURABLE_HOURS)
#   SOAK_SAMPLE_S             sampling interval in seconds (default 60)
#   SOAK_SHARD_GB             SSD size per phase in GiB (default 4)
#   SOAK_RAM_GB               RAM for record images in GiB (default 0.5)
#   SOAK_KEY_SIZE             key size in bytes (default 16)
#   SOAK_VALUE_SIZE           value size in bytes, >= 16 (default 1024)
#   SOAK_CONNS                concurrent client connections (default 16)
#   SOAK_MIXED_DURABLE_PCT    % of SSD capacity for live durable keys in mixed (default 40)
#   SOAK_MIXED_OP_DURABLE_PCT % of operations in mixed targeting durable class (default 30)
#   SOAK_MIXED_GET_PCT        % of operations in mixed that are GETs (default 60)
#   SOAK_CACHE_TTL            cache TTL spec in mixed phase (default 0:50,1200:30,3600:20)
#   SOAK_DURABLE_FILL_PCT     % of SSD capacity for durable-only phase (default 75)
#   SOAK_VERIFY_KEYS          sample size for post-crash verification (default 1000000)
#   SOAK_SEED                 RNG seed (default 1)
#   SOAK_READY_TIMEOUT_S      server Ready wait timeout in seconds (default 300)
#   SOAK_ALLOW_BUFFERED       1 to pass --allow-buffered to emberkv-server (default 0)
#   BENCH_BIN_DIR             directory with prebuilt binaries (unset -> cargo build --release)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

CSV_HEADER="timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count"

ACTIVE_BENCH_PID=""
OWN_PID_FILE=""

stop_active_bench() {
    if [[ -n "$ACTIVE_BENCH_PID" ]] && kill -0 "$ACTIVE_BENCH_PID" 2>/dev/null; then
        kill -TERM "$ACTIVE_BENCH_PID" 2>/dev/null || true
        wait "$ACTIVE_BENCH_PID" 2>/dev/null || true
    fi
    ACTIVE_BENCH_PID=""
}

cleanup_exit() {
    stop_active_bench
    if [[ -n "$OWN_PID_FILE" ]] && [[ -f "$OWN_PID_FILE" ]]; then
        local recorded
        recorded="$(cat "$OWN_PID_FILE" 2>/dev/null || true)"
        if [[ "$recorded" == "$$" ]]; then
            rm -f "$OWN_PID_FILE"
        fi
    fi
}

# The load generator and the servers run in their own sessions (setsid), so a
# signal from the terminal reaches only this script, which then sends the
# generator one TERM: it saves its record and exits. (A second signal would
# make it exit without saving.)
on_signal() {
    local sig="$1"
    trap '' INT TERM HUP
    trap - EXIT
    stop_active_bench
    sample_and_stop_server
    cleanup_exit
    echo "soak: interrupted by SIG$sig; progress saved in $SOAK_DIR" >&2
    exit 143
}

free_port() {
    local port
    for port in $(shuf -i 20000-60000 -n 60); do
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
            echo "$port"
            return 0
        fi
    done
    echo "soak: no free TCP port found" >&2
    return 1
}

# One last sample of the running phase, so that what the server counted since
# the previous one (full_ssd) is not lost with it, then stops the server.
sample_and_stop_server() {
    case "${PHASE:-}" in
    mixed_running)
        if is_soak_server "$MIXED_SERVER_PID"; then
            sample_server mixed "$MIXED_ELAPSED_S" "$MIXED_SERVER_PID" "$MIXED_PORT" \
                "$SOAK_DIR/mixed-server.log" 0
        fi
        ;;
    durable_running)
        if is_soak_server "$DURABLE_SERVER_PID"; then
            sample_server durable "$DURABLE_ELAPSED_S" "$DURABLE_SERVER_PID" "$DURABLE_PORT" \
                "$SOAK_DIR/durable-server.log" 0
        fi
        ;;
    esac
    stop_pid_graceful "${MIXED_SERVER_PID:-}"
    stop_pid_graceful "${DURABLE_SERVER_PID:-}"
}

# Ends the run as failed, for good: "check" sees the CSV line, and a resume is
# refused. $1 = reason (one line).
fail_run() {
    local reason="$1" elapsed="$MIXED_ELAPSED_S"
    if [[ "$PHASE" == durable* ]]; then
        elapsed="$DURABLE_ELAPSED_S"
    fi
    reason="$(tr '\n,' '  ' <<<"$reason")"
    echo "#FAILED phase=$PHASE elapsed_s=$elapsed reason=$reason" >>"$CSV_FILE"
    stop_active_bench
    stop_pid_graceful "${MIXED_SERVER_PID:-}"
    stop_pid_graceful "${DURABLE_SERVER_PID:-}"
    MIXED_SERVER_PID=""
    DURABLE_SERVER_PID=""
    PHASE="failed"
    save_state
    echo "SOAK=FAILED reason=$reason" >&2
    exit 1
}

# Runs a command of the load generator in the background and waits for it, so
# that a signal to this script can stop it. Returns its exit code.
run_bench() {
    local rc=0
    setsid "$BENCH_BIN" "$@" &
    ACTIVE_BENCH_PID=$!
    wait "$ACTIVE_BENCH_PID" || rc=$?
    ACTIVE_BENCH_PID=""
    return "$rc"
}

counter() {
    awk -F= -v name="$1" '$1 == name { print $2 }' "$2"
}

rss_kb_of_pid() {
    local pid="$1"
    if [[ -n "$pid" && -r "/proc/$pid/status" ]]; then
        awk '/^VmRSS:/ { print $2; found=1; exit } END { if (!found) print 0 }' "/proc/$pid/status"
    else
        echo "0"
    fi
}

# Writes state.env atomically so shell interruption never leaves a partial file.
save_state() {
    local tmp="$STATE_FILE.tmp.$$"
    cat >"$tmp" <<EOF
PHASE='$PHASE'
MIXED_TARGET_S='$MIXED_TARGET_S'
DURABLE_TARGET_S='$DURABLE_TARGET_S'
SOAK_SAMPLE_S='$SOAK_SAMPLE_S'
SOAK_SHARD_GB='$SOAK_SHARD_GB'
SOAK_RAM_GB='$SOAK_RAM_GB'
SOAK_KEY_SIZE='$SOAK_KEY_SIZE'
SOAK_VALUE_SIZE='$SOAK_VALUE_SIZE'
SOAK_CONNS='$SOAK_CONNS'
SOAK_MIXED_DURABLE_PCT='$SOAK_MIXED_DURABLE_PCT'
SOAK_MIXED_OP_DURABLE_PCT='$SOAK_MIXED_OP_DURABLE_PCT'
SOAK_MIXED_GET_PCT='$SOAK_MIXED_GET_PCT'
SOAK_CACHE_TTL='$SOAK_CACHE_TTL'
SOAK_DURABLE_FILL_PCT='$SOAK_DURABLE_FILL_PCT'
SOAK_VERIFY_KEYS='$SOAK_VERIFY_KEYS'
SOAK_SEED='$SOAK_SEED'
SOAK_READY_TIMEOUT_S='$SOAK_READY_TIMEOUT_S'
SOAK_ALLOW_BUFFERED='$SOAK_ALLOW_BUFFERED'
MIXED_DURABLE_KEYS='$MIXED_DURABLE_KEYS'
MIXED_CACHE_KEYS='$MIXED_CACHE_KEYS'
MIXED_MAX_KEYS='$MIXED_MAX_KEYS'
DURABLE_FILL_KEYS='$DURABLE_FILL_KEYS'
DURABLE_MAX_KEYS='$DURABLE_MAX_KEYS'
MIXED_ELAPSED_S='$MIXED_ELAPSED_S'
DURABLE_ELAPSED_S='$DURABLE_ELAPSED_S'
MIXED_ELAPSED_MS='$MIXED_ELAPSED_MS'
DURABLE_ELAPSED_MS='$DURABLE_ELAPSED_MS'
MIXED_SERVER_PID='$MIXED_SERVER_PID'
MIXED_PORT='$MIXED_PORT'
DURABLE_SERVER_PID='$DURABLE_SERVER_PID'
DURABLE_PORT='$DURABLE_PORT'
MIXED_FATAL_ABORT='$MIXED_FATAL_ABORT'
DURABLE_FATAL_ABORT='$DURABLE_FATAL_ABORT'
EOF
    mv -f "$tmp" "$STATE_FILE"
}

# Wait until the server at ($1=pid, $2=port) answers STATS or exits.
wait_server_ready() {
    local pid="$1" port="$2" log="$3"
    local tries=0 limit=$((SOAK_READY_TIMEOUT_S * 20))
    until "$BENCH_BIN" stats --port "$port" >/dev/null 2>&1; do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "soak: server (pid $pid) exited before becoming ready" >&2
            tail -n 20 "$log" >&2 2>/dev/null || true
            return 1
        fi
        tries=$((tries + 1))
        if ((tries > limit)); then
            echo "soak: server (pid $pid) was not ready within ${SOAK_READY_TIMEOUT_S}s" >&2
            return 1
        fi
        sleep 0.05
    done
    return 0
}

# True if PID $1 is a server of a soak run. PIDs come from a file that outlives a
# reboot, so the number alone may belong to any other process by now.
is_soak_server() {
    local pid="$1" comm=""
    [[ "$pid" =~ ^[0-9]+$ ]] || return 1
    { read -r comm <"/proc/$pid/comm"; } 2>/dev/null || return 1
    [[ "$comm" == "emberkv-server" ]] || return 1
    tr '\0' '\n' <"/proc/$pid/cmdline" 2>/dev/null | grep -Eq '/(mixed|durable)-store$'
}

# Stop a server strictly by its own PID and wait until it exits.
stop_pid_graceful() {
    local pid="$1"
    if is_soak_server "$pid"; then
        kill -TERM "$pid" 2>/dev/null || true
        local tries=0
        while kill -0 "$pid" 2>/dev/null; do
            tries=$((tries + 1))
            if ((tries > 600)); then
                kill -KILL "$pid" 2>/dev/null || true
                break
            fi
            sleep 0.05
        done
        wait "$pid" 2>/dev/null || true
    fi
}

# Kill -9 a server strictly by its own PID and wait until the process is gone.
kill9_pid() {
    local pid="$1"
    if is_soak_server "$pid"; then
        kill -KILL "$pid" 2>/dev/null || true
        while kill -0 "$pid" 2>/dev/null; do
            sleep 0.02
        done
        wait "$pid" 2>/dev/null || true
    fi
}

start_server_for_dir() {
    local store_dir="$1" log_file="$2"
    local port
    port="$(free_port)"
    local flags=()
    if [[ "$SOAK_ALLOW_BUFFERED" == "1" ]]; then
        flags+=(--allow-buffered)
    fi
    nohup setsid "$SERVER_BIN" run --dir "$store_dir" --port "$port" --ram-gb "$SOAK_RAM_GB" \
        "${flags[@]}" >>"$log_file" 2>&1 </dev/null &
    STARTED_PID=$!
    STARTED_PORT="$port"
    wait_server_ready "$STARTED_PID" "$STARTED_PORT" "$log_file"
}

ensure_server_running() {
    local which="$1"
    local pid port store_dir log_file
    if [[ "$which" == "mixed" ]]; then
        pid="$MIXED_SERVER_PID"
        port="$MIXED_PORT"
        store_dir="$SOAK_DIR/mixed-store"
        log_file="$SOAK_DIR/mixed-server.log"
    else
        pid="$DURABLE_SERVER_PID"
        port="$DURABLE_PORT"
        store_dir="$SOAK_DIR/durable-store"
        log_file="$SOAK_DIR/durable-server.log"
    fi

    if [[ -n "$port" ]] && is_soak_server "$pid"; then
        if "$BENCH_BIN" stats --port "$port" >/dev/null 2>&1; then
            return 0
        fi
    fi

    # A new server has new counters: tell "check" if this phase has samples.
    if [[ "$PHASE" == "${which}_running" ]]; then
        echo "#RESTART phase=$which" >>"$CSV_FILE"
    fi
    start_server_for_dir "$store_dir" "$log_file"
    if [[ "$which" == "mixed" ]]; then
        MIXED_SERVER_PID="$STARTED_PID"
        MIXED_PORT="$STARTED_PORT"
    else
        DURABLE_SERVER_PID="$STARTED_PID"
        DURABLE_PORT="$STARTED_PORT"
    fi
    save_state
}

# Appends one sample row to $CSV_FILE.
# Args: $1=phase $2=elapsed_s $3=pid $4=port $5=log_file $6=client_err_corrupt
sample_server() {
    local phase="$1" elapsed="$2" pid="$3" port="$4" log_file="$5" client_corrupt="${6:-0}"
    local ts alive=0 fatal=0 rss_kb=0
    local segs_free="absent" segs_pending="absent" full_ssd="absent"
    local cache_segs="absent" err_corrupt="absent" err_read="absent"
    local ssd_bytes_c="absent" cseg_exp="absent" cseg_evict="absent" ckpt_count="absent"

    ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    if [[ -f "$log_file" ]] && grep -Eqi '(^|[^a-z])(fatal|panicked)([^a-z]|$)' "$log_file"; then
        fatal=1
    fi

    local tmp_stats="$SOAK_DIR/.stats.tmp.$$"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
        rss_kb="$(rss_kb_of_pid "$pid")"
        if "$BENCH_BIN" stats --port "$port" >"$tmp_stats" 2>/dev/null; then
            alive=1
            segs_free="$(counter segs_free "$tmp_stats")"
            segs_free="${segs_free:-absent}"
            segs_pending="$(counter segs_pending "$tmp_stats")"
            segs_pending="${segs_pending:-absent}"
            full_ssd="$(counter full_ssd "$tmp_stats")"
            full_ssd="${full_ssd:-absent}"
            err_corrupt="$(counter err_corrupt "$tmp_stats")"
            err_corrupt="${err_corrupt:-absent}"
            if [[ "$client_corrupt" =~ ^[0-9]+$ && "$err_corrupt" =~ ^[0-9]+$ ]]; then
                err_corrupt=$((err_corrupt + client_corrupt))
            fi
            err_read="$(counter err_read "$tmp_stats")"
            err_read="${err_read:-absent}"
            ssd_bytes_c="$(counter ssd_bytes_c "$tmp_stats")"
            ssd_bytes_c="${ssd_bytes_c:-absent}"
            cseg_exp="$(counter cseg_freed_expired "$tmp_stats")"
            cseg_exp="${cseg_exp:-absent}"
            cseg_evict="$(counter cseg_freed_evicted "$tmp_stats")"
            cseg_evict="${cseg_evict:-absent}"
            ckpt_count="$(counter ckpt_count "$tmp_stats")"
            ckpt_count="${ckpt_count:-absent}"

            # Direct counter if a future stage adds one; otherwise conservative
            # lower bound: floor(ssd_bytes_c / 1 MiB) - freed cache segments.
            local direct_cseg
            direct_cseg="$(counter cseg_used "$tmp_stats")"
            if [[ -z "$direct_cseg" ]]; then
                direct_cseg="$(counter cache_segs "$tmp_stats")"
            fi
            if [[ "$direct_cseg" =~ ^[0-9]+$ ]]; then
                cache_segs="$direct_cseg"
            elif [[ "$ssd_bytes_c" =~ ^[0-9]+$ && "$cseg_exp" =~ ^[0-9]+$ &&
                "$cseg_evict" =~ ^[0-9]+$ ]]; then
                local written=$((ssd_bytes_c / 1048576))
                local freed=$((cseg_exp + cseg_evict))
                if ((written > freed)); then
                    cache_segs=$((written - freed))
                else
                    cache_segs=0
                fi
            fi
        fi
    fi
    rm -f "$tmp_stats"

    echo "$ts,$phase,$elapsed,$alive,$fatal,$rss_kb,$segs_free,$segs_pending,$full_ssd,$cache_segs,$err_corrupt,$err_read,$ssd_bytes_c,$cseg_exp,$cseg_evict,$ckpt_count" >>"$CSV_FILE"
    LAST_SAMPLE_ALIVE="$alive"
    LAST_SAMPLE_FATAL="$fatal"
}

# One slice of load. $1 = phase, $2 = milliseconds the phase still needs; the
# rest are arguments of "emberkv-bench mix". Sets SLICE_MS (the time the
# generator measured, 0 if it gave no result), SLICE_CORRUPT, and SLICE_FAILURE
# (empty if the slice is good).
run_slice() {
    local phase="$1" left_ms="$2"
    shift 2
    local slice="$SOAK_SAMPLE_S"
    if ((left_ms < slice * 1000)); then
        slice=$(((left_ms + 999) / 1000))
    fi
    local report="$SOAK_DIR/.slice.report.$$" err="$SOAK_DIR/.slice.err.$$" rc=0
    rm -f "$report"
    run_bench mix "$@" --seconds "$slice" --out "$report" >/dev/null 2>"$err" || rc=$?

    SLICE_MS=0
    SLICE_CORRUPT=0
    SLICE_FAILURE=""
    local elapsed corrupt missed
    if ((rc != 0)); then
        SLICE_FAILURE="$phase slice failed (exit $rc): $(grep -v 'GET misses' "$err" | tail -n 1)"
        if grep -qi 'ErrCorrupt' "$err"; then
            SLICE_CORRUPT=1
        fi
    elif [[ ! -f "$report" ]]; then
        SLICE_FAILURE="$phase slice wrote no report"
    else
        # Only [result]: the STATS sections use some of the same names.
        awk '/^\[/ { on = ($0 == "[result]") } on' "$report" >"$report.result"
        elapsed="$(counter elapsed_s "$report.result")"
        corrupt="$(counter err_corrupt "$report.result")"
        missed="$(counter miss_durable "$report.result")"
        if [[ ! "$elapsed" =~ ^[0-9]+(\.[0-9]+)?$ || ! "$corrupt" =~ ^[0-9]+$ || ! "$missed" =~ ^[0-9]+$ ]]; then
            SLICE_FAILURE="$phase slice report lacks elapsed_s, err_corrupt or miss_durable"
        else
            SLICE_MS="$(LC_ALL=C awk -v s="$elapsed" 'BEGIN { printf "%d", s * 1000 }')"
            SLICE_CORRUPT="$corrupt"
            if ((SLICE_MS < slice * 900)); then
                SLICE_FAILURE="$phase slice ran ${elapsed}s of ${slice}s"
            elif [[ "$phase" == "durable" ]] && ((missed != 0)); then
                # No record here: every key was filled, so a miss is a lost key.
                SLICE_FAILURE="durable slice lost keys (miss_durable=$missed)"
            fi
        fi
    fi
    rm -f "$report" "$report.result" "$err"
}

soak_run() {
    local dir_arg=""
    while (($# > 0)); do
        case "$1" in
        --dir)
            shift
            dir_arg="${1:?--dir needs a value}"
            ;;
        *)
            echo "soak run: unknown argument '$1'" >&2
            exit 2
            ;;
        esac
        shift
    done

    SOAK_DIR="${dir_arg:-${SOAK_DIR:-$ROOT/target/soak-run}}"
    mkdir -p "$SOAK_DIR"
    STATE_FILE="$SOAK_DIR/state.env"
    CSV_FILE="$SOAK_DIR/soak.csv"
    RECORD_FILE="$SOAK_DIR/durable.rec"
    VERIFY_FILE="$SOAK_DIR/verify.txt"
    PID_FILE="$SOAK_DIR/soak.pid"

    # Guard against a concurrent second start on the same run directory.
    if [[ -f "$PID_FILE" ]]; then
        local existing_pid
        existing_pid="$(cat "$PID_FILE" 2>/dev/null || true)"
        if [[ "$existing_pid" =~ ^[0-9]+$ && "$existing_pid" != "$$" ]] && kill -0 "$existing_pid" 2>/dev/null; then
            echo "soak: another soak.sh (pid $existing_pid) is already running in $SOAK_DIR; refusing to overwrite" >&2
            exit 1
        fi
    fi
    echo "$$" >"$PID_FILE"
    OWN_PID_FILE="$PID_FILE"
    trap cleanup_exit EXIT
    trap 'on_signal INT' INT
    trap 'on_signal TERM' TERM
    trap 'on_signal HUP' HUP

    if [[ -f "$STATE_FILE" ]]; then
        # Resume existing run without destroying any files or counters.
        # shellcheck disable=SC1090
        source "$STATE_FILE"
        MIXED_ELAPSED_MS="${MIXED_ELAPSED_MS:-$((MIXED_ELAPSED_S * 1000))}"
        DURABLE_ELAPSED_MS="${DURABLE_ELAPSED_MS:-$((DURABLE_ELAPSED_S * 1000))}"
        if [[ "$PHASE" == "failed" ]]; then
            echo "soak: the run in $SOAK_DIR failed (see #FAILED in $CSV_FILE); it cannot be resumed, use a new SOAK_DIR" >&2
            exit 1
        fi
        if [[ "$PHASE" == "done" ]]; then
            echo "soak: run in $SOAK_DIR is already complete; refusing to destroy existing run (use a new SOAK_DIR or 'scripts/soak.sh check $SOAK_DIR')" >&2
            exit 1
        fi
        echo "soak: resuming run in $SOAK_DIR phase=$PHASE mixed_elapsed_s=$MIXED_ELAPSED_S/$MIXED_TARGET_S durable_elapsed_s=$DURABLE_ELAPSED_S/$DURABLE_TARGET_S"
    else
        SOAK_MIXED_HOURS="${SOAK_MIXED_HOURS:-24}"
        SOAK_DURABLE_HOURS="${SOAK_DURABLE_HOURS:-2}"
        SOAK_SAMPLE_S="${SOAK_SAMPLE_S:-60}"
        SOAK_SHARD_GB="${SOAK_SHARD_GB:-4}"
        SOAK_RAM_GB="${SOAK_RAM_GB:-0.5}"
        SOAK_KEY_SIZE="${SOAK_KEY_SIZE:-16}"
        SOAK_VALUE_SIZE="${SOAK_VALUE_SIZE:-1024}"
        SOAK_CONNS="${SOAK_CONNS:-16}"
        SOAK_MIXED_DURABLE_PCT="${SOAK_MIXED_DURABLE_PCT:-40}"
        SOAK_MIXED_OP_DURABLE_PCT="${SOAK_MIXED_OP_DURABLE_PCT:-30}"
        SOAK_MIXED_GET_PCT="${SOAK_MIXED_GET_PCT:-60}"
        SOAK_CACHE_TTL="${SOAK_CACHE_TTL:-0:50,1200:30,3600:20}"
        SOAK_DURABLE_FILL_PCT="${SOAK_DURABLE_FILL_PCT:-75}"
        SOAK_VERIFY_KEYS="${SOAK_VERIFY_KEYS:-1000000}"
        SOAK_SEED="${SOAK_SEED:-1}"
        SOAK_READY_TIMEOUT_S="${SOAK_READY_TIMEOUT_S:-300}"
        SOAK_ALLOW_BUFFERED="${SOAK_ALLOW_BUFFERED:-0}"

        if [[ -n "${SOAK_MIXED_SECONDS:-}" ]]; then
            MIXED_TARGET_S="$SOAK_MIXED_SECONDS"
        else
            MIXED_TARGET_S="$(LC_ALL=C awk -v h="$SOAK_MIXED_HOURS" 'BEGIN { printf "%d", int(h * 3600 + 0.5) }')"
        fi
        if [[ -n "${SOAK_DURABLE_SECONDS:-}" ]]; then
            DURABLE_TARGET_S="$SOAK_DURABLE_SECONDS"
        else
            DURABLE_TARGET_S="$(LC_ALL=C awk -v h="$SOAK_DURABLE_HOURS" 'BEGIN { printf "%d", int(h * 3600 + 0.5) }')"
        fi

        if [[ ! "$SOAK_VALUE_SIZE" =~ ^[0-9]+$ ]] || ((SOAK_VALUE_SIZE < 16)); then
            echo "soak: SOAK_VALUE_SIZE must be at least 16 for versioned records" >&2
            exit 2
        fi
        if [[ ! "$SOAK_SAMPLE_S" =~ ^[1-9][0-9]*$ ]]; then
            echo "soak: SOAK_SAMPLE_S must be a positive integer" >&2
            exit 2
        fi

        local ssd_segs ssd_bytes rec_bytes
        ssd_segs="$(LC_ALL=C awk -v g="$SOAK_SHARD_GB" 'BEGIN { printf "%d", int(g * 1073741824 / 1048576) }')"
        if ((ssd_segs < 32)); then
            echo "soak: SOAK_SHARD_GB=$SOAK_SHARD_GB yields only $ssd_segs segments (need at least 32)" >&2
            exit 2
        fi
        ssd_bytes=$((ssd_segs * 1048576))
        rec_bytes=$((((32 + SOAK_KEY_SIZE + SOAK_VALUE_SIZE + 7) / 8) * 8))

        MIXED_DURABLE_KEYS="$(LC_ALL=C awk -v b="$ssd_bytes" -v pct="$SOAK_MIXED_DURABLE_PCT" -v r="$rec_bytes" \
            'BEGIN { printf "%d", int((b * pct / 100.0) / r) }')"
        # Enough cache keys to fill well beyond the remaining SSD space so cache
        # continuously populates SSD segments and exercises eviction/expiry.
        MIXED_CACHE_KEYS="$(LC_ALL=C awk -v b="$ssd_bytes" -v pct="$SOAK_MIXED_DURABLE_PCT" -v r="$rec_bytes" \
            'BEGIN { printf "%d", int((b * (100.0 - pct + 40.0) / 100.0) / r) }')"
        MIXED_MAX_KEYS=$((MIXED_DURABLE_KEYS + MIXED_CACHE_KEYS + 1000))

        DURABLE_FILL_KEYS="$(LC_ALL=C awk -v b="$ssd_bytes" -v pct="$SOAK_DURABLE_FILL_PCT" -v r="$rec_bytes" \
            'BEGIN { printf "%d", int((b * pct / 100.0) / r) }')"
        DURABLE_MAX_KEYS=$((DURABLE_FILL_KEYS + DURABLE_FILL_KEYS / 10 + 1000))

        # Check disk space before formatting: two stores + compact record + 1 GiB headroom.
        local rec_disk_bytes=$((MIXED_DURABLE_KEYS * 4 + 1024))
        local need_bytes=$((2 * (ssd_bytes + 1048576) + rec_disk_bytes + 1073741824))
        local free_bytes
        free_bytes="$(df -PB1 "$SOAK_DIR" | awk 'NR == 2 { print $4 }')"
        echo "soak: dir=$SOAK_DIR shard_gb=$SOAK_SHARD_GB ssd_segs=$ssd_segs ram_gb=$SOAK_RAM_GB" \
            "mixed_s=$MIXED_TARGET_S durable_s=$DURABLE_TARGET_S sample_s=$SOAK_SAMPLE_S" \
            "mixed_durable_keys=$MIXED_DURABLE_KEYS mixed_cache_keys=$MIXED_CACHE_KEYS" \
            "durable_fill_keys=$DURABLE_FILL_KEYS verify_keys=$SOAK_VERIFY_KEYS" \
            "need_bytes=$need_bytes free_bytes=$free_bytes"
        if [[ ! "$free_bytes" =~ ^[0-9]+$ ]] || ((free_bytes < need_bytes)); then
            echo "SOAK=INCONCLUSIVE reason=disk_too_small need_bytes=$need_bytes free_bytes=$free_bytes dir=$SOAK_DIR"
            exit 3
        fi

        PHASE="mixed_init"
        MIXED_ELAPSED_S=0
        DURABLE_ELAPSED_S=0
        MIXED_ELAPSED_MS=0
        DURABLE_ELAPSED_MS=0
        MIXED_SERVER_PID=""
        MIXED_PORT=""
        DURABLE_SERVER_PID=""
        DURABLE_PORT=""
        MIXED_FATAL_ABORT=0
        DURABLE_FATAL_ABORT=0
        echo "$CSV_HEADER" >"$CSV_FILE"
        save_state
    fi

    local bin_dir="${BENCH_BIN_DIR:-$ROOT/target/release}"
    if [[ -z "${BENCH_BIN_DIR:-}" ]]; then
        cargo build --release -q -p emberkv-server -p emberkv-bench
    fi
    SERVER_BIN="$bin_dir/emberkv-server"
    BENCH_BIN="$bin_dir/emberkv-bench"

    # --- Phase 1a: format mixed store ---
    if [[ "$PHASE" == "mixed_init" ]]; then
        if [[ ! -f "$SOAK_DIR/mixed-store/shard-000.dat" ]]; then
            "$SERVER_BIN" format --dir "$SOAK_DIR/mixed-store" --shards 1 \
                --shard-gb "$SOAK_SHARD_GB" --max-keys "$MIXED_MAX_KEYS" >/dev/null
        fi
        ensure_server_running mixed
        PHASE="mixed_fill"
        save_state
    fi

    # --- Phase 1b: load 40% durable (recorded) and warm cache to SSD ---
    if [[ "$PHASE" == "mixed_fill" ]]; then
        ensure_server_running mixed
        run_bench fill --port "$MIXED_PORT" --keys "$MIXED_DURABLE_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class durable --record "$RECORD_FILE" --record-seed "$SOAK_SEED" >/dev/null ||
            fail_run "the recorded durable fill failed"

        # Load cache keys and run a brief GET pass so freq >= 1 records spill
        # from RAM into SSD cache streams before elapsed_s=0.
        run_bench fill --port "$MIXED_PORT" --keys "$MIXED_CACHE_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class cache >/dev/null || fail_run "the cache fill failed"

        run_bench mix --port "$MIXED_PORT" --keys "$MIXED_CACHE_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class cache --get-pct 80 --ops "$MIXED_CACHE_KEYS" \
            --conns "$SOAK_CONNS" --zipf 0 --allow-err-full \
            --seed "$SOAK_SEED" >/dev/null || fail_run "the cache warm-up failed"

        sample_server mixed 0 "$MIXED_SERVER_PID" "$MIXED_PORT" "$SOAK_DIR/mixed-server.log" 0
        PHASE="mixed_running"
        save_state
    fi

    # --- Phase 1c: mixed workload sampled every SOAK_SAMPLE_S seconds ---
    if [[ "$PHASE" == "mixed_running" ]]; then
        ensure_server_running mixed
        while ((MIXED_ELAPSED_MS < MIXED_TARGET_S * 1000)); do
            run_slice mixed "$((MIXED_TARGET_S * 1000 - MIXED_ELAPSED_MS))" \
                --port "$MIXED_PORT" \
                --keys "$MIXED_DURABLE_KEYS" --cache-keys "$MIXED_CACHE_KEYS" \
                --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
                --durable-pct "$SOAK_MIXED_OP_DURABLE_PCT" \
                --get-pct "$SOAK_MIXED_GET_PCT" \
                --ttl "$SOAK_CACHE_TTL" \
                --conns "$SOAK_CONNS" --zipf 0.99 \
                --record "$RECORD_FILE" --allow-err-full \
                --seed $((SOAK_SEED + MIXED_ELAPSED_S))

            MIXED_ELAPSED_MS=$((MIXED_ELAPSED_MS + SLICE_MS))
            MIXED_ELAPSED_S=$((MIXED_ELAPSED_MS / 1000))
            sample_server mixed "$MIXED_ELAPSED_S" "$MIXED_SERVER_PID" "$MIXED_PORT" \
                "$SOAK_DIR/mixed-server.log" "$SLICE_CORRUPT"
            save_state

            if [[ -n "$SLICE_FAILURE" ]]; then
                fail_run "$SLICE_FAILURE"
            fi
            if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
                MIXED_FATAL_ABORT=1
                fail_run "mixed server unhealthy (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
            fi
        done
        PHASE="mixed_verify"
        save_state
    fi

    # --- Phase 2: kill -9, restart, verify sample of durable keys ---
    if [[ "$PHASE" == "mixed_verify" ]]; then
        kill9_pid "$MIXED_SERVER_PID"
        MIXED_SERVER_PID=""
        MIXED_PORT=""
        save_state

        start_server_for_dir "$SOAK_DIR/mixed-store" "$SOAK_DIR/mixed-server.log" ||
            fail_run "the server did not come back after kill -9"
        MIXED_SERVER_PID="$STARTED_PID"
        MIXED_PORT="$STARTED_PORT"
        save_state

        local verify_rc=0
        run_bench verify --port "$MIXED_PORT" --record "$RECORD_FILE" \
            --sample "$SOAK_VERIFY_KEYS" --seed "$SOAK_SEED" \
            >"$VERIFY_FILE" 2>"$SOAK_DIR/verify.err" || verify_rc=$?
        echo "verify_exit_code=$verify_rc" >>"$VERIFY_FILE"

        if ((verify_rc != 0)); then
            fail_run "verify after kill -9 failed (exit $verify_rc): $(tail -n 1 "$SOAK_DIR/verify.err")"
        fi

        stop_pid_graceful "$MIXED_SERVER_PID"
        MIXED_SERVER_PID=""
        MIXED_PORT=""
        PHASE="durable_init"
        save_state
    fi

    # --- Phase 3a: fresh store, 75% durable fill ---
    if [[ "$PHASE" == "durable_init" ]]; then
        if [[ ! -f "$SOAK_DIR/durable-store/shard-000.dat" ]]; then
            "$SERVER_BIN" format --dir "$SOAK_DIR/durable-store" --shards 1 \
                --shard-gb "$SOAK_SHARD_GB" --max-keys "$DURABLE_MAX_KEYS" >/dev/null
        fi
        ensure_server_running durable
        run_bench fill --port "$DURABLE_PORT" --keys "$DURABLE_FILL_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class durable >"$SOAK_DIR/durable-fill.out" 2>"$SOAK_DIR/durable-fill.err" ||
            fail_run "durable-only fill failed: $(tail -n 1 "$SOAK_DIR/durable-fill.err")"
        if [[ "$(counter filled "$SOAK_DIR/durable-fill.out")" != "$DURABLE_FILL_KEYS" ]]; then
            fail_run "durable-only fill did not store $DURABLE_FILL_KEYS keys"
        fi
        sample_server durable 0 "$DURABLE_SERVER_PID" "$DURABLE_PORT" "$SOAK_DIR/durable-server.log" 0
        PHASE="durable_running"
        save_state
    fi

    # --- Phase 3b: durable-only workload sampled every SOAK_SAMPLE_S seconds ---
    if [[ "$PHASE" == "durable_running" ]]; then
        ensure_server_running durable
        while ((DURABLE_ELAPSED_MS < DURABLE_TARGET_S * 1000)); do
            run_slice durable "$((DURABLE_TARGET_S * 1000 - DURABLE_ELAPSED_MS))" \
                --port "$DURABLE_PORT" \
                --keys "$DURABLE_FILL_KEYS" \
                --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
                --class durable --get-pct 50 \
                --conns "$SOAK_CONNS" --zipf 0.99 \
                --allow-err-full \
                --seed $((SOAK_SEED + 1000000 + DURABLE_ELAPSED_S))

            DURABLE_ELAPSED_MS=$((DURABLE_ELAPSED_MS + SLICE_MS))
            DURABLE_ELAPSED_S=$((DURABLE_ELAPSED_MS / 1000))
            sample_server durable "$DURABLE_ELAPSED_S" "$DURABLE_SERVER_PID" "$DURABLE_PORT" \
                "$SOAK_DIR/durable-server.log" "$SLICE_CORRUPT"
            save_state

            if [[ -n "$SLICE_FAILURE" ]]; then
                fail_run "$SLICE_FAILURE"
            fi
            if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
                DURABLE_FATAL_ABORT=1
                fail_run "durable server unhealthy (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
            fi
        done

        stop_pid_graceful "$DURABLE_SERVER_PID"
        DURABLE_SERVER_PID=""
        DURABLE_PORT=""
        PHASE="done"
        save_state
    fi

    echo "soak: complete dir=$SOAK_DIR csv=$CSV_FILE verify=$VERIFY_FILE"
}

soak_check() {
    if (($# < 1)); then
        echo "usage: scripts/soak.sh check <csv_or_dir> [options]" >&2
        exit 2
    fi
    local target="$1"
    shift

    local mixed_hours="24"
    local durable_hours="2"
    local mixed_min_s=""
    local durable_min_s=""
    local rss_base_s=""
    local full_ssd_window_s=""
    local verify_file=""
    local max_gap_s="3600"
    local min_verify_keys="1000000"
    local custom_mixed_hours=0

    while (($# > 0)); do
        case "$1" in
        --mixed-hours)
            shift
            mixed_hours="${1:?--mixed-hours needs a value}"
            custom_mixed_hours=1
            ;;
        --durable-hours)
            shift
            durable_hours="${1:?--durable-hours needs a value}"
            ;;
        --mixed-min-s)
            shift
            mixed_min_s="${1:?--mixed-min-s needs a value}"
            custom_mixed_hours=1
            ;;
        --durable-min-s)
            shift
            durable_min_s="${1:?--durable-min-s needs a value}"
            ;;
        --rss-base-s)
            shift
            rss_base_s="${1:?--rss-base-s needs a value}"
            ;;
        --full-ssd-window-s)
            shift
            full_ssd_window_s="${1:?--full-ssd-window-s needs a value}"
            ;;
        --verify)
            shift
            verify_file="${1:?--verify needs a value}"
            ;;
        --max-gap-s)
            shift
            max_gap_s="${1:?--max-gap-s needs a value}"
            ;;
        --min-verify-keys)
            shift
            min_verify_keys="${1:?--min-verify-keys needs a value}"
            ;;
        *)
            echo "soak check: unknown option '$1'" >&2
            exit 2
            ;;
        esac
        shift
    done

    local csv_path="$target" need_verify=0 run_phase=""
    if [[ -d "$target" ]]; then
        need_verify=1
        if [[ -f "$target/state.env" ]]; then
            run_phase="$(awk -F"'" '$1 == "PHASE=" { print $2 }' "$target/state.env")"
        fi
        csv_path="$target/soak.csv"
        if [[ -z "$verify_file" && -f "$target/verify.txt" ]]; then
            verify_file="$target/verify.txt"
        fi
    fi
    if [[ ! -f "$csv_path" ]]; then
        echo "soak check: CSV file not found: $csv_path" >&2
        exit 2
    fi

    if [[ -z "$mixed_min_s" ]]; then
        mixed_min_s="$(LC_ALL=C awk -v h="$mixed_hours" 'BEGIN { printf "%d", int(h * 3600 + 0.5) }')"
    fi
    if [[ -z "$durable_min_s" ]]; then
        durable_min_s="$(LC_ALL=C awk -v h="$durable_hours" 'BEGIN { printf "%d", int(h * 3600 + 0.5) }')"
    fi
    if [[ -z "$rss_base_s" ]]; then
        if ((custom_mixed_hours == 0)); then
            rss_base_s=7200
        else
            rss_base_s=$((mixed_min_s / 12))
        fi
    fi
    if [[ -z "$full_ssd_window_s" ]]; then
        if ((custom_mixed_hours == 0)); then
            full_ssd_window_s=43200
        else
            full_ssd_window_s=$((mixed_min_s / 2))
        fi
    fi

    local awk_rc=0
    LC_ALL=C awk -F, \
        -v mixed_min_s="$mixed_min_s" \
        -v durable_min_s="$durable_min_s" \
        -v rss_base_s="$rss_base_s" \
        -v window_s="$full_ssd_window_s" \
        -v verify_file="$verify_file" \
        -v max_gap_s="$max_gap_s" \
        -v need_verify="$need_verify" \
        -v run_phase="$run_phase" \
        -v min_verify_keys="$min_verify_keys" '
    function is_uint(s) {
        return (s ~ /^[0-9]+$/)
    }
    function add_fail(name, detail) {
        fails[++nfail] = name
        fail_msg[nfail] = detail
    }
    NR == 1 {
        for (i = 1; i <= NF; i++) col[$i] = i
        req[1]="phase"; req[2]="elapsed_s"; req[3]="alive"; req[4]="fatal"
        req[5]="rss_kb"; req[6]="segs_free"; req[7]="segs_pending"
        req[8]="full_ssd"; req[9]="cache_segs"; req[10]="err_corrupt"
        for (k = 1; k <= 10; k++) {
            if (!(req[k] in col)) {
                add_fail("csv_format", "missing column " req[k])
            }
        }
        next
    }
    NF == 0 { next }
    /^#FAILED/ {
        failed_lines++
        if (first_failed == "") first_failed = substr($0, 9)
        next
    }
    /^#RESTART/ {
        restarts++
        if ($0 ~ /phase=mixed/) m_restart[m_n + 1] = 1
        else d_restart[d_n + 1] = 1
        next
    }
    {
        rows++
        p = $(col["phase"])
        e = $(col["elapsed_s"])
        al = $(col["alive"])
        fa = $(col["fatal"])
        rss = $(col["rss_kb"])
        fs = $(col["full_ssd"])
        cs = $(col["cache_segs"])
        ec = $(col["err_corrupt"])

        if (!is_uint(e)) {
            bad_rows++
            next
        }
        e += 0

        if (al != "1") {
            dead_samples++
            if (first_dead == "") first_dead = p "@" e "s"
        }
        if (fa != "0") {
            fatal_samples++
            if (first_fatal == "") first_fatal = p "@" e "s"
        }
        if (is_uint(ec)) {
            ec += 0
            if (ec > max_err_corrupt) max_err_corrupt = ec
            if (ec > 0 && first_corrupt == "") first_corrupt = p "@" e "s(err_corrupt=" ec ")"
        } else if (al == "1") {
            corrupt_non_num++
        }

        if (p == "mixed") {
            m_n++
            m_e[m_n] = e
            m_rss[m_n] = rss
            m_fs[m_n] = fs
            m_cs[m_n] = cs
            if (m_n == 1 || e > m_max_e) m_max_e = e
        } else if (p == "durable") {
            d_n++
            d_e[d_n] = e
            d_fs[d_n] = fs
            if (d_n == 1 || e > d_max_e) d_max_e = e
        }
    }
    END {
        if (rows == 0 || bad_rows > 0) {
            add_fail("csv_format", "rows=" rows " bad_rows=" bad_rows)
        }
        if (failed_lines > 0) {
            add_fail("run_failed", first_failed)
        }
        if (run_phase != "" && run_phase != "done") {
            add_fail("run_incomplete", "phase=" run_phase)
        }
        if (need_verify == 1 && verify_file == "") {
            add_fail("verify_missing", "no verify.txt in the run directory")
        }
        for (i = 2; i <= m_n; i++) {
            if (m_e[i] - m_e[i - 1] > max_gap) max_gap = m_e[i] - m_e[i - 1]
        }
        for (i = 2; i <= d_n; i++) {
            if (d_e[i] - d_e[i - 1] > max_gap) max_gap = d_e[i] - d_e[i - 1]
        }
        if ((m_n > 0 && m_e[1] > max_gap_s + 0) || max_gap > max_gap_s + 0) {
            add_fail("samples_gap", "largest_gap_s=" max_gap + 0 " limit_s=" max_gap_s)
        }
        if (dead_samples > 0) {
            add_fail("server_alive", "dead_samples=" dead_samples " first=" first_dead)
        }
        if (fatal_samples > 0) {
            add_fail("no_fatal", "fatal_samples=" fatal_samples " first=" first_fatal)
        }
        if (max_err_corrupt > 0 || corrupt_non_num > 0) {
            add_fail("no_err_corrupt", "max_err_corrupt=" max_err_corrupt " non_numeric=" corrupt_non_num " first=" first_corrupt)
        }

        rss_base = -1; rss_end = -1; rss_ratio = "na"
        m_win_first_fs = -1; m_win_max_fs = -1; m_win_inc = 0
        m_min_cs = -1; m_empty_cs_at = ""

        if (m_n == 0) {
            add_fail("mixed_phase_missing", "no mixed rows found")
        } else {
            if (m_max_e < mixed_min_s) {
                add_fail("mixed_duration", "max_elapsed_s=" m_max_e " required>=" mixed_min_s)
            }
            for (i = 1; i <= m_n; i++) {
                if (rss_base < 0 && m_e[i] >= rss_base_s && is_uint(m_rss[i]) && (m_rss[i] + 0) > 0) {
                    rss_base = m_rss[i] + 0
                    rss_base_e = m_e[i]
                }
                if (is_uint(m_rss[i]) && (m_rss[i] + 0) > 0) {
                    rss_end = m_rss[i] + 0
                    rss_end_e = m_e[i]
                }
            }
            # The baseline is the sample near base_s, and the end a later one.
            if (rss_base <= 0 || rss_end <= 0 || rss_end_e <= rss_base_e ||
                rss_base_e > rss_base_s * 1.5 + 60) {
                add_fail("rss_baseline_missing", "rss_base=" rss_base " rss_end=" rss_end " base_s=" rss_base_s " sample_s=" rss_base_e)
            } else {
                rss_ratio = sprintf("%.4f", rss_end / rss_base)
                if (rss_end * 100 > rss_base * 105) {
                    add_fail("rss_growth", "rss_base_kb=" rss_base " rss_end_kb=" rss_end " ratio=" rss_ratio " limit=1.0500")
                }
            }

            win_start = m_max_e - window_s
            prev_fs = -1
            for (i = 1; i <= m_n; i++) {
                if (m_e[i] < win_start) continue
                win_n++
                # A restarted server counts from 0 again.
                if (i in m_restart) prev_fs = 0
                if (is_uint(m_fs[i])) {
                    v = m_fs[i] + 0
                    if (m_win_first_fs < 0) m_win_first_fs = v
                    if (v > m_win_max_fs) m_win_max_fs = v
                    if (prev_fs >= 0 && (v > prev_fs || (v < prev_fs && v > 0))) m_win_inc++
                    prev_fs = v
                } else {
                    m_win_inc++
                }
                if (is_uint(m_cs[i])) {
                    cv = m_cs[i] + 0
                    if (m_min_cs < 0 || cv < m_min_cs) m_min_cs = cv
                    if (cv <= 0 && m_empty_cs_at == "") m_empty_cs_at = m_e[i] "s"
                } else {
                    if (m_empty_cs_at == "") m_empty_cs_at = m_e[i] "s(non-numeric)"
                }
            }
            if (win_n < 2) {
                add_fail("mixed_samples_insufficient", "samples_in_window=" win_n + 0 " required>=2")
            }
            if (m_win_first_fs < 0 || m_win_max_fs > m_win_first_fs || m_win_inc > 0) {
                add_fail("mixed_full_ssd_increased", "window_start_s=" win_start " first=" m_win_first_fs " max=" m_win_max_fs " increases=" m_win_inc)
            }
            if (m_min_cs <= 0 || m_empty_cs_at != "") {
                add_fail("cache_segs_empty", "window_start_s=" win_start " min_cache_segs=" m_min_cs " first_empty=" m_empty_cs_at)
            }
        }

        d_first_fs = -1; d_max_fs = -1; d_inc = 0
        if (d_n == 0) {
            add_fail("durable_phase_missing", "no durable rows found")
        } else {
            if (d_max_e < durable_min_s) {
                add_fail("durable_duration", "max_elapsed_s=" d_max_e " required>=" durable_min_s)
            }
            prev_df = -1
            for (i = 1; i <= d_n; i++) {
                if (i in d_restart) prev_df = 0
                if (is_uint(d_fs[i])) {
                    v = d_fs[i] + 0
                    if (d_first_fs < 0) d_first_fs = v
                    if (v > d_max_fs) d_max_fs = v
                    if (prev_df >= 0 && (v > prev_df || (v < prev_df && v > 0))) d_inc++
                    prev_df = v
                } else {
                    d_inc++
                }
            }
            if (d_n < 2) {
                add_fail("durable_samples_insufficient", "durable_samples=" d_n " required>=2")
            } else if (d_first_fs < 0 || d_max_fs > d_first_fs || d_inc > 0) {
                add_fail("durable_full_ssd_increased", "first=" d_first_fs " max=" d_max_fs " increases=" d_inc)
            }
        }

        if (verify_file != "") {
            v_checked = -1; v_lost = -1; v_old = -1; v_wrong = -1; v_corrupt = -1; v_errors = -1
            while ((getline line < verify_file) > 0) {
                split(line, kv, "=")
                if (kv[1] == "checked") v_checked = kv[2] + 0
                else if (kv[1] == "lost") v_lost = kv[2] + 0
                else if (kv[1] == "old") v_old = kv[2] + 0
                else if (kv[1] == "wrong") v_wrong = kv[2] + 0
                else if (kv[1] == "corrupt") v_corrupt = kv[2] + 0
                else if (kv[1] == "errors") v_errors = kv[2] + 0
                else if (kv[1] == "verify_exit_code" && kv[2] + 0 != 0) add_fail("verify_exit_code", "code=" kv[2])
            }
            close(verify_file)
            if (v_checked < 0) {
                add_fail("verify_missing", "could not read checked count from " verify_file)
            } else {
                if (v_checked < min_verify_keys) add_fail("verify_sample_size", "checked=" v_checked " required>=" min_verify_keys)
                if (v_lost != 0) add_fail("verify_lost", "lost=" v_lost)
                if (v_old != 0) add_fail("verify_old", "old=" v_old)
                if (v_wrong != 0) add_fail("verify_wrong", "wrong=" v_wrong)
                if (v_corrupt != 0) add_fail("verify_corrupt", "corrupt=" v_corrupt)
                if (v_errors != 0) add_fail("verify_errors", "errors=" v_errors)
            }
        }

        printf "mixed_samples=%d mixed_elapsed_s=%d rss_base_kb=%d rss_end_kb=%d rss_ratio=%s\n", m_n + 0, m_max_e + 0, rss_base, rss_end, rss_ratio
        printf "mixed_full_ssd_window_delta=%d mixed_min_cache_segs=%d\n", (m_win_first_fs >= 0 && m_win_max_fs >= 0 ? m_win_max_fs - m_win_first_fs : -1), m_min_cs
        printf "durable_samples=%d durable_elapsed_s=%d durable_full_ssd_delta=%d\n", d_n + 0, d_max_e + 0, (d_first_fs >= 0 && d_max_fs >= 0 ? d_max_fs - d_first_fs : -1)
        printf "restarts=%d verify=%s\n", restarts + 0, (verify_file != "" ? "checked" : "NOT_CHECKED")
        printf "dead_samples=%d fatal_samples=%d max_err_corrupt=%d\n", dead_samples + 0, fatal_samples + 0, max_err_corrupt + 0

        if (nfail > 0) {
            names = ""
            for (i = 1; i <= nfail; i++) {
                printf "FAIL: %s %s\n", fails[i], fail_msg[i]
                names = (i == 1 ? fails[i] : names "," fails[i])
            }
            printf "SOAK CHECK FAIL (%d failed: %s)\n", nfail, names
            exit 1
        }
        print "SOAK CHECK PASS"
    }' "$csv_path" || awk_rc=$?
    exit "$awk_rc"
}

soak_status() {
    local dir_arg=""
    while (($# > 0)); do
        case "$1" in
        --dir)
            shift
            dir_arg="${1:?--dir needs a value}"
            ;;
        *)
            echo "soak status: unknown argument '$1'" >&2
            exit 2
            ;;
        esac
        shift
    done
    local dir="${dir_arg:-${SOAK_DIR:-$ROOT/target/soak-run}}"
    if [[ ! -f "$dir/state.env" ]]; then
        echo "soak status: no run state in $dir"
        exit 1
    fi
    cat "$dir/state.env"
    if [[ -f "$dir/soak.csv" ]]; then
        echo "csv_rows=$(($(wc -l <"$dir/soak.csv") - 1))"
    fi
}

soak_stop() {
    local dir_arg=""
    while (($# > 0)); do
        case "$1" in
        --dir)
            shift
            dir_arg="${1:?--dir needs a value}"
            ;;
        *)
            echo "soak stop: unknown argument '$1'" >&2
            exit 2
            ;;
        esac
        shift
    done
    local dir="${dir_arg:-${SOAK_DIR:-$ROOT/target/soak-run}}"
    if [[ ! -f "$dir/state.env" ]]; then
        echo "soak stop: no run state in $dir" >&2
        exit 1
    fi
    STATE_FILE="$dir/state.env"
    # Interrupt a running soak.sh first: stopping the servers under it would
    # make its load fail, and the run with it.
    local runner=""
    if [[ -f "$dir/soak.pid" ]]; then
        runner="$(cat "$dir/soak.pid" 2>/dev/null || true)"
    fi
    if [[ "$runner" =~ ^[0-9]+$ ]] &&
        tr '\0' '\n' <"/proc/$runner/cmdline" 2>/dev/null | grep -q 'soak\.sh$'; then
        kill -TERM "$runner" 2>/dev/null || true
        while kill -0 "$runner" 2>/dev/null; do
            sleep 0.05
        done
    fi
    # shellcheck disable=SC1090
    source "$STATE_FILE"
    MIXED_ELAPSED_MS="${MIXED_ELAPSED_MS:-0}"
    DURABLE_ELAPSED_MS="${DURABLE_ELAPSED_MS:-0}"
    stop_pid_graceful "${MIXED_SERVER_PID:-}"
    stop_pid_graceful "${DURABLE_SERVER_PID:-}"
    MIXED_SERVER_PID=""
    DURABLE_SERVER_PID=""
    save_state
    echo "soak stop: stopped servers recorded in $dir"
}

case "${1:-}" in
run)
    shift
    soak_run "$@"
    ;;
check)
    shift
    soak_check "$@"
    ;;
status)
    shift
    soak_status "$@"
    ;;
stop)
    shift
    soak_stop "$@"
    ;;
*)
    echo "usage: scripts/soak.sh run|check|status|stop ..." >&2
    exit 2
    ;;
esac

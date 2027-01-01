#!/usr/bin/env bash
# Long-running soak harness and CSV evaluator (docs/stages/stage-7.md, T-7.6
# acceptance 4 and 5).
#
# Subcommands:
#   scripts/soak.sh run [--dir <dir>]
#       A slice, a fill or the verification that fails (lost, old or wrong value,
#       connection error, dead server) ends the run as failed: the CSV gets a
#       "#FAILED" line, "check" fails on it, and the run cannot be resumed.
#       The run also stops at once, with "early stop: <reason>" in the CSV, on
#       ERR_FULL (first occurrence in durable or in the steady-state tail of
#       mixed, or consecutive slices earlier in mixed), a server err_corrupt or
#       err_read, empty mixed cache_segs, sustained RSS growth, a nearly full
#       disk, or a hung load slice (see the variables below).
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
#       optionally a verify.txt against acceptance 5), naming every
#       threshold that fails. Exits 0 on PASS, 1 on FAIL, 2 on usage error.
#       Options:
#         --mixed-hours <H>       minimum mixed duration in hours (default 24)
#         --durable-hours <H>     minimum durable-only duration in hours (default 2)
#         --mixed-min-s <S>       override minimum mixed elapsed seconds
#         --durable-min-s <S>     override minimum durable elapsed seconds
#         --rss-base-s <S>        hour-2 RSS baseline time in seconds (default 7200)
#         --full-ssd-window-s <S> trailing steady-state window in seconds (default 43200)
#         --verify <file>         also check verify.txt, including verify_exit_code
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
#   SOAK_STOP_TIMEOUT_S       graceful SIGTERM shutdown timeout in seconds (default 300)
#   SOAK_STATS_TIMEOUT_S      STATS poll timeout in seconds (default 60)
#   SOAK_ALLOW_BUFFERED       1 to pass --allow-buffered to emberkv-server (default 0)
#   SOAK_MIN_FREE_MB          stop the run when SOAK_DIR has less free space (default 1024)
#   SOAK_ABORT_FULL_SSD       1 (default) stops on ERR_FULL (immediately in durable and
#                             in the mixed steady-state window; after consecutive slices
#                             earlier in mixed); 0 leaves it to "check"
#   SOAK_FULL_SSD_EARLY_SLICES consecutive ERR_FULL slices before early stop outside the
#                             mixed steady-state window (default 3)
#   SOAK_RSS_BASE_S           RSS baseline time of the early stop (default 7200, or a
#                             twelfth of the mixed phase if that is shorter)
#   SOAK_RSS_STOP_PCT         early-stop RSS threshold above baseline in percent
#                             (default 15; "check" still enforces 5%)
#   SOAK_RSS_STOP_SAMPLES     stop after this many samples in a row with the server RSS
#                             above SOAK_RSS_STOP_PCT% over baseline (default 30)
#   SOAK_SLICE_GRACE_S        a load slice that runs this much longer than asked is
#                             hung and fails the run (default 600)
#   SOAK_SETUP_TIMEOUT_S     timeout for each fill, warm-up or verification (default 7200)
#   BENCH_BIN_DIR             directory with prebuilt binaries (unset -> cargo build --release)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

CSV_HEADER="timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count"

ACTIVE_BENCH_PID=""
OWN_PID_FILE=""
IN_KILL9=0
PENDING_SIG=""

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

# True while process $1 runs (a zombie has ended).
is_running() {
    local stat
    { read -r stat <"/proc/$1/stat"; } 2>/dev/null || return 1
    stat="${stat##*) }"
    [[ "${stat%% *}" != "Z" ]]
}

# True if server log $1 contains a fatal error or panic.
server_log_has_fatal() {
    local log_file="$1"
    [[ -f "$log_file" ]] && grep -Eqi '(^|[^a-z])(fatal|panicked)([^a-z]|$)' "$log_file"
}

# The load generator and the servers run in their own sessions (setsid), so a
# signal from the terminal reaches only this script, which then sends the
# generator one TERM: it saves its record and exits. (A second signal would
# make it exit without saving.)
on_signal() {
    local sig="$1"
    if ((IN_KILL9)); then
        PENDING_SIG="$sig"
        return 0
    fi
    trap '' INT TERM HUP
    trap - EXIT
    stop_active_bench
    sample_and_stop_server
    cleanup_exit
    echo "soak: interrupted by SIG$sig; progress saved in $SOAK_DIR" >&2
    exit 143
}

# Below 32768, where Linux starts to give ports to outgoing connections: one of those on
# the chosen port makes the listen fail.
free_port() {
    local port
    for port in $(shuf -i 20000-32000 -n 60); do
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
            echo "$port"
            return 0
        fi
    done
    echo "soak: no free TCP port found" >&2
    return 1
}

# One last sample of the running phase, so that what the server counted since
# the previous one (full_ssd) is not lost with it, then stops the server and
# verifies its shutdown exit status and log.
sample_and_stop_server() {
    case "${PHASE:-}" in
    mixed_running)
        if is_soak_server mixed "${MIXED_SERVER_PID:-}" "${MIXED_SERVER_START:-}"; then
            sample_server mixed "$MIXED_ELAPSED_S" "$MIXED_SERVER_PID" "${MIXED_SERVER_START:-}" "$MIXED_PORT" \
                "$SOAK_DIR/mixed-server.log"
            if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
                fail_run "mixed server unhealthy on interrupt (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
            fi
        fi
        ;;
    durable_running)
        if is_soak_server durable "${DURABLE_SERVER_PID:-}" "${DURABLE_SERVER_START:-}"; then
            sample_server durable "$DURABLE_ELAPSED_S" "$DURABLE_SERVER_PID" "${DURABLE_SERVER_START:-}" "$DURABLE_PORT" \
                "$SOAK_DIR/durable-server.log"
            if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
                fail_run "durable server unhealthy on interrupt (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
            fi
        fi
        ;;
    esac
    if [[ -n "${MIXED_SERVER_PID:-}" ]]; then
        stop_and_check_server mixed "$MIXED_SERVER_PID" "${MIXED_SERVER_START:-}" "$SOAK_DIR/mixed-server.log" "${MIXED_SERVER_OWNED:-0}"
        MIXED_SERVER_PID=""
        MIXED_SERVER_START=""
        MIXED_PORT=""
        MIXED_SERVER_OWNED=0
    fi
    if [[ -n "${DURABLE_SERVER_PID:-}" ]]; then
        stop_and_check_server durable "$DURABLE_SERVER_PID" "${DURABLE_SERVER_START:-}" "$SOAK_DIR/durable-server.log" "${DURABLE_SERVER_OWNED:-0}"
        DURABLE_SERVER_PID=""
        DURABLE_SERVER_START=""
        DURABLE_PORT=""
        DURABLE_SERVER_OWNED=0
    fi
    if [[ -n "${STATE_FILE:-}" && -f "${STATE_FILE:-}" ]]; then
        save_state
    fi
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
    local m_pid="${MIXED_SERVER_PID:-}" m_start="${MIXED_SERVER_START:-}"
    local d_pid="${DURABLE_SERVER_PID:-}" d_start="${DURABLE_SERVER_START:-}"
    local m_owned="${MIXED_SERVER_OWNED:-0}" d_owned="${DURABLE_SERVER_OWNED:-0}"
    MIXED_SERVER_PID=""
    MIXED_SERVER_START=""
    DURABLE_SERVER_PID=""
    DURABLE_SERVER_START=""
    MIXED_SERVER_OWNED=0
    DURABLE_SERVER_OWNED=0
    stop_pid_graceful mixed "$m_pid" "$m_start" "$m_owned" || true
    stop_pid_graceful durable "$d_pid" "$d_start" "$d_owned" || true
    PHASE="failed"
    save_state
    echo "SOAK=FAILED reason=$reason" >&2
    exit 1
}

# Returns the last numeric full_ssd of phase $1 in $CSV_FILE, or 0 if none.
last_csv_full_ssd() {
    local phase="$1"
    if [[ ! -f "$CSV_FILE" ]]; then
        echo "0"
        return 0
    fi
    LC_ALL=C awk -F, -v p="$phase" '
        NR == 1 {
            for (i = 1; i <= NF; i++) col[$i] = i
            next
        }
        /^#/ { next }
        ("phase" in col) && ("full_ssd" in col) && $(col["phase"]) == p {
            last = $(col["full_ssd"])
        }
        END {
            if (last ~ /^[0-9]+$/) print last
            else print 0
        }
    ' "$CSV_FILE"
}

# Early stop: what "check" would reject after 24 h ends the run when it is seen.
# $1 = phase, $2 = elapsed seconds now, $3 = 1 when resuming an already-running
# server without #RESTART (0 for fresh or restarted server). A young server has
# touched little of its memory, so the RSS baseline waits WATCH_BASE_S after
# every (re)start.
watch_start() {
    WATCH_PHASE="$1"
    local now_s="$2" resumed_live="${3:-0}"
    WATCH_FULL_PREV=0
    WATCH_FULL_STREAK=0
    SLICE_ERR_FULL=0
    if ((resumed_live)); then
        WATCH_FULL_PREV="$(last_csv_full_ssd "$WATCH_PHASE")"
    fi
    WATCH_RSS_AFTER_S=$((now_s + WATCH_BASE_S))
    WATCH_RSS_BASE=0
    WATCH_RSS_OVER=0
}

# Looks at the last sample in the CSV. With "baseline" as $1 (the sample right
# after the fill of the mixed phase), its full_ssd is the start value: the
# warm-up may meet ERR_FULL.
watch_sample() {
    local mode="${1:-}" row elapsed rss full cache_segs corrupt read_err free_kb
    row="$(tail -n 1 "$CSV_FILE")"
    IFS=, read -r _ _ elapsed _ _ rss _ _ full cache_segs corrupt read_err _ <<<"$row"

    if [[ "$corrupt" != 0 ]]; then
        fail_run "early stop: $WATCH_PHASE server counter err_corrupt=$corrupt at ${elapsed}s"
    fi
    if [[ "$read_err" != 0 ]]; then
        fail_run "early stop: $WATCH_PHASE server counter err_read=$read_err at ${elapsed}s"
    fi
    if [[ "$WATCH_PHASE" == mixed && "$cache_segs" == 0 ]]; then
        fail_run "early stop: mixed cache_segs=0 at ${elapsed}s"
    fi
    if [[ ! "$full" =~ ^[0-9]+$ ]]; then
        fail_run "early stop: $WATCH_PHASE server counter full_ssd=$full at ${elapsed}s"
    fi
    if ((full < WATCH_FULL_PREV)); then
        fail_run "early stop: $WATCH_PHASE full_ssd decreased without restart ($WATCH_FULL_PREV -> $full) at ${elapsed}s"
    fi
    local in_window=0
    if [[ "$WATCH_PHASE" == durable ]]; then
        in_window=1
    elif ((elapsed > WATCH_FULL_WINDOW_START_S)); then
        in_window=1
    fi
    local client_full="${SLICE_ERR_FULL:-0}"
    SLICE_ERR_FULL=0
    if [[ "$mode" != baseline ]]; then
        local saw_full=0 detail=""
        if ((full > WATCH_FULL_PREV)); then
            saw_full=1
            detail="full_ssd $WATCH_FULL_PREV -> $full"
        fi
        if [[ "$client_full" =~ ^[0-9]+$ ]] && ((client_full > 0)); then
            saw_full=1
            detail="${detail:+$detail, }err_full=$client_full"
        fi
        if ((saw_full)); then
            WATCH_FULL_STREAK=$((WATCH_FULL_STREAK + 1))
            echo "soak: WARNING: ERR_FULL in $WATCH_PHASE at ${elapsed}s ($detail)" >&2
            if ((SOAK_ABORT_FULL_SSD && (in_window || WATCH_FULL_STREAK >= SOAK_FULL_SSD_EARLY_SLICES))); then
                fail_run "early stop: ERR_FULL in the $WATCH_PHASE phase: $detail at ${elapsed}s"
            fi
        else
            WATCH_FULL_STREAK=0
        fi
    fi
    WATCH_FULL_PREV="$full"
    if [[ "$WATCH_PHASE" == mixed && "$rss" =~ ^[0-9]+$ ]] && ((elapsed >= WATCH_RSS_AFTER_S && rss > 0)); then
        if ((WATCH_RSS_BASE == 0)); then
            WATCH_RSS_BASE="$rss"
        elif (((rss - WATCH_RSS_BASE) * 100 > WATCH_RSS_BASE * SOAK_RSS_STOP_PCT)); then
            WATCH_RSS_OVER=$((WATCH_RSS_OVER + 1))
            if ((WATCH_RSS_OVER >= SOAK_RSS_STOP_SAMPLES)); then
                fail_run "early stop: server memory grows: rss_kb $WATCH_RSS_BASE -> $rss at ${elapsed}s (over ${SOAK_RSS_STOP_PCT}% for $WATCH_RSS_OVER samples)"
            fi
        else
            WATCH_RSS_OVER=0
        fi
    fi
    free_kb="$(df -Pk "$SOAK_DIR" | awk 'NR == 2 { print $4 }')"
    if [[ "$free_kb" =~ ^[0-9]+$ ]] && ((free_kb < SOAK_MIN_FREE_MB * 1024)); then
        fail_run "early stop: disk nearly full: free_kb=$free_kb in $SOAK_DIR at ${elapsed}s"
    fi
}

# Runs a command of the load generator in the background and waits for it, so
# that a signal to this script can stop it. Returns its exit code.
run_bench() {
    local rc=0
    # timeout forwards the TERM from on_signal to the generator.
    setsid timeout -k 30 "${BENCH_TIMEOUT_S:-${SOAK_SETUP_TIMEOUT_S:-7200}}" "$BENCH_BIN" "$@" &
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
        awk '/^VmRSS:/ { print $2; found=1; exit } END { if (!found) print 0 }' "/proc/$pid/status" 2>/dev/null || echo "0"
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
MIXED_SERVER_START='$MIXED_SERVER_START'
MIXED_PORT='$MIXED_PORT'
DURABLE_SERVER_PID='$DURABLE_SERVER_PID'
DURABLE_SERVER_START='$DURABLE_SERVER_START'
DURABLE_PORT='$DURABLE_PORT'
MIXED_FATAL_ABORT='$MIXED_FATAL_ABORT'
DURABLE_FATAL_ABORT='$DURABLE_FATAL_ABORT'
MIXED_CRASHED='$MIXED_CRASHED'
MIXED_CACHE_SEGS_BASE='${MIXED_CACHE_SEGS_BASE:-0}'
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

# Read process starttime (field 22 of /proc/<pid>/stat).
proc_starttime() {
    local pid="$1" stat=""
    [[ "$pid" =~ ^[0-9]+$ ]] || return 1
    { IFS= read -r stat <"/proc/$pid/stat"; } 2>/dev/null || return 1
    [[ "$stat" == *") "* ]] || return 1
    local tail="${stat##*) }"
    local -a fields
    read -r -a fields <<<"$tail"
    ((${#fields[@]} >= 20)) || return 1
    [[ "${fields[19]}" =~ ^[0-9]+$ ]] || return 1
    printf '%s\n' "${fields[19]}"
}

# Verify that PID $2 is the live emberkv-server of THIS soak directory's
# ($1 = mixed|durable) store with start time $3. When $4 is TERM or KILL,
# open a pidfd, re-verify identity, and send the signal via pidfd_send_signal.
soak_server_op() {
    local which="$1" pid="$2" saved_start="$3" sig_name="${4:-}"
    [[ "$which" == "mixed" || "$which" == "durable" ]] || return 1
    [[ "$pid" =~ ^[0-9]+$ && "$pid" -gt 1 ]] || return 1
    [[ "$saved_start" =~ ^[0-9]+$ ]] || return 1
    [[ -n "${SOAK_DIR:-}" ]] || return 1
    local expected_dir="$SOAK_DIR/${which}-store"
    python3 - "$expected_dir" "$pid" "$saved_start" "$sig_name" <<'PY'
import os
import signal
import sys

expected_dir = os.path.realpath(sys.argv[1])
pid = int(sys.argv[2])
saved_start = sys.argv[3]
sig_name = sys.argv[4]


def matches():
    try:
        with open(f"/proc/{pid}/stat", "rb") as f:
            raw = f.read()
    except OSError:
        return False
    _, sep, tail = raw.rpartition(b") ")
    if not sep:
        return False
    fields = tail.split()
    if len(fields) < 20:
        return False
    state = fields[0].decode("ascii", "replace")
    starttime = fields[19].decode("ascii", "replace")
    if state in ("Z", "X", "x") or starttime != saved_start:
        return False

    try:
        with open(f"/proc/{pid}/comm", "rb") as f:
            comm = f.read().rstrip(b"\n")
    except OSError:
        return False
    if comm != b"emberkv-server":
        return False

    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            parts = f.read().split(b"\x00")
    except OSError:
        return False
    while parts and parts[-1] == b"":
        parts.pop()
    argv = [os.fsdecode(p) for p in parts]
    dirs = []
    i = 0
    while i < len(argv):
        if argv[i] == "--dir" and i + 1 < len(argv):
            dirs.append(argv[i + 1])
            i += 2
        elif argv[i].startswith("--dir="):
            dirs.append(argv[i][6:])
            i += 1
        else:
            i += 1
    if not dirs:
        return False
    return all(os.path.realpath(d) == expected_dir for d in dirs)


if not matches():
    sys.exit(1)

if not sig_name:
    sys.exit(0)

sig = signal.SIGTERM if sig_name == "TERM" else signal.SIGKILL
try:
    pidfd = os.pidfd_open(pid)
except OSError:
    sys.exit(1)

try:
    if not matches():
        sys.exit(1)
    try:
        signal.pidfd_send_signal(pidfd, sig)
    except OSError:
        sys.exit(1)
finally:
    os.close(pidfd)
sys.exit(0)
PY
}

is_soak_server() {
    soak_server_op "$1" "$2" "$3" ""
}

signal_soak_server() {
    soak_server_op "$1" "$2" "$3" "$4"
}

# Stop a server strictly after proving it is THIS soak directory's server
# (full --dir path and start time), wait until it exits, and check its exit
# status when it is a child of this shell ($4 = 1). Sets STOP_FAILURE and
# STOP_EXIT_CODE; returns non-zero if shutdown failed or timed out.
stop_pid_graceful() {
    local which="$1" pid="$2" saved_start="${3:-}" owned="${4:-0}"
    STOP_FAILURE=""
    STOP_EXIT_CODE=0
    [[ -n "$pid" ]] || return 0
    if ((owned)); then
        if ! is_running "$pid"; then
            local rc=0
            wait "$pid" 2>/dev/null || rc=$?
            STOP_EXIT_CODE="$rc"
            STOP_FAILURE="exited unexpectedly before shutdown (exit $rc)"
            return 1
        fi
        if ! signal_soak_server "$which" "$pid" "$saved_start" TERM; then
            STOP_FAILURE="process identity mismatch before SIGTERM (refused to signal pid $pid)"
            return 1
        fi
        local deadline=$((SECONDS + ${SOAK_STOP_TIMEOUT_S:-300}))
        while is_soak_server "$which" "$pid" "$saved_start"; do
            if ((SECONDS >= deadline)); then
                signal_soak_server "$which" "$pid" "$saved_start" KILL || true
                wait "$pid" 2>/dev/null || true
                STOP_EXIT_CODE=137
                STOP_FAILURE="did not exit after SIGTERM within ${SOAK_STOP_TIMEOUT_S:-300}s (killed with SIGKILL)"
                return 1
            fi
            sleep 0.05
        done
        local rc=0
        wait "$pid" 2>/dev/null || rc=$?
        STOP_EXIT_CODE="$rc"
        if ((rc != 0)); then
            STOP_FAILURE="exited with status $rc during shutdown"
            return 1
        fi
        return 0
    fi
    if signal_soak_server "$which" "$pid" "$saved_start" TERM; then
        local deadline=$((SECONDS + ${SOAK_STOP_TIMEOUT_S:-300}))
        while is_soak_server "$which" "$pid" "$saved_start"; do
            if ((SECONDS >= deadline)); then
                signal_soak_server "$which" "$pid" "$saved_start" KILL || true
                STOP_EXIT_CODE=137
                STOP_FAILURE="did not exit after SIGTERM within ${SOAK_STOP_TIMEOUT_S:-300}s (killed with SIGKILL)"
                return 1
            fi
            sleep 0.05
        done
    fi
    return 0
}

# Stop a server gracefully and fail the run if shutdown exited non-zero, timed
# out, or left a fatal/panic entry in the server log.
stop_and_check_server() {
    local which="$1" pid="$2" saved_start="$3" log_file="$4" owned="${5:-0}"
    if ! stop_pid_graceful "$which" "$pid" "$saved_start" "$owned"; then
        if [[ "$which" == "mixed" ]]; then
            MIXED_SERVER_PID=""
            MIXED_SERVER_START=""
            MIXED_PORT=""
            MIXED_SERVER_OWNED=0
        else
            DURABLE_SERVER_PID=""
            DURABLE_SERVER_START=""
            DURABLE_PORT=""
            DURABLE_SERVER_OWNED=0
        fi
        fail_run "$which server failed during shutdown: $STOP_FAILURE"
    fi
    if server_log_has_fatal "$log_file"; then
        if [[ "$which" == "mixed" ]]; then
            MIXED_SERVER_PID=""
            MIXED_SERVER_START=""
            MIXED_PORT=""
            MIXED_SERVER_OWNED=0
        else
            DURABLE_SERVER_PID=""
            DURABLE_SERVER_START=""
            DURABLE_PORT=""
            DURABLE_SERVER_OWNED=0
        fi
        fail_run "$which server logged fatal or panic during shutdown"
    fi
}

# Kill -9 a server strictly after proving it belongs to THIS soak directory
# (full --dir path and start time) and wait until the process is gone.
# Returns non-zero if the verified server was not running so a missing crash is
# never silently skipped and an unrelated process is never signalled.
kill9_pid() {
    local which="$1" pid="$2" saved_start="$3" owned="${4:-0}"
    if ! signal_soak_server "$which" "$pid" "$saved_start" KILL; then
        return 1
    fi
    while is_soak_server "$which" "$pid" "$saved_start"; do
        sleep 0.02
    done
    if ((owned)); then
        wait "$pid" 2>/dev/null || true
    fi
    return 0
}

start_server_for_dir() {
    local which="$1" store_dir="$2" log_file="$3"
    local port
    port="$(free_port)" || return 1
    local flags=()
    if [[ "$SOAK_ALLOW_BUFFERED" == "1" ]]; then
        flags+=(--allow-buffered)
    fi
    nohup setsid "$SERVER_BIN" run --dir "$store_dir" --port "$port" --ram-gb "$SOAK_RAM_GB" \
        "${flags[@]}" >>"$log_file" 2>&1 </dev/null &
    STARTED_PID=$!
    STARTED_START="$(proc_starttime "$STARTED_PID" 2>/dev/null || true)"
    STARTED_PORT="$port"
    if ! wait_server_ready "$STARTED_PID" "$STARTED_PORT" "$log_file"; then
        stop_pid_graceful "$which" "$STARTED_PID" "$STARTED_START" 1 || true
        return 1
    fi
    if [[ -z "$STARTED_START" ]]; then
        STARTED_START="$(proc_starttime "$STARTED_PID" 2>/dev/null || true)"
    fi
    if ! is_soak_server "$which" "$STARTED_PID" "$STARTED_START"; then
        return 1
    fi
}

# Returns the cache_segs value of the last CSV data row for phase $1, or
# "unknown" if no numeric sample exists.
last_csv_cache_segs() {
    local phase="$1"
    if [[ ! -f "$CSV_FILE" ]]; then
        echo "unknown"
        return 0
    fi
    LC_ALL=C awk -F, -v p="$phase" '
        NR == 1 {
            for (i = 1; i <= NF; i++) col[$i] = i
            next
        }
        /^#/ { next }
        ("phase" in col) && ("cache_segs" in col) && $(col["phase"]) == p {
            last = $(col["cache_segs"])
            found = 1
        }
        END {
            if (found && last ~ /^[0-9]+$/) print last
            else print "unknown"
        }
    ' "$CSV_FILE"
}

ensure_server_running() {
    local which="$1"
    local pid start port store_dir log_file
    if [[ "$which" == "mixed" ]]; then
        pid="$MIXED_SERVER_PID"
        start="${MIXED_SERVER_START:-}"
        port="$MIXED_PORT"
        store_dir="$SOAK_DIR/mixed-store"
        log_file="$SOAK_DIR/mixed-server.log"
    else
        pid="$DURABLE_SERVER_PID"
        start="${DURABLE_SERVER_START:-}"
        port="$DURABLE_PORT"
        store_dir="$SOAK_DIR/durable-store"
        log_file="$SOAK_DIR/durable-server.log"
    fi

    SERVER_RESTARTED=0
    if [[ -n "$port" ]] && is_soak_server "$which" "$pid" "$start"; then
        if timeout "${SOAK_STATS_TIMEOUT_S:-60}" "$BENCH_BIN" stats --port "$port" >/dev/null 2>&1; then
            return 0
        fi
    fi

    # A new server has new counters: tell "check" if this phase has samples.
    local restarted=0
    if [[ "$PHASE" == "${which}_running" ]]; then
        if [[ "$which" == "mixed" ]]; then
            if [[ -z "$pid" ]]; then
                MIXED_CACHE_SEGS_BASE="$(last_csv_cache_segs mixed)"
            else
                # An unplanned restart has no guarantee that cached data survived.
                MIXED_CACHE_SEGS_BASE=0
            fi
        fi
        echo "#RESTART phase=$which" >>"$CSV_FILE"
        restarted=1
        SERVER_RESTARTED=1
    fi
    start_server_for_dir "$which" "$store_dir" "$log_file" || fail_run "the $which server did not become ready"
    if [[ "$which" == "mixed" ]]; then
        MIXED_SERVER_PID="$STARTED_PID"
        MIXED_SERVER_START="$STARTED_START"
        MIXED_PORT="$STARTED_PORT"
        MIXED_SERVER_OWNED=1
    else
        DURABLE_SERVER_PID="$STARTED_PID"
        DURABLE_SERVER_START="$STARTED_START"
        DURABLE_PORT="$STARTED_PORT"
        DURABLE_SERVER_OWNED=1
    fi
    save_state
    # Give a resumed server an initial baseline sample right after #RESTART so
    # even a single remaining slice has a baseline RSS and counter reading.
    if ((restarted)); then
        if [[ "$which" == "mixed" ]]; then
            sample_server mixed "$MIXED_ELAPSED_S" "$MIXED_SERVER_PID" "$MIXED_SERVER_START" "$MIXED_PORT" "$log_file"
        else
            sample_server durable "$DURABLE_ELAPSED_S" "$DURABLE_SERVER_PID" "$DURABLE_SERVER_START" "$DURABLE_PORT" "$log_file"
        fi
        if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
            fail_run "$which server unhealthy after restart (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
        fi
    fi
}

# Appends one sample row to $CSV_FILE.
# Args: $1=phase $2=elapsed_s $3=pid $4=saved_start $5=port $6=log_file
sample_server() {
    local phase="$1" elapsed="$2" pid="$3" saved_start="$4" port="$5" log_file="$6"
    local ts alive=0 fatal=0 rss_kb=0
    local segs_free="absent" segs_pending="absent" full_ssd="absent"
    local cache_segs="absent" err_corrupt="absent" err_read="absent"
    local ssd_bytes_c="absent" cseg_exp="absent" cseg_evict="absent" ckpt_count="absent"

    ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    if server_log_has_fatal "$log_file"; then
        fatal=1
    fi

    local tmp_stats="$SOAK_DIR/.stats.tmp.$$"
    if [[ -n "$pid" ]] && is_soak_server "$phase" "$pid" "$saved_start"; then
        rss_kb="$(rss_kb_of_pid "$pid")"
        if timeout "${SOAK_STATS_TIMEOUT_S:-60}" "$BENCH_BIN" stats --port "$port" >"$tmp_stats" 2>/dev/null; then
            alive=1
            segs_free="$(counter segs_free "$tmp_stats")"
            segs_free="${segs_free:-absent}"
            segs_pending="$(counter segs_pending "$tmp_stats")"
            segs_pending="${segs_pending:-absent}"
            full_ssd="$(counter full_ssd "$tmp_stats")"
            full_ssd="${full_ssd:-absent}"
            err_corrupt="$(counter err_corrupt "$tmp_stats")"
            err_corrupt="${err_corrupt:-absent}"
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

            # Direct counter if a future stage adds one; otherwise add counter
            # deltas since server start to the pre-restart base (0 before any
            # restart). Never report 0 when the count cannot be known.
            local direct_cseg
            direct_cseg="$(counter cseg_used "$tmp_stats")"
            if [[ -z "$direct_cseg" ]]; then
                direct_cseg="$(counter cache_segs "$tmp_stats")"
            fi
            local base="0"
            if [[ "$phase" == "mixed" ]]; then
                base="${MIXED_CACHE_SEGS_BASE:-0}"
            fi
            if [[ "$direct_cseg" =~ ^[0-9]+$ ]]; then
                cache_segs="$direct_cseg"
            elif [[ "$base" =~ ^[0-9]+$ && "$ssd_bytes_c" =~ ^[0-9]+$ &&
                "$cseg_exp" =~ ^[0-9]+$ && "$cseg_evict" =~ ^[0-9]+$ ]]; then
                local written=$((ssd_bytes_c / 1048576))
                local freed=$((cseg_exp + cseg_evict))
                local total=$((base + written))
                # Short cache writes make bytes / segment size a lower bound.
                # At zero the bound cannot distinguish empty from occupied.
                if ((total > freed)); then
                    cache_segs=$((total - freed))
                else
                    cache_segs="unknown"
                fi
            else
                cache_segs="unknown"
            fi
            if [[ "$phase" == mixed && "$cache_segs" == unknown && "${SLICE_SSD_CACHE_HIT:-0}" == 1 ]]; then
                cache_segs="ssd_hit"
            fi
        fi
    fi
    rm -f "$tmp_stats"

    echo "$ts,$phase,$elapsed,$alive,$fatal,$rss_kb,$segs_free,$segs_pending,$full_ssd,$cache_segs,$err_corrupt,$err_read,$ssd_bytes_c,$cseg_exp,$cseg_evict,$ckpt_count" >>"$CSV_FILE"
    LAST_SAMPLE_ALIVE="$alive"
    LAST_SAMPLE_FATAL="$fatal"
    SLICE_SSD_CACHE_HIT=0
}

# One slice of load. $1 = phase, $2 = milliseconds the phase still needs; the
# rest are arguments of "emberkv-bench mix". Sets SLICE_MS (the time the
# generator measured, 0 if it gave no result) and SLICE_FAILURE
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
    BENCH_TIMEOUT_S=$((slice + SOAK_SLICE_GRACE_S))
    run_bench mix "$@" --seconds "$slice" --out "$report" >/dev/null 2>"$err" || rc=$?
    BENCH_TIMEOUT_S=""

    SLICE_MS=0
    SLICE_FAILURE=""
    SLICE_ERR_FULL=0
    SLICE_SSD_CACHE_HIT=0
    local elapsed corrupt missed
    if ((rc == 124 || rc == 137)); then
        SLICE_FAILURE="$phase slice hung: no result ${SOAK_SLICE_GRACE_S}s after its ${slice}s"
    elif ((rc != 0)); then
        SLICE_FAILURE="$phase slice failed (exit $rc): $(awk '!/GET misses/ {last=$0} END {print last}' "$err" 2>/dev/null || true)"
    elif [[ ! -f "$report" ]]; then
        SLICE_FAILURE="$phase slice wrote no report"
    else
        # Only [result]: the STATS sections use some of the same names.
        awk '/^\[/ { on = ($0 == "[result]") } on' "$report" >"$report.result"
        elapsed="$(counter elapsed_s "$report.result")"
        corrupt="$(counter err_corrupt "$report.result")"
        missed="$(counter miss_durable "$report.result")"
        local err_full
        err_full="$(counter err_full "$report.result")"
        if [[ ! "$elapsed" =~ ^[0-9]+(\.[0-9]+)?$ || ! "$corrupt" =~ ^[0-9]+$ ||
            ! "$missed" =~ ^[0-9]+$ || ! "$err_full" =~ ^[0-9]+$ ]]; then
            SLICE_FAILURE="$phase slice report lacks valid elapsed_s, err_corrupt, miss_durable or err_full"
        else
            SLICE_MS="$(LC_ALL=C awk -v s="$elapsed" 'BEGIN { printf "%d", s * 1000 }')"
            SLICE_ERR_FULL="$err_full"
            if ((err_full > 0)); then
                local start_ms="$MIXED_ELAPSED_MS"
                [[ "$phase" != durable ]] || start_ms="$DURABLE_ELAPSED_MS"
                printf '#ERR_FULL phase=%s elapsed_s=%s count=%s\n' \
                    "$phase" "$(((start_ms + SLICE_MS) / 1000))" "$err_full" >>"$CSV_FILE"
            fi
            if [[ "$phase" == mixed ]] && awk -F= '
                /^\[/ { section = $0 }
                $1 == "hit_ssd_cache" && $2 ~ /^[0-9]+$/ { hits[section] = $2 + 0 }
                END { exit !(("[stats_before:shard=0]" in hits) &&
                    hits["[stats_after:shard=0]"] > hits["[stats_before:shard=0]"]) }
            ' "$report"; then
                SLICE_SSD_CACHE_HIT=1
            fi
            if [[ "$corrupt" != 0 ]]; then
                SLICE_FAILURE="$phase slice reported err_corrupt=$corrupt"
            elif ((SLICE_MS < slice * 900)); then
                SLICE_FAILURE="$phase slice ran ${elapsed}s of ${slice}s"
            elif ((missed != 0)); then
                # Both phases filled every durable key without TTL.
                SLICE_FAILURE="$phase slice lost durable keys (miss_durable=$missed)"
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
    SOAK_DIR="$(cd "$SOAK_DIR" && pwd -P)"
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

    MIXED_SERVER_OWNED=0
    DURABLE_SERVER_OWNED=0

    if [[ -f "$STATE_FILE" ]]; then
        # Resume existing run without destroying any files or counters.
        # shellcheck disable=SC1090
        source "$STATE_FILE"
        MIXED_ELAPSED_MS="${MIXED_ELAPSED_MS:-$((MIXED_ELAPSED_S * 1000))}"
        DURABLE_ELAPSED_MS="${DURABLE_ELAPSED_MS:-$((DURABLE_ELAPSED_S * 1000))}"
        MIXED_SERVER_START="${MIXED_SERVER_START:-}"
        DURABLE_SERVER_START="${DURABLE_SERVER_START:-}"
        MIXED_CRASHED="${MIXED_CRASHED:-0}"
        MIXED_CACHE_SEGS_BASE="${MIXED_CACHE_SEGS_BASE:-0}"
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
        MIXED_SERVER_START=""
        MIXED_PORT=""
        DURABLE_SERVER_PID=""
        DURABLE_SERVER_START=""
        DURABLE_PORT=""
        MIXED_FATAL_ABORT=0
        DURABLE_FATAL_ABORT=0
        MIXED_CRASHED=0
        MIXED_CACHE_SEGS_BASE=0
        echo "$CSV_HEADER" >"$CSV_FILE"
        save_state
    fi

    # Early stop limits: read at every start, not kept in state.env.
    SOAK_MIN_FREE_MB="${SOAK_MIN_FREE_MB:-1024}"
    SOAK_ABORT_FULL_SSD="${SOAK_ABORT_FULL_SSD:-1}"
    SOAK_FULL_SSD_EARLY_SLICES="${SOAK_FULL_SSD_EARLY_SLICES:-3}"
    SOAK_RSS_STOP_PCT="${SOAK_RSS_STOP_PCT:-15}"
    SOAK_RSS_STOP_SAMPLES="${SOAK_RSS_STOP_SAMPLES:-30}"
    SOAK_SLICE_GRACE_S="${SOAK_SLICE_GRACE_S:-600}"
    SOAK_STOP_TIMEOUT_S="${SOAK_STOP_TIMEOUT_S:-300}"
    SOAK_STATS_TIMEOUT_S="${SOAK_STATS_TIMEOUT_S:-60}"
    WATCH_BASE_S="${SOAK_RSS_BASE_S:-$((MIXED_TARGET_S / 12 < 7200 ? MIXED_TARGET_S / 12 : 7200))}"
    local full_win_s=$((MIXED_TARGET_S / 2 < 43200 ? MIXED_TARGET_S / 2 : 43200))
    WATCH_FULL_WINDOW_START_S=$((MIXED_TARGET_S - full_win_s))
    WATCH_PHASE=""
    SERVER_RESTARTED=0
    SLICE_ERR_FULL=0
    BENCH_TIMEOUT_S=""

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
                --shard-gb "$SOAK_SHARD_GB" --max-keys "$MIXED_MAX_KEYS" >/dev/null ||
                fail_run "mixed store format failed"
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
            --class durable --record "$RECORD_FILE" --record-seed "$SOAK_SEED" \
            >"$SOAK_DIR/mixed-durable-fill.out" 2>"$SOAK_DIR/mixed-durable-fill.err" ||
            fail_run "the recorded durable fill failed: $(tail -n 1 "$SOAK_DIR/mixed-durable-fill.err" 2>/dev/null || true)"
        if [[ "$(counter filled "$SOAK_DIR/mixed-durable-fill.out")" != "$MIXED_DURABLE_KEYS" ]]; then
            fail_run "recorded durable fill did not store $MIXED_DURABLE_KEYS keys"
        fi

        # Load cache keys and run a brief GET pass so freq >= 1 records spill
        # from RAM into SSD cache streams before elapsed_s=0.
        run_bench fill --port "$MIXED_PORT" --keys "$MIXED_CACHE_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class cache >"$SOAK_DIR/mixed-cache-fill.out" 2>"$SOAK_DIR/mixed-cache-fill.err" ||
            fail_run "the cache fill failed: $(tail -n 1 "$SOAK_DIR/mixed-cache-fill.err" 2>/dev/null || true)"
        if [[ "$(counter filled "$SOAK_DIR/mixed-cache-fill.out")" != "$MIXED_CACHE_KEYS" ]]; then
            fail_run "cache fill did not store $MIXED_CACHE_KEYS keys"
        fi

        run_bench mix --port "$MIXED_PORT" --keys "$MIXED_CACHE_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class cache --get-pct 80 --ops "$MIXED_CACHE_KEYS" \
            --conns "$SOAK_CONNS" --zipf 0 \
            --seed "$SOAK_SEED" >/dev/null || fail_run "the cache warm-up failed"

        sample_server mixed 0 "$MIXED_SERVER_PID" "$MIXED_SERVER_START" "$MIXED_PORT" "$SOAK_DIR/mixed-server.log"
        watch_start mixed 0 0
        if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
            MIXED_FATAL_ABORT=1
            fail_run "mixed server unhealthy after fill (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
        fi
        watch_sample baseline
        PHASE="mixed_running"
        save_state
    fi

    # --- Phase 1c: mixed workload sampled every SOAK_SAMPLE_S seconds ---
    if [[ "$PHASE" == "mixed_running" ]]; then
        if ((MIXED_ELAPSED_MS < MIXED_TARGET_S * 1000)); then
            ensure_server_running mixed
        fi
        # A resumed run starts its watch here; a fresh one did it after the fill.
        if [[ "${WATCH_PHASE:-}" != mixed ]]; then
            watch_start mixed "$MIXED_ELAPSED_S" "$((SERVER_RESTARTED == 0))"
        fi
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

            if [[ -n "$SLICE_FAILURE" ]]; then
                fail_run "$SLICE_FAILURE"
            fi

            MIXED_ELAPSED_MS=$((MIXED_ELAPSED_MS + SLICE_MS))
            MIXED_ELAPSED_S=$((MIXED_ELAPSED_MS / 1000))
            sample_server mixed "$MIXED_ELAPSED_S" "$MIXED_SERVER_PID" "$MIXED_SERVER_START" "$MIXED_PORT" \
                "$SOAK_DIR/mixed-server.log"
            save_state

            if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
                MIXED_FATAL_ABORT=1
                fail_run "mixed server unhealthy (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
            fi
            watch_sample
        done
        PHASE="mixed_verify"
        save_state
    fi

    # --- Phase 2: kill -9, restart, verify sample of durable keys ---
    if [[ "$PHASE" == "mixed_verify" ]]; then
        if [[ "${MIXED_CRASHED:-0}" != "1" ]]; then
            if [[ "${MIXED_CRASHED:-0}" == "killing" ]]; then
                if ! is_soak_server mixed "$MIXED_SERVER_PID" "${MIXED_SERVER_START:-}"; then
                    fail_run "interrupted during required kill -9 before crash result was recorded"
                fi
            elif [[ "${MIXED_CRASHED:-0}" != "0" ]]; then
                fail_run "invalid MIXED_CRASHED marker: $MIXED_CRASHED"
            elif [[ -z "$MIXED_SERVER_PID" ]]; then
                # If a signal interrupted soak.sh before kill -9 (so on_signal
                # gracefully stopped and cleared MIXED_SERVER_PID), restart the
                # mixed server and run a brief recorded mixed burst before kill -9
                # so recovery tests a real crash rather than a clean shutdown.
                start_server_for_dir mixed "$SOAK_DIR/mixed-store" "$SOAK_DIR/mixed-server.log" ||
                    fail_run "mixed server failed to start for required kill -9"
                MIXED_SERVER_PID="$STARTED_PID"
                MIXED_SERVER_START="$STARTED_START"
                MIXED_PORT="$STARTED_PORT"
                MIXED_SERVER_OWNED=1
                save_state

                run_bench mix --port "$MIXED_PORT" \
                    --keys "$MIXED_DURABLE_KEYS" --cache-keys "$MIXED_CACHE_KEYS" \
                    --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
                    --durable-pct "$SOAK_MIXED_OP_DURABLE_PCT" \
                    --get-pct "$SOAK_MIXED_GET_PCT" \
                    --ttl "$SOAK_CACHE_TTL" \
                    --conns "$SOAK_CONNS" --zipf 0.99 \
                    --record "$RECORD_FILE" --allow-err-full \
                    --seconds 1 \
                    --seed $((SOAK_SEED + MIXED_ELAPSED_S + 1)) >/dev/null ||
                    fail_run "pre-crash mixed burst failed before required kill -9"
            fi

            if ! is_soak_server mixed "$MIXED_SERVER_PID" "${MIXED_SERVER_START:-}"; then
                fail_run "mixed server was not running for required kill -9"
            fi

            IN_KILL9=1
            MIXED_CRASHED="killing"
            save_state
            if ! kill9_pid mixed "$MIXED_SERVER_PID" "${MIXED_SERVER_START:-}" "$MIXED_SERVER_OWNED"; then
                IN_KILL9=0
                fail_run "mixed server was not running for required kill -9"
            fi
            MIXED_CRASHED="1"
            MIXED_SERVER_PID=""
            MIXED_SERVER_START=""
            MIXED_PORT=""
            MIXED_SERVER_OWNED=0
            save_state
            IN_KILL9=0
            if [[ -n "$PENDING_SIG" ]]; then
                on_signal "$PENDING_SIG"
            fi
        fi

        if ! is_soak_server mixed "$MIXED_SERVER_PID" "${MIXED_SERVER_START:-}"; then
            start_server_for_dir mixed "$SOAK_DIR/mixed-store" "$SOAK_DIR/mixed-server.log" ||
                fail_run "the server did not come back after kill -9"
            MIXED_SERVER_PID="$STARTED_PID"
            MIXED_SERVER_START="$STARTED_START"
            MIXED_PORT="$STARTED_PORT"
            MIXED_SERVER_OWNED=1
            save_state
        fi

        local verify_rc=0
        run_bench verify --port "$MIXED_PORT" --record "$RECORD_FILE" \
            --sample "$SOAK_VERIFY_KEYS" --seed "$SOAK_SEED" \
            >"$VERIFY_FILE" 2>"$SOAK_DIR/verify.err" || verify_rc=$?
        echo "verify_exit_code=$verify_rc" >>"$VERIFY_FILE"

        if ((verify_rc != 0)); then
            fail_run "verify after kill -9 failed (exit $verify_rc): $(tail -n 1 "$SOAK_DIR/verify.err" 2>/dev/null || true)"
        fi

        stop_and_check_server mixed "$MIXED_SERVER_PID" "$MIXED_SERVER_START" "$SOAK_DIR/mixed-server.log" "$MIXED_SERVER_OWNED"
        MIXED_SERVER_PID=""
        MIXED_SERVER_START=""
        MIXED_PORT=""
        MIXED_SERVER_OWNED=0
        PHASE="durable_init"
        save_state
    fi

    # --- Phase 3a: fresh store, 75% durable fill ---
    if [[ "$PHASE" == "durable_init" ]]; then
        if [[ ! -f "$SOAK_DIR/durable-store/shard-000.dat" ]]; then
            "$SERVER_BIN" format --dir "$SOAK_DIR/durable-store" --shards 1 \
                --shard-gb "$SOAK_SHARD_GB" --max-keys "$DURABLE_MAX_KEYS" >/dev/null ||
                fail_run "durable store format failed"
        fi
        ensure_server_running durable
        run_bench fill --port "$DURABLE_PORT" --keys "$DURABLE_FILL_KEYS" \
            --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
            --class durable >"$SOAK_DIR/durable-fill.out" 2>"$SOAK_DIR/durable-fill.err" ||
            fail_run "durable-only fill failed: $(tail -n 1 "$SOAK_DIR/durable-fill.err" 2>/dev/null || true)"
        if [[ "$(counter filled "$SOAK_DIR/durable-fill.out")" != "$DURABLE_FILL_KEYS" ]]; then
            fail_run "durable-only fill did not store $DURABLE_FILL_KEYS keys"
        fi
        sample_server durable 0 "$DURABLE_SERVER_PID" "$DURABLE_SERVER_START" "$DURABLE_PORT" "$SOAK_DIR/durable-server.log"
        watch_start durable 0 0
        if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
            DURABLE_FATAL_ABORT=1
            fail_run "durable server unhealthy after fill (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
        fi
        watch_sample
        PHASE="durable_running"
        save_state
    fi

    # --- Phase 3b: durable-only workload sampled every SOAK_SAMPLE_S seconds ---
    if [[ "$PHASE" == "durable_running" ]]; then
        if ((DURABLE_ELAPSED_MS < DURABLE_TARGET_S * 1000)); then
            ensure_server_running durable
        fi
        if [[ "${WATCH_PHASE:-}" != durable ]]; then
            watch_start durable "$DURABLE_ELAPSED_S" "$((SERVER_RESTARTED == 0))"
        fi
        while ((DURABLE_ELAPSED_MS < DURABLE_TARGET_S * 1000)); do
            run_slice durable "$((DURABLE_TARGET_S * 1000 - DURABLE_ELAPSED_MS))" \
                --port "$DURABLE_PORT" \
                --keys "$DURABLE_FILL_KEYS" \
                --key-size "$SOAK_KEY_SIZE" --value-size "$SOAK_VALUE_SIZE" \
                --class durable --get-pct 50 \
                --conns "$SOAK_CONNS" --zipf 0.99 \
                --allow-err-full \
                --seed $((SOAK_SEED + 1000000 + DURABLE_ELAPSED_S))

            if [[ -n "$SLICE_FAILURE" ]]; then
                fail_run "$SLICE_FAILURE"
            fi

            DURABLE_ELAPSED_MS=$((DURABLE_ELAPSED_MS + SLICE_MS))
            DURABLE_ELAPSED_S=$((DURABLE_ELAPSED_MS / 1000))
            sample_server durable "$DURABLE_ELAPSED_S" "$DURABLE_SERVER_PID" "$DURABLE_SERVER_START" "$DURABLE_PORT" \
                "$SOAK_DIR/durable-server.log"
            save_state

            if ((LAST_SAMPLE_ALIVE == 0 || LAST_SAMPLE_FATAL != 0)); then
                DURABLE_FATAL_ABORT=1
                fail_run "durable server unhealthy (alive=$LAST_SAMPLE_ALIVE fatal=$LAST_SAMPLE_FATAL)"
            fi
            watch_sample
        done

        stop_and_check_server durable "$DURABLE_SERVER_PID" "$DURABLE_SERVER_START" "$SOAK_DIR/durable-server.log" "$DURABLE_SERVER_OWNED"
        DURABLE_SERVER_PID=""
        DURABLE_SERVER_START=""
        DURABLE_PORT=""
        DURABLE_SERVER_OWNED=0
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

    local csv_path="$target" need_verify=0 run_phase="" mixed_crashed="" mixed_log_fatal=0 durable_log_fatal=0
    if [[ -d "$target" ]]; then
        need_verify=1
        if [[ -f "$target/state.env" ]]; then
            run_phase="$(awk -F"'" '$1 == "PHASE=" { print $2 }' "$target/state.env")"
            mixed_crashed="$(awk -F"'" '$1 == "MIXED_CRASHED=" { print $2 }' "$target/state.env")"
        fi
        csv_path="$target/soak.csv"
        if [[ -z "$verify_file" && -f "$target/verify.txt" ]]; then
            verify_file="$target/verify.txt"
        fi
        if server_log_has_fatal "$target/mixed-server.log"; then
            mixed_log_fatal=1
        fi
        if server_log_has_fatal "$target/durable-server.log"; then
            durable_log_fatal=1
        fi
    fi
    if [[ ! -f "$csv_path" ]]; then
        echo "soak check: CSV file not found: $csv_path" >&2
        exit 2
    fi

    local awk_rc=0
    LC_ALL=C awk -F, \
        -v csv_header="$CSV_HEADER" \
        -v mixed_hours="$mixed_hours" -v durable_hours="$durable_hours" \
        -v mixed_min_s="$mixed_min_s" -v durable_min_s="$durable_min_s" \
        -v rss_base_s="$rss_base_s" -v window_s="$full_ssd_window_s" \
        -v custom_mixed_hours="$custom_mixed_hours" \
        -v verify_file="$verify_file" -v need_verify="$need_verify" \
        -v max_gap_s="$max_gap_s" -v run_phase="$run_phase" \
        -v mixed_crashed="$mixed_crashed" \
        -v min_verify_keys="$min_verify_keys" \
        -v mixed_log_fatal="$mixed_log_fatal" -v durable_log_fatal="$durable_log_fatal" '
    function add_fail(name, detail) {
        if (!(name in fail_msg)) {
            fails[++nfail] = name
            fail_msg[name] = detail
        }
    }
    # Compare canonical decimal integers without losing low bits of a u64.
    function greater(a, b) {
        if (length(a) != length(b)) return length(a) > length(b)
        return ("x" a > "x" b)
    }
    function parse(name, value, where, kind, min, max, allow_absent) {
        if (allow_absent && value == "absent") return value
        if (kind == "phase" && (value == "mixed" || value == "durable")) return value
        if (kind == "timestamp" && value ~ /^[0-9][0-9][0-9][0-9]-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-6][0-9]Z$/)
            return value
        if (kind == "uint" && value ~ /^[0-9]+$/) {
            sub(/^0+/, "", value)
            if (value == "") value = "0"
            if (!greater(min, value) && !greater(value, max)) return value
        }
        add_fail(name, where ": invalid or missing " name " (value=" value ")")
        return ""
    }
    function option(name, value, min, max) {
        return parse(name, value, "check option", "uint", min, max, 0)
    }
    function duration(name, seconds, hours) {
        if (seconds != "") return option(name, seconds, "1", exact)
        if (hours !~ /^[0-9]+([.][0-9]+)?$/)
            return option(name, "", "1", exact)
        return option(name, sprintf("%.0f", int(hours * 3600 + 0.5)), "1", exact)
    }
    BEGIN {
        u64 = "18446744073709551615"
        exact = "9007199254740991"
        width = split(csv_header, required, ",")
        nverify = split("checked ok lost old wrong corrupt errors verify_exit_code", verify_keys, " ")
        for (i = 1; i <= nverify; i++) known[verify_keys[i]] = 1
        mixed_min_s = duration("mixed_min_s", mixed_min_s, mixed_hours)
        durable_min_s = duration("durable_min_s", durable_min_s, durable_hours)
        if (rss_base_s == "") rss_base_s = custom_mixed_hours ? int(mixed_min_s / 12) : 7200
        if (window_s == "") window_s = custom_mixed_hours ? int(mixed_min_s / 2) + (mixed_min_s == 1) : 43200
        rss_base_s = option("rss_base_s", rss_base_s, "0", exact)
        window_s = option("full_ssd_window_s", window_s, "1", exact)
        max_gap_s = option("max_gap_s", max_gap_s, "1", exact)
        min_verify_keys = option("min_verify_keys", min_verify_keys, "1", u64)
        if (nfail) {
            for (i = 1; i <= nfail; i++) print "soak check: " fail_msg[fails[i]] > "/dev/stderr"
            usage_error = 1
            exit 2
        }
        mixed_min_s += 0; durable_min_s += 0; rss_base_s += 0; window_s += 0; max_gap_s += 0
    }
    NR == 1 {
        columns = NF
        for (i = 1; i <= NF; i++) {
            if ($i == "" || $i in col) add_fail("csv_format", "empty or duplicate column " $i)
            col[$i] = i
        }
        for (i = 1; i <= width; i++) {
            if (!(required[i] in col)) add_fail("csv_format", "missing column " required[i])
        }
        next
    }
    /^#FAILED( |$)/ {
        add_fail("run_failed", substr($0, 9))
        next
    }
    /^#ERR_FULL / {
        if (NF != 1 || $0 !~ /^#ERR_FULL phase=(mixed|durable) elapsed_s=[0-9]+ count=[1-9][0-9]*$/) {
            add_fail("csv_format", "invalid slice ERR_FULL on line " NR)
            next
        }
        split($0, fields, " ")
        split(fields[2], phase_pair, "=")
        split(fields[3], elapsed_pair, "=")
        split(fields[4], count_pair, "=")
        n = ++client_events
        client_phase[n] = phase_pair[2]
        client_end[n] = elapsed_pair[2] + 0
        client_count[n] = count_pair[2]
        next
    }
    /^#RESTART phase=(mixed|durable)$/ {
        restart_phase = substr($0, 16)
        if (counts[restart_phase] == 0 || restart_phase != previous_phase || restarting[restart_phase]) {
            add_fail("csv_format", "restart outside its phase on line " NR)
        }
        restarting[restart_phase] = 1
        restarts++
        next
    }
    {
        where = "CSV line " NR
        if (NF != columns) add_fail("csv_format", where ": got " NF " fields, expected " columns)
        p = ("phase" in col) ? $(col["phase"]) : ""
        invalid = 0
        for (i = 1; i <= width; i++) {
            name = required[i]
            kind = name == "phase" ? "phase" : (name == "timestamp_utc" ? "timestamp" : "uint")
            min = name == "rss_kb" ? "1" : "0"
            max = u64
            if (name == "alive" || name == "fatal") max = "1"
            if (name == "elapsed_s" || name == "rss_kb") max = exact
            value = name in col ? $(col[name]) : ""
            if (name == "cache_segs" && (value == "unknown" || value == "ssd_hit")) {
                sample[name] = value
            } else {
                sample[name] = parse(name, value, where, kind, min, max, 0)
                if (sample[name] == "") invalid = 1
            }
        }
        if (sample["err_corrupt"] == "" || sample["err_corrupt"] != "0")
            add_fail("no_err_corrupt", where ": err_corrupt=" sample["err_corrupt"])
        if (sample["err_read"] == "" || sample["err_read"] != "0")
            add_fail("no_err_read", where ": err_read=" sample["err_read"])
        if (invalid) next

        e = sample["elapsed_s"] + 0
        prev = counts[p] ? elapsed[p, counts[p]] : 0
        if (e < prev || (p == "mixed" && previous_phase == "durable"))
            add_fail("csv_order", where ": phase or elapsed time went backwards")
        if (e - prev > max_gap_s)
            add_fail("samples_gap", p ": gap_s=" (e - prev) " limit_s=" max_gap_s)
        if (sample["alive"] != "1") add_fail("server_alive", where)
        if (sample["fatal"] != "0") add_fail("no_fatal", where)

        n = ++counts[p]
        elapsed[p, n] = e
        full[p, n] = sample["full_ssd"]
        restart[p, n] = restarting[p]
        restarting[p] = 0
        previous_phase = p
        if (p == "mixed") {
            rss[n] = sample["rss_kb"] + 0
            cache[n] = sample["cache_segs"]
            if (cache[n] == "unknown") {
                add_fail("cache_segs_unknown", where ": cache_segs is unknown (missing cache segment count sample; elapsed_s=" e ")")
            }
        }
    }
    function check_full(p, start,    i, value, prev, in_window, samples) {
        prev = "0"
        for (i = 1; i <= counts[p]; i++) {
            value = full[p, i]
            in_window = elapsed[p, i] >= start
            if (in_window) samples++
            if (restart[p, i]) prev = "0"
            if (prev != "" && !restart[p, i] && greater(prev, value))
                add_fail(p "_full_ssd_increased", "counter decreased without #RESTART at " elapsed[p, i] "s")
            if (greater(value, prev)) {
                if (p == "durable" || elapsed[p, i] > start || (restart[p, i] && in_window))
                    add_fail(p "_full_ssd_increased", prev " -> " value " at " elapsed[p, i] "s")
                else
                    print "WARNING: ERR_FULL server full_ssd " prev " -> " value " in mixed at " elapsed[p, i] "s"
            }
            if (p == "mixed") {
                if (cache[i] == "ssd_hit") {
                    cache_hit_samples++
                } else if (cache[i] != "unknown") {
                    if (min_cache == "" || greater(min_cache, cache[i])) min_cache = cache[i]
                    if (cache[i] == "0") add_fail("cache_segs_empty", "elapsed_s=" elapsed[p, i])
                }
            }
            prev = value
        }
        if (samples < 2) add_fail(p "_samples_insufficient", "samples_in_window=" (samples + 0) " required>=2")
    }
    function check_rss(first, last,    ratio) {
        ratio = rss[last] / rss[first]
        if (rss[last] - rss[first] > int(rss[first] / 20))
            add_fail("rss_growth", "from " elapsed["mixed", first] "s to " elapsed["mixed", last] "s: ratio=" sprintf("%.4f", ratio))
        if (ratio > worst_ratio) {
            worst_ratio = ratio
            rss_base = rss[first]
            rss_end = rss[last]
        }
    }
    # Compares the last sample of a server with its baseline. False when the
    # stretch has no progress to compare.
    function end_stretch(last) {
        if (base && elapsed["mixed", last] > elapsed["mixed", base]) check_rss(base, last)
        else if (start != first && elapsed["mixed", last] > elapsed["mixed", start]) check_rss(first, last)
        else return 0
        return 1
    }
    function check_verify(    line, result, parts, key, pos, count, value, values, seen) {
        while ((result = (getline line < verify_file)) > 0) {
            count = split(line, parts, "=")
            key = parts[1]
            if (!(key in known)) {
                add_fail("verify_format", "unexpected key " key)
                continue
            }
            if (++seen[key] > 1) add_fail("verify_" key, "duplicate " key)
            value = count == 2 ? parts[2] : ""
            values[key] = parse("verify_" key, value, "verification", "uint", "0",
                key == "verify_exit_code" ? "255" : u64, 0)
        }
        close(verify_file)
        if (result < 0) add_fail("verify_missing", "could not read verification file")
        for (pos = 1; pos <= nverify; pos++) {
            key = verify_keys[pos]
            if (!(key in seen)) {
                if (key == "verify_exit_code" && !need_verify) continue
                values[key] = parse("verify_" key, "", "verification", "uint", "0",
                    key == "verify_exit_code" ? "255" : u64, 0)
            }
            if (key != "checked" && key != "ok" && values[key] != "" && values[key] != "0")
                add_fail("verify_" key, key "=" values[key])
        }
        if (values["checked"] != "" && greater(min_verify_keys, values["checked"]))
            add_fail("verify_sample_size", "checked=" values["checked"] " required>=" min_verify_keys)
        if ("x" values["ok"] != "x" values["checked"])
            add_fail("verify_ok", "ok=" values["ok"] " checked=" values["checked"])
    }
    END {
        if (usage_error) exit 2
        if (!NR) add_fail("csv_format", "empty CSV")
        if (need_verify && run_phase != "done") add_fail("run_incomplete", "phase=" run_phase)
        if (need_verify && mixed_crashed != "1") add_fail("mixed_crash_missing", "required kill -9 crash marker missing or incomplete (MIXED_CRASHED=" mixed_crashed ")")
        if (need_verify && verify_file == "") add_fail("verify_missing", "no verify.txt in the run directory")
        if (mixed_log_fatal) add_fail("no_fatal", "mixed-server.log contains fatal or panic")
        if (durable_log_fatal) add_fail("no_fatal", "durable-server.log contains fatal or panic")
        if (verify_file != "") check_verify()

        mixed_n = counts["mixed"]
        durable_n = counts["durable"]
        mixed_end = elapsed["mixed", mixed_n] + 0
        durable_end = elapsed["durable", durable_n] + 0
        if (!mixed_n) add_fail("mixed_phase_missing", "no mixed rows found")
        if (!durable_n) add_fail("durable_phase_missing", "no durable rows found")
        if (mixed_end < mixed_min_s) add_fail("mixed_duration", "elapsed_s=" mixed_end " required>=" mixed_min_s)
        if (durable_end < durable_min_s) add_fail("durable_duration", "elapsed_s=" durable_end " required>=" durable_min_s)
        if (restarting["mixed"] || restarting["durable"]) add_fail("csv_format", "restart without a sample")
        check_full("mixed", mixed_end - window_s)
        check_full("durable", 0)
        for (i = 1; i <= client_events; i++) {
            detail = "client err_full=" client_count[i] " in " client_phase[i] " at " client_end[i] "s"
            if (client_phase[i] == "durable" || client_end[i] > mixed_end - window_s)
                add_fail(client_phase[i] "_client_err_full", detail)
            else
                print "WARNING: ERR_FULL " detail
        }
        # The baseline is the first sample at or after hour 2. A server that
        # was started again gets its own baseline once it has run that long:
        # a young server has touched little of its memory. A stretch too
        # short for that is compared with the first baseline. A restart cannot
        # erase growth in the stretch before it.
        for (i = 1; i <= mixed_n; i++) {
            if (elapsed["mixed", i] < rss_base_s) continue
            if (!first) {
                first = base = start = i
            } else if (restart["mixed", i]) {
                end_stretch(i - 1)
                start = i
                base = 0
            } else if (!base && elapsed["mixed", i] - elapsed["mixed", start] >= rss_base_s) {
                base = i
            }
        }
        if (first && !end_stretch(mixed_n) && restart["mixed", start])
            add_fail("rss_baseline_missing", "no final RSS comparison after restart")
        if (!first || elapsed["mixed", first] > rss_base_s * 1.5 + 60 || !worst_ratio)
            add_fail("rss_baseline_missing", "no usable RSS comparison from base_s=" rss_base_s)

        if (nfail > 0) {
            names = ""
            for (i = 1; i <= nfail; i++) {
                printf "FAIL: %s %s\n", fails[i], fail_msg[fails[i]]
                names = (i == 1 ? fails[i] : names "," fails[i])
            }
            printf "SOAK CHECK FAIL (%d failed: %s)\n", nfail, names
            exit 1
        }
        printf "mixed_samples=%d mixed_elapsed_s=%.0f rss_base_kb=%.0f rss_end_kb=%.0f rss_ratio=%.4f\n", mixed_n, mixed_end, rss_base, rss_end, worst_ratio
        printf "mixed_full_ssd_window_delta=0 mixed_min_cache_segs=%s mixed_cache_ssd_hit_samples=%d\n",
            (min_cache == "" ? "unknown" : min_cache), cache_hit_samples
        printf "durable_samples=%d durable_elapsed_s=%.0f durable_full_ssd_delta=0\n", durable_n, durable_end
        printf "restarts=%d verify=%s\n", restarts + 0, (verify_file != "" ? "checked" : "NOT_CHECKED")
        print "dead_samples=0 fatal_samples=0 max_err_corrupt=0 max_err_read=0"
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
    dir="$(cd "$dir" && pwd -P)"
    SOAK_DIR="$dir"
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
    MIXED_SERVER_START="${MIXED_SERVER_START:-}"
    DURABLE_SERVER_START="${DURABLE_SERVER_START:-}"
    MIXED_CRASHED="${MIXED_CRASHED:-0}"
    stop_pid_graceful mixed "${MIXED_SERVER_PID:-}" "${MIXED_SERVER_START:-}" 0 || true
    stop_pid_graceful durable "${DURABLE_SERVER_PID:-}" "${DURABLE_SERVER_START:-}" 0 || true
    MIXED_SERVER_PID=""
    MIXED_SERVER_START=""
    DURABLE_SERVER_PID=""
    DURABLE_SERVER_START=""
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

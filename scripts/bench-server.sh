#!/usr/bin/env bash
# Helper for benchmark server lifecycle, port safety, sector snapshots, and
# cgroup memory.peak capture (Stage 9 T-9.3 runbooks).
#
# Subcommands:
#   start    --pid-file <path> --log <path> --port <1..65535>
#            [--host <addr, default 127.0.0.1>]
#            [--ready-cmd <bash-cmd>] [--ready-timeout <sec, default 25>]
#            -- <server-cmd> [args...]
#   stop     --pid-file <path> [--timeout <sec, default 30>]
#   sectors  --drive <name-or-/dev/name> --out <path> [--sync-mount <dir>]
#   mem-peak --out <path>
#
# Exit codes: 0 on success, 1 on runtime failure, 2 on usage error.
set -euo pipefail

LC_ALL=C
export LC_ALL

PROC_ROOT="${BENCH_PROC_ROOT:-/proc}"
SYS_ROOT="${BENCH_SYS_ROOT:-/sys}"

die_usage() {
    echo "bench-server.sh: usage error: $*" >&2
    exit 2
}

die() {
    echo "bench-server.sh: $*" >&2
    exit 1
}

is_pos_number() {
    awk -v v="$1" 'BEGIN {
        if (v !~ /^[0-9]+(\.[0-9]+)?$/) exit 1
        if (v + 0 <= 0) exit 1
        exit 0
    }'
}

secs_to_ms() {
    awk -v v="$1" 'BEGIN { printf "%.0f\n", (v + 0) * 1000 }'
}

now_ms() {
    python3 -c 'import time; print(int(time.monotonic() * 1000))'
}

# Print "<state> <starttime>" from $PROC_ROOT/<pid>/stat.
# Uses the last ")" to skip comm even when it contains spaces or parentheses.
read_proc_stat() {
    local pid="$1"
    local stat_file="$PROC_ROOT/$pid/stat"
    [[ -r "$stat_file" ]] || return 1
    local raw
    IFS= read -r raw <"$stat_file" || return 1
    [[ "$raw" == *") "* ]] || return 1
    local tail="${raw##*) }"
    local -a fields
    read -r -a fields <<<"$tail"
    ((${#fields[@]} >= 20)) || return 1
    local state="${fields[0]}"
    local starttime="${fields[19]}"
    [[ "$starttime" =~ ^[0-9]+$ ]] || return 1
    printf '%s %s\n' "$state" "$starttime"
}

# Classify a saved (pid, starttime) identity as: ALIVE, ZOMBIE, or GONE.
proc_identity_state() {
    local pid="$1" saved_start="$2"
    local info state cur_start
    if ! info="$(read_proc_stat "$pid")"; then
        echo "GONE"
        return 0
    fi
    read -r state cur_start <<<"$info"
    if [[ "$cur_start" != "$saved_start" ]]; then
        echo "GONE"
        return 0
    fi
    if [[ "$state" == "Z" || "$state" == "X" || "$state" == "x" ]]; then
        echo "ZOMBIE"
        return 0
    fi
    echo "ALIVE"
}

# Return 0 if host:port is free, 1 if in use or cannot be bound.
check_port_free() {
    local host="$1" port="$2"
    python3 - "$host" "$port" <<'PY'
import socket
import sys

host = sys.argv[1]
port = int(sys.argv[2])

# 1. Active listener check (catches listeners on 127.0.0.1, 0.0.0.0, or ::).
try:
    s = socket.create_connection((host, port), timeout=0.3)
    s.close()
    sys.exit(1)
except OSError:
    pass

# 2. Bind check with SO_REUSEADDR (allows TIME_WAIT, rejects active listeners
#    or bound sockets on the exact address).
infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
if not infos:
    sys.exit(1)
for family, socktype, proto, _, sockaddr in infos:
    s = socket.socket(family, socktype, proto)
    try:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(sockaddr)
    except OSError:
        s.close()
        sys.exit(1)
    finally:
        s.close()
sys.exit(0)
PY
}

# Return 0 if TCP connect to host:port succeeds.
tcp_probe() {
    local host="$1" port="$2"
    python3 - "$host" "$port" <<'PY'
import socket
import sys

host = sys.argv[1]
port = int(sys.argv[2])
try:
    s = socket.create_connection((host, port), timeout=0.2)
    s.close()
    sys.exit(0)
except OSError:
    sys.exit(1)
PY
}

# Stop a verified (pid, starttime) process: TERM, bounded wait, then KILL.
# Returns 0 on clean exit after TERM, 1 if KILL was needed.
terminate_verified() {
    local pid="$1" saved_start="$2" timeout_s="$3"
    local pstate
    pstate="$(proc_identity_state "$pid" "$saved_start")"
    [[ "$pstate" == "ALIVE" ]] || return 0

    kill -TERM "$pid" 2>/dev/null || return 0

    local deadline
    deadline=$(($(now_ms) + $(secs_to_ms "$timeout_s")))
    while true; do
        pstate="$(proc_identity_state "$pid" "$saved_start")"
        if [[ "$pstate" != "ALIVE" ]]; then
            return 0
        fi
        if (($(now_ms) >= deadline)); then
            break
        fi
        sleep 0.05
    done

    # Re-verify identity right before SIGKILL so a reused PID is never killed.
    pstate="$(proc_identity_state "$pid" "$saved_start")"
    if [[ "$pstate" != "ALIVE" ]]; then
        return 0
    fi
    kill -KILL "$pid" 2>/dev/null || true

    local kill_deadline
    kill_deadline=$(($(now_ms) + 5000))
    while true; do
        pstate="$(proc_identity_state "$pid" "$saved_start")"
        [[ "$pstate" != "ALIVE" ]] && break
        (($(now_ms) >= kill_deadline)) && break
        sleep 0.05
    done
    return 1
}

parse_pid_file() {
    local pid_file="$1"
    [[ -r "$pid_file" ]] || die "pid file not readable: $pid_file"
    local line pid saved_start extra
    IFS= read -r line <"$pid_file" || die "empty pid file: $pid_file"
    read -r pid saved_start extra <<<"$line"
    [[ -z "${extra:-}" ]] || die "malformed pid file $pid_file: extra fields"
    [[ "${pid:-}" =~ ^[0-9]+$ && "$pid" -gt 1 ]] || die "malformed pid in $pid_file"
    [[ "${saved_start:-}" =~ ^[0-9]+$ ]] || die "malformed starttime in $pid_file"
    printf '%s %s\n' "$pid" "$saved_start"
}

cmd_start() {
    local pid_file="" log_file="" host="127.0.0.1" port="" ready_cmd="" ready_timeout="25"
    while (($# > 0)); do
        case "$1" in
            --pid-file)
                (($# >= 2)) || die_usage "--pid-file needs a value"
                pid_file="$2"; shift 2 ;;
            --log)
                (($# >= 2)) || die_usage "--log needs a value"
                log_file="$2"; shift 2 ;;
            --host)
                (($# >= 2)) || die_usage "--host needs a value"
                host="$2"; shift 2 ;;
            --port)
                (($# >= 2)) || die_usage "--port needs a value"
                port="$2"; shift 2 ;;
            --ready-cmd)
                (($# >= 2)) || die_usage "--ready-cmd needs a value"
                ready_cmd="$2"; shift 2 ;;
            --ready-timeout)
                (($# >= 2)) || die_usage "--ready-timeout needs a value"
                ready_timeout="$2"; shift 2 ;;
            --)
                shift; break ;;
            *)
                die_usage "unknown start option: $1" ;;
        esac
    done

    [[ -n "$pid_file" ]] || die_usage "start requires --pid-file"
    [[ -n "$log_file" ]] || die_usage "start requires --log"
    [[ -n "$port" ]] || die_usage "start requires --port"
    [[ "$port" =~ ^[0-9]+$ ]] && ((port >= 1 && port <= 65535)) || die_usage "invalid --port: $port"
    is_pos_number "$ready_timeout" || die_usage "invalid --ready-timeout: $ready_timeout"
    (($# >= 1)) || die_usage "start requires -- <server-cmd> [args...]"
    command -v -- "$1" >/dev/null 2>&1 || die "server command not found: $1"

    # Refuse to overwrite a pid file whose recorded server is still alive.
    if [[ -f "$pid_file" ]]; then
        local existing_info existing_pid existing_start
        if existing_info="$(parse_pid_file "$pid_file" 2>/dev/null)"; then
            read -r existing_pid existing_start <<<"$existing_info"
            if [[ "$(proc_identity_state "$existing_pid" "$existing_start")" == "ALIVE" ]]; then
                die "pid file $pid_file already refers to running server pid $existing_pid"
            fi
        fi
    fi

    if ! check_port_free "$host" "$port"; then
        die "port $host:$port is already in use; refusing to start server"
    fi

    mkdir -p -- "$(dirname -- "$pid_file")" "$(dirname -- "$log_file")"

    # Start the server directly (no && list, no subshell) so $! is the server PID.
    "$@" </dev/null >"$log_file" 2>&1 &
    local server_pid=$!

    local stat_info state starttime
    if ! stat_info="$(read_proc_stat "$server_pid")"; then
        wait "$server_pid" 2>/dev/null || true
        die "server pid $server_pid exited before its start time could be read (see $log_file)"
    fi
    read -r state starttime <<<"$stat_info"
    if [[ "$state" == "Z" || "$state" == "X" || "$state" == "x" ]]; then
        wait "$server_pid" 2>/dev/null || true
        die "server pid $server_pid exited immediately on startup (see $log_file)"
    fi

    local tmp_pid="${pid_file}.tmp.$$"
    printf '%s %s\n' "$server_pid" "$starttime" >"$tmp_pid"
    mv -f -- "$tmp_pid" "$pid_file"

    local deadline pstate ready=0
    deadline=$(($(now_ms) + $(secs_to_ms "$ready_timeout")))
    while true; do
        pstate="$(proc_identity_state "$server_pid" "$starttime")"
        if [[ "$pstate" != "ALIVE" ]]; then
            rm -f -- "$pid_file"
            wait "$server_pid" 2>/dev/null || true
            die "server pid $server_pid exited before becoming ready (see $log_file)"
        fi

        if [[ -n "$ready_cmd" ]]; then
            if /bin/bash -c "$ready_cmd" >/dev/null 2>&1; then
                ready=1
            fi
        else
            if tcp_probe "$host" "$port"; then
                ready=1
            fi
        fi

        if ((ready)); then
            pstate="$(proc_identity_state "$server_pid" "$starttime")"
            if [[ "$pstate" != "ALIVE" ]]; then
                rm -f -- "$pid_file"
                wait "$server_pid" 2>/dev/null || true
                die "server pid $server_pid died right as readiness succeeded (see $log_file)"
            fi
            exit 0
        fi

        if (($(now_ms) >= deadline)); then
            break
        fi
        sleep 0.05
    done

    terminate_verified "$server_pid" "$starttime" 2 || true
    wait "$server_pid" 2>/dev/null || true
    rm -f -- "$pid_file"
    die "server pid $server_pid did not become ready on $host:$port within ${ready_timeout}s (see $log_file)"
}

cmd_stop() {
    local pid_file="" timeout_s="30"
    while (($# > 0)); do
        case "$1" in
            --pid-file)
                (($# >= 2)) || die_usage "--pid-file needs a value"
                pid_file="$2"; shift 2 ;;
            --timeout)
                (($# >= 2)) || die_usage "--timeout needs a value"
                timeout_s="$2"; shift 2 ;;
            *)
                die_usage "unknown stop option: $1" ;;
        esac
    done

    [[ -n "$pid_file" ]] || die_usage "stop requires --pid-file"
    is_pos_number "$timeout_s" || die_usage "invalid --timeout: $timeout_s"

    local info pid saved_start
    info="$(parse_pid_file "$pid_file")"
    read -r pid saved_start <<<"$info"

    local pstate
    pstate="$(proc_identity_state "$pid" "$saved_start")"
    if [[ "$pstate" != "ALIVE" ]]; then
        rm -f -- "$pid_file"
        die "server pid $pid (starttime $saved_start) is not running (died earlier or PID reused)"
    fi

    if terminate_verified "$pid" "$saved_start" "$timeout_s"; then
        rm -f -- "$pid_file"
        exit 0
    fi

    rm -f -- "$pid_file"
    die "server pid $pid did not exit after SIGTERM within ${timeout_s}s; sent SIGKILL"
}

cmd_sectors() {
    local drive="" out_file="" sync_mount=""
    while (($# > 0)); do
        case "$1" in
            --drive)
                (($# >= 2)) || die_usage "--drive needs a value"
                drive="$2"; shift 2 ;;
            --out)
                (($# >= 2)) || die_usage "--out needs a value"
                out_file="$2"; shift 2 ;;
            --sync-mount)
                (($# >= 2)) || die_usage "--sync-mount needs a value"
                sync_mount="$2"; shift 2 ;;
            *)
                die_usage "unknown sectors option: $1" ;;
        esac
    done

    [[ -n "$drive" ]] || die_usage "sectors requires --drive"
    [[ -n "$out_file" ]] || die_usage "sectors requires --out"

    local dev_name="${drive#/dev/}"
    [[ -n "$dev_name" && "$dev_name" != */* && "$dev_name" != "." && "$dev_name" != ".." ]] ||
        die_usage "invalid --drive: $drive"

    if [[ -n "$sync_mount" ]]; then
        sync -f -- "$sync_mount"
    fi

    local stat_file="$SYS_ROOT/block/$dev_name/stat"
    [[ -r "$stat_file" ]] || die "cannot read drive stat: $stat_file"
    local sectors
    sectors="$(awk '{ print $7 }' "$stat_file")"
    [[ "$sectors" =~ ^[0-9]+$ ]] || die "invalid sector counter in $stat_file: $sectors"

    mkdir -p -- "$(dirname -- "$out_file")"
    printf '%s\n' "$sectors" >"$out_file"
}

cmd_mem_peak() {
    local out_file=""
    while (($# > 0)); do
        case "$1" in
            --out)
                (($# >= 2)) || die_usage "--out needs a value"
                out_file="$2"; shift 2 ;;
            *)
                die_usage "unknown mem-peak option: $1" ;;
        esac
    done

    [[ -n "$out_file" ]] || die_usage "mem-peak requires --out"

    local cg_file="$PROC_ROOT/self/cgroup"
    [[ -r "$cg_file" ]] || die "cannot read cgroup file: $cg_file"
    local rel="" line
    while IFS= read -r line; do
        if [[ "$line" == 0::* ]]; then
            rel="${line#0::}"
            break
        fi
    done <"$cg_file"
    [[ -n "$rel" && "$rel" == /* ]] || die "no cgroup v2 entry in $cg_file"
    [[ "$rel" != *"/../"* && "$rel" != *"/.." && "$rel" != *"/./"* && "$rel" != *"/." ]] ||
        die "invalid cgroup path: $rel"

    local cg_dir="$SYS_ROOT/fs/cgroup$rel"
    local peak_file="$cg_dir/memory.peak"
    [[ -r "$peak_file" ]] || die "cannot read cgroup memory.peak: $peak_file"
    local peak
    IFS= read -r peak <"$peak_file" || die "cannot read $peak_file"
    [[ "$peak" =~ ^[0-9]+$ ]] || die "invalid memory.peak value in $peak_file: $peak"

    mkdir -p -- "$(dirname -- "$out_file")"
    {
        printf 'memory_peak_bytes=%s\n' "$peak"
        if [[ -r "$cg_dir/memory.current" ]]; then
            local cur=""
            if IFS= read -r cur <"$cg_dir/memory.current" && [[ "$cur" =~ ^[0-9]+$ ]]; then
                printf 'memory_current_bytes=%s\n' "$cur"
            fi
        fi
    } >"$out_file"
}

main() {
    (($# >= 1)) || die_usage "missing subcommand (start|stop|sectors|mem-peak)"
    local sub="$1"
    shift
    case "$sub" in
        start) cmd_start "$@" ;;
        stop) cmd_stop "$@" ;;
        sectors) cmd_sectors "$@" ;;
        mem-peak) cmd_mem_peak "$@" ;;
        *) die_usage "unknown subcommand: $sub" ;;
    esac
}

main "$@"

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
#   mem-peak --out <path> [--events-out <path>]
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

# Send TERM or KILL to (pid, saved_start) strictly via pidfd after verifying starttime.
signal_pid_verified() {
    local pid="$1" saved_start="$2" sig_name="$3"
    python3 - "$pid" "$saved_start" "$sig_name" "$PROC_ROOT" <<'PY'
import os
import signal
import sys

pid = int(sys.argv[1])
saved_start = sys.argv[2]
sig_name = sys.argv[3]
proc_root = sys.argv[4]


def matches():
    try:
        with open(f"{proc_root}/{pid}/stat", "rb") as f:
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
    return state not in ("Z", "X", "x") and starttime == saved_start


if not matches():
    sys.exit(1)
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

# Stop a process via its holder control socket (preferred: captures exact exit
# status and signals the unreaped child through a pidfd) or, if no holder
# socket is present, via a direct pidfd after verifying (pid, starttime).
# Without a control socket, a clean exit must still be proved by the holder's
# exit record; otherwise UNVERIFIED is reported so `stop` fails.
# Prints one result line:
#   OK
#   EXITED <rc>
#   ALREADY_DEAD <detail>
#   KILLED
#   UNVERIFIED
#   NOT_RUNNING
stop_server_verified() {
    local pid_file="$1" pid="$2" saved_start="$3" timeout_s="$4"
    python3 - "$pid_file" "$pid" "$saved_start" "$timeout_s" "$PROC_ROOT" <<'PY'
import errno
import os
import select
import signal
import socket
import sys
import time

pid_file = os.path.abspath(sys.argv[1])
pid = int(sys.argv[2])
saved_start = sys.argv[3]
timeout_s = float(sys.argv[4])
proc_root = sys.argv[5]
ctl_path = pid_file + ".ctl"
exit_path = pid_file + ".exit"


def read_stat(target_pid):
    try:
        with open(f"{proc_root}/{target_pid}/stat", "rb") as f:
            raw = f.read()
    except OSError:
        return None
    _, sep, tail = raw.rpartition(b") ")
    if not sep:
        return None
    fields = tail.split()
    if len(fields) < 20:
        return None
    state = fields[0].decode("ascii", "replace")
    starttime = fields[19].decode("ascii", "replace")
    if not starttime.isdigit():
        return None
    return state, starttime


def format_rc(rc):
    if rc < 0:
        return f"signal {-rc}"
    return f"exit {rc}"


def read_exit_file():
    try:
        with open(exit_path, "r", encoding="ascii") as f:
            line = f.readline().strip()
    except OSError:
        return None
    if not line:
        return None
    fields = {}
    for tok in line.split():
        k, sep, v = tok.partition("=")
        if not sep:
            return None
        fields[k] = v
    if "rc" not in fields:
        return None
    if "pid" in fields and fields["pid"] != str(pid):
        return None
    if "start" in fields and fields["start"] != saved_start:
        return None
    try:
        return int(fields["rc"])
    except ValueError:
        return None


def wait_pidfd(pfd, limit_s):
    deadline = time.monotonic() + limit_s
    while True:
        rem = deadline - time.monotonic()
        if rem <= 0:
            r, _, _ = select.select([pfd], [], [], 0)
            return bool(r)
        try:
            r, _, _ = select.select([pfd], [], [], rem)
        except InterruptedError:
            continue
        if r:
            return True


# 1. Preferred path: ask the holder process over its Unix control socket.
if os.path.exists(ctl_path):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout_s + 10.0)
    connected = False
    try:
        os.chdir(os.path.dirname(ctl_path))
        sock.connect(os.path.basename(ctl_path))
        connected = True
        sock.sendall(f"STOP {pid} {saved_start} {timeout_s}\n".encode("ascii"))
        data = b""
        while b"\n" not in data:
            chunk = sock.recv(256)
            if not chunk:
                break
            data += chunk
        reply = data.decode("ascii", "replace").strip()
    except OSError:
        reply = ""
    finally:
        sock.close()
    if connected and reply:
        parts = reply.split(None, 1)
        kind = parts[0]
        if kind == "EXITED" and len(parts) == 2:
            rc = int(parts[1])
            if rc == 0:
                print("OK")
            else:
                print(f"EXITED {format_rc(rc)}")
            sys.exit(0)
        if kind == "ALREADY_DEAD" and len(parts) == 2:
            rc = int(parts[1])
            print(f"ALREADY_DEAD {format_rc(rc)}")
            sys.exit(0)
        if kind == "KILLED":
            print("KILLED")
            sys.exit(0)
        if kind == "MISMATCH":
            print("NOT_RUNNING")
            sys.exit(0)

# 2. If the holder already reaped an early-exited server, report that status.
recorded_rc = read_exit_file()
if recorded_rc is not None:
    print(f"ALREADY_DEAD {format_rc(recorded_rc)}")
    sys.exit(0)

# 3. Fallback (missing or unreachable control socket): verify identity after
#    opening a pidfd so signals can never hit a reused PID, stop the process,
#    and succeed only if the holder proves rc=0 in the exit record.
before = read_stat(pid)
if before is None or before[1] != saved_start or before[0] in ("Z", "X", "x"):
    print("NOT_RUNNING")
    sys.exit(0)

try:
    pidfd = os.pidfd_open(pid)
except OSError as err:
    if err.errno in (errno.ESRCH, errno.ENOENT, errno.EINVAL):
        print("NOT_RUNNING")
        sys.exit(0)
    raise

try:
    after = read_stat(pid)
    if after is None or after[1] != saved_start or after[0] in ("Z", "X", "x"):
        print("NOT_RUNNING")
        sys.exit(0)
    try:
        signal.pidfd_send_signal(pidfd, signal.SIGTERM)
    except ProcessLookupError:
        print("NOT_RUNNING")
        sys.exit(0)
    if wait_pidfd(pidfd, timeout_s):
        deadline = time.monotonic() + 0.5
        rc = read_exit_file()
        while rc is None and time.monotonic() < deadline:
            time.sleep(0.01)
            rc = read_exit_file()
        if rc == 0:
            print("OK")
        elif rc is not None:
            print(f"EXITED {format_rc(rc)}")
        else:
            print("UNVERIFIED")
        sys.exit(0)
    try:
        signal.pidfd_send_signal(pidfd, signal.SIGKILL)
    except ProcessLookupError:
        print("UNVERIFIED")
        sys.exit(0)
    wait_pidfd(pidfd, 5.0)
    print("KILLED")
finally:
    os.close(pidfd)
PY
}

cleanup_pid_sidecars() {
    local pid_file="$1"
    rm -f -- "$pid_file" "${pid_file}.ctl" "${pid_file}.exit"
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

    # Check control socket filename length (Linux AF_UNIX sun_path max is 108
    # bytes including NUL) before creating sidecars or launching the server.
    local ctl_name
    ctl_name="$(basename -- "$pid_file").ctl"
    if ((${#ctl_name} > 107)); then
        die "control socket filename too long (${#ctl_name} bytes, max 107): $ctl_name"
    fi

    if ! check_port_free "$host" "$port"; then
        die "port $host:$port is already in use; refusing to start server"
    fi

    mkdir -p -- "$(dirname -- "$pid_file")" "$(dirname -- "$log_file")"
    rm -f -- "${pid_file}.ctl" "${pid_file}.exit"

    local init_file="${pid_file}.init.$$"
    local init_err="${pid_file}.init.err.$$"
    rm -f -- "$init_file" "$init_err"

    local start_cleanup_armed=1
    local holder_pid="" holder_start="" server_pid="" starttime=""

    cleanup_start_on_exit() {
        ((start_cleanup_armed)) || return 0
        start_cleanup_armed=0
        if [[ -n "$server_pid" && -n "$starttime" ]]; then
            stop_server_verified "$pid_file" "$server_pid" "$starttime" 2 >/dev/null 2>&1 || true
        fi
        if [[ -n "$holder_pid" && -n "$holder_start" ]]; then
            if [[ "$(proc_identity_state "$holder_pid" "$holder_start")" == "ALIVE" ]]; then
                signal_pid_verified "$holder_pid" "$holder_start" TERM >/dev/null 2>&1 || true
                local deadline_h
                deadline_h=$(($(now_ms) + 5000))
                while [[ "$(proc_identity_state "$holder_pid" "$holder_start")" == "ALIVE" ]]; do
                    if (($(now_ms) >= deadline_h)); then
                        signal_pid_verified "$holder_pid" "$holder_start" KILL >/dev/null 2>&1 || true
                        break
                    fi
                    sleep 0.02
                done
            fi
            wait "$holder_pid" 2>/dev/null || true
        elif [[ -n "$holder_pid" ]]; then
            wait "$holder_pid" 2>/dev/null || true
        fi
        rm -f -- "$init_file" "$init_err"
        cleanup_pid_sidecars "$pid_file"
    }

    on_start_signal() {
        local code="$1"
        trap '' INT TERM HUP
        cleanup_start_on_exit
        exit "$code"
    }

    trap cleanup_start_on_exit EXIT
    trap 'on_start_signal 130' INT
    trap 'on_start_signal 143' TERM
    trap 'on_start_signal 129' HUP

    # Spawn a lightweight holder that prepares its control socket, signal pipe,
    # and log file BEFORE launching the server as a direct child, holds its
    # pidfd (preventing PID-reuse signal races), and captures its exact exit
    # status for `bench-server.sh stop`.
    python3 - "$pid_file" "$log_file" "$PROC_ROOT" "$init_file" "$@" \
        </dev/null >/dev/null 2>"$init_err" <<'PY' &
import os
import select
import signal
import socket
import subprocess
import sys
import time

pid_file = os.path.abspath(sys.argv[1])
log_file = os.path.abspath(sys.argv[2])
proc_root = sys.argv[3]
init_file = os.path.abspath(sys.argv[4])
cmd = sys.argv[5:]

pid_dir = os.path.dirname(pid_file)
ctl_name = os.path.basename(pid_file) + ".ctl"
ctl_path = os.path.join(pid_dir, ctl_name)
exit_file = pid_file + ".exit"


def write_atomic(path, text):
    tmp = f"{path}.tmp.{os.getpid()}"
    with open(tmp, "w", encoding="ascii") as out:
        out.write(text)
        out.flush()
    os.replace(tmp, path)


def read_stat(target_pid):
    try:
        with open(f"{proc_root}/{target_pid}/stat", "rb") as f:
            raw = f.read()
    except OSError:
        return None
    _, sep, tail = raw.rpartition(b") ")
    if not sep:
        return None
    fields = tail.split()
    if len(fields) < 20:
        return None
    state = fields[0].decode("ascii", "replace")
    starttime = fields[19].decode("ascii", "replace")
    if not starttime.isdigit():
        return None
    return state, starttime


def wait_pidfd(pfd, limit_s):
    deadline = time.monotonic() + limit_s
    while True:
        rem = deadline - time.monotonic()
        if rem <= 0:
            r, _, _ = select.select([pfd], [], [], 0)
            return bool(r)
        try:
            r, _, _ = select.select([pfd], [], [], rem)
        except InterruptedError:
            continue
        if r:
            return True


def unlink_quiet(path):
    try:
        os.unlink(path)
    except OSError:
        pass


def fail_init(msg):
    try:
        write_atomic(init_file, f"ERR {msg}\n")
    except OSError:
        pass
    sys.exit(1)


if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
    fail_init("pidfd support is required")

if len(os.fsencode(ctl_name)) > 107:
    fail_init(f"control socket filename too long: {ctl_name}")

sig_r, sig_w = os.pipe()
os.set_blocking(sig_r, False)
os.set_blocking(sig_w, False)
for sig_num in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig_num, lambda _n, _f: None)
signal.set_wakeup_fd(sig_w, warn_on_full_buffer=False)

ctl_sock = None
log_fd = None
proc = None
pidfd = None
try:
    orig_cwd = os.getcwd()
    os.chdir(pid_dir)
    unlink_quiet(ctl_name)
    unlink_quiet(exit_file)
    ctl_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    ctl_sock.bind(ctl_name)
    ctl_sock.listen(4)
    os.chdir(orig_cwd)

    log_fd = open(log_file, "wb")
    if select.select([sig_r], [], [], 0)[0]:
        raise RuntimeError("interrupted before server launch")

    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=log_fd,
        stderr=log_fd,
        close_fds=True,
    )
    log_fd.close()
    log_fd = None

    pidfd = os.pidfd_open(proc.pid)
    stat_info = read_stat(proc.pid)
    if stat_info is None or stat_info[0] in ("Z", "X", "x") or proc.poll() is not None:
        rc = proc.wait()
        raise RuntimeError(f"server pid {proc.pid} exited immediately on startup (rc={rc})")

    starttime = stat_info[1]
    write_atomic(pid_file, f"{proc.pid} {starttime}\n")
except Exception as err:
    if log_fd is not None:
        log_fd.close()
    if proc is not None and proc.poll() is None:
        try:
            if pidfd is not None:
                signal.pidfd_send_signal(pidfd, signal.SIGTERM)
                if not wait_pidfd(pidfd, 2.0):
                    signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                    wait_pidfd(pidfd, 5.0)
            else:
                proc.kill()
        except OSError:
            pass
        try:
            proc.wait(timeout=5.0)
        except Exception:
            pass
    if pidfd is not None:
        os.close(pidfd)
    if ctl_sock is not None:
        ctl_sock.close()
    unlink_quiet(ctl_path)
    unlink_quiet(pid_file)
    os.close(sig_r)
    os.close(sig_w)
    fail_init(str(err))

# Detach stderr before signaling readiness so cmd_start's init_err can be removed.
devnull = os.open(os.devnull, os.O_WRONLY)
os.dup2(devnull, 2)
os.close(devnull)

write_atomic(init_file, f"OK {proc.pid} {starttime}\n")

try:
    while True:
        try:
            rlist, _, _ = select.select([ctl_sock, pidfd, sig_r], [], [])
        except InterruptedError:
            continue

        if sig_r in rlist:
            try:
                signal.pidfd_send_signal(pidfd, signal.SIGTERM)
            except ProcessLookupError:
                pass
            if not wait_pidfd(pidfd, 2.0):
                try:
                    signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                wait_pidfd(pidfd, 5.0)
            rc = proc.wait() if proc.poll() is not None else -9
            write_atomic(exit_file, f"pid={proc.pid} start={starttime} rc={rc}\n")
            break

        if pidfd in rlist:
            rc = proc.wait()
            write_atomic(exit_file, f"pid={proc.pid} start={starttime} rc={rc}\n")
            break

        if ctl_sock in rlist:
            conn, _ = ctl_sock.accept()
            try:
                req = conn.recv(256).decode("ascii", "replace").strip()
                parts = req.split()
                if len(parts) == 4 and parts[0] == "STOP":
                    req_pid = int(parts[1])
                    req_start = parts[2]
                    stop_timeout = float(parts[3])
                    if req_pid != proc.pid or req_start != starttime:
                        conn.sendall(b"MISMATCH\n")
                        continue
                    if proc.poll() is not None:
                        rc = proc.wait()
                        reply = f"ALREADY_DEAD {rc}\n"
                    else:
                        try:
                            signal.pidfd_send_signal(pidfd, signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                        if wait_pidfd(pidfd, stop_timeout):
                            rc = proc.wait()
                            reply = f"EXITED {rc}\n"
                        else:
                            try:
                                signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                            wait_pidfd(pidfd, 5.0)
                            rc = proc.wait() if proc.poll() is not None else -9
                            reply = f"KILLED {rc}\n"
                    conn.sendall(reply.encode("ascii"))
                    break
            finally:
                conn.close()
finally:
    unlink_quiet(ctl_path)
    ctl_sock.close()
    os.close(pidfd)
    os.close(sig_r)
    os.close(sig_w)
PY
    holder_pid=$!
    local holder_info=""
    if holder_info="$(read_proc_stat "$holder_pid" 2>/dev/null)"; then
        read -r _ holder_start <<<"$holder_info"
    fi

    local init_deadline
    init_deadline=$(($(now_ms) + 10000))
    while [[ ! -f "$init_file" ]]; do
        if ! kill -0 "$holder_pid" 2>/dev/null; then
            break
        fi
        if (($(now_ms) >= init_deadline)); then
            break
        fi
        sleep 0.02
    done

    local init_line=""
    if [[ -f "$init_file" ]]; then
        IFS= read -r init_line <"$init_file" || true
    fi
    local holder_err=""
    if [[ -s "$init_err" ]]; then
        holder_err="$(cat "$init_err" 2>/dev/null || true)"
    fi
    rm -f -- "$init_file" "$init_err"

    if [[ "$init_line" != OK\ * ]]; then
        if [[ "$init_line" == ERR\ * ]]; then
            die "${init_line#ERR } (see $log_file)"
        fi
        if [[ -n "$holder_err" ]]; then
            die "server holder failed: $holder_err (see $log_file)"
        fi
        die "server failed to start before its identity could be recorded (see $log_file)"
    fi

    local _ok
    read -r _ok server_pid starttime <<<"$init_line"

    local deadline pstate ready=0
    deadline=$(($(now_ms) + $(secs_to_ms "$ready_timeout")))
    while true; do
        pstate="$(proc_identity_state "$server_pid" "$starttime")"
        if [[ "$pstate" != "ALIVE" ]]; then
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
                die "server pid $server_pid died right as readiness succeeded (see $log_file)"
            fi
            start_cleanup_armed=0
            trap - EXIT INT TERM HUP
            exit 0
        fi

        if (($(now_ms) >= deadline)); then
            break
        fi
        sleep 0.05
    done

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

    local outcome
    outcome="$(stop_server_verified "$pid_file" "$pid" "$saved_start" "$timeout_s")"
    cleanup_pid_sidecars "$pid_file"

    case "$outcome" in
        OK)
            exit 0
            ;;
        EXITED\ *)
            die "server pid $pid failed during shutdown (${outcome#EXITED })"
            ;;
        ALREADY_DEAD\ *)
            die "server pid $pid (starttime $saved_start) is not running (died earlier, ${outcome#ALREADY_DEAD })"
            ;;
        NOT_RUNNING)
            die "server pid $pid (starttime $saved_start) is not running (died earlier or PID reused)"
            ;;
        KILLED)
            die "server pid $pid did not exit after SIGTERM within ${timeout_s}s; sent SIGKILL"
            ;;
        UNVERIFIED)
            die "server pid $pid stopped without control socket; clean exit status could not be proved"
            ;;
        *)
            die "unexpected stop outcome for server pid $pid: $outcome"
            ;;
    esac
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
    local out_file="" events_out=""
    while (($# > 0)); do
        case "$1" in
            --out)
                (($# >= 2)) || die_usage "--out needs a value"
                out_file="$2"; shift 2 ;;
            --events-out)
                (($# >= 2)) || die_usage "--events-out needs a value"
                events_out="$2"; shift 2 ;;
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
    local events_status=0
    if [[ -n "$events_out" ]]; then
        mkdir -p -- "$(dirname -- "$events_out")"
        cat -- "$cg_dir/memory.events" >"$events_out" || events_status=$?
    fi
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
    return "$events_status"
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

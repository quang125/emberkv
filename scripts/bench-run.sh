#!/bin/bash -p
# Run one benchmark configuration under the Stage 9 measurement protocol
# (docs/stages/stage-9.md, T-9.2 acceptance 2 to 5):
#
#   1. Enforce the RAM limit via cgroup v2 (systemd-run --scope or a cgroup dir);
#      the kernel page cache counts toward memory.max and swap is disabled (0).
#   2. Prepare (ONLY with --execute --wipe <dev> --i-know-this-erases <dev>, and
#      after passing every safety refusal check).
#   3. Load data.
#   4. Warm up window by window until throughput is stable across
#      STABLE_WINDOW_COUNT consecutive windows.
#   5. Read /sys/block/<drive>/stat (sectors written, field 7), run measurement,
#      read it again; refuse counters that go backwards or wrap.
#   6. Repeat at least MIN_RUNS times and report median, min, max, and range.
#
# SAFETY: --dry-run is the default and only prints commands. A run without
# --wipe is diagnostic and does not satisfy the preparation protocol.
#
# Executions require live procfs and sysfs. The metadata collector has its own
# read-only test hooks; inherited hook variables are rejected here.
set -euo pipefail

LC_ALL=C
export LC_ALL

# --- Stability and protocol constants (defined once) ---

# Number of consecutive warm-up windows required before measuring (acceptance 3).
readonly STABLE_WINDOW_COUNT=3

# Maximum allowed relative spread across STABLE_WINDOW_COUNT consecutive windows:
#   ((max - min) / mean) * 100 <= STABLE_SPREAD_PCT
# Why 5%? Normal OS scheduling jitter, background compaction/GC bursts, and SSD
# wear-leveling noise stay under a few percent on a steady system, whereas cold
# warm-up transients (page-cache fill, hot-set promotion, log allocation, CPU
# boost ramp) drift by 10%-100%+. Using max-to-min spread over all 3 windows
# (not only adjacent pairs) also rejects slow monotonic drift (e.g. +4%, +4%).
readonly STABLE_SPREAD_PCT=5

# Minimum repetitions per configuration (acceptance 5).
readonly MIN_RUNS=3

# Linux /sys/block/<drive>/stat field 7 ("sectors written") is always counted
# in 512-byte sectors regardless of logical or physical sector size.
readonly SECTOR_BYTES=512
# How long a workload may take to stop after SIGTERM and then after SIGKILL.
readonly STOP_TERM_TENTHS=100
readonly STOP_KILL_TENTHS=100
# ext4 otherwise zeroes inode tables and the journal from a kernel thread after
# mount, and those writes would be counted as writes of the system measured.
readonly MKFS_NO_LAZY=lazy_itable_init=0,lazy_journal_init=0
# libblkid stops quietly at a read error, so both ends of the device (where the
# signatures live) must be readable before an empty probe result counts.
readonly READ_CHECK_PY='# signature-read-check
import os, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
size = os.lseek(fd, 0, os.SEEK_END)
count = min(size, 1 << 20)
if count <= 0:
    sys.exit(1)
for offset in (0, size - count):
    if len(os.pread(fd, count, offset)) != count:
        sys.exit(1)'
readonly MAX_SIGNED=9223372036854775807

readonly SAFE_BIN=/usr/bin SAFE_SBIN=/usr/sbin
readonly ENV_SCRIPT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/bench-env.sh"
readonly LIVE_PROC_ROOT=/proc LIVE_SYS_ROOT=/sys
readonly PROC_ROOT="$LIVE_PROC_ROOT" SYS_ROOT="$LIVE_SYS_ROOT"

# --- Stopping the workload: who may be signalled, and why it is one of ours ---
#
# This script runs as root and sends no signal at all. Each run has a supervisor
# (below) that the script asks to stop by closing a pipe; the pipe also closes if
# the script itself dies. Only the supervisor signals, and only:
#   1. the members of the workload's cgroup, first. Each is opened as a pidfd,
#      its start time (/proc/<pid>/stat) and its membership are checked again,
#      and the signal goes through the pidfd, so it cannot reach a process that
#      later got the same id;
#   2. the worker and its process group. The worker is the supervisor's child and
#      stays unreaped until after the last signal, so the kernel cannot give its
#      id, which is also the group and session id, to anybody else.
# A process counts as stopped when all its threads are dead or zombies.
# The supervisor is a subreaper. It reports processes that leave both the
# group and cgroup and leaves them running. It treats any process moved into
# the benchmark cgroup as workload. SIGKILL of the supervisor runs no cleanup.
readonly SUPERVISOR_PY='# workload-supervisor
import ctypes, errno, os, select, signal, sys, time

join, report, prefix, unit, status = sys.argv[1:6]
term_tenths, kill_tenths, controller = (int(a) for a in sys.argv[6:9])
command = sys.argv[9:]
me = os.getpid()
worker = 0


def say(text):
    try:
        print("bench-run: " + text, file=sys.stderr, flush=True)
    except OSError:
        pass


def finish(state, code):
    tmp = "%s.tmp.%d" % (status, me)
    with open(tmp, "w") as out:
        out.write(state + "\n")
        out.flush()
    os.replace(tmp, status)
    os._exit(code)


def listdir_retry(path):
    while True:
        try:
            return os.listdir(path)
        except InterruptedError:
            continue


def read_stat(path):
    try:
        with open(path, "rb") as source:
            _, separator, tail = source.read().rpartition(b")")
    except (FileNotFoundError, ProcessLookupError):
        return None
    fields = tail.split()
    if not separator or len(fields) < 20 or len(fields[0]) != 1:
        raise ValueError("incomplete process stat")
    return fields[0].decode("ascii"), int(fields[1]), int(fields[2]), fields[19]


def stat(pid):
    try:
        return read_stat("/proc/%d/stat" % pid)
    except (PermissionError, ValueError):
        return None


def running(pid):
    # A zombie leader can still have live threads. Re-scan if a thread
    # vanishes mid-pass so a retiring thread cannot hide its replacement.
    tasks = "/proc/%d/task" % pid
    for _ in range(32):
        vanished = False
        try:
            for tid in listdir_retry(tasks):
                info = read_stat(tasks + "/" + tid + "/stat")
                if info is None:
                    vanished = True
                elif info[0] not in "ZXx":
                    return True
        except (FileNotFoundError, ProcessLookupError):
            return False
        except (PermissionError, ValueError):
            # For a known workload process, an unreadable state is unconfirmed.
            return True
        if not vanished:
            return False
    return True


def processes():
    return [int(name) for name in listdir_retry("/proc") if name.isdigit()]


def cgroup():
    if join:
        return join
    try:
        with open(report) as source:
            path = source.readline().rstrip("\n")
    except FileNotFoundError:
        return ""
    # Only the scope that this invocation created, whatever the file says.
    if path.startswith(prefix) and "/../" not in path and os.path.basename(path) == unit + ".scope":
        return path
    return ""


def members():
    directory = cgroup()
    if not directory or not os.path.isdir(directory):
        return []
    try:
        with open(directory + "/cgroup.procs") as source:
            return [int(line) for line in source.read().split()]
    except OSError:
        if os.path.isdir(directory):
            raise
        return []


def alive():
    found = set(members())
    found.add(worker)
    for pid in processes():
        info = stat(pid)
        if info is not None and info[2] == worker:
            found.add(pid)
    return [pid for pid in found if pid > 0 and pid != me and running(pid)]


def signal_member(pid, number):
    if pid <= 1 or pid in (me, controller):
        return
    before = stat(pid)
    if before is None:
        return
    try:
        handle = os.pidfd_open(pid)
    except OSError as error:
        # A PID that disappears can reappear as a TID, which pidfd_open rejects.
        if error.errno in (errno.ESRCH, errno.ENOENT, errno.EINVAL, errno.EACCES, errno.EPERM):
            return
        raise
    try:
        after = stat(pid)
        if after is not None and after[3] == before[3] and pid in members():
            signal.pidfd_send_signal(handle, number)
    except (PermissionError, ProcessLookupError):
        pass
    finally:
        os.close(handle)


def signal_all(number):
    directory = cgroup()
    if number == signal.SIGKILL and directory and os.path.exists(directory + "/cgroup.kill"):
        try:
            with open(directory + "/cgroup.kill", "w") as out:
                out.write("1\n")
        except OSError:
            pass
    for pid in members():
        signal_member(pid, number)
    # Safe: the worker is not reaped yet.
    for send in (os.killpg, os.kill):
        try:
            send(worker, number)
        except ProcessLookupError:
            pass


def adopted():
    for pid in processes():
        if pid != worker:
            info = stat(pid)
            if info is not None and info[1] == me:
                yield pid


# Reap adopted orphans as they exit, while reserving the worker PID.
def reap_orphans():
    while True:
        try:
            info = os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return
        if info is None:
            return
        if info.si_pid == worker:
            # P_ALL can keep returning the unreaped worker first.
            for pid in adopted():
                try:
                    os.waitpid(pid, os.WNOHANG)
                except ChildProcessError:
                    pass
            return
        os.waitpid(info.si_pid, 0)


def stopped_within(tenths):
    for _ in range(tenths):
        reap_orphans()
        if not alive():
            return True
        time.sleep(0.1)
    return not alive()


quiet = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT, signal.SIGPIPE)
for number in quiet:
    signal.signal(number, signal.SIG_IGN)
libc = ctypes.CDLL(None, use_errno=True)
if (libc.prctl(36, 1, 0, 0, 0) != 0 or not hasattr(os, "pidfd_open")
        or not hasattr(signal, "pidfd_send_signal")):
    say("error: the workload supervisor needs child subreapers and pidfds")
    finish("stopped", 126)
os.setsid()
# The supervisor needs only the control pipe on stdin and its output streams.
for name in listdir_retry("/proc/self/fd"):
    fd = int(name)
    if fd > 2:
        os.closerange(fd, fd + 1)
wake_read, wake_write = os.pipe()
os.set_blocking(wake_write, False)
signal.signal(signal.SIGCHLD, lambda number, frame: None)
signal.siginterrupt(signal.SIGCHLD, False)
signal.set_wakeup_fd(wake_write, warn_on_full_buffer=False)
try:
    worker = os.fork()
except OSError as error:
    say("error: cannot start the workload: %s" % error)
    finish("stopped", 126)
if worker == 0:
    try:
        signal.set_wakeup_fd(-1)
        os.close(wake_read)
        os.close(wake_write)
        for number in quiet + (signal.SIGCHLD, signal.SIGXFSZ):
            signal.signal(number, signal.SIG_DFL)
        os.setsid()
        with open("/dev/null", "rb") as null:
            os.dup2(null.fileno(), 0)
        if join:
            with open(join + "/cgroup.procs", "w") as out:
                out.write("%d\n" % os.getpid())
        os.execv(command[0], command)
    except BaseException as error:
        say("error: cannot start the workload: %s" % error)
    os._exit(126)

try:
    # Run until the worker ends or the controller asks to stop (or is gone).
    while True:
        reap_orphans()
        if not running(worker):
            break
        ready = select.select([0, wake_read], [], [])[0]
        if wake_read in ready:
            os.read(wake_read, 4096)
        if 0 in ready:
            break
    if alive():
        say("stopping workload processes that are still running")
        signal_all(signal.SIGTERM)
        if not stopped_within(term_tenths):
            signal_all(signal.SIGKILL)
            if not stopped_within(kill_tenths):
                say("error: cannot confirm that the workload stopped (process group %d)" % worker)
                finish("unconfirmed", 125)
    reap_orphans()
    escaped = [pid for pid in adopted() if running(pid)]
    for pid in escaped:
        say("error: process %d is still running outside the workload process group "
            "and cgroup; it was not signalled" % pid)
    pid, wait_status = os.waitpid(worker, os.WNOHANG)
    if pid == 0:
        raise RuntimeError("worker is still running")
    code = os.waitstatus_to_exitcode(wait_status)
except Exception as error:
    say("error: cannot confirm that the workload stopped: %s" % error)
    try:
        signal_all(signal.SIGKILL)
    except Exception:
        try:
            # The worker is still unreaped, so its group id is still ours.
            os.killpg(worker, signal.SIGKILL)
        except OSError:
            pass
    finish("unconfirmed", 125)
finish("escaped" if escaped else "stopped", code if code >= 0 else 128 - code)
'

# --- Defaults for CLI arguments ---
RUN_NAME=""
DRIVE=""
MEM_LIMIT=""
CGROUP_MODE="systemd"
CGROUP_DIR=""
RUNS="$MIN_RUNS"
DRY_RUN=1
WIPE_DEV=""
CONFIRM_WIPE=""
ERASE_SIGNATURE=""
PREPARE_MODE="both"
FS_TYPE="ext4"
MKFS_OPTS=""
MOUNT_OPTS="noatime"
MOUNT_POINT=""
WARMUP_MAX_WINDOWS=20
LOAD_CMD=""
WARMUP_CMD=""
MEASURE_CMD=""
OUT_DIR=""
SYSTEM_VERSIONS=()

# --- Mutable execution state tracked for cleanup trap ---
PREPARED_MOUNT_ID=""
PREPARED_THIS_RUN=0
ORIG_CGROUP_MEM_MAX=""
CHANGED_CGROUP_MEM_MAX=0
ORIG_CGROUP_SWAP_MAX=""
CHANGED_CGROUP_SWAP_MAX=0
MAIN_PID="$$"
INITIAL_SIGNATURES=""
OWN_EXT4_UUID=""
MOUNT_PENDING=0
# The supervisor of the current run and the pipe that asks it to stop.
SUPERVISOR_PID=""
CONTROL_FD=""
CONTROL_READ_FD=""
PREVIOUS_BACKGROUND=""
WORKLOAD_LAUNCHING=0
WORKLOAD_CGROUP_FILE=""
WORKLOAD_STATUS_FILE=""
WORKLOAD_UNIT=""

usage() {
    cat <<EOF
usage: scripts/bench-run.sh [options]

Default mode is --dry-run (prints commands only; never executes anything).

Required options:
  --name <label>                  Configuration name
  --drive <device>                Whole block device for /sys/block/<drive>/stat
  --mem-limit <size>              cgroup v2 memory limit (e.g. 8G, 512M, 8589934592)
  --load-cmd <cmd>                Data load command (run inside cgroup v2; BENCH_RUN_INDEX=1..N)
  --warmup-cmd <cmd>              One warm-up window command; prints ops_per_s=<n> or <n>
  --measure-cmd <cmd>             Measurement command; prints ops_per_s=<n>

Protocol options:
  --runs <n>                      Number of runs, integer >= $MIN_RUNS (default: $MIN_RUNS)
  --cgroup-mode <systemd|dir>     cgroup v2 enforcement (default: systemd)
  --cgroup-dir <path>             Existing cgroup v2 directory (required for --cgroup-mode dir)
  --warmup-max-windows <n>        Fail if warm-up does not stabilize in <n> windows (default: 20)
  --out-dir <dir>                 Output directory for logs and summary.json (default: ./bench-results/<name>);
                                  results of an earlier run there are moved to <dir>/previous.*
  --system-version <name=cmd>     Probe the measured system version for each run (repeatable)

Execution & safety options:
  --dry-run                       Print planned commands only (DEFAULT)
  --execute                       Actually execute the protocol
  --wipe <device>                 Wipe whole block device before each run (otherwise diagnostic only)
  --i-know-this-erases <device>   Must match the --wipe argument exactly
  --erase-signature <type,...>    Also needed to wipe a device that carries on-disk signatures:
                                  name every type found, as the refusal prints them (e.g. ext4)
  --prepare-mode <blkdiscard|mkfs|both>  Prepare step when wiping (default: both)
  --fs <fstype>                   Filesystem for mkfs (ext4)
  --mkfs-opts <opts>              Supported ext4 options: -q, -b, -i, -I, -m
                                  (mkfs.ext4 always runs with -E $MKFS_NO_LAZY)
  --mount-opts <opts>             Allowed flags: noatime, relatime, strictatime, nodiratime,
                                  discard, nodiscard, sync, async (default: noatime)
  --mount-point <dir>             Mount point (required when prepare-mode is mkfs or both with --wipe, must already exist)
  -h, --help                      Show this help

Stability rule (fixed constants):
  STABLE_WINDOW_COUNT=$STABLE_WINDOW_COUNT, STABLE_SPREAD_PCT=$STABLE_SPREAD_PCT%
EOF
}

die() {
    echo "bench-run: error: $*" >&2
    exit 1
}

die_usage() {
    echo "bench-run: usage error: $*" >&2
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

# Compare nonnegative, normalized decimal strings without parsing as octal or float.
decimal_le() {
    ((${#1} < ${#2})) || { ((${#1} == ${#2})) && [[ "$1" == "$2" || "$1" < "$2" ]]; }
}

parse_size_bytes() {
    local raw="$1" num unit mult=1 ceiling
    [[ "$raw" =~ ^0*([1-9][0-9]*)([KkMmGgTt][Bb]?)?$ ]] || return 1
    num="${BASH_REMATCH[1]}"
    unit="${BASH_REMATCH[2]}"
    case "$unit" in
        [Kk]*) mult=1024 ;;
        [Mm]*) mult=$((1024 ** 2)) ;;
        [Gg]*) mult=$((1024 ** 3)) ;;
        [Tt]*) mult=$((1024 ** 4)) ;;
    esac
    ceiling=$((MAX_SIGNED / mult))
    decimal_le "$num" "$ceiling" || return 1
    printf '%s' "$((num * mult))"
}

# Return 0 if the STABLE_WINDOW_COUNT throughput values are stable within
# STABLE_SPREAD_PCT%, else 1.
is_stable_window() {
    if (($# != STABLE_WINDOW_COUNT)); then
        return 1
    fi
    awk -v spread="$STABLE_SPREAD_PCT" '
        BEGIN {
            min = ""; max = ""; sum = 0; n = 0
            for (i = 1; i < ARGC; i++) {
                v = ARGV[i]
                if (v !~ /^[0-9]+(\.[0-9]+)?$/ || v + 0 <= 0) exit 1
                v = v + 0
                if (min == "" || v < min) min = v
                if (max == "" || v > max) max = v
                sum += v
                n++
            }
            if (n == 0) exit 1
            mean = sum / n
            if (mean <= 0) exit 1
            if ((max - min) * 100 <= (spread + 1e-12) * mean) exit 0
            exit 1
        }
    ' "$@"
}

# Compute "median min max range" from one or more numeric arguments.
compute_stats() {
    if (($# < 1)); then
        return 1
    fi
    local v
    for v in "$@"; do
        if [[ ! "$v" =~ ^-?[0-9]+(\.[0-9]+)?$ ]]; then
            return 1
        fi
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
            printf "%.17g %.17g %.17g %.17g\n", med, min, max, range
        }
    '
}

# Read sectors_written (field 7) from <sys_root>/block/<drive_name>/stat.
read_sectors_written() {
    local drive_name="$1"
    local stat_file="$SYS_ROOT/block/$drive_name/stat"
    if [[ ! -r "$stat_file" ]]; then
        echo "bench-run: error: cannot read $stat_file" >&2
        return 1
    fi
    local val="" field
    local lines=() fields=()
    mapfile -t lines <"$stat_file" || lines=()
    if ((${#lines[@]} == 1)); then
        IFS=$' \t' read -r -a fields <<<"${lines[0]}"
        if ((${#fields[@]} >= 11)); then
            val="${fields[6]}"
            for field in "${fields[@]}"; do
                [[ "$field" =~ ^[0-9]+$ ]] || val=""
            done
        fi
    fi
    if [[ -z "$val" ]]; then
        echo "bench-run: error: malformed stat file $stat_file" >&2
        return 1
    fi
    if [[ ! "$val" =~ ^[0-9]+$ ]]; then
        echo "bench-run: error: non-integer sectors_written in $stat_file: $val" >&2
        return 1
    fi
    printf '%s' "$val"
}

# Compute bytes written from two sectors_written snapshots.
# Fails (returns 1) if the counter is invalid, went backwards, or wrapped.
sector_delta_bytes() {
    local before="$1" after="$2"
    if [[ ! "$before" =~ ^[0-9]+$ || ! "$after" =~ ^[0-9]+$ ]]; then
        echo "bench-run: error: invalid sector counter values: before=$before after=$after" >&2
        return 1
    fi
    [[ "$before" =~ ^0*([0-9]+)$ ]]
    before="${BASH_REMATCH[1]}"
    [[ "$after" =~ ^0*([0-9]+)$ ]]
    after="${BASH_REMATCH[1]}"
    if ! decimal_le "$before" "$after"; then
        echo "bench-run: error: drive stat sectors_written went backwards or wrapped ($before -> $after)" >&2
        return 1
    fi
    # Subtract digit by digit so even a one-sector change above 2^53 is exact.
    local i j digit sub borrow=0 delta=""
    j=$(("${#before}" - 1))
    for ((i = ${#after} - 1; i >= 0; i--)); do
        sub=0
        if ((j >= 0)); then
            sub="${before:j:1}"
            j=$((j - 1))
        fi
        digit=$((${after:i:1} - sub - borrow))
        borrow=0
        if ((digit < 0)); then
            digit=$((digit + 10))
            borrow=1
        fi
        delta="$digit$delta"
    done
    [[ "$delta" =~ ^0*([0-9]+)$ ]]
    delta="${BASH_REMATCH[1]}"
    if ! decimal_le "$delta" "$((MAX_SIGNED / SECTOR_BYTES))"; then
        echo "bench-run: error: byte delta exceeds supported integer range" >&2
        return 1
    fi
    printf '%s
' "$((delta * SECTOR_BYTES))"
}

compute_byte_stats() {
    if (($# < 1)); then
        return 1
    fi
    local v ordered count min max lo hi mid
    local normal=()
    for v in "$@"; do
        [[ "$v" =~ ^0*([0-9]+)$ ]] || return 1
        normal+=("${BASH_REMATCH[1]}")
    done
    ordered="$(printf '%s\n' "${normal[@]}" | sort -n)" || return 1
    local values=()
    mapfile -t values <<<"$ordered"
    count="${#values[@]}"
    min="${values[0]}"
    max="${values[count-1]}"
    lo="${values[(count-1)/2]}"
    hi="${values[count/2]}"
    mid=$((lo + (hi - lo) / 2))
    if (((hi - lo) % 2)); then mid+=.5; fi
    printf '%s %s %s %s\n' "$mid" "$min" "$max" "$((max - min))"
}

# Extract a metric (e.g. ops_per_s) from command output.
extract_metric() {
    local text="$1" key="$2"
    local val
    val="$(awk -v k="$key" '
        BEGIN { prefix = k "=" }
        index($0, prefix) == 1 { found = 1; value = substr($0, length(prefix) + 1); next }
        NF == 1 && $1 ~ /^[0-9]+(\.[0-9]+)?$/ { fallback = $1 }
        END {
            if (found) print value
            else if (k == "ops_per_s") print fallback
        }
    ' <<<"$text")" || return 1
    trim "$val"
}

# The destructive path only uses these installed tools, with an empty environment.
# Bash -p prevents startup files and exported functions from running in this script.
clean_exec() (
    exec -c "$@"
)

canonical_path() {
    local path
    path="$(clean_exec "$SAFE_BIN/readlink" -e -- "$1" && printf '.')" || return 1
    path="${path%$'\n.'}"
    [[ "$path" != *$'\n'* ]] || return 1
    printf '%s' "$path"
}

wipe_refusal() {
    die "refusing to wipe $WIPE_DEV: $*"
}

block_id() {
    local info
    info="$(clean_exec "$SAFE_BIN/stat" -Lc '%F:%Hr:%Lr' -- "$1")" || return 1
    [[ "$info" =~ ^block\ special\ file:([0-9]+:[0-9]+)$ ]] || return 1
    printf '%s' "${BASH_REMATCH[1]}"
}

sys_entry() {
    local entry
    entry="$(canonical_path "$SYS_ROOT/dev/block/$1")" || return 1
    [[ "$entry" == "$SYS_ROOT"/devices/* ]] || return 1
    printf '%s' "$entry"
}

# Linux encodes these four characters in mountinfo and /proc/swaps paths.
decode_proc_path() {
    local path="$1"
    path="${path//\\040/ }"
    path="${path//\\011/$'\t'}"
    path="${path//\\012/$'\n'}"
    path="${path//\\134/\\}"
    printf '%s.' "$path"
}

# Include partitions and recursive holders in mount and swap checks.
# Any partition or active holder also blocks a wipe by itself.
collect_wipe_ids() {
    local -A seen=()
    local queue=("$WIPE_SYS") entry id children name child holders
    local index=0
    WIPE_IDS=""
    WIPE_HOLDER=""
    WIPE_PARTITION=""
    while ((index < ${#queue[@]})); do
        entry="${queue[index]}"
        index=$((index + 1))
        IFS= read -r id <"$entry/dev" || wipe_refusal "cannot read $entry/dev"
        [[ "$id" =~ ^[0-9]+:[0-9]+$ ]] || wipe_refusal "invalid device number in $entry/dev"
        [[ -z "${seen[$id]+yes}" ]] || continue
        seen[$id]=1
        WIPE_IDS+="$id"$'\n'

        children="$(clean_exec "$SAFE_BIN/ls" -1A -- "$entry")" ||
            wipe_refusal "cannot enumerate partitions of $entry"
        while IFS= read -r name; do
            [[ -n "$name" ]] || continue
            child="$entry/$name"
            if [[ -d "$child" && ! -L "$child" ]]; then
                [[ -r "$child" && -x "$child" ]] || wipe_refusal "cannot inspect $child"
                if [[ -e "$child/partition" || -L "$child/partition" ]]; then
                    WIPE_PARTITION="${WIPE_PARTITION:-$name}"
                    queue+=("$child")
                fi
            fi
        done <<<"$children"

        holders="$(clean_exec "$SAFE_BIN/ls" -1A -- "$entry/holders")" ||
            wipe_refusal "cannot read holders of $entry"
        while IFS= read -r name; do
            [[ -n "$name" ]] || continue
            child="$(canonical_path "$entry/holders/$name")" ||
                wipe_refusal "cannot resolve holder $name"
            [[ "$child" == "$SYS_ROOT"/devices/* ]] || wipe_refusal "invalid holder $name"
            WIPE_HOLDER="$name"
            queue+=("$child")
        done <<<"$holders"
    done
}

path_ids() {
    local info
    info="$(clean_exec "$SAFE_BIN/stat" -Lc '%Hd:%Ld %F:%Hr:%Lr' -- "$1")" || return 1
    [[ "$info" =~ ^([0-9]+:[0-9]+)\ .+:([0-9]+:[0-9]+)$ ]] || return 1
    printf '%s\n%s' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
}

check_mounts() {
    local snapshot="$1" local_view="$2" line id parent dev root target tail rest fs opts path
    local has_root=0
    while IFS= read -r line; do
        [[ "$line" == *' - '* ]] || wipe_refusal "malformed mountinfo"
        IFS=' ' read -r id parent dev root target _ <<<"${line%% - *}"
        tail="${line#* - }"
        [[ "$tail" == *' '* ]] || wipe_refusal "malformed mountinfo"
        fs="${tail%% *}"
        rest="${tail#* }"
        [[ "$rest" == *' '* ]] || wipe_refusal "malformed mountinfo"
        # Mount source (${rest%% *}) may be empty in valid kernel mountinfo lines
        # (e.g. "... - proc  rw"); super options follow the space after source.
        opts="${rest#* }"
        [[ "$id" =~ ^[0-9]+$ && "$parent" =~ ^[0-9]+$ && "$dev" =~ ^[0-9]+:[0-9]+$ &&
           "$root" == /* && "$target" == /* && -n "$fs" && -n "$opts" && "$opts" != *' '* ]] ||
            wipe_refusal "malformed mountinfo"
        [[ "$target" != / ]] || has_root=1
        if [[ $'\n'$WIPE_IDS$'\n' == *$'\n'"$dev"$'\n'* ]]; then
            if [[ "$target" == / ]]; then
                wipe_refusal "a device in the wipe tree holds the root filesystem"
            fi
            wipe_refusal "a device in the wipe tree is mounted at $target"
        fi

        path="$(decode_proc_path "$target")"
        if ((local_view)) && [[ "${path%.}" == "$MOUNT_PATH" ]]; then
            [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "stacked mounts at the mount point"
            MOUNT_AT_POINT="$id $dev"
        fi

        # Btrfs and some other filesystems report an anonymous device number.
        # Check Btrfs membership separately. Refuse unknown anonymous backings.
        if [[ "$fs" == btrfs ]]; then
            check_btrfs_devices
        elif [[ "$dev" == 0:* ]]; then
            case "$fs" in
                autofs|binfmt_misc|bpf|cgroup|cgroup2|configfs|debugfs|devpts|devtmpfs|efivarfs|fusectl|hugetlbfs|mqueue|nsfs|proc|pstore|ramfs|rpc_pipefs|securityfs|selinuxfs|sysfs|tmpfs|tracefs) ;;
                *)
                    wipe_refusal "cannot establish backing devices for $fs mounted at $target"
                    ;;
            esac
        fi
    done <<<"$snapshot"
    ((has_root)) || wipe_refusal "root filesystem missing from mountinfo"
}

# Kernel threads and zombies have no mount namespace to inspect. The comm
# field of /proc/.../stat can contain spaces and parentheses.
task_has_no_mount_namespace() {
    local line state flags
    line="$(clean_exec "$SAFE_BIN/cat" -- "$1/stat")" || return 1
    [[ "$line" == *') '* ]] || return 1
    IFS=' ' read -r state _ _ _ _ _ flags _ <<<"${line##*) }"
    if [[ "$state" == Z || "$state" == X ]]; then
        return 0
    fi
    [[ "$flags" =~ ^[0-9]{1,10}$ ]] && (((10#$flags & 0x00200000) != 0))
}

# Check other live mount namespaces visible through procfs as well as our own.
# A disappearing task is harmless; a live task we cannot inspect is ambiguous.
check_other_mount_namespaces() {
    local task ns snapshot
    local -A scanned=()
    for task in "$PROC_ROOT"/[1-9]*/task/[1-9]*; do
        [[ -d "$task" ]] || continue
        [[ ! "$task/ns/mnt" -ef "$PROC_ROOT/self/ns/mnt" ]] || continue
        if ! ns="$(clean_exec "$SAFE_BIN/readlink" -- "$task/ns/mnt")"; then
            if [[ -d "$task" ]] && ! task_has_no_mount_namespace "$task"; then
                wipe_refusal "cannot identify mount namespace of task ${task##*/}"
            fi
            continue
        fi
        [[ "$ns" =~ ^mnt:\[[0-9]+\]$ ]] || wipe_refusal "invalid mount namespace for task ${task##*/}"
        [[ -z "${scanned[$ns]+yes}" ]] || continue
        if ! snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$task/mountinfo")"; then
            [[ ! -d "$task" ]] || wipe_refusal "cannot read mountinfo of task ${task##*/}"
            continue
        fi
        # Verify the task did not switch namespaces while its snapshot was read.
        [[ "$(clean_exec "$SAFE_BIN/readlink" -- "$task/ns/mnt")" == "$ns" ]] ||
            wipe_refusal "mount namespace changed during inspection"
        check_mounts "$snapshot" 0
        scanned[$ns]=1
    done
}

check_btrfs_devices() {
    local fs dev id found=0
    [[ -r "$SYS_ROOT/fs/btrfs" && -x "$SYS_ROOT/fs/btrfs" ]] ||
        wipe_refusal "cannot read Btrfs mount membership"
    for fs in "$SYS_ROOT"/fs/btrfs/*/devices; do
        [[ -d "$fs" ]] || continue
        [[ -r "$fs" && -x "$fs" ]] || wipe_refusal "cannot read Btrfs mount membership"
        for dev in "$fs"/*; do
            [[ -L "$dev" ]] || wipe_refusal "cannot resolve Btrfs devices"
            IFS= read -r id <"$dev/dev" || wipe_refusal "cannot read Btrfs device number"
            [[ "$id" =~ ^[0-9]+:[0-9]+$ ]] || wipe_refusal "invalid Btrfs device number"
            if [[ $'\n'$WIPE_IDS$'\n' == *$'\n'"$id"$'\n'* ]]; then
                wipe_refusal "a device in the wipe tree belongs to a mounted Btrfs filesystem"
            fi
            found=1
        done
    done
    ((found)) || wipe_refusal "no devices found for mounted Btrfs"
}

check_swaps_and_loops() {
    local snapshot source type size used priority extra path ids id entries name backing
    snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$PROC_ROOT/swaps")" || wipe_refusal "cannot read swaps"
    [[ "${snapshot%%$'\n'*}" =~ ^Filename[[:space:]]+Type[[:space:]]+Size[[:space:]]+Used[[:space:]]+Priority[[:space:]]*$ ]] ||
        wipe_refusal "malformed swaps header"
    if [[ "$snapshot" == *$'\n'* ]]; then
        while IFS=$' \t' read -r source type size used priority extra; do
            [[ "$source" == /* && ( "$type" == partition || "$type" == file ) &&
               "$size" =~ ^[0-9]+$ && "$used" =~ ^[0-9]+$ && "$priority" =~ ^-?[0-9]+$ && -z "$extra" ]] ||
                wipe_refusal "malformed swaps entry"
            path="$(decode_proc_path "$source")"
            ids="$(path_ids "${path%.}")" || wipe_refusal "cannot identify active swap source $source"
            while IFS= read -r id; do
                if [[ $'\n'$WIPE_IDS$'\n' == *$'\n'"$id"$'\n'* ]]; then
                    wipe_refusal "active swap uses a device in the wipe tree"
                fi
            done <<<"$ids"
        done <<<"${snapshot#*$'\n'}"
    fi

    entries="$(clean_exec "$SAFE_BIN/ls" -1A -- "$SYS_ROOT/block")" || wipe_refusal "cannot enumerate loop devices"
    while IFS= read -r name; do
        [[ "$name" =~ ^loop[0-9]+$ ]] || continue
        path="$SYS_ROOT/block/$name"
        [[ -d "$path" && -r "$path" && -x "$path" ]] || wipe_refusal "cannot inspect loop device $name"
        [[ -e "$path/loop" ]] || continue
        backing="$(clean_exec "$SAFE_BIN/cat" -- "$path/loop/backing_file" && printf '.')" ||
            wipe_refusal "cannot read backing file for $name"
        backing="${backing%$'\n.'}"
        [[ "$backing" == /* ]] || wipe_refusal "invalid backing file for $name"
        ids="$(path_ids "$backing")" || wipe_refusal "cannot identify backing device for $name"
        while IFS= read -r id; do
            if [[ $'\n'$WIPE_IDS$'\n' == *$'\n'"$id"$'\n'* ]]; then
                wipe_refusal "$name uses a device in the wipe tree"
            fi
        done <<<"$ids"
    done <<<"$entries"
}

check_wipe_identity() {
    local path id node entry diskseq drive_id
    path="$(canonical_path "$WIPE_DEV")" || wipe_refusal "cannot resolve wipe device"
    [[ "$path" == "$WIPE_PATH" ]] || wipe_refusal "wipe path changed"
    id="$(block_id "$path")" || wipe_refusal "cannot identify wipe path"
    [[ "$id" == "$WIPE_ID" ]] || wipe_refusal "wipe device number changed"
    id="$(block_id "$WIPE_FD_PATH")" || wipe_refusal "cannot identify opened device"
    [[ "$id" == "$WIPE_ID" ]] || wipe_refusal "opened device number changed"
    node="$(clean_exec "$SAFE_BIN/stat" -Lc '%d:%i' -- "$path")" ||
        wipe_refusal "cannot identify wipe device node"
    [[ "$node" == "$WIPE_NODE" ]] || wipe_refusal "wipe device node changed"
    node="$(clean_exec "$SAFE_BIN/stat" -Lc '%d:%i' -- "$WIPE_FD_PATH")" ||
        wipe_refusal "cannot identify opened device node"
    [[ "$node" == "$WIPE_NODE" ]] || wipe_refusal "opened device node changed"
    drive_id="$(block_id "$DRIVE")" || wipe_refusal "cannot identify --drive"
    [[ "$drive_id" == "$WIPE_ID" ]] || wipe_refusal "--drive and --wipe identify different devices"
    entry="$(sys_entry "$id")" || wipe_refusal "cannot resolve opened device in sysfs"
    [[ "$entry" == "$WIPE_SYS" ]] || wipe_refusal "sysfs device changed"
    IFS= read -r diskseq <"$entry/diskseq" || wipe_refusal "cannot read disk sequence number"
    [[ "$diskseq" == "$WIPE_DISKSEQ" ]] || wipe_refusal "disk sequence number changed"
}

# True when every thread of the process is a zombie or dead: nothing is open.
process_has_exited() {
    local task line found=0
    for task in "$1"/task/[1-9]*; do
        [[ -d "$task" ]] || continue
        line="$(clean_exec "$SAFE_BIN/cat" -- "$task/stat" 2>/dev/null)" || return 1
        [[ "$line" == *') '* && "${line##*) }" == [ZX]' '* ]] || return 1
        found=1
    done
    ((found))
}

# Refuse if one stat result of an open file or mapping is in the wipe tree.
check_file_use() {
    local info="$1" pid="$2" kind="$3" name="$4" fs_dev ftype rdev use="holds an open file on"
    [[ "$info" =~ ^([0-9]+:[0-9]+)\ (.+):([0-9]+:[0-9]+)$ ]] ||
        wipe_refusal "cannot identify open file descriptor or mapping $name of pid $pid"
    fs_dev="${BASH_REMATCH[1]}"
    ftype="${BASH_REMATCH[2]}"
    rdev="${BASH_REMATCH[3]}"
    [[ "$kind" == fd ]] || use="maps a file on"
    if [[ $'\n'$WIPE_IDS$'\n' == *$'\n'"$fs_dev"$'\n'* ]]; then
        wipe_refusal "pid $pid $use a device in the wipe tree ($kind $name)"
    fi
    if [[ "$ftype" == "block special file" && $'\n'$WIPE_IDS$'\n' == *$'\n'"$rdev"$'\n'* ]]; then
        use="holds"
        [[ "$kind" == fd ]] || use="maps"
        wipe_refusal "pid $pid $use a device in the wipe tree open ($kind $name)"
    fi
}

# Inspect /proc/<pid>/fd or /proc/<pid>/map_files. One stat per batch; when a
# batch is incomplete, one stat per entry tells a vanished entry from a hidden one.
check_process_files() {
    local proc_dir="$1" pid="$2" kind="$3" names name path out i j
    local paths=() batch=() results=()
    if ! names="$(clean_exec "$SAFE_BIN/ls" -1A -- "$proc_dir/$kind" 2>/dev/null)"; then
        [[ -d "$proc_dir" ]] || return 0
        process_has_exited "$proc_dir" && return 0
        wipe_refusal "cannot inspect open file descriptors or mappings ($kind) of pid $pid"
    fi
    while IFS= read -r name; do
        [[ -n "$name" ]] || continue
        [[ "$pid" != "$$" || "$kind" != fd || "$name" != "$WIPE_FD" ]] || continue
        paths+=("$proc_dir/$kind/$name")
    done <<<"$names"
    for ((i = 0; i < ${#paths[@]}; i += 500)); do
        batch=("${paths[@]:i:500}")
        results=()
        if out="$(clean_exec "$SAFE_BIN/stat" -Lc '%Hd:%Ld %F:%Hr:%Lr' -- "${batch[@]}" 2>/dev/null)"; then
            mapfile -t results <<<"$out"
        fi
        if ((${#results[@]} == ${#batch[@]})); then
            for ((j = 0; j < ${#batch[@]}; j++)); do
                check_file_use "${results[j]}" "$pid" "$kind" "${batch[j]##*/}"
            done
            continue
        fi
        for path in "${batch[@]}"; do
            if ! out="$(clean_exec "$SAFE_BIN/stat" -Lc '%Hd:%Ld %F:%Hr:%Lr' -- "$path" 2>/dev/null)"; then
                if [[ ! -L "$path" || ! -d "$proc_dir" ]]; then
                    continue
                fi
                wipe_refusal "cannot inspect open file descriptor or mapping $path"
            fi
            check_file_use "$out" "$pid" "$kind" "${path##*/}"
        done
    done
}

# Check open file descriptors and memory mappings of every process, and probe
# O_EXCL on the wipe device, to catch non-O_EXCL userspace users (dd, fio, QEMU,
# raw database engines, mmap with the descriptor closed) and kernel holders.
# A live process that cannot be inspected means refuse.
# Note: O_EXCL cannot be held open across separate blkdiscard/wipefs/mkfs/mount
# invocations (each tool needs O_EXCL itself), so a holder can still appear after
# this check and before a destructive tool opens the device.
check_open_fds() {
    local proc_dir pid
    [[ -d "$PROC_ROOT/1/fd" ]] || wipe_refusal "cannot inspect open file descriptors of pid 1"
    for proc_dir in "$PROC_ROOT"/[1-9]*; do
        [[ -d "$proc_dir" ]] || continue
        pid="${proc_dir##*/}"
        [[ "$pid" =~ ^[0-9]+$ ]] || continue
        check_process_files "$proc_dir" "$pid" fd
        check_process_files "$proc_dir" "$pid" map_files
    done
}

check_exclusive_open() {
    clean_exec "$SAFE_BIN/python3" -I -S -c \
        'import os, sys; fd = os.open(sys.argv[1], os.O_RDONLY | os.O_EXCL); os.close(fd)' \
        "$WIPE_FD_PATH" 2>/dev/null ||
        wipe_refusal "device failed O_EXCL exclusive open check (busy or inaccessible)"
}

check_mount_point_empty() {
    local entries
    entries="$(clean_exec "$SAFE_BIN/ls" -1A -- "$MOUNT_PATH")" ||
        wipe_refusal "cannot inspect mount point $MOUNT_PATH"
    [[ -z "$entries" ]] || wipe_refusal "mount point is not empty: $MOUNT_PATH"
}

check_wipe_safety() {
    local snapshot
    check_wipe_identity
    collect_wipe_ids
    [[ "${WIPE_IDS%%$'\n'*}" == "$WIPE_ID" ]] || wipe_refusal "sysfs device number changed"
    snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$PROC_ROOT/self/mountinfo")" ||
        wipe_refusal "cannot read mountinfo"
    MOUNT_AT_POINT=""
    check_mounts "$snapshot" 1
    check_other_mount_namespaces
    check_swaps_and_loops
    check_open_fds
    check_exclusive_open
    [[ -z "$WIPE_HOLDER" ]] || wipe_refusal "a device in the wipe tree has active holder $WIPE_HOLDER"
    [[ -z "$WIPE_PARTITION" ]] || wipe_refusal "whole disk contains partition $WIPE_PARTITION"
    check_wipe_identity
}

# Set SIGNATURES to one "TYPE OFFSET UUID" line ("-" for no UUID) per on-disk
# signature of the opened device; wipefs pads its columns, so the text is never
# compared as printed. Any doubt about the probe refuses. Never call in a subshell.
probe_signatures() {
    local out line type offset uuid extra
    clean_exec "$SAFE_BIN/python3" -I -S -c "$READ_CHECK_PY" "$WIPE_FD_PATH" </dev/null >/dev/null 2>&1 ||
        wipe_refusal "signature probe failed: cannot read both ends of the device"
    out="$(clean_exec "$SAFE_SBIN/wipefs" --no-act --noheadings --output TYPE,OFFSET,UUID -- "$WIPE_FD_PATH" </dev/null 2>&1)" ||
        wipe_refusal "signature probe failed: ${out:-wipefs error}"
    SIGNATURES=""
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        type="" offset="" uuid="" extra=""
        IFS=$' \t' read -r type offset uuid extra <<<"$line"
        [[ "$type" =~ ^[A-Za-z0-9_.+-]+$ && "$offset" =~ ^0x[0-9a-f]+$ &&
           "$uuid" =~ ^[0-9A-Za-z-]*$ && -z "$extra" ]] ||
            wipe_refusal "signature probe failed: unexpected output: $line"
        SIGNATURES+="$type $offset ${uuid:--}"$'\n'
    done <<<"$out"
}

# Set NAME_LIST to the distinct arguments, comma separated, in C order. Builtins
# only: nothing found on PATH may take part in a decision about wiping.
set_name_list() {
    local name other placed
    local sorted=() next=()
    for name in "$@"; do
        [[ -n "$name" ]] || continue
        next=()
        placed=0
        for other in "${sorted[@]}"; do
            if ((!placed)) && [[ "$name" == "$other" ]]; then
                placed=1
            elif ((!placed)) && [[ "$name" < "$other" ]]; then
                next+=("$name")
                placed=1
            fi
            next+=("$other")
        done
        ((placed)) || next+=("$name")
        sorted=("${next[@]}")
    done
    local IFS=,
    NAME_LIST="${sorted[*]}"
}

# First probe of the invocation: the device must be blank, or
# --erase-signature must name exactly the signature types that were found.
authorize_signatures() {
    local found wanted line type
    local types=() names=()
    probe_signatures
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        IFS=$' \t' read -r type _ <<<"$line"
        types+=("$type")
    done <<<"$SIGNATURES"
    set_name_list "${types[@]}"
    found="$NAME_LIST"
    IFS=, read -r -a names <<<"$ERASE_SIGNATURE"
    set_name_list "${names[@]}"
    wanted="$NAME_LIST"
    [[ -z "$SIGNATURES" || -n "$found" ]] ||
        wipe_refusal "signature probe failed: cannot name the signatures found"
    if [[ -z "$found" ]]; then
        [[ -z "$wanted" ]] ||
            wipe_refusal "--erase-signature $ERASE_SIGNATURE was given but no signature was found"
    else
        [[ -n "$wanted" ]] ||
            wipe_refusal "the device carries on-disk signatures: $found (if its data may be destroyed, add --erase-signature $found)"
        [[ "$wanted" == "$found" ]] ||
            wipe_refusal "--erase-signature $ERASE_SIGNATURE does not match the signatures found: $found"
    fi
    INITIAL_SIGNATURES="$SIGNATURES"
}

# Before each destructive step: only the signatures authorized at the start, or
# the file system this invocation created itself, may be on the device.
check_signatures() {
    local line type uuid
    probe_signatures
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        [[ $'\n'"$INITIAL_SIGNATURES" != *$'\n'"$line"$'\n'* ]] || continue
        read -r type _ uuid <<<"$line"
        [[ "$type" == ext4 && -n "$OWN_EXT4_UUID" && "$uuid" == "$OWN_EXT4_UUID" ]] ||
            wipe_refusal "unexpected $type signature appeared on the device"
    done <<<"$SIGNATURES"
}

# Remember the file system just created, so that the next run may erase it.
record_own_filesystem() {
    local type uuid extra
    probe_signatures
    read -r type _ uuid extra <<<"$SIGNATURES"
    [[ "$type" == ext4 && -n "$uuid" && "$uuid" != - && -z "$extra" && "${SIGNATURES%$'\n'}" != *$'\n'* ]] ||
        wipe_refusal "cannot identify the file system created by mkfs.ext4"
    OWN_EXT4_UUID="$uuid"
}

open_wipe_device() {
    local type
    [[ -n "$CONFIRM_WIPE" ]] || wipe_refusal "missing --i-know-this-erases <same device>"
    [[ "$CONFIRM_WIPE" == "$WIPE_DEV" ]] || wipe_refusal "confirmation does not match --wipe"
    [[ "$(clean_exec "$SAFE_BIN/stat" -fc %T -- "$PROC_ROOT")" == proc &&
       "$(clean_exec "$SAFE_BIN/stat" -fc %T -- "$SYS_ROOT")" == sysfs ]] ||
        wipe_refusal "live procfs and sysfs are required"
    [[ "$PROC_ROOT/self/ns/mnt" -ef "$PROC_ROOT/1/ns/mnt" ]] ||
        wipe_refusal "cannot establish the same mount namespace as PID 1"

    WIPE_PATH="$(canonical_path "$WIPE_DEV")" || wipe_refusal "cannot resolve wipe device"
    WIPE_NODE="$(clean_exec "$SAFE_BIN/stat" -Lc '%d:%i' -- "$WIPE_PATH")" ||
        wipe_refusal "cannot identify wipe device node"
    WIPE_ID="$(block_id "$WIPE_PATH")" || wipe_refusal "not a block device"
    WIPE_SYS="$(sys_entry "$WIPE_ID")" || wipe_refusal "cannot resolve wipe device in sysfs"
    type="$(clean_exec "$SAFE_BIN/lsblk" -dnro TYPE,MAJ:MIN -- "$WIPE_PATH")" ||
        wipe_refusal "lsblk failed while checking device type"
    [[ "$type" == "disk $WIPE_ID" && ! -e "$WIPE_SYS/partition" ]] ||
        wipe_refusal "not a whole block device"
    IFS= read -r WIPE_DISKSEQ <"$WIPE_SYS/diskseq" || wipe_refusal "cannot read disk sequence number"
    [[ "$WIPE_DISKSEQ" =~ ^[0-9]+$ ]] || wipe_refusal "invalid disk sequence number"
    exec {WIPE_FD}<"$WIPE_PATH" || wipe_refusal "cannot open wipe device"
    WIPE_FD_PATH="$PROC_ROOT/$$/fd/$WIPE_FD"

    DRIVE_NAME="${WIPE_SYS##*/}"
    MOUNT_PATH=""
    if [[ "$PREPARE_MODE" != blkdiscard ]]; then
        MOUNT_PATH="$(canonical_path "$MOUNT_POINT")" || wipe_refusal "cannot resolve mount point"
        [[ -d "$MOUNT_PATH" && "$MOUNT_PATH" != / ]] || wipe_refusal "invalid mount point"
        # These options cannot select another device, invoke a helper, or force a wipe.
        [[ "$FS_TYPE" == ext4 ]] || wipe_refusal "supported wipe filesystem is ext4"
        [[ "$MOUNT_OPTS" =~ ^(noatime|relatime|strictatime|nodiratime|discard|nodiscard|sync|async)(,(noatime|relatime|strictatime|nodiratime|discard|nodiscard|sync|async))*$ ]] ||
            wipe_refusal "unsupported mount options"
        [[ "$MKFS_OPTS" != *$'\n'* ]] || wipe_refusal "unsupported mkfs options"
        IFS=$' \t' read -r -a MKFS_ARGS <<<"$MKFS_OPTS"
        local i=0
        while ((i < ${#MKFS_ARGS[@]})); do
            case "${MKFS_ARGS[i]}" in
                -q) i=$((i + 1)) ;;
                -b|-i|-I|-m)
                    [[ "${MKFS_ARGS[i+1]:-}" =~ ^[0-9]+$ ]] || wipe_refusal "invalid mkfs option value"
                    i=$((i + 2))
                    ;;
                *) wipe_refusal "unsupported mkfs option: ${MKFS_ARGS[i]}" ;;
            esac
        done
    fi
    check_wipe_safety
    [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
    if [[ -n "$MOUNT_PATH" ]]; then
        check_mount_point_empty
    fi
    authorize_signatures
}

# Resolve --drive to a whole-disk kernel name under $SYS_ROOT/block for non-wipe runs.
resolve_drive_for_execute() {
    local resolved id entry name candidate
    if [[ -e "$DRIVE" || -L "$DRIVE" ]]; then
        resolved="$(canonical_path "$DRIVE")" || die "cannot resolve --drive: $DRIVE"
        if id="$(block_id "$resolved" 2>/dev/null)" && entry="$(sys_entry "$id" 2>/dev/null)"; then
            if [[ -e "$entry/partition" ]]; then
                entry="${entry%/*}"
            fi
            name="${entry##*/}"
            if [[ -n "$name" && -r "$SYS_ROOT/block/$name/stat" ]]; then
                DRIVE_NAME="$name"
                return 0
            fi
        fi
        name="${resolved##*/}"
    else
        name="${DRIVE##*/}"
    fi

    if [[ -n "$name" && -r "$SYS_ROOT/block/$name/stat" ]]; then
        DRIVE_NAME="$name"
        return 0
    fi
    for candidate in "$SYS_ROOT"/block/*; do
        if [[ -n "$name" && -d "$candidate/$name" && -r "$candidate/stat" ]]; then
            DRIVE_NAME="${candidate##*/}"
            return 0
        fi
    done
    die "cannot resolve --drive $DRIVE to a readable $SYS_ROOT/block/<drive>/stat"
}

# Print a command array safely for dry-run and logs.
format_cmd() {
    local out="" arg
    for arg in "$@"; do
        out+="$(printf '%q ' "$arg")"
    done
    printf '%s' "${out% }"
}

prepare_cgroup_dir_for_run() {
    [[ "$CGROUP_MODE" == dir ]] || return 0
    local members cur_mem cur_swap cur
    members="$(clean_exec "$SAFE_BIN/cat" -- "$CGROUP_DIR/cgroup.procs")" || die "cannot read cgroup.procs"
    [[ -z "$members" ]] || die "cgroup already contains processes"

    cur_mem="$(clean_exec "$SAFE_BIN/cat" -- "$CGROUP_DIR/memory.max")" ||
        die "cannot read original memory.max"
    cur_mem="$(trim "$cur_mem")"
    [[ "$cur_mem" =~ ^([0-9]+|max)$ ]] || die "invalid memory.max: $cur_mem"
    if [[ "$cur_mem" != "$MEM_LIMIT_BYTES" ]]; then
        if ((! CHANGED_CGROUP_MEM_MAX)); then
            ORIG_CGROUP_MEM_MAX="$cur_mem"
            CHANGED_CGROUP_MEM_MAX=1
        fi
        printf '%s\n' "$MEM_LIMIT_BYTES" >"$CGROUP_DIR/memory.max" || die "cannot set memory.max"
    fi

    cur_swap="$(clean_exec "$SAFE_BIN/cat" -- "$CGROUP_DIR/memory.swap.max")" ||
        die "cannot read original memory.swap.max"
    cur_swap="$(trim "$cur_swap")"
    [[ "$cur_swap" =~ ^([0-9]+|max)$ ]] || die "invalid memory.swap.max: $cur_swap"
    if [[ "$cur_swap" != 0 ]]; then
        if ((! CHANGED_CGROUP_SWAP_MAX)); then
            ORIG_CGROUP_SWAP_MAX="$cur_swap"
            CHANGED_CGROUP_SWAP_MAX=1
        fi
        printf '0\n' >"$CGROUP_DIR/memory.swap.max" || die "cannot set memory.swap.max"
    fi

    # Reclaim lingering clean page cache from prior runs in this reused cgroup
    # so every run starts with the same RAM headroom.
    if [[ -r "$CGROUP_DIR/memory.current" ]]; then
        cur="$(clean_exec "$SAFE_BIN/cat" -- "$CGROUP_DIR/memory.current")" ||
            die "cannot read memory.current"
        cur="$(trim "$cur")"
        [[ "$cur" =~ ^[0-9]+$ ]] || die "invalid memory.current: $cur"
        if ((cur > 0)); then
            if [[ -w "$CGROUP_DIR/memory.reclaim" ]]; then
                printf '%s\n' "$cur" >"$CGROUP_DIR/memory.reclaim" 2>/dev/null || true
            else
                if ((! CHANGED_CGROUP_MEM_MAX)); then
                    ORIG_CGROUP_MEM_MAX="$MEM_LIMIT_BYTES"
                    CHANGED_CGROUP_MEM_MAX=1
                fi
                printf '0\n' >"$CGROUP_DIR/memory.max" 2>/dev/null || true
                printf '%s\n' "$MEM_LIMIT_BYTES" >"$CGROUP_DIR/memory.max" ||
                    die "cannot restore memory.max after reclaim"
            fi
        fi
    fi
}

# Hold one cgroup for load, all warm-up windows, and measurement. Destroying
# the scope between phases can reparent the cache charges before measurement.
# Becomes the supervisor, which starts the worker in the cgroup.
run_in_cgroup() {
    local script="$1" run_idx="$2" join=""
    local args=("$run_idx" "$OUT_DIR" "$SYS_ROOT" "$PROC_ROOT" "$DRIVE_NAME"
        "$LOAD_CMD" "$WARMUP_CMD" "$MEASURE_CMD" "$WARMUP_MAX_WINDOWS" "$MEM_LIMIT_BYTES"
        "$CGROUP_DIR" "$SAFE_BIN" "${MOUNT_PATH:-}" "$WORKLOAD_UNIT")
    local command=(/bin/bash -peuo pipefail -c "$script" bench-run-worker "${args[@]}")
    if [[ "$CGROUP_MODE" == systemd ]]; then
        command=("$SAFE_BIN/systemd-run" --scope -p "MemoryMax=$MEM_LIMIT_BYTES" -p "MemorySwapMax=0"
            "--unit=$WORKLOAD_UNIT" -- "${command[@]}")
    else
        join="$CGROUP_DIR"
    fi
    exec "$SAFE_BIN/python3" -I -S -c "$SUPERVISOR_PY" "$join" "$WORKLOAD_CGROUP_FILE" \
        "$SYS_ROOT/fs/cgroup/" "$WORKLOAD_UNIT" "$WORKLOAD_STATUS_FILE" \
        "$STOP_TERM_TENTHS" "$STOP_KILL_TENTHS" "$MAIN_PID" "${command[@]}"
}

# Keep the wipe descriptor in the controller, outside arbitrary workload commands.
launch_supervisor() {
    (
        trap '' INT TERM HUP QUIT PIPE
        exec {CONTROL_FD}>&-
        exec {CONTROL_READ_FD}<&-
        if [[ -n "$WIPE_DEV" ]]; then exec {WIPE_FD}<&-; fi
        run_in_cgroup "$1" "$2"
    ) <&"$CONTROL_READ_FD" &
}

# A failed fork can leave "$!" unchanged. A reused PID still has a shell job.
adopt_supervisor() {
    local pid="${!:-}"
    [[ -n "$pid" ]] || return 1
    [[ "$pid" != "$PREVIOUS_BACKGROUND" ]] || supervisor_is_running "$pid" || return 1
    SUPERVISOR_PID="$pid"
    WORKLOAD_LAUNCHING=0
}

start_workload() {
    local fifo="$OUT_DIR/.control.$MAIN_PID" both
    "$SAFE_BIN/rm" -f -- "$fifo" "$WORKLOAD_STATUS_FILE" "$WORKLOAD_CGROUP_FILE"
    [[ ! -e "$WORKLOAD_STATUS_FILE" ]] || die "cannot remove $WORKLOAD_STATUS_FILE"
    "$SAFE_BIN/mkfifo" -m 600 -- "$fifo" || die "cannot create the control pipe in $OUT_DIR"
    exec {both}<>"$fifo"
    exec {CONTROL_READ_FD}<"$fifo"
    exec {CONTROL_FD}>"$fifo"
    exec {both}>&-
    "$SAFE_BIN/rm" -f -- "$fifo"
    PREVIOUS_BACKGROUND="${!:-}"
    WORKLOAD_LAUNCHING=1
    launch_supervisor "$1" "$2"
    adopt_supervisor || die "could not start the workload supervisor"
    exec {CONTROL_READ_FD}<&-
    CONTROL_READ_FD=""
}

check_cgroup() {
    local root="$SYS_ROOT/fs/cgroup"
    [[ "$(clean_exec "$SAFE_BIN/stat" -fc %T -- "$root")" == cgroup2fs ]] || die "cgroup v2 is required"
    if [[ "$CGROUP_MODE" == dir ]]; then
        CGROUP_DIR="$(canonical_path "$CGROUP_DIR")" || die "cannot resolve cgroup directory"
        [[ "$(clean_exec "$SAFE_BIN/stat" -fc %T -- "$CGROUP_DIR")" == cgroup2fs &&
           -w "$CGROUP_DIR/memory.max" && -w "$CGROUP_DIR/memory.swap.max" &&
           -w "$CGROUP_DIR/cgroup.procs" ]] || die "a writable cgroup v2 memory leaf is required"
        # The kernel rejects processes in non-leaf domain cgroups with active controllers.
        local child
        for child in "$CGROUP_DIR"/*/cgroup.procs; do
            [[ ! -e "$child" ]] || die "cgroup must have no child cgroups"
        done
    else
        [[ -x "$SAFE_BIN/systemd-run" ]] || die "systemd-run is unavailable"
    fi
}

verify_worker_cgroup() {
    local membership rel root limit swap anc anc_limit
    IFS= read -r membership <"$PROC_ROOT/self/cgroup" || die "cannot read cgroup membership"
    [[ "$membership" == 0::/* && "$membership" != 0::/ ]] || die "worker did not enter a cgroup v2 leaf"
    rel="${membership#0::}"
    WORKER_CGROUP_REL="$rel"
    [[ "$rel" != *"/../"* && "$rel" != *"/.." && "$rel" != *"/./"* && "$rel" != *"/." ]] ||
        die "invalid cgroup path: $rel"
    root="$SYS_ROOT/fs/cgroup$rel"
    [[ -z "$CGROUP_DIR" || "$root" -ef "$CGROUP_DIR" ]] || die "worker joined the wrong cgroup"
    [[ -n "$CGROUP_DIR" || "${root##*/}" == "$WORKLOAD_UNIT.scope" ]] || die "worker joined the wrong cgroup"
    IFS= read -r limit <"$root/memory.max" || die "cannot read effective cgroup memory.max"
    IFS= read -r swap <"$root/memory.swap.max" || die "cannot read effective cgroup memory.swap.max"
    [[ "$limit" == "$MEM_LIMIT_BYTES" && "$swap" == 0 ]] || die "cgroup memory or swap limit did not take effect"

    # Walk ancestor cgroups up to the cgroup v2 root; a tighter ancestor
    # memory.max silently overrides this leaf's limit.
    while [[ "$rel" == */* ]]; do
        rel="${rel%/*}"
        [[ -n "$rel" ]] || break
        anc="$SYS_ROOT/fs/cgroup$rel"
        if [[ -e "$anc/memory.max" ]]; then
            IFS= read -r anc_limit <"$anc/memory.max" ||
                die "cannot read ancestor cgroup memory.max in $anc"
            if [[ "$anc_limit" != max ]]; then
                [[ "$anc_limit" =~ ^[0-9]+$ ]] ||
                    die "invalid ancestor cgroup memory.max in $anc: $anc_limit"
                if decimal_le "$anc_limit" "$MEM_LIMIT_BYTES" && [[ "$anc_limit" != "$MEM_LIMIT_BYTES" ]]; then
                    die "ancestor cgroup $anc enforces tighter memory.max ($anc_limit < $MEM_LIMIT_BYTES)"
                fi
            fi
        fi
    done
}

flush_drive_writes() {
    if [[ -n "${MOUNT_PATH:-}" ]]; then
        "$SAFE_BIN/sync" -f -- "$MOUNT_PATH" || die "sync -f failed for $MOUNT_PATH"
    else
        "$SAFE_BIN/sync" || die "sync failed"
    fi
}

run_worker_cmd() {
    /bin/bash -c "$1"
}

write_atomic() {
    local dest="$1" content="$2" tmp
    tmp="${dest}.tmp.$$"
    printf '%s\n' "$content" >"$tmp" || die "cannot write $dest"
    "$SAFE_BIN/mv" -fT -- "$tmp" "$dest" || die "cannot rename $tmp to $dest"
}

run_workload() {
    local i="$1"
    export BENCH_RUN_INDEX="$i"
    verify_worker_cgroup
    # The supervisor uses this to find the scope during shutdown.
    write_atomic "$OUT_DIR/run-${i}-cgroup" "$SYS_ROOT/fs/cgroup${WORKER_CGROUP_REL}"

    echo "==> load"
    run_worker_cmd "$LOAD_CMD" >"$OUT_DIR/run-${i}-load.log" 2>&1

    echo "==> warmup (need $STABLE_WINDOW_COUNT consecutive windows within $STABLE_SPREAD_PCT% spread)"
    local window_history=()
    local w=0 stabilized=0 w_out w_ops start
    while ((w < WARMUP_MAX_WINDOWS)); do
        w=$((w + 1))
        run_worker_cmd "$WARMUP_CMD" >"$OUT_DIR/run-${i}-warmup-${w}.log" 2>"$OUT_DIR/run-${i}-warmup-${w}.err"
        w_out="$(cat -- "$OUT_DIR/run-${i}-warmup-${w}.log")"
        w_ops="$(extract_metric "$w_out" ops_per_s)"
        [[ ${#w_ops} -le 64 && "$w_ops" =~ ^[0-9]+(\.[0-9]+)?$ ]] ||
            die "warmup window $w did not emit a valid ops_per_s"
        window_history+=("$w_ops")
        echo "    window $w: ops_per_s=$w_ops"
        if (("${#window_history[@]}" >= STABLE_WINDOW_COUNT)); then
            start=$(("${#window_history[@]}" - STABLE_WINDOW_COUNT))
            if is_stable_window "${window_history[@]:start:STABLE_WINDOW_COUNT}"; then
                stabilized=1
                break
            fi
        fi
    done
    ((stabilized)) || die "run $i: warm-up did not stabilize within $WARMUP_MAX_WINDOWS windows"
    echo "    warm-up stabilized at window $w"

    local sec_before sec_after bytes_written m_out m_ops
    flush_drive_writes
    sec_before="$(read_sectors_written "$DRIVE_NAME")"
    echo "==> measure (sectors_written before=$sec_before)"
    run_worker_cmd "$MEASURE_CMD" >"$OUT_DIR/run-${i}-measure.log" 2>"$OUT_DIR/run-${i}-measure.err"
    flush_drive_writes
    sec_after="$(read_sectors_written "$DRIVE_NAME")"
    m_out="$(cat -- "$OUT_DIR/run-${i}-measure.log")"
    echo "    measure complete (sectors_written after=$sec_after)"

    if ! bytes_written="$(sector_delta_bytes "$sec_before" "$sec_after")"; then
        write_atomic "$OUT_DIR/run-${i}-counter-error" "$w $sec_before $sec_after"
        die "run $i: aborting due to invalid drive stat counter ($sec_before -> $sec_after)"
    fi
    m_ops="$(extract_metric "$m_out" ops_per_s)"
    [[ ${#m_ops} -le 64 && "$m_ops" =~ ^0*([0-9]+)(\.[0-9]+)?$ ]] ||
        die "run $i: measure command did not emit a valid ops_per_s"
    m_ops="${BASH_REMATCH[1]}${BASH_REMATCH[2]}"
    [[ "$m_ops" =~ [1-9] ]] ||
        die "run $i: measure command emitted non-positive ops_per_s ($m_ops)"
    write_atomic "$OUT_DIR/run-${i}-metrics" "$w $m_ops $bytes_written"
    echo "    result: ops_per_s=$m_ops bytes_written=$bytes_written"
}

print_cgroup_cmd() {
    local cmd="$1"
    if [[ "$CGROUP_MODE" == "systemd" ]]; then
        printf 'systemd-run --scope -p MemoryMax=%s -p MemorySwapMax=0 --unit=bench-run-<pid>-<run> -- bash -c %q' "$MEM_LIMIT_BYTES" "$cmd"
    else
        printf 'echo %s > %q/memory.max && echo 0 > %q/memory.swap.max && (echo $BASHPID > %q/cgroup.procs && exec bash -c %q)' \
            "$MEM_LIMIT_BYTES" "$CGROUP_DIR" "$CGROUP_DIR" "$CGROUP_DIR" "$cmd"
    fi
}

run_prepare() {
    [[ -n "$WIPE_DEV" ]] || return 0
    check_wipe_safety
    if [[ -n "$MOUNT_PATH" ]]; then
        [[ "$(canonical_path "$MOUNT_POINT")" == "$MOUNT_PATH" ]] || wipe_refusal "mount point changed"
        [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
        check_mount_point_empty
    fi

    if [[ "$PREPARE_MODE" != mkfs ]]; then
        check_signatures
        echo "==> $(format_cmd blkdiscard -- "$WIPE_PATH")"
        clean_exec "$SAFE_SBIN/blkdiscard" -- "$WIPE_FD_PATH" </dev/null
        PREPARED_THIS_RUN=1
    fi
    if [[ "$PREPARE_MODE" != blkdiscard ]]; then
        if ((PREPARED_THIS_RUN)) || [[ -n "$INITIAL_SIGNATURES" ]]; then
            check_wipe_safety
            [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
            check_signatures
            echo "==> $(format_cmd wipefs -a --lock=nonblock -- "$WIPE_PATH")"
            clean_exec "$SAFE_SBIN/wipefs" -a --lock=nonblock -- "$WIPE_FD_PATH" </dev/null
        fi
        check_wipe_safety
        [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
        check_signatures
        local mkfs_args=(-E "$MKFS_NO_LAZY" "${MKFS_ARGS[@]}")
        echo "==> $(format_cmd mkfs.ext4 "${mkfs_args[@]}" -- "$WIPE_PATH")"
        clean_exec "$SAFE_SBIN/mkfs.ext4" "${mkfs_args[@]}" -- "$WIPE_FD_PATH" </dev/null
        PREPARED_THIS_RUN=1
        record_own_filesystem

        check_wipe_safety
        [[ "$(canonical_path "$MOUNT_POINT")" == "$MOUNT_PATH" ]] || wipe_refusal "mount point changed"
        [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
        check_mount_point_empty
        echo "==> $(format_cmd mount -t ext4 -o "$MOUNT_OPTS" -- "$WIPE_PATH" "$MOUNT_PATH")"
        # From here until the mount is recorded, cleanup looks for it itself.
        MOUNT_PENDING=1
        clean_exec "$SAFE_BIN/mount" -i -c -t ext4 -o "$MOUNT_OPTS" -- "$WIPE_FD_PATH" "$MOUNT_PATH"
        local snapshot
        snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$PROC_ROOT/self/mountinfo")" ||
            wipe_refusal "cannot verify new mount"
        PREPARED_MOUNT_ID="$(mount_id_at_point "$snapshot")" || wipe_refusal "cannot verify new mount"
        MOUNT_PENDING=0
    fi
}

# A signal or failure arrived between mount and recording it. Adopt a mount of
# the wiped device at the mount point; leave anything else alone and say so.
recover_pending_mount() {
    local snapshot target path found=0
    MOUNT_PENDING=0
    if ! snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$PROC_ROOT/self/mountinfo")"; then
        echo "bench-run: error: cannot tell whether $MOUNT_PATH is mounted" >&2
        return 1
    fi
    while IFS=' ' read -r _ _ _ _ target _; do
        path="$(decode_proc_path "$target")"
        [[ "${path%.}" != "$MOUNT_PATH" ]] || found=1
    done <<<"$snapshot"
    ((found)) || return 0
    if ! PREPARED_MOUNT_ID="$(mount_id_at_point "$snapshot")"; then
        PREPARED_MOUNT_ID=""
        echo "bench-run: error: leaving $MOUNT_PATH mounted: not recognized as the new mount" >&2
        return 1
    fi
}

mount_id_at_point() {
    local snapshot="$1" id dev target path found=""
    while IFS=' ' read -r id _ dev _ target _; do
        path="$(decode_proc_path "$target")"
        if [[ "${path%.}" == "$MOUNT_PATH" ]]; then
            [[ -z "$found" && "$dev" == "$WIPE_ID" && "$id" =~ ^[0-9]+$ ]] || return 1
            found="$id"
        fi
    done <<<"$snapshot"
    [[ -n "$found" ]] || return 1
    printf '%s' "$found"
}

unmount_prepared() {
    [[ -n "${PREPARED_MOUNT_ID:-}" ]] || return 0
    local snapshot current_id
    if [[ "$(canonical_path "$MOUNT_POINT" 2>/dev/null || true)" != "$MOUNT_PATH" ]]; then
        echo "bench-run: error: refusing to unmount $MOUNT_POINT: mount point changed" >&2
        PREPARED_MOUNT_ID=""
        return 1
    fi
    if ! snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$PROC_ROOT/self/mountinfo")"; then
        echo "bench-run: error: cannot verify mount before unmounting" >&2
        PREPARED_MOUNT_ID=""
        return 1
    fi
    current_id="$(mount_id_at_point "$snapshot" || true)"
    if [[ "$current_id" != "$PREPARED_MOUNT_ID" ]]; then
        echo "bench-run: error: prepared mount was replaced" >&2
        PREPARED_MOUNT_ID=""
        return 1
    fi
    echo "==> $(format_cmd umount -- "$MOUNT_PATH")"
    if ! clean_exec "$SAFE_BIN/umount" -i -c -- "$MOUNT_PATH"; then
        echo "bench-run: error: failed to unmount $MOUNT_PATH" >&2
        PREPARED_MOUNT_ID=""
        return 1
    fi
    PREPARED_MOUNT_ID=""
}

supervisor_is_running() {
    local pid="${1:-$SUPERVISOR_PID}"
    [[ $'\n'$(jobs -r -p)$'\n' == *$'\n'"$pid"$'\n'* ]]
}

# Ask the supervisor to stop the workload and require its confirmation. Its own
# limits bound the wait; this one only covers a supervisor that hangs.
stop_workload() {
    local waited="${1:-0}" tenths state="" still_running=0
    if ((WORKLOAD_LAUNCHING)); then
        adopt_supervisor || true
        WORKLOAD_LAUNCHING=0
    fi
    if [[ -n "$CONTROL_FD" ]]; then
        exec {CONTROL_FD}>&-
        CONTROL_FD=""
    fi
    if [[ -n "$CONTROL_READ_FD" ]]; then
        exec {CONTROL_READ_FD}<&-
        CONTROL_READ_FD=""
    fi
    [[ -n "$SUPERVISOR_PID" ]] || return 0
    if [[ "$waited" == 0 ]]; then
        for ((tenths = 0; tenths < 2 * (STOP_TERM_TENTHS + STOP_KILL_TENTHS) + 100; tenths++)); do
            supervisor_is_running || break
            "$SAFE_BIN/sleep" 0.1
        done
        if supervisor_is_running; then
            still_running=1
        else
            wait "$SUPERVISOR_PID" 2>/dev/null || true
        fi
    fi
    if ((! still_running)) && [[ -s "$WORKLOAD_STATUS_FILE" ]]; then
        IFS= read -r state <"$WORKLOAD_STATUS_FILE" || state=""
    fi
    SUPERVISOR_PID=""
    case "$state" in
        stopped) return 0 ;;
        escaped)
            echo "bench-run: error: processes of the workload were left running" >&2 ;;
        *)
            echo "bench-run: error: the supervisor did not confirm that the workload stopped" >&2 ;;
    esac
    return 1
}

cleanup_state() {
    local failed=0
    stop_workload || failed=1
    if ((MOUNT_PENDING)) && [[ -z "$PREPARED_MOUNT_ID" ]]; then
        recover_pending_mount || failed=1
    fi
    if [[ -n "${PREPARED_MOUNT_ID:-}" ]]; then
        unmount_prepared || failed=1
    fi
    if ((CHANGED_CGROUP_MEM_MAX)); then
        if ! printf '%s\n' "$ORIG_CGROUP_MEM_MAX" >"$CGROUP_DIR/memory.max" 2>/dev/null; then
            echo "bench-run: error: cleanup failed: cannot restore $CGROUP_DIR/memory.max to $ORIG_CGROUP_MEM_MAX" >&2
            failed=1
        fi
        CHANGED_CGROUP_MEM_MAX=0
    fi
    if ((CHANGED_CGROUP_SWAP_MAX)); then
        if ! printf '%s\n' "$ORIG_CGROUP_SWAP_MAX" >"$CGROUP_DIR/memory.swap.max" 2>/dev/null; then
            echo "bench-run: error: cleanup failed: cannot restore $CGROUP_DIR/memory.swap.max to $ORIG_CGROUP_SWAP_MAX" >&2
            failed=1
        fi
        CHANGED_CGROUP_SWAP_MAX=0
    fi
    if [[ -n "${WIPE_FD:-}" ]]; then
        exec {WIPE_FD}<&- 2>/dev/null || true
        WIPE_FD=""
    fi
    return "$failed"
}

cleanup_trap() {
    local rc=$?
    local sig="${1:-EXIT}"
    [[ "$BASHPID" == "$MAIN_PID" ]] || return 0
    set +e
    trap - EXIT
    # A second signal, or a closed output pipe, must not cut the cleanup short.
    trap '' INT TERM HUP QUIT PIPE
    if [[ "$sig" == INT ]]; then
        rc=130
    elif [[ "$sig" == TERM ]]; then
        rc=143
    elif [[ "$sig" == HUP ]]; then
        rc=129
    elif [[ "$sig" == QUIT ]]; then
        rc=131
    elif [[ "$sig" == PIPE ]]; then
        rc=141
    fi
    if ! cleanup_state; then
        ((rc != 0)) || rc=1
    fi
    exit "$rc"
}

print_dry_run_plan() {
    echo "# dry-run: no commands will be executed (pass --execute to run)"
    echo "# name=$RUN_NAME drive=$DRIVE_NAME mem_limit_bytes=$MEM_LIMIT_BYTES cgroup_mode=$CGROUP_MODE runs=$RUNS"
    echo "# stable_window_count=$STABLE_WINDOW_COUNT stable_spread_pct=$STABLE_SPREAD_PCT"
    local i
    for ((i = 1; i <= RUNS; i++)); do
        echo "# --- run $i/$RUNS ---"
        if [[ -n "$WIPE_DEV" ]]; then
            if ((i > 1)) && [[ -n "$MOUNT_POINT" ]] && [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
                echo "umount -- $(printf '%q' "$MOUNT_POINT")"
            fi
            echo "# safety check: confirmation, whole disk without partitions, no mounts, swap, open FDs, mappings, or holders"
            echo "# safety check: signature probe (wipefs --no-act) before every destructive step${ERASE_SIGNATURE:+; authorized to erase: $ERASE_SIGNATURE}"
            if [[ "$PREPARE_MODE" == "blkdiscard" || "$PREPARE_MODE" == "both" ]]; then
                echo "blkdiscard -- $(printf '%q' "$WIPE_DEV")"
            fi
            if [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
                if [[ "$PREPARE_MODE" == "both" || -n "$ERASE_SIGNATURE" ]] || ((i > 1)); then
                    echo "wipefs -a --lock=nonblock -- $(printf '%q' "$WIPE_DEV")"
                fi
                local extra=()
                IFS=$'\t ' read -r -a extra <<<"$MKFS_OPTS"
                echo "$(format_cmd "mkfs.$FS_TYPE" -E "$MKFS_NO_LAZY" "${extra[@]}" -- "$WIPE_DEV")"
                echo "$(format_cmd mount -i -c -t "$FS_TYPE" -o "$MOUNT_OPTS" -- "$WIPE_DEV" "$MOUNT_POINT")"
            fi
        fi
        echo "# capture run-$i-env.json from the prepared mount or observed device"
        echo "# one cgroup for the entire run"
        print_cgroup_cmd '<load, warm-up and measure below>'
        printf '\n'
        echo "# load: $(format_cmd /bin/bash -c "$LOAD_CMD")"
        echo "# warmup: repeat up to $WARMUP_MAX_WINDOWS windows until $STABLE_WINDOW_COUNT consecutive windows have spread <= $STABLE_SPREAD_PCT%"
        echo "# warmup window: $(format_cmd /bin/bash -c "$WARMUP_CMD")"
        echo "# flush dirty pages (sync -f on mount point, else sync), then read sectors_written (field 7) from $SYS_ROOT/block/$DRIVE_NAME/stat -> before"
        echo "# measure: $(format_cmd /bin/bash -c "$MEASURE_CMD")"
        echo "# flush dirty pages, then read sectors_written (field 7) from $SYS_ROOT/block/$DRIVE_NAME/stat -> after"
        echo "# bytes_written = (after - before) * $SECTOR_BYTES (refuse if after < before)"
    done
    if [[ -n "$WIPE_DEV" && -n "$MOUNT_POINT" ]] && [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
        echo "umount -- $(printf '%q' "$MOUNT_POINT")"
    fi
    echo "# compute median, min, max, range across $RUNS runs and write $OUT_DIR/summary.json"
    case "$RUN_NAME" in
    emberkv-h5-ycsb-[abc] | rocksdb-h5-ycsb-[abc])
        echo "# verify per-run H5 workload evidence and write $OUT_DIR/config.json"
        ;;
    esac
}

parse_args() {
    while (($# > 0)); do
        case "$1" in
        --name)
            (($# >= 2)) || die_usage "--name requires a value"
            RUN_NAME="$2"; shift 2 ;;
        --drive)
            (($# >= 2)) || die_usage "--drive requires a value"
            DRIVE="$2"; shift 2 ;;
        --mem-limit)
            (($# >= 2)) || die_usage "--mem-limit requires a value"
            MEM_LIMIT="$2"; shift 2 ;;
        --cgroup-mode)
            (($# >= 2)) || die_usage "--cgroup-mode requires a value"
            CGROUP_MODE="$2"; shift 2 ;;
        --cgroup-dir)
            (($# >= 2)) || die_usage "--cgroup-dir requires a value"
            CGROUP_DIR="$2"; shift 2 ;;
        --runs)
            (($# >= 2)) || die_usage "--runs requires a value"
            RUNS="$2"; shift 2 ;;
        --warmup-max-windows)
            (($# >= 2)) || die_usage "--warmup-max-windows requires a value"
            WARMUP_MAX_WINDOWS="$2"; shift 2 ;;
        --load-cmd)
            (($# >= 2)) || die_usage "--load-cmd requires a value"
            LOAD_CMD="$2"; shift 2 ;;
        --warmup-cmd)
            (($# >= 2)) || die_usage "--warmup-cmd requires a value"
            WARMUP_CMD="$2"; shift 2 ;;
        --measure-cmd)
            (($# >= 2)) || die_usage "--measure-cmd requires a value"
            MEASURE_CMD="$2"; shift 2 ;;
        --out-dir)
            (($# >= 2)) || die_usage "--out-dir requires a value"
            OUT_DIR="$2"; shift 2 ;;
        --system-version)
            (($# >= 2)) || die_usage "--system-version requires name=command"
            [[ "$2" =~ ^[a-zA-Z0-9_.-]+=. ]] || die_usage "--system-version requires name=command"
            SYSTEM_VERSIONS+=("$2"); shift 2 ;;
        --dry-run)
            DRY_RUN=1; shift ;;
        --execute)
            DRY_RUN=0; shift ;;
        --wipe)
            (($# >= 2)) || die_usage "--wipe requires a value"
            [[ -n "$2" ]] || die_usage "--wipe requires a nonempty device"
            WIPE_DEV="$2"; shift 2 ;;
        --i-know-this-erases)
            (($# >= 2)) || die_usage "--i-know-this-erases requires a value"
            CONFIRM_WIPE="$2"; shift 2 ;;
        --erase-signature)
            (($# >= 2)) || die_usage "--erase-signature requires a value"
            [[ "$2" =~ ^[A-Za-z0-9_.+-]+(,[A-Za-z0-9_.+-]+)*$ ]] ||
                die_usage "invalid --erase-signature: $2"
            ERASE_SIGNATURE="$2"; shift 2 ;;
        --prepare-mode)
            (($# >= 2)) || die_usage "--prepare-mode requires a value"
            PREPARE_MODE="$2"; shift 2 ;;
        --fs)
            (($# >= 2)) || die_usage "--fs requires a value"
            FS_TYPE="$2"; shift 2 ;;
        --mkfs-opts)
            (($# >= 2)) || die_usage "--mkfs-opts requires a value"
            MKFS_OPTS="$2"; shift 2 ;;
        --mount-opts)
            (($# >= 2)) || die_usage "--mount-opts requires a value"
            MOUNT_OPTS="$2"; shift 2 ;;
        --mount-point)
            (($# >= 2)) || die_usage "--mount-point requires a value"
            MOUNT_POINT="$2"; shift 2 ;;
        -h | --help)
            usage; exit 0 ;;
        *)
            die_usage "unknown argument: $1" ;;
        esac
    done

    [[ -n "$RUN_NAME" ]] || die_usage "--name is required"
    [[ "$RUN_NAME" != */* && "$RUN_NAME" != . && "$RUN_NAME" != .. ]] ||
        die_usage "--name must not be a path: $RUN_NAME"
    [[ -z "$ERASE_SIGNATURE" || -n "$WIPE_DEV" ]] || die_usage "--erase-signature needs --wipe"
    [[ -n "$DRIVE" ]] || die_usage "--drive is required"
    [[ -n "$MEM_LIMIT" ]] || die_usage "--mem-limit is required"
    [[ -n "$LOAD_CMD" ]] || die_usage "--load-cmd is required"
    [[ -n "$WARMUP_CMD" ]] || die_usage "--warmup-cmd is required"
    [[ -n "$MEASURE_CMD" ]] || die_usage "--measure-cmd is required"

    if ! MEM_LIMIT_BYTES="$(parse_size_bytes "$MEM_LIMIT")"; then
        die_usage "invalid --mem-limit: $MEM_LIMIT"
    fi

    case "$CGROUP_MODE" in
    systemd) ;;
    dir)
        [[ -n "$CGROUP_DIR" ]] || die_usage "--cgroup-dir is required when --cgroup-mode dir"
        ;;
    *)
        die_usage "invalid --cgroup-mode: $CGROUP_MODE (expected systemd or dir)"
        ;;
    esac

    [[ "$RUNS" =~ ^0*([1-9][0-9]{0,8})$ ]] || die_usage "invalid --runs: $RUNS"
    RUNS="${BASH_REMATCH[1]}"
    ((RUNS >= MIN_RUNS)) || die_usage "--runs must be an integer >= $MIN_RUNS"

    [[ "$WARMUP_MAX_WINDOWS" =~ ^0*([1-9][0-9]{0,8})$ ]] || die_usage "invalid --warmup-max-windows: $WARMUP_MAX_WINDOWS"
    WARMUP_MAX_WINDOWS="${BASH_REMATCH[1]}"
    ((WARMUP_MAX_WINDOWS >= STABLE_WINDOW_COUNT)) || die_usage "--warmup-max-windows must be >= $STABLE_WINDOW_COUNT"

    case "$PREPARE_MODE" in
    blkdiscard | mkfs | both) ;;
    *)
        die_usage "invalid --prepare-mode: $PREPARE_MODE (expected blkdiscard, mkfs, or both)"
        ;;
    esac

    if [[ -n "$WIPE_DEV" && ("$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both") && -z "$MOUNT_POINT" ]]; then
        die_usage "--mount-point is required when wiping with --prepare-mode $PREPARE_MODE"
    fi

    if [[ -z "$OUT_DIR" ]]; then
        OUT_DIR="./bench-results/$RUN_NAME"
    fi

    DRIVE_NAME="${DRIVE##*/}"
    [[ -n "$DRIVE_NAME" && "$DRIVE_NAME" != . && "$DRIVE_NAME" != .. ]] ||
        die_usage "--drive must name a device"
}

write_summary_json() {
    local status="$1"
    local err_msg="$2"
    local ops_med="$3" ops_min="$4" ops_max="$5" ops_range="$6"
    local bw_med="$7" bw_min="$8" bw_max="$9" bw_range="${10}"
    shift 10
    local run_ops_list="$1"
    local run_bw_list="$2"
    local run_warm_list="$3"

    local out
    out="$(mktemp -- "$OUT_DIR/.summary.XXXXXX")" || die "cannot create summary file"
    {
        printf '{\n'
        printf '  "schema_version": 1,\n'
        printf '  "name": %s,\n' "$(json_escape "$RUN_NAME")"
        printf '  "status": %s,\n' "$(json_escape "$status")"
        if [[ -n "$err_msg" ]]; then
            printf '  "error": %s,\n' "$(json_escape "$err_msg")"
        else
            printf '  "error": null,\n'
        fi
        printf '  "drive": %s,\n' "$(json_escape "$DRIVE_NAME")"
        local preparation=none
        if [[ -n "$WIPE_DEV" ]]; then preparation="$PREPARE_MODE"; fi
        printf '  "preparation": %s,\n' "$(json_escape "$preparation")"
        printf '  "mem_limit_bytes": %s,\n' "$MEM_LIMIT_BYTES"
        printf '  "cgroup_mode": %s,\n' "$(json_escape "$CGROUP_MODE")"
        printf '  "runs_requested": %s,\n' "$RUNS"
        printf '  "stable_window_count": %s,\n' "$STABLE_WINDOW_COUNT"
        printf '  "stable_spread_pct": %s,\n' "$STABLE_SPREAD_PCT"
        printf '  "ops_per_s": {\n'
        printf '    "runs": [%s],\n' "$run_ops_list"
        if [[ -n "$ops_med" ]]; then
            printf '    "median": %s,\n' "$ops_med"
            printf '    "min": %s,\n' "$ops_min"
            printf '    "max": %s,\n' "$ops_max"
            printf '    "range": %s\n' "$ops_range"
        else
            printf '    "median": null,\n'
            printf '    "min": null,\n'
            printf '    "max": null,\n'
            printf '    "range": null\n'
        fi
        printf '  },\n'
        printf '  "bytes_written": {\n'
        printf '    "runs": [%s],\n' "$run_bw_list"
        if [[ -n "$bw_med" ]]; then
            printf '    "median": %s,\n' "$bw_med"
            printf '    "min": %s,\n' "$bw_min"
            printf '    "max": %s,\n' "$bw_max"
            printf '    "range": %s\n' "$bw_range"
        else
            printf '    "median": null,\n'
            printf '    "min": null,\n'
            printf '    "max": null,\n'
            printf '    "range": null\n'
        fi
        printf '  },\n'
        printf '  "warmup_windows": [%s]\n' "$run_warm_list"
        printf '}\n'
    } >"$out"
    chmod "$(printf '%o' $((0666 & ~8#$(umask))))" -- "$out"
    mv -fT -- "$out" "$OUT_DIR/summary.json"
}

# Results of an earlier invocation must not mix with this one; nothing is deleted.
archive_previous_results() {
    local path dir found=() old=()
    shopt -s nullglob
    found=("$OUT_DIR"/run-[1-9]*-*)
    shopt -u nullglob
    for path in "${found[@]}" "$OUT_DIR/summary.json" "$OUT_DIR/config.json"; do
        [[ ! -e "$path" && ! -L "$path" ]] || old+=("$path")
    done
    ((${#old[@]})) || return 0
    dir="$(mktemp -d -- "$OUT_DIR/previous.XXXXXX")" || die "cannot create a directory for earlier results"
    mv -- "${old[@]}" "$dir/" || die "cannot move earlier results to $dir"
    echo "==> moved results of an earlier run to $dir"
}

capture_run_env() {
    local i="$1" target=(--device "/dev/$DRIVE_NAME") git_env=()
    if [[ -n "${MOUNT_PATH:-}" ]]; then
        target=(--path "$MOUNT_PATH")
    fi
    # Use the live collector and keep test hooks and shell startup files out of it.
    # Git under sudo uses SUDO_UID to recognize the invoking user's checkout.
    if [[ "${SUDO_UID:-}" =~ ^[0-9]+$ ]]; then git_env=("SUDO_UID=$SUDO_UID"); fi
    clean_exec "$SAFE_BIN/env" PATH=/usr/bin:/bin "${git_env[@]}" "$ENV_SCRIPT" "${target[@]}" \
        --out "$OUT_DIR/run-$i-env.json" -- "${SYSTEM_VERSIONS[@]}" ||
        die "run $i: cannot capture benchmark environment"
}

write_h5_config() {
    case "$RUN_NAME" in
    emberkv-h5-ycsb-[abc] | rocksdb-h5-ycsb-[abc]) ;;
    *) return 0 ;;
    esac

    # For emberkv, the native report supplies the effective parameters. An
    # external driver must emit the verified settings from its measured run.
    "$SAFE_BIN/python3" -I - "$OUT_DIR" "$RUN_NAME" "$RUNS" "${MOUNT_PATH:-}" <<'PY'
import configparser
import json
import os
import re
import sys
import tempfile
from decimal import Decimal, InvalidOperation
from pathlib import Path

out, name, runs, mount = sys.argv[1:]
out = Path(out)


def integer(value, minimum, maximum):
    if not (type(value) is int or isinstance(value, str) and re.fullmatch(r"[0-9]+", value)):
        raise ValueError("expected an integer from the workload evidence")
    value = int(value)
    if not minimum <= value <= maximum:
        raise ValueError("workload size is out of bounds")
    return value


def read_config(index):
    if name.startswith("emberkv-"):
        paths = [out / f"run-{index}-emberkv-report.txt", out / f"emberkv-report-run-{index}.txt"]
        path, = [path for path in paths if path.is_file()]
        report = configparser.ConfigParser(interpolation=None)
        with path.open(encoding="utf-8") as source:
            report.read_file(source)
        params = report["params"]
        if (params["command"] != "ycsb" or params["durable_pct"] != "100"
                or not params.get("dir") or params["transport"] != "embedded"):
            raise ValueError("expected an embedded, file-backed durable YCSB run")
        if mount and not Path(params["dir"]).resolve().is_relative_to(Path(mount)):
            raise ValueError("emberkv store is outside the prepared mount")
        # File-backed emberkv durable PUTs acknowledge after the commit sync.
        durability = "fsync-before-ack"
    else:
        params = json.loads((out / f"run-{index}-h5-config.json").read_text(encoding="utf-8"))
        durability = params["durability"]
        env = json.loads((out / f"run-{index}-env.json").read_text(encoding="utf-8"))
        if not env["systems"].get("rocksdb"):
            raise ValueError("RocksDB version was not measured (use --system-version)")

    workload = params["workload"]
    if (workload != name[-1].upper() or params["transport"] != "embedded"
            or durability != "fsync-before-ack" or Decimal(str(params["zipf"])) != Decimal("0.99")):
        raise ValueError("measured workload, transport, Zipf or durability does not match H5")
    record = integer(params["key_size"], 1, 255) + integer(params["value_size"], 0, 8192)
    keys = integer(params["keys"], 1, 2**64 - 1)
    cfg = dict(workload=workload, transport=params["transport"], durability=durability,
               zipf=str(params["zipf"]), record_bytes=record, data_bytes=keys * record)
    if name.startswith("emberkv-") and "shards" in params:
        cfg["shards"] = integer(params["shards"], 1, 1000)
    return cfg


try:
    first = read_config(1)
    if any(read_config(i) != first for i in range(2, int(runs) + 1)):
        raise ValueError("H5 workload evidence differs between runs")
    with tempfile.NamedTemporaryFile(mode="w", dir=out, prefix=".config.", delete=False) as file:
        print(json.dumps(first, indent=2), file=file)
        mask = os.umask(0)
        os.umask(mask)
        os.fchmod(file.fileno(), 0o666 & ~mask)
    Path(file.name).replace(out / "config.json")
except (OSError, ValueError, TypeError, KeyError, InvalidOperation, configparser.Error) as error:
    sys.exit(f"bench-run: invalid H5 workload evidence: {error}")
PY
}

execute_runs() {
    MAIN_PID="$BASHPID"
    trap 'cleanup_trap EXIT' EXIT
    trap 'cleanup_trap INT' INT
    trap 'cleanup_trap TERM' TERM
    trap 'cleanup_trap HUP' HUP
    trap 'cleanup_trap QUIT' QUIT
    trap 'cleanup_trap PIPE' PIPE

    check_cgroup
    if [[ -n "$WIPE_DEV" ]]; then
        open_wipe_device
    else
        resolve_drive_for_execute
    fi
    read_sectors_written "$DRIVE_NAME" >/dev/null || die "cannot validate drive stat for $DRIVE_NAME"
    mkdir -p -- "$OUT_DIR"
    archive_previous_results
    write_summary_json "incomplete" "run did not finish" "" "" "" "" "" "" "" "" "" "" ""

    local ops_values=()
    local bw_values=()
    local warm_counts=()
    local i worker w m_ops bytes_written sec_before sec_after stats run_rc
    worker="$(
        declare -p STABLE_WINDOW_COUNT STABLE_SPREAD_PCT SECTOR_BYTES MAX_SIGNED
        declare -f die trim decimal_le is_stable_window read_sectors_written sector_delta_bytes extract_metric verify_worker_cgroup flush_drive_writes run_worker_cmd write_atomic run_workload
        cat <<'WORKER'
export LC_ALL=C
OUT_DIR="$2" SYS_ROOT="$3" PROC_ROOT="$4" DRIVE_NAME="$5"
LOAD_CMD="$6" WARMUP_CMD="$7" MEASURE_CMD="$8" WARMUP_MAX_WINDOWS="$9"
MEM_LIMIT_BYTES="${10}" CGROUP_DIR="${11}" SAFE_BIN="${12}" MOUNT_PATH="${13}"
WORKLOAD_UNIT="${14}"
run_workload "$1"
WORKER
    )"

    for ((i = 1; i <= RUNS; i++)); do
        echo "=== run $i/$RUNS: $RUN_NAME ==="
        if ((i > 1)); then unmount_prepared || die "failed to unmount before run $i"; fi
        run_prepare
        capture_run_env "$i"
        prepare_cgroup_dir_for_run

        local error_file="$OUT_DIR/run-${i}-counter-error"
        local metrics_file="$OUT_DIR/run-${i}-metrics"
        rm -f -- "$error_file" "$metrics_file"
        WORKLOAD_UNIT="bench-run-$MAIN_PID-$i"
        WORKLOAD_CGROUP_FILE="$OUT_DIR/run-${i}-cgroup"
        WORKLOAD_STATUS_FILE="$OUT_DIR/run-${i}-stopped"
        start_workload "$worker" "$i"
        run_rc=0
        wait "$SUPERVISOR_PID" || run_rc=$?
        stop_workload 1 || die "run $i: the workload was not completely stopped"
        if ((run_rc != 0)); then
            if [[ -f "$error_file" ]]; then
                read -r w sec_before sec_after <"$error_file" || die "cannot read counter error"
                warm_counts+=("$w")
                bw_values+=(null)
                write_summary_json "error" \
                    "invalid drive stat counter ($sec_before -> $sec_after)" "" "" "" "" "" "" "" "" \
                    "$(IFS=,; echo "${ops_values[*]}")" "$(IFS=,; echo "${bw_values[*]}")" \
                    "$(IFS=,; echo "${warm_counts[*]}")"
            else
                write_summary_json "error" "run $i failed" "" "" "" "" "" "" "" "" \
                    "$(IFS=,; echo "${ops_values[*]}")" "$(IFS=,; echo "${bw_values[*]}")" \
                    "$(IFS=,; echo "${warm_counts[*]}")"
            fi
            die "run $i failed"
        fi
        if [[ -n "$WIPE_DEV" ]]; then check_wipe_identity; fi
        read -r w m_ops bytes_written <"$metrics_file" || die "cannot read run metrics"
        warm_counts+=("$w")
        ops_values+=("$m_ops")
        bw_values+=("$bytes_written")
    done

    local join_ops join_bw join_warm
    join_ops="$(IFS=,; echo "${ops_values[*]}")"
    join_bw="$(IFS=,; echo "${bw_values[*]}")"
    join_warm="$(IFS=,; echo "${warm_counts[*]}")"

    if ! cleanup_state; then
        write_summary_json "error" "final cleanup failed" "" "" "" "" "" "" "" "" \
            "$join_ops" "$join_bw" "$join_warm"
        die "final cleanup failed"
    fi

    if ! write_h5_config; then
        write_summary_json "error" "invalid H5 workload evidence" "" "" "" "" "" "" "" "" \
            "$join_ops" "$join_bw" "$join_warm"
        die "cannot publish H5 configuration"
    fi

    local ops_med ops_min ops_max ops_range bw_med bw_min bw_max bw_range
    stats="$(compute_stats "${ops_values[@]}")" || die "cannot summarize throughput"
    read -r ops_med ops_min ops_max ops_range <<<"$stats"
    stats="$(compute_byte_stats "${bw_values[@]}")" || die "cannot summarize device writes"
    read -r bw_med bw_min bw_max bw_range <<<"$stats"

    write_summary_json "ok" "" \
        "$ops_med" "$ops_min" "$ops_max" "$ops_range" \
        "$bw_med" "$bw_min" "$bw_max" "$bw_range" \
        "$join_ops" "$join_bw" "$join_warm"

    echo "=== summary: $RUN_NAME ($RUNS runs) ==="
    echo "ops_per_s: median=$ops_med min=$ops_min max=$ops_max range=$ops_range"
    echo "bytes_written: median=$bw_med min=$bw_min max=$bw_max range=$bw_range"
    echo "summary_json=$OUT_DIR/summary.json"
}

main() {
    parse_args "$@"
    if ((DRY_RUN == 1)); then
        print_dry_run_plan
        exit 0
    fi
    [[ ! -v BENCH_SYS_ROOT ]] || die "BENCH_SYS_ROOT is set and cannot be used with --execute"
    [[ ! -v BENCH_PROC_ROOT ]] || die "BENCH_PROC_ROOT is set and cannot be used with --execute"
    [[ $- == *p* ]] || die "invoke this script directly to use its privileged Bash startup mode"
    execute_runs
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi

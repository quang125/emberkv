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
readonly MAX_SIGNED=9223372036854775807

readonly SAFE_BIN=/usr/bin SAFE_SBIN=/usr/sbin
readonly LIVE_PROC_ROOT=/proc LIVE_SYS_ROOT=/sys
readonly PROC_ROOT="$LIVE_PROC_ROOT" SYS_ROOT="$LIVE_SYS_ROOT"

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

# --- Mutable execution state tracked for cleanup trap ---
PREPARED_MOUNT_ID=""
PREPARED_THIS_RUN=0
ORIG_CGROUP_MEM_MAX=""
CHANGED_CGROUP_MEM_MAX=0
ORIG_CGROUP_SWAP_MAX=""
CHANGED_CGROUP_SWAP_MAX=0
ACTIVE_CHILD_PID=""
MAIN_PID="$$"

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
  --measure-cmd <cmd>             Measurement command; prints ops_per_s=<n> (and optional p50/p99/p999_us)

Protocol options:
  --runs <n>                      Number of runs, integer >= $MIN_RUNS (default: $MIN_RUNS)
  --cgroup-mode <systemd|dir>     cgroup v2 enforcement (default: systemd)
  --cgroup-dir <path>             Existing cgroup v2 directory (required for --cgroup-mode dir)
  --warmup-max-windows <n>        Fail if warm-up does not stabilize in <n> windows (default: 20)
  --out-dir <dir>                 Output directory for logs and summary.json (default: ./bench-results/<name>)

Execution & safety options:
  --dry-run                       Print planned commands only (DEFAULT)
  --execute                       Actually execute the protocol
  --wipe <device>                 Wipe whole block device before each run (otherwise diagnostic only)
  --i-know-this-erases <device>   Must match the --wipe argument exactly
  --prepare-mode <blkdiscard|mkfs|both>  Prepare step when wiping (default: both)
  --fs <fstype>                   Filesystem for mkfs (ext4)
  --mkfs-opts <opts>              Supported ext4 options: -q, -b, -i, -I, -m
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
    local val
    val="$(awk '
        NR != 1 || NF < 11 { exit 1 }
        {
            for (i = 1; i <= NF; i++) if ($i !~ /^[0-9]+$/) exit 1
            sectors = $7
        }
        END { if (sectors == "") exit 1; print sectors }
    ' "$stat_file")" || {
        echo "bench-run: error: malformed stat file $stat_file" >&2
        return 1
    }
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
    for v in "$@"; do
        [[ "$v" =~ ^[0-9]+$ ]] || return 1
    done
    ordered="$(printf '%s\n' "$@" | sort -n)" || return 1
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

# Check open file descriptors across /proc/*/fd and probe O_EXCL on the wipe
# device to catch both non-O_EXCL userspace openers (e.g. dd, fio, QEMU, raw
# database engines) and kernel/O_EXCL holders. If any live process's /proc/<pid>/fd
# directory or descriptor cannot be read (e.g. entries of other users), refuse.
# Note: O_EXCL cannot be held open across separate blkdiscard/wipefs/mkfs/mount
# invocations (each tool needs O_EXCL itself), so a holder can still appear after
# this check and before a destructive tool opens the device.
check_open_fds() {
    local proc_dir pid fds fd_num fd_path info fs_dev ftype rdev
    [[ -d "$PROC_ROOT/1/fd" ]] || wipe_refusal "cannot inspect open file descriptors of pid 1"
    for proc_dir in "$PROC_ROOT"/[1-9]*; do
        [[ -d "$proc_dir" ]] || continue
        pid="${proc_dir##*/}"
        [[ "$pid" =~ ^[0-9]+$ ]] || continue
        if ! fds="$(clean_exec "$SAFE_BIN/ls" -1A -- "$proc_dir/fd" 2>/dev/null)"; then
            if [[ ! -d "$proc_dir" ]]; then
                continue
            fi
            wipe_refusal "cannot inspect open file descriptors of pid $pid"
        fi
        while IFS= read -r fd_num; do
            [[ -n "$fd_num" ]] || continue
            if [[ "$pid" == "$$" && "$fd_num" == "$WIPE_FD" ]]; then
                continue
            fi
            fd_path="$proc_dir/fd/$fd_num"
            if ! info="$(clean_exec "$SAFE_BIN/stat" -Lc '%Hd:%Ld %F:%Hr:%Lr' -- "$fd_path" 2>/dev/null)"; then
                if [[ ! -L "$fd_path" || ! -d "$proc_dir" ]]; then
                    continue
                fi
                wipe_refusal "cannot inspect open file descriptor $fd_path"
            fi
            [[ "$info" =~ ^([0-9]+:[0-9]+)\ (.+):([0-9]+:[0-9]+)$ ]] ||
                wipe_refusal "cannot identify open file descriptor $fd_path"
            fs_dev="${BASH_REMATCH[1]}"
            ftype="${BASH_REMATCH[2]}"
            rdev="${BASH_REMATCH[3]}"
            if [[ $'\n'$WIPE_IDS$'\n' == *$'\n'"$fs_dev"$'\n'* ]]; then
                wipe_refusal "pid $pid holds an open file on a device in the wipe tree (fd $fd_num)"
            fi
            if [[ "$ftype" == "block special file" && $'\n'$WIPE_IDS$'\n' == *$'\n'"$rdev"$'\n'* ]]; then
                wipe_refusal "pid $pid holds a device in the wipe tree open (fd $fd_num)"
            fi
        done <<<"$fds"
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
        fi
        printf '%s\n' "$MEM_LIMIT_BYTES" >"$CGROUP_DIR/memory.max" || die "cannot set memory.max"
        CHANGED_CGROUP_MEM_MAX=1
    fi

    cur_swap="$(clean_exec "$SAFE_BIN/cat" -- "$CGROUP_DIR/memory.swap.max")" ||
        die "cannot read original memory.swap.max"
    cur_swap="$(trim "$cur_swap")"
    [[ "$cur_swap" =~ ^([0-9]+|max)$ ]] || die "invalid memory.swap.max: $cur_swap"
    if [[ "$cur_swap" != 0 ]]; then
        if ((! CHANGED_CGROUP_SWAP_MAX)); then
            ORIG_CGROUP_SWAP_MAX="$cur_swap"
        fi
        printf '0\n' >"$CGROUP_DIR/memory.swap.max" || die "cannot set memory.swap.max"
        CHANGED_CGROUP_SWAP_MAX=1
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
run_in_cgroup() {
    local script="$1" run_idx="$2"
    local args=("$run_idx" "$OUT_DIR" "$SYS_ROOT" "$PROC_ROOT" "$DRIVE_NAME"
        "$LOAD_CMD" "$WARMUP_CMD" "$MEASURE_CMD" "$WARMUP_MAX_WINDOWS" "$MEM_LIMIT_BYTES"
        "$CGROUP_DIR" "$SAFE_BIN" "${MOUNT_PATH:-}")
    if [[ "$CGROUP_MODE" == systemd ]]; then
        exec "$SAFE_BIN/systemd-run" --scope -p "MemoryMax=$MEM_LIMIT_BYTES" -p "MemorySwapMax=0" -- \
            /bin/bash -peuo pipefail -c "$script" bench-run-worker "${args[@]}"
    else
        printf '%s\n' "$BASHPID" >"$CGROUP_DIR/cgroup.procs" || die "cannot enter cgroup"
        exec /bin/bash -peuo pipefail -c "$script" bench-run-worker "${args[@]}"
    fi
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
    [[ "$rel" != *"/../"* && "$rel" != *"/.." && "$rel" != *"/./"* && "$rel" != *"/." ]] ||
        die "invalid cgroup path: $rel"
    root="$SYS_ROOT/fs/cgroup$rel"
    [[ -z "$CGROUP_DIR" || "$root" -ef "$CGROUP_DIR" ]] || die "worker joined the wrong cgroup"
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
    /bin/bash -c "$1" &
    WORKER_CHILD=$!
    local rc=0
    wait "$WORKER_CHILD" || rc=$?
    WORKER_CHILD=""
    return "$rc"
}

run_workload() {
    local i="$1"
    export BENCH_RUN_INDEX="$i"
    verify_worker_cgroup

    echo "==> load"
    run_worker_cmd "$LOAD_CMD" >"$OUT_DIR/run-${i}-load.log" 2>&1

    echo "==> warmup (need $STABLE_WINDOW_COUNT consecutive windows within $STABLE_SPREAD_PCT% spread)"
    local window_history=()
    local w=0 stabilized=0 w_out w_ops start
    while ((w < WARMUP_MAX_WINDOWS)); do
        w=$((w + 1))
        run_worker_cmd "$WARMUP_CMD" >"$OUT_DIR/run-${i}-warmup-${w}.log"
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
    run_worker_cmd "$MEASURE_CMD" >"$OUT_DIR/run-${i}-measure.log"
    flush_drive_writes
    sec_after="$(read_sectors_written "$DRIVE_NAME")"
    m_out="$(cat -- "$OUT_DIR/run-${i}-measure.log")"
    echo "    measure complete (sectors_written after=$sec_after)"

    if ! bytes_written="$(sector_delta_bytes "$sec_before" "$sec_after")"; then
        printf '%s %s %s\n' "$w" "$sec_before" "$sec_after" >"$OUT_DIR/run-${i}-counter-error"
        die "run $i: aborting due to invalid drive stat counter ($sec_before -> $sec_after)"
    fi
    m_ops="$(extract_metric "$m_out" ops_per_s)"
    [[ ${#m_ops} -le 64 && "$m_ops" =~ ^0*([0-9]+)(\.[0-9]+)?$ ]] ||
        die "run $i: measure command did not emit a valid ops_per_s"
    m_ops="${BASH_REMATCH[1]}${BASH_REMATCH[2]}"
    printf '%s %s %s\n' "$w" "$m_ops" "$bytes_written" >"$OUT_DIR/run-${i}-metrics"
    echo "    result: ops_per_s=$m_ops bytes_written=$bytes_written"
}

print_cgroup_cmd() {
    local cmd="$1"
    if [[ "$CGROUP_MODE" == "systemd" ]]; then
        printf 'systemd-run --scope -p MemoryMax=%s -p MemorySwapMax=0 -- bash -c %q' "$MEM_LIMIT_BYTES" "$cmd"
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
        echo "==> $(format_cmd blkdiscard -- "$WIPE_PATH")"
        clean_exec "$SAFE_SBIN/blkdiscard" -- "$WIPE_FD_PATH" </dev/null
        PREPARED_THIS_RUN=1
    fi
    if [[ "$PREPARE_MODE" != blkdiscard ]]; then
        if ((PREPARED_THIS_RUN)); then
            check_wipe_safety
            [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
            echo "==> $(format_cmd wipefs -a --lock=nonblock -- "$WIPE_PATH")"
            clean_exec "$SAFE_SBIN/wipefs" -a --lock=nonblock -- "$WIPE_FD_PATH" </dev/null
        fi
        check_wipe_safety
        [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
        echo "==> $(format_cmd mkfs.ext4 "${MKFS_ARGS[@]}" -- "$WIPE_PATH")"
        clean_exec "$SAFE_SBIN/mkfs.ext4" "${MKFS_ARGS[@]}" -- "$WIPE_FD_PATH" </dev/null
        PREPARED_THIS_RUN=1

        check_wipe_safety
        [[ "$(canonical_path "$MOUNT_POINT")" == "$MOUNT_PATH" ]] || wipe_refusal "mount point changed"
        [[ -z "$MOUNT_AT_POINT" ]] || wipe_refusal "mount point is already mounted"
        check_mount_point_empty
        echo "==> $(format_cmd mount -t ext4 -o "$MOUNT_OPTS" -- "$WIPE_PATH" "$MOUNT_PATH")"
        clean_exec "$SAFE_BIN/mount" -i -c -t ext4 -o "$MOUNT_OPTS" -- "$WIPE_FD_PATH" "$MOUNT_PATH"
        local snapshot
        snapshot="$(clean_exec "$SAFE_BIN/cat" -- "$PROC_ROOT/self/mountinfo")" ||
            wipe_refusal "cannot verify new mount"
        PREPARED_MOUNT_ID="$(mount_id_at_point "$snapshot")" || wipe_refusal "cannot verify new mount"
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

cleanup_state() {
    local failed=0
    if [[ -n "${ACTIVE_CHILD_PID:-}" ]]; then
        kill -TERM "$ACTIVE_CHILD_PID" 2>/dev/null || true
        wait "$ACTIVE_CHILD_PID" 2>/dev/null || true
        ACTIVE_CHILD_PID=""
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
    trap - EXIT INT TERM
    if [[ "$sig" == INT ]]; then
        rc=130
    elif [[ "$sig" == TERM ]]; then
        rc=143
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
            echo "# safety check: confirmation, whole disk without partitions, no mounts, swap, open FDs, or holders"
            if [[ "$PREPARE_MODE" == "blkdiscard" || "$PREPARE_MODE" == "both" ]]; then
                echo "blkdiscard -- $(printf '%q' "$WIPE_DEV")"
            fi
            if [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
                if [[ "$PREPARE_MODE" == "both" ]] || ((i > 1)); then
                    echo "wipefs -a --lock=nonblock -- $(printf '%q' "$WIPE_DEV")"
                fi
                local extra=()
                IFS=$'\t ' read -r -a extra <<<"$MKFS_OPTS"
                echo "$(format_cmd "mkfs.$FS_TYPE" "${extra[@]}" -- "$WIPE_DEV")"
                echo "$(format_cmd mount -i -c -t "$FS_TYPE" -o "$MOUNT_OPTS" -- "$WIPE_DEV" "$MOUNT_POINT")"
            fi
        fi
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
    mv -fT -- "$out" "$OUT_DIR/summary.json"
}

execute_runs() {
    MAIN_PID="$BASHPID"
    trap 'cleanup_trap EXIT' EXIT
    trap 'cleanup_trap INT' INT
    trap 'cleanup_trap TERM' TERM

    check_cgroup
    if [[ -n "$WIPE_DEV" ]]; then
        open_wipe_device
    else
        resolve_drive_for_execute
    fi
    read_sectors_written "$DRIVE_NAME" >/dev/null || die "cannot validate drive stat for $DRIVE_NAME"
    mkdir -p -- "$OUT_DIR"
    write_summary_json "incomplete" "run did not finish" "" "" "" "" "" "" "" "" "" "" ""

    local ops_values=()
    local bw_values=()
    local warm_counts=()
    local i worker w m_ops bytes_written sec_before sec_after stats run_rc
    worker="$(
        declare -p STABLE_WINDOW_COUNT STABLE_SPREAD_PCT SECTOR_BYTES MAX_SIGNED
        declare -f die trim decimal_le is_stable_window read_sectors_written sector_delta_bytes extract_metric verify_worker_cgroup flush_drive_writes run_worker_cmd run_workload
        cat <<'WORKER'
export LC_ALL=C
OUT_DIR="$2" SYS_ROOT="$3" PROC_ROOT="$4" DRIVE_NAME="$5"
LOAD_CMD="$6" WARMUP_CMD="$7" MEASURE_CMD="$8" WARMUP_MAX_WINDOWS="$9"
MEM_LIMIT_BYTES="${10}" CGROUP_DIR="${11}" SAFE_BIN="${12}" MOUNT_PATH="${13}"
WORKER_CHILD=""
worker_stop() {
    if [[ -n "$WORKER_CHILD" ]]; then
        kill -TERM "$WORKER_CHILD" 2>/dev/null || true
        wait "$WORKER_CHILD" 2>/dev/null || true
    fi
    exit 143
}
trap worker_stop INT TERM
run_workload "$1"
WORKER
    )"

    for ((i = 1; i <= RUNS; i++)); do
        echo "=== run $i/$RUNS: $RUN_NAME ==="
        if ((i > 1)); then unmount_prepared || die "failed to unmount before run $i"; fi
        run_prepare
        prepare_cgroup_dir_for_run

        local error_file="$OUT_DIR/run-${i}-counter-error"
        local metrics_file="$OUT_DIR/run-${i}-metrics"
        rm -f -- "$error_file" "$metrics_file"
        # Keep the wipe descriptor in the controller, outside arbitrary workload commands.
        (
            if [[ -n "$WIPE_DEV" ]]; then exec {WIPE_FD}<&-; fi
            run_in_cgroup "$worker" "$i"
        ) &
        ACTIVE_CHILD_PID=$!
        run_rc=0
        wait "$ACTIVE_CHILD_PID" || run_rc=$?
        ACTIVE_CHILD_PID=""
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

    local ops_med ops_min ops_max ops_range bw_med bw_min bw_max bw_range
    stats="$(compute_stats "${ops_values[@]}")" || die "cannot summarize throughput"
    read -r ops_med ops_min ops_max ops_range <<<"$stats"
    stats="$(compute_byte_stats "${bw_values[@]}")" || die "cannot summarize device writes"
    read -r bw_med bw_min bw_max bw_range <<<"$stats"

    local join_ops join_bw join_warm
    join_ops="$(IFS=,; echo "${ops_values[*]}")"
    join_bw="$(IFS=,; echo "${bw_values[*]}")"
    join_warm="$(IFS=,; echo "${warm_counts[*]}")"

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

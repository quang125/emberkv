#!/usr/bin/env bash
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
# SAFETY: --dry-run is the default and only prints commands.
#
# Test hooks (environment variables; default to live system paths):
#   BENCH_PROC_ROOT  (default: /proc)
#   BENCH_SYS_ROOT   (default: /sys)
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

readonly PROC_ROOT="${BENCH_PROC_ROOT:-/proc}"
readonly SYS_ROOT="${BENCH_SYS_ROOT:-/sys}"

# --- Defaults for CLI arguments ---
RUN_NAME=""
DRIVE=""
MEM_LIMIT=""
CGROUP_MODE="systemd"
CGROUP_DIR=""
RUNS="$MIN_RUNS"
EXECUTE=0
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

usage() {
    cat <<EOF
usage: scripts/bench-run.sh [options]

Default mode is --dry-run (prints commands only; never executes anything).

Required options:
  --name <label>                  Configuration name
  --drive <device>                Whole block device for /sys/block/<drive>/stat
  --mem-limit <size>              cgroup v2 memory limit (e.g. 8G, 512M, 8589934592)
  --load-cmd <cmd>                Data load command (run inside cgroup v2)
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
  --wipe <device>                 Wipe whole block device before each run
  --i-know-this-erases <device>   Must match --wipe <device> exactly (literal and canonical path)
  --prepare-mode <blkdiscard|mkfs|both>  Prepare step when wiping (default: both)
  --fs <fstype>                   Filesystem for mkfs (default: ext4)
  --mkfs-opts <opts>              Extra flags passed to mkfs.<fstype>
  --mount-opts <opts>             Mount options (default: noatime)
  --mount-point <dir>             Mount point (required when prepare-mode is mkfs or both with --wipe)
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
    s="$(printf '%s' "$s" | tr -d '\001-\010\013\014\016-\037')"
    printf '"%s"' "$s"
}

# Convert size string (e.g. 8G, 512M, 4096K, 8589934592) to integer bytes.
parse_size_bytes() {
    local raw="$1"
    if [[ "$raw" =~ ^[0-9]+$ ]] && ((raw > 0)); then
        printf '%s' "$raw"
        return 0
    fi
    if [[ "$raw" =~ ^([0-9]+)([KkMmGgTt])[Bb]?$ ]]; then
        local num="${BASH_REMATCH[1]}" unit="${BASH_REMATCH[2]}" mult=1
        case "$unit" in
        K | k) mult=1024 ;;
        M | m) mult=$((1024 * 1024)) ;;
        G | g) mult=$((1024 * 1024 * 1024)) ;;
        T | t) mult=$((1024 * 1024 * 1024 * 1024)) ;;
        esac
        awk -v n="$num" -v m="$mult" 'BEGIN { v = n * m; if (v <= 0) exit 1; printf "%.0f", v }'
        return $?
    fi
    return 1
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
            if ((max - min) * 100 <= spread * mean + 1e-9) exit 0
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
            printf "%.6g %.6g %.6g %.6g\n", med, min, max, range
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
    val="$(awk '{ if (NF < 7) exit 1; print $7; exit }' "$stat_file")" || {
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
    awk -v b="$before" -v a="$after" -v sb="$SECTOR_BYTES" '
        BEGIN {
            if (a + 0 < b + 0) {
                exit 2
            }
            delta = (a + 0) - (b + 0)
            printf "%.0f\n", delta * sb
        }
    ' || {
        local rc=$?
        if ((rc == 2)); then
            echo "bench-run: error: drive stat sectors_written went backwards or wrapped ($before -> $after)" >&2
        fi
        return 1
    }
}

# Extract a metric (e.g. ops_per_s) from command output.
extract_metric() {
    local text="$1" key="$2"
    local val
    val="$(printf '%s\n' "$text" | awk -F= -v k="$key" '$1 == k { print $2 }' | tail -n1)"
    val="$(trim "$val")"
    if [[ -z "$val" && "$key" == "ops_per_s" ]]; then
        # Accept a bare numeric last line as throughput if ops_per_s= is absent.
        val="$(printf '%s\n' "$text" | awk 'NF == 1 && $1 ~ /^[0-9]+(\.[0-9]+)?$/ { v = $1 } END { print v }')"
        val="$(trim "$val")"
    fi
    printf '%s' "$val"
}

# Canonicalize a path if readlink is available.
canon_path() {
    local p="$1"
    if command -v readlink >/dev/null 2>&1; then
        readlink -f -- "$p" 2>/dev/null || printf '%s' "$p"
    else
        printf '%s' "$p"
    fi
}

# Return 0 if needle is present in newline-separated haystack lines.
in_list() {
    local needle="$1" list="$2" line
    while IFS= read -r line; do
        if [[ -n "$line" && "$line" == "$needle" ]]; then
            return 0
        fi
    done <<<"$list"
    return 1
}

# Collect device, all partitions, and all sysfs holders into stdout (one per line).
collect_device_tree() {
    local dev="$1"
    local canon_dev="$2"
    local base_name="${canon_dev##*/}"

    local nodes=""
    local seen_names=""
    local queue=("$base_name")

    # Add lsblk descendants (partitions, dm/lvm/crypt holders, etc.).
    local lsblk_out=""
    if ! lsblk_out="$(lsblk -nr -o KNAME,PATH -- "$canon_dev" 2>/dev/null)"; then
        die "refusing to wipe $dev: lsblk failed while inspecting device tree"
    fi

    local kname path
    while read -r kname path; do
        [[ -z "$kname" ]] && continue
        if [[ -z "$path" ]]; then
            path="/dev/$kname"
        fi
        if ! in_list "$kname" "$seen_names"; then
            seen_names+="$kname"$'\n'
            queue+=("$kname")
        fi
        nodes+="$kname $path"$'\n'
    done <<<"$lsblk_out"

    # Also walk sysfs holders recursively in case lsblk misses a holder.
    local idx=0 cur holder hname hdir
    while ((idx < ${#queue[@]})); do
        cur="${queue[$idx]}"
        idx=$((idx + 1))
        shopt -s nullglob
        for hdir in "$SYS_ROOT/block/$cur/holders"/* "$SYS_ROOT/block/"*"/$cur/holders"/*; do
            [[ -e "$hdir" ]] || continue
            hname="${hdir##*/}"
            if ! in_list "$hname" "$seen_names"; then
                seen_names+="$hname"$'\n'
                queue+=("$hname")
                nodes+="$hname /dev/$hname"$'\n'
            fi
        done
        shopt -u nullglob
    done

    printf '%s' "$nodes"
}

# Check all wipe safety refusals. Exits non-zero on ANY unsafe or unreadable state.
check_wipe_safety() {
    local dev="$1"
    local confirm="$2"

    # 1. Explicit confirmation must match both literally and canonically.
    if [[ -z "$confirm" ]]; then
        die "refusing to wipe $dev: missing --i-know-this-erases <same device>"
    fi
    if [[ "$confirm" != "$dev" ]]; then
        die "refusing to wipe $dev: --i-know-this-erases '$confirm' does not match --wipe '$dev'"
    fi
    local canon_dev canon_confirm
    canon_dev="$(canon_path "$dev")"
    canon_confirm="$(canon_path "$confirm")"
    if [[ "$canon_dev" != "$canon_confirm" ]]; then
        die "refusing to wipe $dev: canonical paths differ ('$canon_dev' vs '$canon_confirm')"
    fi

    # 2. Must be a whole block device (not a regular file, char dev, partition, dm, loop, etc.).
    local ftype=""
    if ! ftype="$(stat -c '%F' -- "$canon_dev" 2>/dev/null)"; then
        die "refusing to wipe $dev: stat failed on $canon_dev"
    fi
    ftype="$(trim "$ftype")"
    if [[ "$ftype" != "block special file" ]]; then
        die "refusing to wipe $dev: not a block device (stat type: '$ftype')"
    fi

    local dev_type="" pkname=""
    if ! dev_type="$(lsblk -dn -o TYPE -- "$canon_dev" 2>/dev/null)"; then
        die "refusing to wipe $dev: lsblk failed while checking device type"
    fi
    dev_type="$(trim "$(printf '%s\n' "$dev_type" | head -n1)")"
    if [[ "$dev_type" != "disk" ]]; then
        die "refusing to wipe $dev: not a whole block device (lsblk TYPE='$dev_type')"
    fi

    if ! pkname="$(lsblk -dn -o PKNAME -- "$canon_dev" 2>/dev/null)"; then
        die "refusing to wipe $dev: lsblk failed while checking parent device"
    fi
    pkname="$(trim "$(printf '%s\n' "$pkname" | head -n1)")"
    if [[ -n "$pkname" ]]; then
        die "refusing to wipe $dev: has parent device '$pkname' (not a whole block device)"
    fi

    # 3. Collect device, all partitions, and all holders.
    local tree
    tree="$(collect_device_tree "$dev" "$canon_dev")"
    if [[ -z "$tree" ]]; then
        die "refusing to wipe $dev: empty device tree from lsblk"
    fi

    local node_paths="" node_knames=""
    local k p cp
    while read -r k p; do
        [[ -z "$k" ]] && continue
        cp="$(canon_path "$p")"
        node_knames+="$k"$'\n'
        node_paths+="$p"$'\n'
        if [[ "$cp" != "$p" ]]; then
            node_paths+="$cp"$'\n'
        fi
    done <<<"$tree"

    matches_tree() {
        local candidate="$1"
        [[ -n "$candidate" ]] || return 1
        candidate="${candidate%%\[*}"
        local cc base
        cc="$(canon_path "$candidate")"
        base="${cc##*/}"
        if in_list "$candidate" "$node_paths" || in_list "$cc" "$node_paths" || in_list "$base" "$node_knames"; then
            return 0
        fi
        return 1
    }

    # 4. Require readable /proc/mounts and /proc/swaps (fail closed).
    local mounts_file="$PROC_ROOT/mounts"
    local swaps_file="$PROC_ROOT/swaps"
    if [[ ! -r "$mounts_file" ]]; then
        die "refusing to wipe $dev: cannot read $mounts_file"
    fi
    if [[ ! -r "$swaps_file" ]]; then
        die "refusing to wipe $dev: cannot read $swaps_file"
    fi

    # 5. Check root filesystem (/) first for a clear message.
    local root_src=""
    if command -v findmnt >/dev/null 2>&1; then
        root_src="$(findmnt -rn -o SOURCE / 2>/dev/null | head -n1 || true)"
        root_src="$(trim "$root_src")"
        if [[ -n "$root_src" ]] && matches_tree "$root_src"; then
            die "refusing to wipe $dev: device, partition, or holder '$root_src' holds the root filesystem (/)"
        fi
    fi
    local m_src m_tgt _rest
    while read -r m_src m_tgt _rest; do
        if [[ "$m_tgt" == "/" ]] && matches_tree "$m_src"; then
            die "refusing to wipe $dev: device, partition, or holder '$m_src' holds the root filesystem (/)"
        fi
    done <"$mounts_file"

    # Also check lsblk mountpoints for root or [SWAP].
    local lsblk_mp=""
    if ! lsblk_mp="$(lsblk -nr -o PATH,MOUNTPOINT -- "$canon_dev" 2>/dev/null)"; then
        die "refusing to wipe $dev: lsblk failed while checking mountpoints"
    fi
    local mp_dev mp_tgt
    while read -r mp_dev mp_tgt; do
        [[ -z "$mp_tgt" ]] && continue
        if [[ "$mp_tgt" == "/" ]]; then
            die "refusing to wipe $dev: '$mp_dev' holds the root filesystem (/)"
        fi
    done <<<"$lsblk_mp"

    # 6. Check swap (/proc/swaps, swapon, and lsblk [SWAP]).
    local sw_dev _sw_rest
    while read -r sw_dev _sw_rest; do
        [[ "$sw_dev" == "Filename" || -z "$sw_dev" ]] && continue
        if matches_tree "$sw_dev"; then
            die "refusing to wipe $dev: device, partition, or holder '$sw_dev' is active swap"
        fi
    done <"$swaps_file"

    if command -v swapon >/dev/null 2>&1; then
        local sw_out=""
        sw_out="$(swapon --show=NAME --noheadings 2>/dev/null || true)"
        while IFS= read -r sw_dev; do
            sw_dev="$(trim "$sw_dev")"
            [[ -z "$sw_dev" ]] && continue
            if matches_tree "$sw_dev"; then
                die "refusing to wipe $dev: device, partition, or holder '$sw_dev' is active swap"
            fi
        done <<<"$sw_out"
    fi

    while read -r mp_dev mp_tgt; do
        [[ -z "$mp_tgt" ]] && continue
        if [[ "$mp_tgt" == "[SWAP]" ]]; then
            die "refusing to wipe $dev: '$mp_dev' is active swap"
        fi
    done <<<"$lsblk_mp"

    # 7. Check any mount (device, partition, or holder).
    if command -v findmnt >/dev/null 2>&1; then
        local fm_all=""
        if ! fm_all="$(findmnt -rn -o SOURCE,TARGET 2>/dev/null)"; then
            die "refusing to wipe $dev: findmnt failed while checking mounted filesystems"
        fi
        while read -r m_src m_tgt; do
            [[ -z "$m_src" ]] && continue
            if matches_tree "$m_src"; then
                die "refusing to wipe $dev: device, partition, or holder '$m_src' is mounted at '$m_tgt'"
            fi
        done <<<"$fm_all"
    fi

    while read -r m_src m_tgt _rest; do
        [[ -z "$m_src" ]] && continue
        if matches_tree "$m_src"; then
            die "refusing to wipe $dev: device, partition, or holder '$m_src' is mounted at '$m_tgt'"
        fi
    done <"$mounts_file"

    while read -r mp_dev mp_tgt; do
        [[ -z "$mp_tgt" ]] && continue
        die "refusing to wipe $dev: '$mp_dev' is mounted at '$mp_tgt'"
    done <<<"$lsblk_mp"

    return 0
}

# Print a command array safely for dry-run and logs.
format_cmd() {
    local out="" arg
    for arg in "$@"; do
        out+="$(printf '%q ' "$arg")"
    done
    printf '%s' "${out% }"
}

# Execute a command string inside the configured cgroup v2 memory limit.
run_in_cgroup() {
    local cmd="$1"
    if [[ "$CGROUP_MODE" == "systemd" ]]; then
        systemd-run --scope -p "MemoryMax=$MEM_LIMIT_BYTES" -p "MemorySwapMax=0" -- bash -c "$cmd"
    else
        if [[ ! -d "$CGROUP_DIR" ]]; then
            die "cgroup directory does not exist: $CGROUP_DIR"
        fi
        if [[ ! -e "$CGROUP_DIR/memory.max" ]]; then
            die "cgroup v2 memory.max not found in $CGROUP_DIR"
        fi
        printf '%s\n' "$MEM_LIMIT_BYTES" >"$CGROUP_DIR/memory.max" \
            || die "failed to write memory.max in $CGROUP_DIR"
        if [[ -e "$CGROUP_DIR/memory.swap.max" ]]; then
            printf '0\n' >"$CGROUP_DIR/memory.swap.max" \
                || die "failed to write memory.swap.max in $CGROUP_DIR"
        fi
        (
            printf '%s\n' "$BASHPID" >"$CGROUP_DIR/cgroup.procs" \
                || { echo "bench-run: error: failed to write cgroup.procs in $CGROUP_DIR" >&2; exit 1; }
            exec bash -c "$cmd"
        )
    fi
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
    local run_idx="$1"
    if [[ -z "$WIPE_DEV" ]]; then
        return 0
    fi

    # Between runs, unmount only the mount point we prepared earlier if it is mounted.
    if ((run_idx > 1)) && [[ -n "$MOUNT_POINT" ]] && [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
        echo "==> umount $MOUNT_POINT"
        umount -- "$MOUNT_POINT"
    fi

    # Re-check safety right before every destructive prepare.
    check_wipe_safety "$WIPE_DEV" "$CONFIRM_WIPE"

    if [[ "$PREPARE_MODE" == "blkdiscard" || "$PREPARE_MODE" == "both" ]]; then
        local cmd=(blkdiscard -- "$WIPE_DEV")
        echo "==> $(format_cmd "${cmd[@]}")"
        "${cmd[@]}"
    fi

    if [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
        local mkfs_bin="mkfs.$FS_TYPE"
        local cmd=("$mkfs_bin")
        if [[ -n "$MKFS_OPTS" ]]; then
            local extra=()
            read -r -a extra <<<"$MKFS_OPTS"
            cmd+=("${extra[@]}")
        fi
        cmd+=(-- "$WIPE_DEV")
        echo "==> $(format_cmd "${cmd[@]}")"
        "${cmd[@]}"

        local mcmd=(mount -t "$FS_TYPE" -o "$MOUNT_OPTS" -- "$WIPE_DEV" "$MOUNT_POINT")
        echo "==> $(format_cmd "${mcmd[@]}")"
        "${mcmd[@]}"
    fi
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
            echo "# safety check: confirm, whole block device, not mounted, not swap, not root (/), no mounted/swap holders"
            if [[ "$PREPARE_MODE" == "blkdiscard" || "$PREPARE_MODE" == "both" ]]; then
                echo "blkdiscard -- $(printf '%q' "$WIPE_DEV")"
            fi
            if [[ "$PREPARE_MODE" == "mkfs" || "$PREPARE_MODE" == "both" ]]; then
                if [[ -n "$MKFS_OPTS" ]]; then
                    echo "mkfs.$FS_TYPE $MKFS_OPTS -- $(printf '%q' "$WIPE_DEV")"
                else
                    echo "mkfs.$FS_TYPE -- $(printf '%q' "$WIPE_DEV")"
                fi
                echo "mount -t $FS_TYPE -o $MOUNT_OPTS -- $(printf '%q' "$WIPE_DEV") $(printf '%q' "$MOUNT_POINT")"
            fi
        fi
        echo "$(print_cgroup_cmd "$LOAD_CMD")"
        echo "# warmup: repeat up to $WARMUP_MAX_WINDOWS windows until $STABLE_WINDOW_COUNT consecutive windows have spread <= $STABLE_SPREAD_PCT%"
        echo "$(print_cgroup_cmd "$WARMUP_CMD")"
        echo "# read sectors_written (field 7) from $SYS_ROOT/block/$DRIVE_NAME/stat -> before"
        echo "$(print_cgroup_cmd "$MEASURE_CMD")"
        echo "# read sectors_written (field 7) from $SYS_ROOT/block/$DRIVE_NAME/stat -> after"
        echo "# bytes_written = (after - before) * $SECTOR_BYTES (refuse if after < before)"
    done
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
            DRY_RUN=1; EXECUTE=0; shift ;;
        --execute)
            EXECUTE=1; DRY_RUN=0; shift ;;
        --wipe)
            (($# >= 2)) || die_usage "--wipe requires a value"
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

    if [[ ! "$RUNS" =~ ^[0-9]+$ ]] || ((RUNS < MIN_RUNS)); then
        die_usage "--runs must be an integer >= $MIN_RUNS (got '$RUNS')"
    fi

    if [[ ! "$WARMUP_MAX_WINDOWS" =~ ^[0-9]+$ ]] || ((WARMUP_MAX_WINDOWS < STABLE_WINDOW_COUNT)); then
        die_usage "--warmup-max-windows must be an integer >= $STABLE_WINDOW_COUNT (got '$WARMUP_MAX_WINDOWS')"
    fi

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

    local out="$OUT_DIR/summary.json"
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
}

execute_runs() {
    mkdir -p "$OUT_DIR"

    # Pre-flight wipe safety check before running anything at all.
    if [[ -n "$WIPE_DEV" ]]; then
        check_wipe_safety "$WIPE_DEV" "$CONFIRM_WIPE"
    fi

    local ops_values=()
    local bw_values=()
    local warm_counts=()
    local i

    for ((i = 1; i <= RUNS; i++)); do
        echo "=== run $i/$RUNS: $RUN_NAME ==="
        run_prepare "$i"

        echo "==> load"
        run_in_cgroup "$LOAD_CMD" >"$OUT_DIR/run-${i}-load.log" 2>&1

        echo "==> warmup (need $STABLE_WINDOW_COUNT consecutive windows within $STABLE_SPREAD_PCT% spread)"
        local window_history=()
        local w=0 stabilized=0 w_out="" w_ops=""
        while ((w < WARMUP_MAX_WINDOWS)); do
            w=$((w + 1))
            w_out="$(run_in_cgroup "$WARMUP_CMD")"
            printf '%s\n' "$w_out" >"$OUT_DIR/run-${i}-warmup-${w}.log"
            w_ops="$(extract_metric "$w_out" "ops_per_s")"
            if [[ -z "$w_ops" || ! "$w_ops" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
                die "warmup window $w did not emit a valid ops_per_s (got '$w_ops')"
            fi
            window_history+=("$w_ops")
            echo "    window $w: ops_per_s=$w_ops"
            if ((${#window_history[@]} >= STABLE_WINDOW_COUNT)); then
                local start=$((${#window_history[@]} - STABLE_WINDOW_COUNT))
                if is_stable_window "${window_history[@]:$start:$STABLE_WINDOW_COUNT}"; then
                    stabilized=1
                    break
                fi
            fi
        done

        if ((stabilized == 0)); then
            die "run $i: warm-up did not stabilize within $WARMUP_MAX_WINDOWS windows"
        fi
        warm_counts+=("$w")
        echo "    warm-up stabilized at window $w"

        local sec_before sec_after bytes_written m_out m_ops
        sec_before="$(read_sectors_written "$DRIVE_NAME")"
        echo "==> measure (sectors_written before=$sec_before)"
        m_out="$(run_in_cgroup "$MEASURE_CMD")"
        printf '%s\n' "$m_out" >"$OUT_DIR/run-${i}-measure.log"
        sec_after="$(read_sectors_written "$DRIVE_NAME")"
        echo "    measure complete (sectors_written after=$sec_after)"

        if ! bytes_written="$(sector_delta_bytes "$sec_before" "$sec_after")"; then
            local join_ops="" join_bw="" join_warm=""
            join_ops="$(IFS=,; echo "${ops_values[*]+"${ops_values[*]}"}")"
            join_bw="$(IFS=,; echo "${bw_values[*]+"${bw_values[*]}"}")"
            if [[ -n "$join_bw" ]]; then
                join_bw+=",null"
            else
                join_bw="null"
            fi
            join_warm="$(IFS=,; echo "${warm_counts[*]+"${warm_counts[*]}"}")"
            write_summary_json "error" \
                "drive stat sectors_written went backwards or wrapped ($sec_before -> $sec_after)" \
                "" "" "" "" "" "" "" "" \
                "$join_ops" "$join_bw" "$join_warm"
            die "run $i: aborting due to invalid drive stat counter ($sec_before -> $sec_after)"
        fi

        m_ops="$(extract_metric "$m_out" "ops_per_s")"
        if [[ -z "$m_ops" || ! "$m_ops" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
            die "run $i: measure command did not emit a valid ops_per_s (got '$m_ops')"
        fi

        ops_values+=("$m_ops")
        bw_values+=("$bytes_written")
        echo "    result: ops_per_s=$m_ops bytes_written=$bytes_written"
    done

    local ops_med ops_min ops_max ops_range
    read -r ops_med ops_min ops_max ops_range <<<"$(compute_stats "${ops_values[@]}")"
    local bw_med bw_min bw_max bw_range
    read -r bw_med bw_min bw_max bw_range <<<"$(compute_stats "${bw_values[@]}")"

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
    execute_runs
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi

#!/usr/bin/env bash
# Record the benchmark environment as JSON (docs/stages/stage-9.md, T-9.2).
#
# Records:
#   - CPU model, logical/physical core counts, CPU frequency governor
#   - RAM total (bytes)
#   - Kernel release and architecture
#   - Virtualization status (WSL / VM booleans and type only; no raw /proc/version)
#   - For --path or --device: kernel disk name, SSD model and firmware,
#     filesystem type, and non-identifying mount flags
#   - Git commit hash and dirty boolean
#   - Versions of compared systems given as name=command arguments
#
# Privacy guarantees:
#   - Never records host name, user name, serial numbers, WWN/UUID, IP or MAC addresses.
#   - Never records /dev/disk/by-id/* names (they often embed serial numbers).
#   - Any value that cannot be read is emitted as JSON null with a reason in "reasons".
#
# Test hooks (environment variables; default to live system paths):
#   BENCH_PROC_ROOT  (default: /proc)
#   BENCH_SYS_ROOT   (default: /sys)
set -euo pipefail

LC_ALL=C
export LC_ALL

readonly PROC_ROOT="${BENCH_PROC_ROOT:-/proc}"
readonly SYS_ROOT="${BENCH_SYS_ROOT:-/sys}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEFAULT_REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

TARGET_PATH=""
TARGET_DEVICE=""
OUT_FILE=""
REPO_DIR="$DEFAULT_REPO_ROOT"
SYSTEM_ARGS=()

# Parallel arrays for reasons (key -> explanation).
REASON_KEYS=()
REASON_VALS=()

usage() {
    cat <<'EOF'
usage: scripts/bench-env.sh [options] [name=command ...]

Options:
  --path <path>      Path on the benchmark filesystem (resolves fs, mount options, SSD)
  --device <dev>     Block device (e.g. /dev/nvme0n1 or /dev/nvme0n1p1)
  --repo <dir>       Git repository directory (default: parent of scripts/)
  --out <file>       Write JSON to <file> instead of stdout
  -h, --help         Show this help

Positional arguments:
  name=command       Run <command> and extract a dotted release number from its
                     first non-empty line under systems.<name>. Use public system names.

Missing or unreadable values are recorded as null with an entry in "reasons".
EOF
}

add_reason() {
    REASON_KEYS+=("$1")
    REASON_VALS+=("$2")
}

# Escape a string for JSON (handles \, ", control chars).
json_escape() {
    local s="$1"
    # Replace backslash first, then quote, then common control characters.
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    s="${s//$'\b'/\\b}"
    s="${s//$'\f'/\\f}"
    s="${s//$'\n'/\\n}"
    s="${s//$'\r'/\\r}"
    s="${s//$'\t'/\\t}"
    # Drop malformed UTF-8 and control bytes JSON cannot carry unescaped.
    s="$(printf '%s' "$s" | iconv -c -f UTF-8 -t UTF-8 | tr -d '\001-\007\013\016-\037')"
    printf '"%s"' "$s"
}

json_str_or_null() {
    local val="$1"
    if [[ -z "$val" ]]; then
        printf 'null'
    else
        json_escape "$val"
    fi
}

json_int_or_null() {
    local val="$1"
    if [[ "$val" =~ ^0*([0-9]+)$ ]]; then
        printf '%s' "${BASH_REMATCH[1]}"
    else
        printf 'null'
    fi
}

json_bool_or_null() {
    local val="$1"
    case "$val" in
    true | false) printf '%s' "$val" ;;
    *) printf 'null' ;;
    esac
}

trim() {
    local s="$1"
    s="${s#"${s%%[![:space:]]*}"}"
    s="${s%"${s##*[![:space:]]}"}"
    printf '%s' "$s"
}

read_first_line() {
    local file="$1"
    local data
    if [[ -f "$file" ]] && data="$(cat -- "$file" 2>/dev/null)"; then
        trim "${data%%$'\n'*}"
    fi
}

parse_args() {
    while (($# > 0)); do
        case "$1" in
        --path)
            (($# >= 2)) || { echo "bench-env: --path requires a value" >&2; exit 2; }
            TARGET_PATH="$2"
            shift 2
            ;;
        --device)
            (($# >= 2)) || { echo "bench-env: --device requires a value" >&2; exit 2; }
            TARGET_DEVICE="$2"
            shift 2
            ;;
        --repo)
            (($# >= 2)) || { echo "bench-env: --repo requires a value" >&2; exit 2; }
            REPO_DIR="$2"
            shift 2
            ;;
        --out)
            (($# >= 2)) || { echo "bench-env: --out requires a value" >&2; exit 2; }
            OUT_FILE="$2"
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        --)
            shift
            while (($# > 0)); do
                SYSTEM_ARGS+=("$1")
                shift
            done
            ;;
        *=*)
            SYSTEM_ARGS+=("$1")
            shift
            ;;
        *)
            echo "bench-env: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
        esac
    done

    if [[ -n "$TARGET_PATH" && -n "$TARGET_DEVICE" ]]; then
        echo "bench-env: specify at most one of --path or --device" >&2
        exit 2
    fi

    local spec name cmd
    for spec in "${SYSTEM_ARGS[@]+"${SYSTEM_ARGS[@]}"}"; do
        if [[ "$spec" != *=* ]]; then
            echo "bench-env: system argument must be name=command: $spec" >&2
            exit 2
        fi
        name="${spec%%=*}"
        cmd="${spec#*=}"
        if [[ ! "$name" =~ ^[A-Za-z0-9_.-]+$ ]]; then
            echo "bench-env: invalid system name: $name" >&2
            exit 2
        fi
        if [[ -z "$cmd" ]]; then
            echo "bench-env: empty command for system: $name" >&2
            exit 2
        fi
    done
}

# Resolve a block device (possibly a partition or symlink) to its whole-disk kernel name.
resolve_whole_disk() {
    local dev="$1"
    local resolved=""
    if command -v readlink >/dev/null 2>&1; then
        resolved="$(readlink -f -- "$dev" 2>/dev/null || printf '%s' "$dev")"
    else
        resolved="$dev"
    fi

    local pkname=""
    if command -v lsblk >/dev/null 2>&1; then
        pkname="$(lsblk -dn -o PKNAME -- "$resolved" 2>/dev/null | head -n1 || true)"
        pkname="$(trim "$pkname")"
        # Walk up if nested (e.g. partition -> disk, or dm -> disk).
        local hops=0
        while [[ -n "$pkname" ]] && ((hops < 8)); do
            resolved="/dev/$pkname"
            pkname="$(lsblk -dn -o PKNAME -- "$resolved" 2>/dev/null | head -n1 || true)"
            pkname="$(trim "$pkname")"
            hops=$((hops + 1))
        done
    fi

    local name="${resolved##*/}"
    # Fallback: strip trailing partition suffix when sysfs shows it under a parent disk.
    if [[ -n "$name" && ! -d "$SYS_ROOT/block/$name" ]]; then
        local candidate
        for candidate in "$SYS_ROOT"/block/*; do
            if [[ -d "$candidate/$name" ]]; then
                name="${candidate##*/}"
                break
            fi
        done
    fi
    if [[ "$name" =~ ^[A-Za-z0-9_.!-]+$ && -d "$SYS_ROOT/block/$name" ]]; then
        printf '%s' "$name"
    fi
}

# Resolve a non-zero major:minor device number (e.g. from findmnt -o MAJ:MIN)
# via sysfs to its whole-disk kernel name.
resolve_disk_by_majmin() {
    local majmin="$1" entry="" name=""
    [[ "$majmin" =~ ^[1-9][0-9]*:[0-9]+$ ]] || return 0
    [[ -e "$SYS_ROOT/dev/block/$majmin" ]] || return 0
    if command -v readlink >/dev/null 2>&1; then
        entry="$(readlink -e -- "$SYS_ROOT/dev/block/$majmin" 2>/dev/null || true)"
    fi
    [[ -n "$entry" ]] || return 0
    if [[ -e "$entry/partition" ]]; then
        entry="${entry%/*}"
    fi
    name="${entry##*/}"
    if [[ "$name" =~ ^[A-Za-z0-9_.!-]+$ && -d "$SYS_ROOT/block/$name" ]]; then
        printf '%s' "$name"
    elif [[ -n "$name" ]]; then
        resolve_whole_disk "/dev/$name"
    fi
}

collect_cpu() {
    local cpuinfo="$PROC_ROOT/cpuinfo"
    CPU_MODEL=""
    CPU_LOGICAL=""
    CPU_PHYSICAL=""
    CPU_GOVERNOR=""

    if [[ -r "$cpuinfo" ]]; then
        CPU_MODEL="$(awk -F: '
            /^(model name|Hardware|Processor)[[:space:]]*:/ {
                val = $2
                for (i = 3; i <= NF; i++) val = val ":" $i
                sub(/^[[:space:]]+/, "", val)
                sub(/[[:space:]]+$/, "", val)
                if (val != "") { print val; exit }
            }
        ' "$cpuinfo" 2>/dev/null)" || CPU_MODEL=""
        [[ -n "$CPU_MODEL" ]] || add_reason "cpu.model" "no model name field in cpuinfo"

        local count
        count="$(awk '/^processor[[:space:]]*:/ { c++ } END { print c + 0 }' "$cpuinfo" 2>/dev/null)" || count=0
        if ((count > 0)); then
            CPU_LOGICAL="$count"
        fi

        local phys
        phys="$(awk -F: '
            /^physical id[[:space:]]*:/ { pid = $2; gsub(/[[:space:]]/, "", pid); has_pid = 1 }
            /^core id[[:space:]]*:/     { cid = $2; gsub(/[[:space:]]/, "", cid); has_cid = 1 }
            /^$/ {
                if (has_pid && has_cid) cores[pid ":" cid] = 1
                has_pid = 0; has_cid = 0
            }
            END {
                if (has_pid && has_cid) cores[pid ":" cid] = 1
                n = 0; for (k in cores) n++
                if (n > 0) print n
            }
        ' "$cpuinfo" 2>/dev/null)" || phys=""
        if [[ "$phys" =~ ^[0-9]+$ ]] && ((phys > 0)); then
            CPU_PHYSICAL="$phys"
        else
            add_reason "cpu.physical_cores" "physical id/core id not present in cpuinfo"
        fi
    else
        add_reason "cpu.model" "cannot read cpuinfo"
        add_reason "cpu.physical_cores" "cannot read cpuinfo"
    fi

    if [[ -z "$CPU_LOGICAL" ]] && command -v nproc >/dev/null 2>&1; then
        local np
        np="$(nproc 2>/dev/null || true)"
        np="$(trim "$np")"
        [[ "$np" =~ ^[0-9]+$ ]] && CPU_LOGICAL="$np"
    fi
    [[ -n "$CPU_LOGICAL" ]] || add_reason "cpu.logical_cores" "cannot read cpuinfo or nproc"

    # Collect unique CPU frequency governors from sysfs.
    local gov_files=() f g unique_govs=""
    shopt -s nullglob
    gov_files=("$SYS_ROOT"/devices/system/cpu/cpu[0-9]*/cpufreq/scaling_governor "$SYS_ROOT"/devices/system/cpu/cpufreq/policy[0-9]*/scaling_governor)
    shopt -u nullglob
    if ((${#gov_files[@]} > 0)); then
        local governors=()
        for f in "${gov_files[@]}"; do
            g="$(read_first_line "$f")"
            if [[ ! "$g" =~ ^[a-zA-Z0-9_-]+$ ]]; then
                governors=()
                break
            fi
            governors+=("$g")
        done
        if (("${#governors[@]}")); then
            unique_govs="$(printf '%s\n' "${governors[@]}" | sort -u | paste -sd, -)" || unique_govs=""
        fi
    fi
    if [[ -n "$unique_govs" ]]; then
        CPU_GOVERNOR="$unique_govs"
    else
        add_reason "cpu.frequency_governor" "cpufreq scaling_governor missing or unreadable"
    fi
}

collect_ram() {
    RAM_BYTES=""
    local meminfo="$PROC_ROOT/meminfo"
    if [[ -r "$meminfo" ]]; then
        local kib
        kib="$(awk '/^MemTotal:/ { print $2; exit }' "$meminfo" 2>/dev/null)" || kib=""
        if [[ "$kib" =~ ^[0-9]+$ ]]; then
            RAM_BYTES="$(awk -v k="$kib" 'BEGIN { if (k + 0 > 0 && k + 0 < 9007199254740992) printf "%.0f", k * 1024 }')"
        fi
    fi
    [[ -n "$RAM_BYTES" ]] || add_reason "ram.total_bytes" "MemTotal unavailable in meminfo"
}

collect_kernel() {
    KERNEL_RELEASE=""
    KERNEL_MACHINE=""
    if command -v uname >/dev/null 2>&1; then
        KERNEL_RELEASE="$(trim "$(uname -r 2>/dev/null || true)")"
        KERNEL_MACHINE="$(trim "$(uname -m 2>/dev/null || true)")"
    fi
    [[ -n "$KERNEL_RELEASE" ]] || add_reason "kernel.release" "uname -r unavailable"
    [[ -n "$KERNEL_MACHINE" ]] || add_reason "kernel.machine" "uname -m unavailable"
}

collect_virt() {
    IS_WSL=""
    WSL_VERSION=""
    IS_VM=""
    VM_TYPE=""

    local ver_file="$PROC_ROOT/version"
    local osrel_file="$PROC_ROOT/sys/kernel/osrelease"
    local probe=""
    if [[ -r "$osrel_file" ]]; then
        probe+="$(cat "$osrel_file" 2>/dev/null || true) "
    fi
    if [[ -r "$ver_file" ]]; then
        probe+="$(cat "$ver_file" 2>/dev/null || true)"
    fi

    if [[ -n "$probe" ]]; then
        local lower
        lower="$(printf '%s' "$probe" | tr '[:upper:]' '[:lower:]')"
        if [[ "$lower" == *wsl2* || "$lower" == *microsoft-standard* ]]; then
            IS_WSL="true"
            WSL_VERSION="2"
        elif [[ "$lower" == *microsoft* || "$lower" == *wsl* ]]; then
            IS_WSL="true"
            WSL_VERSION="1"
        else
            IS_WSL="false"
            WSL_VERSION=""
            add_reason "virtualization.wsl_version" "not running under WSL"
        fi
    else
        add_reason "virtualization.is_wsl" "cannot read kernel version/osrelease"
        add_reason "virtualization.wsl_version" "cannot read kernel version/osrelease"
    fi

    # Detect VM using systemd-detect-virt first (safe: prints only generic type word).
    if command -v systemd-detect-virt >/dev/null 2>&1; then
        local dv_out="" dv_rc=0
        dv_out="$(systemd-detect-virt --vm 2>/dev/null)" || dv_rc=$?
        dv_out="$(trim "$dv_out")"
        if ((dv_rc == 0)) && [[ -n "$dv_out" && "$dv_out" != "none" ]]; then
            IS_VM="true"
            VM_TYPE="$dv_out"
        elif [[ "$dv_out" == "none" ]]; then
            # Some WSL environments report "none" for --vm; check generic detect-virt.
            local dv_any="" dv_any_rc=0
            dv_any="$(systemd-detect-virt 2>/dev/null)" || dv_any_rc=$?
            dv_any="$(trim "$dv_any")"
            if [[ "$dv_any" == "wsl" || "$IS_WSL" == "true" ]]; then
                IS_VM="true"
                VM_TYPE="wsl"
            elif ((dv_any_rc == 1)) || [[ "$dv_any" == "none" ]]; then
                IS_VM="false"
                VM_TYPE=""
                add_reason "virtualization.vm_type" "not a VM"
            elif ((dv_any_rc == 0)) && [[ -n "$dv_any" ]]; then
                IS_VM="true"
                VM_TYPE="$dv_any"
            fi
        fi
    fi

    if [[ -z "$IS_VM" ]]; then
        if [[ "$IS_WSL" == "true" ]]; then
            IS_VM="true"
            VM_TYPE="wsl"
        elif [[ -r "$PROC_ROOT/cpuinfo" ]]; then
            if grep -qE '^flags[[:space:]]*:.*\<hypervisor\>' "$PROC_ROOT/cpuinfo" 2>/dev/null; then
                IS_VM="true"
                VM_TYPE=""
                add_reason "virtualization.vm_type" "hypervisor flag present; VM type unavailable"
            else
                IS_VM="false"
                VM_TYPE=""
                add_reason "virtualization.vm_type" "no hypervisor flag detected"
            fi
        else
            add_reason "virtualization.is_vm" "systemd-detect-virt unavailable and cannot read cpuinfo"
            add_reason "virtualization.vm_type" "systemd-detect-virt unavailable and cannot read cpuinfo"
        fi
    fi
}

# Mount options can contain arbitrary paths, credentials and network addresses.
# Keep flags whose entire spelling is known and has no attached value.
public_mount_flags() {
    local flags="$1" flag output=""
    local entries=()
    IFS=, read -r -a entries <<<"$flags"
    for flag in "${entries[@]}"; do
        case "$flag" in
            rw|ro|noatime|relatime|strictatime|nodiratime|lazytime|sync|async|dirsync|discard|nodiscard|nosuid|suid|nodev|dev|noexec|exec|acl|noacl|\
            data=ordered|data=writeback|data=journal|nobarrier|barrier=0|barrier=1|noinit_itable)
                output+="${output:+,}$flag" ;;
        esac
    done
    printf '%s' "$output"
}

collect_target() {
    TGT_DEVICE=""
    TGT_MODEL=""
    TGT_FIRMWARE=""
    TGT_FS=""
    TGT_MOUNT_OPTS=""

    local source_dev=""

    if [[ -z "$TARGET_PATH" && -z "$TARGET_DEVICE" ]]; then
        add_reason "target.device" "no --path or --device given"
        add_reason "target.ssd_model" "no --path or --device given"
        add_reason "target.ssd_firmware" "no --path or --device given"
        add_reason "target.filesystem" "no --path or --device given"
        add_reason "target.mount_options" "no --path or --device given"
        return 0
    fi

    if [[ -n "$TARGET_PATH" ]]; then
        if [[ ! -e "$TARGET_PATH" ]]; then
            add_reason "target.device" "path does not exist"
            add_reason "target.ssd_model" "path does not exist"
            add_reason "target.ssd_firmware" "path does not exist"
            add_reason "target.filesystem" "path does not exist"
            add_reason "target.mount_options" "path does not exist"
            return 0
        fi
        if command -v findmnt >/dev/null 2>&1; then
            local fm_line=""
            fm_line="$(findmnt -rn -T "$TARGET_PATH" -o SOURCE,FSTYPE,OPTIONS 2>/dev/null | head -n1 || true)"
            if [[ -n "$fm_line" ]]; then
                read -r source_dev TGT_FS TGT_MOUNT_OPTS <<<"$fm_line"
                TGT_MOUNT_OPTS="$(public_mount_flags "$TGT_MOUNT_OPTS")"
            fi
        fi
        if [[ -z "$TGT_FS" ]]; then
            add_reason "target.filesystem" "findmnt could not determine filesystem"
        fi
        if [[ -z "$TGT_MOUNT_OPTS" ]]; then
            add_reason "target.mount_options" "findmnt could not determine mount options"
        fi
        # Strip bind-mount/btrfs subvolume suffix (e.g. /dev/sdd[/path] -> /dev/sdd).
        source_dev="${source_dev%%\[*}"
        if [[ "$source_dev" == /dev/* ]]; then
            TGT_DEVICE="$(resolve_whole_disk "$source_dev")"
        else
            # Mounts created with `mount -c` on /proc/<pid>/fd/<n> record a non-/dev/
            # SOURCE in mountinfo; resolve the backing block device via MAJ:MIN.
            local majmin=""
            if command -v findmnt >/dev/null 2>&1; then
                majmin="$(findmnt -rn -T "$TARGET_PATH" -o MAJ:MIN 2>/dev/null | head -n1 || true)"
                majmin="$(trim "$majmin")"
            fi
            TGT_DEVICE="$(resolve_disk_by_majmin "$majmin")"
            if [[ -z "$TGT_DEVICE" ]]; then
                add_reason "target.device" "filesystem has no backing block device"
                add_reason "target.ssd_model" "filesystem has no backing block device"
                add_reason "target.ssd_firmware" "filesystem has no backing block device"
                return 0
            fi
        fi
    else
        TGT_DEVICE="$(resolve_whole_disk "$TARGET_DEVICE")"
        if command -v findmnt >/dev/null 2>&1; then
            local fm_line=""
            fm_line="$(findmnt -rn -S "$TARGET_DEVICE" -o FSTYPE,OPTIONS 2>/dev/null | head -n1 || true)"
            if [[ -z "$fm_line" && -n "$TGT_DEVICE" ]]; then
                # bench-run.sh mounts /proc/<pid>/fd/<n>, so -S cannot match
                # the device name; match its major:minor number instead.
                # A by-id or by-path link must be followed to the kernel name.
                local name="" dev_file="" majmin=""
                name="$(readlink -e -- "$TARGET_DEVICE" 2>/dev/null || true)"
                name="${name:-$TARGET_DEVICE}"
                name="${name##*/}"
                dev_file="$SYS_ROOT/block/$TGT_DEVICE/dev"
                [[ "$name" == "$TGT_DEVICE" ]] || dev_file="$SYS_ROOT/block/$TGT_DEVICE/$name/dev"
                majmin="$(read_first_line "$dev_file")"
                if [[ "$majmin" =~ ^[1-9][0-9]*:[0-9]+$ ]]; then
                    fm_line="$(findmnt -rn -o MAJ:MIN,FSTYPE,OPTIONS 2>/dev/null |
                        awk -v id="$majmin" '$1 == id && !found { print $2, $3; found = 1 }' || true)"
                fi
            fi
            if [[ -n "$fm_line" ]]; then
                read -r TGT_FS TGT_MOUNT_OPTS <<<"$fm_line"
                TGT_MOUNT_OPTS="$(public_mount_flags "$TGT_MOUNT_OPTS")"
            fi
        fi
        if [[ -z "$TGT_FS" ]]; then
            add_reason "target.filesystem" "device is not mounted or filesystem unavailable"
        fi
        if [[ -z "$TGT_MOUNT_OPTS" ]]; then
            add_reason "target.mount_options" "device is not mounted or mount options unavailable"
        fi
    fi

    if [[ -z "$TGT_DEVICE" ]]; then
        add_reason "target.device" "could not resolve block device name"
        add_reason "target.ssd_model" "could not resolve block device name"
        add_reason "target.ssd_firmware" "could not resolve block device name"
        return 0
    fi

    # Never read serial, wwid, uuid, or vpd files.
    TGT_MODEL="$(read_first_line "$SYS_ROOT/block/$TGT_DEVICE/device/model")"
    if [[ -z "$TGT_MODEL" ]] && command -v lsblk >/dev/null 2>&1; then
        TGT_MODEL="$(trim "$(lsblk -dn -o MODEL -- "/dev/$TGT_DEVICE" 2>/dev/null | head -n1 || true)")"
    fi
    [[ -n "$TGT_MODEL" ]] || add_reason "target.ssd_model" "device model not exposed in sysfs or lsblk"

    TGT_FIRMWARE="$(read_first_line "$SYS_ROOT/block/$TGT_DEVICE/device/firmware_rev")"
    if [[ -z "$TGT_FIRMWARE" ]]; then
        TGT_FIRMWARE="$(read_first_line "$SYS_ROOT/block/$TGT_DEVICE/device/rev")"
    fi
    if [[ -z "$TGT_FIRMWARE" ]] && command -v lsblk >/dev/null 2>&1; then
        TGT_FIRMWARE="$(trim "$(lsblk -dn -o REV -- "/dev/$TGT_DEVICE" 2>/dev/null | head -n1 || true)")"
    fi
    [[ -n "$TGT_FIRMWARE" ]] || add_reason "target.ssd_firmware" "device firmware revision not exposed in sysfs or lsblk"
}

collect_git() {
    GIT_COMMIT=""
    GIT_DIRTY=""
    if ! command -v git >/dev/null 2>&1; then
        add_reason "git.commit" "git command not found"
        add_reason "git.dirty" "git command not found"
        return 0
    fi
    local sha=""
    if sha="$(git -C "$REPO_DIR" rev-parse HEAD 2>/dev/null)"; then
        if [[ "$sha" =~ ^([[:xdigit:]]{40}|[[:xdigit:]]{64})$ ]]; then
            GIT_COMMIT="$sha"
        else
            add_reason "git.commit" "HEAD did not resolve to an object ID"
        fi
    else
        add_reason "git.commit" "not a git repository or HEAD unavailable"
    fi
    local status_out=""
    if status_out="$(git -C "$REPO_DIR" status --porcelain 2>/dev/null)"; then
        if [[ -n "$status_out" ]]; then
            GIT_DIRTY="true"
        else
            GIT_DIRTY="false"
        fi
    else
        add_reason "git.dirty" "git status failed"
    fi
}

collect_systems() {
    SYS_NAMES=()
    SYS_VERS=()
    local spec name cmd out rc first_line
    local release_pattern='(^|[[:space:]=])v?([0-9]+\.[0-9]+(\.[0-9]+)?(-(alpha|beta|rc)\.?[0-9]+)?)([[:space:],)]|$)'
    for spec in "${SYSTEM_ARGS[@]+"${SYSTEM_ARGS[@]}"}"; do
        name="${spec%%=*}"
        cmd="${spec#*=}"
        rc=0
        local seen
        for seen in "${SYS_NAMES[@]+"${SYS_NAMES[@]}"}"; do
            if [[ "$seen" == "$name" ]]; then
                echo "bench-env: usage error: system named twice: $name" >&2
                exit 2
            fi
        done
        out="$(bash -c "$cmd" 2>/dev/null)" || rc=$?
        first_line="$(printf '%s\n' "$out" | awk 'NF { print; exit }')"
        first_line="$(trim "$first_line")"
        SYS_NAMES+=("$name")
        if ((rc == 0)) && [[ "$first_line" =~ $release_pattern ]]; then
            SYS_VERS+=("${BASH_REMATCH[2]}")
        elif ((rc != 0)); then
            SYS_VERS+=("")
            add_reason "systems.$name" "version command exited with status $rc"
        else
            SYS_VERS+=("")
            add_reason "systems.$name" "version command did not report a supported release number"
        fi
    done
}

render_json() {
    local ts
    ts="$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || printf '')"
    if [[ -z "$ts" ]]; then
        add_reason "timestamp_utc" "date command unavailable"
    fi

    printf '{\n'
    printf '  "schema_version": 1,\n'
    printf '  "timestamp_utc": %s,\n' "$(json_str_or_null "$ts")"
    printf '  "cpu": {\n'
    printf '    "model": %s,\n' "$(json_str_or_null "$CPU_MODEL")"
    printf '    "logical_cores": %s,\n' "$(json_int_or_null "$CPU_LOGICAL")"
    printf '    "physical_cores": %s,\n' "$(json_int_or_null "$CPU_PHYSICAL")"
    printf '    "frequency_governor": %s\n' "$(json_str_or_null "$CPU_GOVERNOR")"
    printf '  },\n'
    printf '  "ram": {\n'
    printf '    "total_bytes": %s\n' "$(json_int_or_null "$RAM_BYTES")"
    printf '  },\n'
    printf '  "kernel": {\n'
    printf '    "release": %s,\n' "$(json_str_or_null "$KERNEL_RELEASE")"
    printf '    "machine": %s\n' "$(json_str_or_null "$KERNEL_MACHINE")"
    printf '  },\n'
    printf '  "virtualization": {\n'
    printf '    "is_wsl": %s,\n' "$(json_bool_or_null "$IS_WSL")"
    printf '    "wsl_version": %s,\n' "$(json_int_or_null "$WSL_VERSION")"
    printf '    "is_vm": %s,\n' "$(json_bool_or_null "$IS_VM")"
    printf '    "vm_type": %s\n' "$(json_str_or_null "$VM_TYPE")"
    printf '  },\n'
    printf '  "target": {\n'
    printf '    "device": %s,\n' "$(json_str_or_null "$TGT_DEVICE")"
    printf '    "ssd_model": %s,\n' "$(json_str_or_null "$TGT_MODEL")"
    printf '    "ssd_firmware": %s,\n' "$(json_str_or_null "$TGT_FIRMWARE")"
    printf '    "filesystem": %s,\n' "$(json_str_or_null "$TGT_FS")"
    printf '    "mount_options": %s\n' "$(json_str_or_null "$TGT_MOUNT_OPTS")"
    printf '  },\n'
    printf '  "git": {\n'
    printf '    "commit": %s,\n' "$(json_str_or_null "$GIT_COMMIT")"
    printf '    "dirty": %s\n' "$(json_bool_or_null "$GIT_DIRTY")"
    printf '  },\n'

    # Systems object
    if ((${#SYS_NAMES[@]} == 0)); then
        printf '  "systems": {},\n'
    else
        printf '  "systems": {\n'
        local i
        for ((i = 0; i < ${#SYS_NAMES[@]}; i++)); do
            local comma=","
            ((i + 1 == ${#SYS_NAMES[@]})) && comma=""
            printf '    %s: %s%s\n' \
                "$(json_escape "${SYS_NAMES[$i]}")" \
                "$(json_str_or_null "${SYS_VERS[$i]}")" \
                "$comma"
        done
        printf '  },\n'
    fi

    # Reasons object
    if ((${#REASON_KEYS[@]} == 0)); then
        printf '  "reasons": {}\n'
    else
        printf '  "reasons": {\n'
        local j
        for ((j = 0; j < ${#REASON_KEYS[@]}; j++)); do
            local comma=","
            ((j + 1 == ${#REASON_KEYS[@]})) && comma=""
            printf '    %s: %s%s\n' \
                "$(json_escape "${REASON_KEYS[$j]}")" \
                "$(json_escape "${REASON_VALS[$j]}")" \
                "$comma"
        done
        printf '  }\n'
    fi

    printf '}\n'
}

main() {
    parse_args "$@"
    collect_cpu
    collect_ram
    collect_kernel
    collect_virt
    collect_target
    collect_git
    collect_systems

    if [[ -n "$OUT_FILE" ]]; then
        local out_dir
        out_dir="$(dirname -- "$OUT_FILE")"
        mkdir -p -- "$out_dir"
        if [[ -e "$OUT_FILE" && ! -f "$OUT_FILE" ]]; then
            render_json >"$OUT_FILE"
        else
            # A failure never leaves a truncated file behind.
            local tmp
            tmp="$(mktemp -- "$out_dir/.bench-env.XXXXXX")"
            render_json >"$tmp"
            chmod "$(printf '%o' $((0666 & ~8#$(umask))))" -- "$tmp"
            mv -fT -- "$tmp" "$OUT_FILE"
        fi
    else
        render_json
    fi
}

main "$@"

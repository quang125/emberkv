#!/usr/bin/env bash
# Orchestrate remaining emberkv measurements on one rented Linux cloud VM
# (Ubuntu 24.04, e.g. n2-standard-16: 8 physical cores, 64 GB RAM, >=1 local
# 375 GB NVMe SSD) sequentially, with minimal idle time and no watcher.
#
# Subcommands:
#   scripts/cloud-run.sh plan   [options]
#       Print the ordered list of steps for the given (or detected) machine:
#       exact command, estimated hours, and reason for the order. Short and
#       risky steps run first; the 24h+2h soak runs last before the report.
#       Steps never run in parallel so they cannot disturb each other.
#   scripts/cloud-run.sh check  [options]
#       Read-only machine fitness check: physical cores, RAM, kernel and
#       io_uring, O_DIRECT on --data-dir, local NVMe, free space, cgroup v2,
#       and required packages. A single mounted NVMe supports non-wipe steps.
#       Exits 1 with an itemized list when unfit; never writes to disk.
#   scripts/cloud-run.sh run    --out <dir> [options]
#       Execute the plan one step at a time with per-step logs, timestamps,
#       and exit codes under <dir>. Done steps are skipped on restart; a
#       failed step is recorded and the next independent step continues.
#       NEVER formats or wipes any drive: steps requiring a wipe print the
#       exact command for a human and are marked "waiting".
#   scripts/cloud-run.sh status --out <dir> [options]
#       Print a table of steps (done, failed, running, waiting, skipped, left)
#       with start/end UTC timestamps, elapsed seconds, estimates, and exit
#       codes.
#   scripts/cloud-run.sh report --out <dir>
#       Rebuild reports from the available raw evidence.
#   scripts/cloud-run.sh pack   --out <dir> [options]
#       Create one tar.zst (or tar.gz) archive of results, logs, and machine
#       description, excluding store files and traces, and redacting host
#       names, user names, GCP project IDs, and network/email addresses.
#
# Detached execution (NOT started automatically by this script):
#   Option A (systemd user unit, survives SSH logout with linger enabled):
#     loginctl enable-linger "$USER"
#     systemd-run --user --unit=emberkv-cloud --collect -p KillMode=process \
#       ./scripts/cloud-run.sh run --out /data/out --data-dir /data/work \
#         --drive /dev/nvme0n2 --plp no
#     journalctl --user -u emberkv-cloud -f
#
#   Option B (nohup):
#     nohup ./scripts/cloud-run.sh run --out /data/out --data-dir /data/work \
#       --drive /dev/nvme0n2 --plp no </dev/null >cloud-run.log 2>&1 &
#
# Exit codes: 0 on success, 1 on runtime/fitness failure, 2 on usage error.
#
# Test hooks (environment variables; default to live system paths):
#   CLOUD_PROC_ROOT          (default: /proc)
#   CLOUD_SYS_ROOT           (default: /sys)
#   CLOUD_SCRIPTS_DIR        (default: <repo>/scripts)
#   CLOUD_IO_URING_PROBE     (optional test override: ok|enosys|eperm)
#   CLOUD_FS_TYPE_OVERRIDE   (optional test override for --data-dir fstype)
#   CLOUD_ODIRECT_PROBE      (optional test override: ok|einval)
#   CLOUD_FREE_GB_OVERRIDE   (optional test override for free GiB on --data-dir)
#   CLOUD_REDACT_HOST        (optional extra hostname to scrub in pack)
#   CLOUD_REDACT_USER        (optional extra username or full name to scrub in pack)
#   CLOUD_REDACT_PROJECT     (optional extra project ID to scrub in pack)
set -euo pipefail

LC_ALL=C
export LC_ALL

readonly ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly PROC_ROOT="${CLOUD_PROC_ROOT:-/proc}"
readonly SYS_ROOT="${CLOUD_SYS_ROOT:-/sys}"
readonly SCRIPTS_DIR="${CLOUD_SCRIPTS_DIR:-$ROOT/scripts}"

readonly MIN_CORES=4
readonly MIN_RAM_GIB=30
readonly MIN_KERNEL_MAJOR=5
readonly MIN_KERNEL_MINOR=10
readonly DEFAULT_MIN_FREE_GIB=200
readonly WIPE_STEPS=(s9-emberkv-h5 s9-emberkv-suite s9-compare-external)
readonly NO_SECOND_DRIVE="needs a second, unmounted NVMe drive"
readonly SMOKE_RUNS=2
readonly SMOKE_PROTOCOL_RUNS=1

# Fixed diagnostic workloads. Keep the stages and their completion checks.
declare -Ar SMOKE_SETTINGS=(
    [h1]="H1_KEYS=10000 H1_RAM_GB=0.0625"
    [cold]="COLD_KEYS=32768 COLD_WARMUP_SECONDS=2 COLD_SECONDS=3 COLD_CONNS=4"
    [h7]="H7_KEYS=10000 H7_WARMUP_SECONDS=1 H7_SECONDS=2 H7_THREADS=4 H7_DEPTH=4 H7_RAM_GB=0.5 H7_SHARD_GB=0.0625"
    [h4]="H4_SHARD_GB=0.25 H4_RAM_GB=0.125 H4_FILL_PCT=75 H4_OVERWRITE_MULT=0.25 H4_CONNS=8 H4_READY_TIMEOUT_S=60 H4_SETTLE_TIMEOUT_S=30"
    [h8]="H8_GB=0.075 H8_ROUNDS=2 H8_KILL_MIN_S=5 H8_KILL_MAX_S=6 H8_RAM_GB=0.125 H8_CKPT_D0_MB=32 H8_CKPT_INTERVAL_S=2 H8_READY_TIMEOUT_S=60 H8_WRITE_MBS=300 H8_SEED=1"
    [h2-h3]="TRACE_SMOKE=1 TRACE_SECONDS=8 TRACE_SPEED=1 TRACE_RAM_GB=0.0625 TRACE_SSD_GB=0.25 TRACE_MAX_KEYS=2048"
    [soak]="SOAK_SHARD_GB=0.25 SOAK_RAM_GB=0.0625 SOAK_MIXED_SECONDS=60 SOAK_DURABLE_SECONDS=20 SOAK_SAMPLE_S=5 SOAK_RSS_BASE_S=20 SOAK_VERIFY_KEYS=1000 SOAK_READY_TIMEOUT_S=60"
)
readonly SMOKE_H6_ARGS=(--smoke --fsync-iters 100 --seconds 3 --warmup-seconds 1
    --keys 4096 --shard-gb 0.25 --ram-gb 0.125)
readonly SMOKE_SOAK_CHECK_ARGS=(--mixed-min-s 60 --durable-min-s 20 --rss-base-s 20
    --min-verify-keys 1000)

# --- CLI defaults ---
SUBCMD=""
OUT_DIR=""
DATA_DIR=""
MOUNT_POINT="/mnt/bench-ssd"
ARG_CORES=""
ARG_RAM_GB=""
ARG_DRIVES=""
TRACE_FILE_ARG="${TRACE_FILE:-}"
PLP="unknown"
MEM_LIMIT="8G"
RUNS="3"
PROTOCOL_RUNS="3"
SMOKE=0
BIN_DIR="${BENCH_BIN_DIR:-$ROOT/target/release}"
BENCH_ROOT="${BENCH_ROOT:-/opt/bench-systems}"
ARCHIVE_PATH=""
ARCHIVE_FMT="auto"
PROJECT_ID="${GOOGLE_CLOUD_PROJECT:-${GCLOUD_PROJECT:-${CLOUDSDK_CORE_PROJECT:-${GCP_PROJECT:-}}}}"
MIN_FREE_GIB="$DEFAULT_MIN_FREE_GIB"

# --- Detected machine state ---
DET_CORES=""
DET_RAM_GIB=""
DET_ROOT_DISK=""
DET_ALL_NVME=()
DET_FREE_NVME=()
PRIMARY_WIPE_DRIVE=""

# --- Plan arrays (populated by build_plan) ---
STEP_IDS=()
declare -A STEP_MODE=()
declare -A STEP_EST_H=()
declare -A STEP_REASON=()
declare -A STEP_CMD=()
declare -A STEP_NOTE=()

# --- Runtime state for cleanup ---
LOCK_FD=""
ACTIVE_STEP=""
ACTIVE_CHILD_PID=""
PACK_STAGE=""

usage() {
    cat <<'EOF'
usage: scripts/cloud-run.sh <plan|check|run|status|report|pack> [options]

Subcommands:
  plan    Print ordered steps with exact commands, estimated hours, and reasons
  check   Read-only machine fitness check (exit 1 with list of issues if unfit)
  run     Run plan sequentially under --out DIR (skips done, never wipes drives)
  status  Show step status table (done, failed, running, waiting, skipped, left)
  report  Rebuild and verify reports, including available bench-run.sh results
  pack    Pack sanitized tar.zst or tar.gz without store files, traces, or PII

Options:
  --out <dir>            Output directory (required for run, status, pack)
  --data-dir <dir>       Mounted NVMe directory for non-wipe runs
  --mount-point <dir>    Empty mount point for wipe steps (default: /mnt/bench-ssd)
  --cores <n>            Override detected physical core count
  --ram-gb <n>           Override detected RAM size in GiB
  --drives <list>        Comma-separated NVMe block devices (alias: --drive)
  --trace-file <path>    Public cache trace CSV (default: $TRACE_FILE)
  --plp <yes|no|unknown> Drive power-loss protection for H6 (default: unknown)
  --mem-limit <size>     cgroup v2 RAM cap for Stage 9 (default: 8G)
  --runs <n>             Repetitions for multi-run steps (default: 3)
  --smoke                Run the diagnostic plan in a fresh --out (run only)
  --bin-dir <dir>        Prebuilt emberkv release binary dir
  --bench-root <dir>     External comparison install root (default: /opt/bench-systems)
  --min-free-gb <n>      Minimum free GiB on --data-dir for check (default: 200)
  --archive <path>       Archive output path for pack
  --format <auto|zst|gz> Archive compression for pack (default: auto)
  --project-id <id>      Extra GCP project ID to redact in pack
  -h, --help             Show this help
EOF
}

die() {
    echo "cloud-run: error: $*" >&2
    exit 1
}

die_usage() {
    echo "cloud-run: usage error: $*" >&2
    exit 2
}

trim() {
    local s="$1"
    s="${s#"${s%%[![:space:]]*}"}"
    s="${s%"${s##*[![:space:]]}"}"
    printf '%s' "$s"
}

validate_pos_int() {
    local flag="$1" val="$2"
    [[ "$val" =~ ^[1-9][0-9]*$ ]] || die_usage "$flag must be a positive integer (got: $val)"
}

parse_args() {
    (($# >= 1)) || die_usage "missing subcommand (plan|check|run|status|report|pack)"
    case "$1" in
    -h | --help)
        usage
        exit 0
        ;;
    plan | check | run | status | report | pack)
        SUBCMD="$1"
        shift
        ;;
    *)
        die_usage "unknown subcommand: $1"
        ;;
    esac

    while (($# > 0)); do
        case "$1" in
        --out)
            (($# >= 2)) || die_usage "--out requires a value"
            OUT_DIR="$2"; shift 2 ;;
        --data-dir)
            (($# >= 2)) || die_usage "--data-dir requires a value"
            DATA_DIR="$2"; shift 2 ;;
        --mount-point)
            (($# >= 2)) || die_usage "--mount-point requires a value"
            MOUNT_POINT="$2"; shift 2 ;;
        --cores)
            (($# >= 2)) || die_usage "--cores requires a value"
            ARG_CORES="$2"; shift 2 ;;
        --ram-gb)
            (($# >= 2)) || die_usage "--ram-gb requires a value"
            ARG_RAM_GB="$2"; shift 2 ;;
        --drives | --drive)
            (($# >= 2)) || die_usage "$1 requires a value"
            ARG_DRIVES="$2"; shift 2 ;;
        --trace-file)
            (($# >= 2)) || die_usage "--trace-file requires a value"
            TRACE_FILE_ARG="$2"; shift 2 ;;
        --plp)
            (($# >= 2)) || die_usage "--plp requires a value"
            PLP="$2"; shift 2 ;;
        --mem-limit)
            (($# >= 2)) || die_usage "--mem-limit requires a value"
            MEM_LIMIT="$2"; shift 2 ;;
        --runs)
            (($# >= 2)) || die_usage "--runs requires a value"
            RUNS="$2"; shift 2 ;;
        --smoke)
            SMOKE=1; shift ;;
        --bin-dir)
            (($# >= 2)) || die_usage "--bin-dir requires a value"
            BIN_DIR="$2"; shift 2 ;;
        --bench-root)
            (($# >= 2)) || die_usage "--bench-root requires a value"
            BENCH_ROOT="$2"; shift 2 ;;
        --min-free-gb)
            (($# >= 2)) || die_usage "--min-free-gb requires a value"
            MIN_FREE_GIB="$2"; shift 2 ;;
        --archive)
            (($# >= 2)) || die_usage "--archive requires a value"
            ARCHIVE_PATH="$2"; shift 2 ;;
        --format)
            (($# >= 2)) || die_usage "--format requires a value"
            ARCHIVE_FMT="$2"; shift 2 ;;
        --project-id)
            (($# >= 2)) || die_usage "--project-id requires a value"
            PROJECT_ID="$2"; shift 2 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die_usage "unknown argument: $1"
            ;;
        esac
    done

    [[ -z "$ARG_CORES" ]] || validate_pos_int "--cores" "$ARG_CORES"
    [[ -z "$ARG_RAM_GB" ]] || validate_pos_int "--ram-gb" "$ARG_RAM_GB"
    validate_pos_int "--runs" "$RUNS"
    if ((RUNS > PROTOCOL_RUNS)); then PROTOCOL_RUNS="$RUNS"; fi
    if ((SMOKE)); then
        [[ "$SUBCMD" == run ]] || die_usage "--smoke applies only to run"
        RUNS="$SMOKE_RUNS"
        PROTOCOL_RUNS="$SMOKE_PROTOCOL_RUNS"
    fi
    validate_pos_int "--min-free-gb" "$MIN_FREE_GIB"

    case "$PLP" in
    yes | no | unknown) ;;
    *) die_usage "--plp must be yes, no, or unknown (got: $PLP)" ;;
    esac

    case "$ARCHIVE_FMT" in
    auto | zst | gz) ;;
    *) die_usage "--format must be auto, zst, or gz (got: $ARCHIVE_FMT)" ;;
    esac

    if [[ ! "$MEM_LIMIT" =~ ^[1-9][0-9]*[KkMmGgTt]?[Bb]?$ ]]; then
        die_usage "invalid --mem-limit: $MEM_LIMIT"
    fi

    case "$SUBCMD" in
    run | status | report | pack)
        [[ -n "$OUT_DIR" ]] || die_usage "$SUBCMD requires --out <dir>"
        ;;
    plan)
        [[ -n "$OUT_DIR" ]] || OUT_DIR="./cloud-results"
        ;;
    esac

    if [[ -z "$DATA_DIR" && -n "$OUT_DIR" ]]; then
        DATA_DIR="$OUT_DIR/work"
    fi
}

disk_for_id() {
    local entry
    entry="$(readlink -e -- "$SYS_ROOT/dev/block/$1")" || return 1
    [[ ! -e "$entry/partition" ]] || entry="${entry%/*}"
    printf '%s' "${entry##*/}"
}

# Follow a device-mapper or RAID stack down to its physical disks.
disk_contains() {
    local disk="$1" target="$2" slave
    [[ "$disk" != "$target" ]] || return 0
    for slave in "$SYS_ROOT/block/$disk/slaves/"*; do
        [[ -e "$slave" ]] || continue
        disk_contains "$(whole_disk_name "${slave##*/}")" "$target" && return 0
    done
    return 1
}

system_disk() {
    local disk="$1" id target backing
    disk_contains "$DET_ROOT_DISK" "$disk" && return 0
    while read -r _ _ id _ target _; do
        case "$target" in
        /boot | /boot/* | /etc | /usr | /var | /home)
            backing="$(disk_for_id "$id" 2>/dev/null)" || continue
            disk_contains "$backing" "$disk" && return 0
            ;;
        esac
    done <"$PROC_ROOT/self/mountinfo"
    return 1
}

wipe_candidate() {
    local name="$1" part
    [[ -n "$DET_ROOT_DISK" && "$name" =~ ^nvme[0-9]+n[0-9]+$ &&
        -r "$SYS_ROOT/block/$name/dev" ]] || return 1
    ! system_disk "$name" || return 1
    for part in "$SYS_ROOT/block/$name/${name}p"*; do
        [[ ! -e "$part/partition" ]] || return 1
    done
    [[ -z "$(device_use_reason "$name")" ]]
}

# --- Machine detection helpers (strictly read-only) ---

detect_physical_cores() {
    if [[ -n "$ARG_CORES" ]]; then
        DET_CORES="$ARG_CORES"
        return 0
    fi
    local cpuinfo="$PROC_ROOT/cpuinfo" phys="" allowed=""
    if [[ -r "$PROC_ROOT/self/status" ]]; then
        allowed="$(awk '/^Cpus_allowed_list:/ { print $2; exit }' "$PROC_ROOT/self/status")"
    fi
    if [[ -r "$cpuinfo" ]]; then
        phys="$(awk -F: -v allowed="$allowed" '
            BEGIN {
                n = split(allowed, ranges, ",")
                for (i = 1; i <= n; i++) {
                    len = split(ranges[i], edge, "-")
                    for (c = edge[1] + 0; c <= edge[len] + 0; c++) enabled[c] = 1
                }
            }
            function add() {
                if (allowed != "" && !(cpu in enabled)) return
                if (has_pid && has_cid) cores[pid ":" cid] = 1
            }
            /^processor[[:space:]]*:/  { cpu = $2 + 0 }
            /^physical id[[:space:]]*:/ { pid = $2; gsub(/[[:space:]]/, "", pid); has_pid = 1 }
            /^core id[[:space:]]*:/     { cid = $2; gsub(/[[:space:]]/, "", cid); has_cid = 1 }
            /^$/ {
                add()
                has_pid = 0; has_cid = 0
            }
            END {
                add()
                n = 0; for (k in cores) n++
                if (n > 0) print n
            }
        ' "$cpuinfo" 2>/dev/null || true)"
    fi
    if [[ "$phys" =~ ^[1-9][0-9]*$ ]]; then
        DET_CORES="$phys"
    elif [[ -r "$cpuinfo" && -z "$allowed" ]]; then
        DET_CORES="$(awk '/^processor[[:space:]]*:/ { c++ } END { print c + 0 }' "$cpuinfo" 2>/dev/null || echo 0)"
    elif [[ -z "$allowed" ]] && command -v nproc >/dev/null 2>&1; then
        DET_CORES="$(trim "$(nproc 2>/dev/null || echo 0)")"
    else
        DET_CORES="0"
    fi
}

detect_ram_gib() {
    if [[ -n "$ARG_RAM_GB" ]]; then
        DET_RAM_GIB="$ARG_RAM_GB"
        return 0
    fi
    local meminfo="$PROC_ROOT/meminfo" kib=""
    if [[ -r "$meminfo" ]]; then
        kib="$(awk '/^MemTotal:/ { print $2; exit }' "$meminfo" 2>/dev/null || true)"
    fi
    if [[ "$kib" =~ ^[0-9]+$ ]] && ((kib > 0)); then
        DET_RAM_GIB="$((kib / 1048576))"
    else
        DET_RAM_GIB="0"
    fi
}

# Resolve a kernel block name (possibly a partition) to its parent whole disk.
whole_disk_name() {
    local raw="${1#/dev/}"
    local name="$raw"
    [[ -n "$name" ]] || return 0
    if [[ -d "$SYS_ROOT/block/$name" ]]; then
        printf '%s' "$name"
        return 0
    fi
    local candidate
    shopt -s nullglob
    for candidate in "$SYS_ROOT"/block/*; do
        if [[ -d "$candidate/$name" ]]; then
            shopt -u nullglob
            printf '%s' "${candidate##*/}"
            return 0
        fi
    done
    shopt -u nullglob
    # Fallback regex for nvme0n1p1 -> nvme0n1 or sda1 -> sda.
    if [[ "$name" =~ ^(nvme[0-9]+n[0-9]+)p[0-9]+$ ]]; then
        printf '%s' "${BASH_REMATCH[1]}"
    elif [[ "$name" =~ ^([a-z]+)[0-9]+$ ]]; then
        printf '%s' "${BASH_REMATCH[1]}"
    else
        printf '%s' "$name"
    fi
}

detect_root_disk() {
    DET_ROOT_DISK=""
    local mi="$PROC_ROOT/self/mountinfo"
    [[ -r "$mi" ]] || return 0
    local line dev target tail rest src base
    while IFS= read -r line; do
        [[ "$line" == *' - '* ]] || continue
        read -r _ _ dev _ target _ <<<"${line%% - *}"
        [[ "$target" == "/" ]] || continue
        tail="${line#* - }"
        rest="${tail#* }"
        src="${rest%% *}"
        if DET_ROOT_DISK="$(disk_for_id "$dev" 2>/dev/null)"; then
            return 0
        fi
        if [[ "$src" == /dev/* ]]; then
            base="$(readlink -f -- "$src" 2>/dev/null || printf '%s' "$src")"
            base="$(whole_disk_name "$base")"
            if [[ -r "$SYS_ROOT/block/$base/dev" ]]; then DET_ROOT_DISK="$base"; fi
        fi
        return 0
    done <"$mi"
}

# Print "in_use:<reason>" if block device $1 (kernel name, e.g. nvme0n1) or any
# of its partitions is mounted, swap, or has holders; empty string if clean.
device_use_reason() {
    local name="${1#/dev/}"
    local ids=()
    local dev_file="$SYS_ROOT/block/$name/dev"
    local id part_dir hdir h

    if [[ -r "$dev_file" ]]; then
        IFS= read -r id <"$dev_file" || true
        [[ -n "$id" ]] && ids+=("$id")
    fi

    shopt -s nullglob
    for part_dir in "$SYS_ROOT/block/$name/${name}"*; do
        if [[ -e "$part_dir/partition" && -r "$part_dir/dev" ]]; then
            IFS= read -r id <"$part_dir/dev" || true
            [[ -n "$id" ]] && ids+=("$id")
        fi
    done
    shopt -u nullglob

    # Check mountinfo by device number and source path.
    local mi="$PROC_ROOT/self/mountinfo"
    if [[ -r "$mi" ]]; then
        local line mdev mtarget tail rest src
        while IFS= read -r line; do
            [[ "$line" == *' - '* ]] || continue
            read -r _ _ mdev _ mtarget _ <<<"${line%% - *}"
            tail="${line#* - }"
            rest="${tail#* }"
            src="${rest%% *}"
            if [[ "$src" == "/dev/$name" || "$src" == "/dev/${name}p"* ]]; then
                printf 'mounted at %s' "$mtarget"
                return 0
            fi
            for id in "${ids[@]+"${ids[@]}"}"; do
                if [[ "$mdev" == "$id" ]]; then
                    printf 'mounted at %s' "$mtarget"
                    return 0
                fi
            done
        done <"$mi"
    fi

    # Check /proc/swaps.
    local swaps="$PROC_ROOT/swaps"
    if [[ -r "$swaps" ]]; then
        local sdev
        while read -r sdev _; do
            if [[ "$sdev" == "/dev/$name" || "$sdev" == "/dev/${name}p"* ]]; then
                printf 'active swap (%s)' "$sdev"
                return 0
            fi
        done <"$swaps"
    fi

    # Check sysfs holders on disk and partitions.
    shopt -s nullglob
    for hdir in "$SYS_ROOT/block/$name/holders" "$SYS_ROOT/block/$name/${name}"*/holders; do
        for h in "$hdir"/*; do
            shopt -u nullglob
            printf 'has active holder (%s)' "${h##*/}"
            return 0
        done
    done
    shopt -u nullglob

    return 0
}

detect_nvme_drives() {
    DET_ALL_NVME=()
    DET_FREE_NVME=()
    PRIMARY_WIPE_DRIVE=""
    detect_root_disk

    local list=() d name
    if [[ -n "$ARG_DRIVES" ]]; then
        IFS=, read -r -a list <<<"$ARG_DRIVES"
        for d in "${list[@]}"; do
            d="$(trim "$d")"
            [[ -n "$d" ]] || continue
            name="${d#/dev/}"
            [[ "$name" != */* ]] || die_usage "invalid drive name: $d"
            DET_ALL_NVME+=("/dev/$name")
            if wipe_candidate "$name"; then
                DET_FREE_NVME+=("/dev/$name")
            fi
        done
    else
        shopt -s nullglob
        for d in "$SYS_ROOT"/block/nvme*; do
            name="${d##*/}"
            [[ ! -e "$d/partition" ]] || continue
            DET_ALL_NVME+=("/dev/$name")
            if wipe_candidate "$name"; then
                DET_FREE_NVME+=("/dev/$name")
            fi
        done
        shopt -u nullglob
    fi

    if ((${#DET_FREE_NVME[@]} > 0)); then
        PRIMARY_WIPE_DRIVE="${DET_FREE_NVME[0]}"
    fi
}

detect_machine() {
    detect_physical_cores
    detect_ram_gib
    detect_nvme_drives
}

# --- Plan construction (calls existing scripts only; no logic duplication) ---

build_plan() {
    detect_machine
    STEP_IDS=(
        env
        h1
        cold
        h7
        h6
        h4
        h8
        h2-h3
        h4-repeat
        s9-emberkv-h5
        s9-emberkv-suite
        s9-compare-external
        soak
        report
    )

    local env_target_flag="--path $(printf '%q' "$DATA_DIR")"
    local q_scripts q_out q_data q_bin q_mnt q_drive q_bench_root shard_env="" h6_flags="" soak_flags=""
    q_scripts="$(printf '%q' "$SCRIPTS_DIR")"
    q_out="$(printf '%q' "$OUT_DIR")"
    q_data="$(printf '%q' "$DATA_DIR")"
    q_bin="$(printf '%q' "$BIN_DIR")"
    q_mnt="$(printf '%q' "$MOUNT_POINT")"
    q_drive="$(printf '%q' "$PRIMARY_WIPE_DRIVE")"
    q_bench_root="$(printf '%q' "$BENCH_ROOT")"
    [[ -n "$PRIMARY_WIPE_DRIVE" ]] || q_drive="'<verified-unmounted-nvme>'"

    # 1. env
    STEP_MODE[env]="run"
    STEP_EST_H[env]="0.02"
    STEP_REASON[env]="Capture baseline env.json first so every later raw artifact shares a valid campaign timestamp."
    STEP_CMD[env]="$q_scripts/bench-env.sh $env_target_flag --out $q_out/raw/env.json"
    STEP_NOTE[env]="baseline metadata"

    # 2. h1
    STEP_MODE[h1]="run"
    STEP_EST_H[h1]="0.15"
    STEP_REASON[h1]="Pure-RAM and shortest hypothesis check; verifies binaries and loopback TCP before any SSD work."
    STEP_CMD[h1]="set -e; for i in \$(seq 1 $RUNS); do BENCH_BIN_DIR=$q_bin $q_scripts/bench.sh h1 > $q_out/raw/h1/run-\${i}.log; $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/h1/run-\${i}-env.json; done"
    STEP_NOTE[h1]="$RUNS runs, RAM-only"

    # 3. cold
    STEP_MODE[cold]="run"
    STEP_EST_H[cold]="0.10"
    STEP_REASON[cold]="Short SSD read-amplification check that exercises io_uring and O_DIRECT before longer SSD steps."
    STEP_CMD[cold]="BENCH_BIN_DIR=$q_bin COLD_DIR=$q_data/cold-work $q_scripts/bench.sh cold > $q_out/raw/cold/run-1.log && $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/cold/run-1-env.json"
    STEP_NOTE[cold]="temporary store under --data-dir"

    # 4. h7
    STEP_MODE[h7]="run"
    STEP_EST_H[h7]="0.25"
    if ((DET_CORES < 16)); then
        STEP_REASON[h7]="Measure four shards alone on $DET_CORES physical cores. The H7 verdict stays INCONCLUSIVE."
        STEP_NOTE[h7]="$RUNS runs; 4-shard on ${DET_CORES}c"
        shard_env=" H7_SHARDS=4"
    else
        STEP_REASON[h7]="Short RAM multi-shard scaling test; runs early while machine is quiet and before heavy SSD writes."
        STEP_NOTE[h7]="$RUNS runs; 8-shard on ${DET_CORES}c"
    fi
    STEP_CMD[h7]="set -e; for i in \$(seq 1 $RUNS); do BENCH_BIN_DIR=$q_bin H7_DIR=$q_data/h7-work H7_OUT_DIR=''$shard_env $q_scripts/bench.sh h7 > $q_out/raw/h7/run-\${i}.log; $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/h7/run-\${i}-env.json; done"

    # 5. h6
    STEP_MODE[h6]="run"
    STEP_EST_H[h6]="0.50"
    STEP_REASON[h6]="Stage 9 H6 fsync floor and durable PUT latency on regular files; exposes drive fsync/PLP behavior early without wiping."
    if ((SMOKE)); then
        printf -v h6_flags ' %q' "${SMOKE_H6_ARGS[@]}"
        printf -v soak_flags ' %q' "${SMOKE_SOAK_CHECK_ARGS[@]}"
    fi
    STEP_CMD[h6]="$q_scripts/bench-h6.sh --execute --work-dir $q_data/h6-work --out-dir $q_out/raw/h6 --runs $PROTOCOL_RUNS --plp $PLP --bin-dir $q_bin$h6_flags"
    STEP_NOTE[h6]="$PROTOCOL_RUNS runs, plp=$PLP"

    # 6. h4
    STEP_MODE[h4]="run"
    STEP_EST_H[h4]="8.00"
    STEP_REASON[h4]="Run both H4 workloads once to catch cleaner failures before spending time on repetitions."
    STEP_CMD[h4]="BENCH_BIN_DIR=$q_bin H4_DIR=$q_data/h4-work $q_scripts/bench.sh h4 > $q_out/raw/h4/run-1.log && $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/h4/run-1-env.json"
    STEP_NOTE[h4]="first Zipf 0.99 and uniform run, 75% fill"
    STEP_MODE[h4-repeat]="run"
    STEP_EST_H[h4-repeat]="$((8 * (RUNS - 1))).00"
    STEP_REASON[h4-repeat]="Repeat H4 after the first run completes and H8 and trace replay have had their turn."
    STEP_CMD[h4-repeat]="set -e; for i in \$(seq 2 $RUNS); do BENCH_BIN_DIR=$q_bin H4_DIR=$q_data/h4-work $q_scripts/bench.sh h4 > $q_out/raw/h4/run-\${i}.log; $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/h4/run-\${i}-env.json; done"
    STEP_NOTE[h4-repeat]="$((RUNS - 1)) H4 repetitions"
    if ((RUNS == 1)); then STEP_MODE[h4-repeat]="skip"; fi

    # 7. h8
    STEP_MODE[h8]="run"
    STEP_EST_H[h8]="1.50"
    STEP_REASON[h8]="80 GB crash-recovery test (~191 GiB peak space); runs after H4/H6 prove durable writes and frees space before soak."
    STEP_CMD[h8]="BENCH_BIN_DIR=$q_bin H8_DIR=$q_data/h8-work H8_OWNER=$q_out $q_scripts/bench.sh h8 > $q_out/raw/h8/run-1.log && $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/h8/run-1-env.json"
    STEP_NOTE[h8]="10 kill -9 rounds"

    # 8. h2-h3
    if [[ -n "$TRACE_FILE_ARG" && -r "$TRACE_FILE_ARG" && -f "$TRACE_FILE_ARG" ]]; then
        local q_trace
        q_trace="$(printf '%q' "$TRACE_FILE_ARG")"
        STEP_MODE[h2-h3]="run"
        STEP_EST_H[h2-h3]="2.40"
        STEP_REASON[h2-h3]="Cache trace replay measures both H2 and H3 together (TTL on/off); runs before Stage 9 and soak."
        STEP_CMD[h2-h3]="set -e; for i in \$(seq 1 $RUNS); do BENCH_BIN_DIR=$q_bin TRACE_DIR=$q_data/trace-work TRACE_FILE=$q_trace $q_scripts/bench.sh h2 > $q_out/raw/h2-h3/run-\${i}.log; $q_scripts/bench-env.sh --path $q_data --out $q_out/raw/h2-h3/run-\${i}-env.json; done"
        STEP_NOTE[h2-h3]="$RUNS runs with trace"
    else
        STEP_MODE[h2-h3]="skip"
        STEP_EST_H[h2-h3]="0.00"
        STEP_REASON[h2-h3]="Skipped because TRACE_FILE is not set or unreadable; supply TRACE_FILE=<csv> to run H2 and H3."
        STEP_CMD[h2-h3]="SKIPPED: set TRACE_FILE=/path/to/twitter-trace.csv and rerun to execute scripts/bench.sh h2"
        if [[ -z "$TRACE_FILE_ARG" ]]; then
            STEP_NOTE[h2-h3]="skipped: TRACE_FILE not set"
        else
            STEP_NOTE[h2-h3]="skipped: TRACE_FILE missing"
        fi
    fi

    # 9. s9-emberkv-h5 (needs human drive wipe via bench-run.sh)
    STEP_MODE[s9-emberkv-h5]="wait"
    STEP_EST_H[s9-emberkv-h5]="3.00"
    STEP_REASON[s9-emberkv-h5]="Stage 9 emberkv H5 (YCSB A/B/C, 10x RAM durable) requires clean-drive wipes via scripts/bench-run.sh; marked waiting so cloud-run never wipes a drive."
    STEP_CMD[s9-emberkv-h5]="HUMAN_ACTION (requires root + drive wipe; see docs/bench/rocksdb.md 'Run with drive wipe (bench-run.sh)'): for w in a b c; do signature=(); [[ \"\$w\" == a ]] || signature=(--erase-signature ext4); sudo $q_scripts/bench-run.sh --execute --name emberkv-h5-ycsb-\$w --drive $q_drive --mem-limit $MEM_LIMIT --runs $PROTOCOL_RUNS --wipe $q_drive --i-know-this-erases $q_drive \"\${signature[@]}\" --prepare-mode both --fs ext4 --mount-opts noatime --mount-point $q_mnt --out-dir $q_out/stage9/raw/emberkv-h5-ycsb-\$w --load-cmd '<see docs/bench/rocksdb.md: Run with drive wipe>' --warmup-cmd 'echo ops_per_s=1' --measure-cmd '<see docs/bench/rocksdb.md: Run with drive wipe>' || break; done"
    STEP_NOTE[s9-emberkv-h5]="needs human drive wipe"

    # 10. s9-emberkv-suite (needs human drive wipe via bench-run.sh)
    STEP_MODE[s9-emberkv-suite]="wait"
    STEP_EST_H[s9-emberkv-suite]="2.50"
    STEP_REASON[s9-emberkv-suite]="Stage 9 emberkv TCP/RAM/mixed/trace baselines require clean-drive wipes via scripts/bench-run.sh; marked waiting for human wipe confirmation."
    STEP_CMD[s9-emberkv-suite]="HUMAN_ACTION (requires root + drive wipe; see docs/bench/{garnet,valkey,cachelib}.md): run sudo $q_scripts/bench-run.sh --execute --wipe $q_drive --i-know-this-erases $q_drive --prepare-mode both --fs ext4 --mount-opts noatime --mount-point $q_mnt --mem-limit $MEM_LIMIT --runs $PROTOCOL_RUNS for emberkv-tcp-durable-ycsb-a, emberkv-ram-uniform-get, emberkv-mixed-d30, and emberkv-trace (if TRACE_FILE set) into $q_out/stage9/raw/<name>"
    STEP_NOTE[s9-emberkv-suite]="needs human drive wipe"

    # 11. s9-compare-external (needs TO VERIFY resolution + out-of-repo install + wipe)
    STEP_MODE[s9-compare-external]="wait"
    STEP_EST_H[s9-compare-external]="6.00"
    STEP_REASON[s9-compare-external]="External stores (RocksDB, Valkey, Garnet, CacheLib) have TO VERIFY flags/parsers in docs/bench/*.md and require out-of-repo installs plus root drive wipes."
    STEP_CMD[s9-compare-external]="HUMAN_ACTION (unattended run blocked by TO VERIFY items and drive wipes): install external systems under $q_bench_root, resolve TO VERIFY items in docs/bench/{rocksdb,valkey,garnet,cachelib}.md, then run sudo $q_scripts/bench-run.sh --execute --wipe $q_drive --i-know-this-erases $q_drive --mount-point $q_mnt --out-dir $q_out/stage9/raw/<name> for rocksdb-h5-ycsb-{a,b,c}, valkey-ram-uniform-get, garnet-durable-ycsb-a, cachelib-trace, and valkey-rocksdb-mixed-d30"
    STEP_NOTE[s9-compare-external]="needs verify + human wipe"

    local id skip_reason=""
    if ((SMOKE)); then
        skip_reason="smoke covers automated steps only"
    elif [[ -z "$PRIMARY_WIPE_DRIVE" ]] && checked_run_path "$DATA_DIR" disk >/dev/null 2>&1; then
        skip_reason="$NO_SECOND_DRIVE"
    fi
    if [[ -n "$skip_reason" ]]; then
        for id in "${WIPE_STEPS[@]}"; do
            STEP_MODE[$id]="skip"
            STEP_EST_H[$id]="0.00"
            STEP_REASON[$id]="$skip_reason"
            STEP_CMD[$id]="SKIPPED: $skip_reason"
            STEP_NOTE[$id]="$skip_reason"
        done
    elif [[ -z "$PRIMARY_WIPE_DRIVE" ]]; then
        for id in "${WIPE_STEPS[@]}"; do
            STEP_CMD[$id]="HUMAN_ACTION: identify a verified, unmounted, non-system whole NVMe drive before preparing this step."
            STEP_NOTE[$id]="needs a verified wipe drive"
        done
    fi

    # 12. soak (24h mixed + kill -9 verify + 2h 75% durable)
    STEP_MODE[soak]="run"
    STEP_EST_H[soak]="26.50"
    STEP_REASON[soak]="Longest step (24h mixed + kill -9 1M-key verify + 2h 75% durable); always runs last so every short/risky step finishes before a full day of VM time."
    STEP_CMD[soak]="BENCH_BIN_DIR=$q_bin SOAK_DIR=$q_data/soak-run $q_scripts/soak.sh run --dir $q_data/soak-run && $q_scripts/soak.sh check $q_data/soak-run$soak_flags > $q_out/soak/soak-check.txt"
    STEP_NOTE[soak]="24h mixed + 2h durable"

    # 13. report
    STEP_MODE[report]="run"
    STEP_EST_H[report]="0.02"
    STEP_REASON[report]="Aggregates all collected raw outputs into report.md after measurements finish."
    STEP_CMD[report]="$(printf '%q' "$ROOT/scripts/cloud-run.sh") report --out $q_out"
    STEP_NOTE[report]="final report build"
    if ((SMOKE)); then
        for id in "${STEP_IDS[@]}"; do
            [[ "${STEP_MODE[$id]}" == run ]] || continue
            STEP_EST_H[$id]="0.02"
            STEP_NOTE[$id]="smoke workload"
            local settings="${SMOKE_SETTINGS[${id%-repeat}]:-}"
            if [[ -n "$settings" ]]; then
                STEP_CMD[$id]="export $settings; ${STEP_CMD[$id]}"
            fi
        done
    fi
}

# --- Subcommand: plan ---

cmd_plan() {
    build_plan
    local drives_desc="none detected"
    if ((${#DET_ALL_NVME[@]} > 0)); then
        drives_desc="$(IFS=,; echo "${DET_ALL_NVME[*]}")"
    fi
    local free_desc="none"
    if ((${#DET_FREE_NVME[@]} > 0)); then
        free_desc="$(IFS=,; echo "${DET_FREE_NVME[*]}")"
    fi

    echo "=== emberkv cloud measurement plan ==="
    echo "machine: physical_cores=${DET_CORES} ram_gib=${DET_RAM_GIB} nvme_drives=${drives_desc} unmounted_nvme=${free_desc}"
    echo "paths: out=${OUT_DIR} data_dir=${DATA_DIR} mount_point=${MOUNT_POINT} wipe_drive=${PRIMARY_WIPE_DRIVE}"
    echo "options: runs=${RUNS} mem_limit=${MEM_LIMIT} plp=${PLP} trace_file=${TRACE_FILE_ARG:-<unset>}"
    if ((DET_CORES < 16)); then
        echo "note: physical_cores=${DET_CORES} (< 16); H7 runs 4-shard config alongside INCONCLUSIVE 8-shard note."
    fi
    echo "policy: sequential execution only (never concurrent); never formats or wipes drives."
    echo ""

    local idx=0 id mode est auto_sum="0" wait_sum="0" total_sum="0"
    for id in "${STEP_IDS[@]}"; do
        idx=$((idx + 1))
        mode="${STEP_MODE[$id]}"
        est="${STEP_EST_H[$id]}"
        if [[ "$mode" == "run" ]]; then
            auto_sum="$(awk -v a="$auto_sum" -v b="$est" 'BEGIN { printf "%.2f", a + b }')"
        elif [[ "$mode" == "wait" ]]; then
            wait_sum="$(awk -v a="$wait_sum" -v b="$est" 'BEGIN { printf "%.2f", a + b }')"
        fi
        total_sum="$(awk -v a="$total_sum" -v b="$est" 'BEGIN { printf "%.2f", a + b }')"

        printf '%2d. [%s] %s (est %s h)\n' "$idx" "$mode" "$id" "$est"
        printf '    reason:  %s\n' "${STEP_REASON[$id]}"
        printf '    command: %s\n' "${STEP_CMD[$id]}"
    done

    echo ""
    echo "estimated_hours_automated=${auto_sum}"
    echo "estimated_hours_waiting_human=${wait_sum}"
    echo "estimated_hours_total=${total_sum}"
}

# --- Subcommand: check (strictly read-only) ---

cmd_check() {
    detect_machine
    local issues=()
    local notes=()

    echo "=== emberkv cloud machine check (read-only) ==="

    # 1. Physical cores
    if [[ "$DET_CORES" =~ ^[0-9]+$ ]] && ((DET_CORES >= MIN_CORES)); then
        echo "[PASS] physical_cores: $DET_CORES (minimum $MIN_CORES)"
        if ((DET_CORES < 16)); then
            notes+=("physical_cores=$DET_CORES (< 16): H7 will report 4-shard results and mark 8-shard H7 INCONCLUSIVE")
        fi
    else
        echo "[FAIL] physical_cores: ${DET_CORES:-0} (need >= $MIN_CORES)"
        issues+=("physical_cores: found ${DET_CORES:-0}, need >= $MIN_CORES")
    fi

    # 2. RAM
    if [[ "$DET_RAM_GIB" =~ ^[0-9]+$ ]] && ((DET_RAM_GIB >= MIN_RAM_GIB)); then
        echo "[PASS] ram_gib: $DET_RAM_GIB GiB (minimum $MIN_RAM_GIB GiB)"
    else
        echo "[FAIL] ram_gib: ${DET_RAM_GIB:-0} GiB (need >= $MIN_RAM_GIB GiB)"
        issues+=("ram_gib: found ${DET_RAM_GIB:-0} GiB, need >= $MIN_RAM_GIB GiB")
    fi

    # 3. Kernel version and io_uring
    local krel="" kmaj=0 kmin=0
    if [[ -r "$PROC_ROOT/sys/kernel/osrelease" ]]; then
        IFS= read -r krel <"$PROC_ROOT/sys/kernel/osrelease" || true
        krel="$(trim "$krel")"
    elif command -v uname >/dev/null 2>&1; then
        krel="$(trim "$(uname -r 2>/dev/null || true)")"
    fi
    if [[ "$krel" =~ ^([0-9]+)\.([0-9]+) ]]; then
        kmaj="${BASH_REMATCH[1]}"
        kmin="${BASH_REMATCH[2]}"
    fi
    local kernel_ok=0
    if ((kmaj > MIN_KERNEL_MAJOR || (kmaj == MIN_KERNEL_MAJOR && kmin >= MIN_KERNEL_MINOR))); then
        kernel_ok=1
    fi

    local uring_disabled=""
    if [[ -r "$PROC_ROOT/sys/kernel/io_uring_disabled" ]]; then
        IFS= read -r uring_disabled <"$PROC_ROOT/sys/kernel/io_uring_disabled" || true
        uring_disabled="$(trim "$uring_disabled")"
    fi

    local uring_probe="ok"
    if [[ -n "${CLOUD_IO_URING_PROBE:-}" ]]; then
        uring_probe="$CLOUD_IO_URING_PROBE"
    elif command -v python3 >/dev/null 2>&1; then
        uring_probe="$(python3 -I - <<'PY'
import ctypes, errno, os, platform

# io_uring_setup syscall number is 425 on x86_64 and aarch64 Linux.
arch = platform.machine()
nr = 425 if arch in ("x86_64", "aarch64", "arm64") else None
if nr is None:
    print("unsupported_arch")
    raise SystemExit(0)

libc = ctypes.CDLL(None, use_errno=True)
buf = ctypes.create_string_buffer(120)  # sizeof(struct io_uring_params) == 120
fd = libc.syscall(nr, ctypes.c_uint(1), buf)
if fd >= 0:
    os.close(fd)
    print("ok")
else:
    err = ctypes.get_errno()
    if err == errno.ENOSYS:
        print("enosys")
    elif err in (errno.EPERM, errno.EACCES):
        print("eperm")
    elif err == errno.ENOMEM:
        # Syscall exists and is enabled; memlock rlimit prevented setup.
        print("ok")
    else:
        print(f"errno_{err}")
PY
        )" || uring_probe="probe_failed"
    else
        uring_probe="no_python3"
    fi

    if ((kernel_ok == 1)) && [[ "${uring_disabled:-0}" == "0" && "$uring_probe" == "ok" ]]; then
        echo "[PASS] kernel_io_uring: kernel=$krel io_uring=available"
    else
        local kdetail="kernel=${krel:-unknown}"
        ((kernel_ok == 1)) || kdetail+=" (need >= ${MIN_KERNEL_MAJOR}.${MIN_KERNEL_MINOR})"
        [[ "${uring_disabled:-0}" == "0" ]] || kdetail+=" io_uring_disabled=$uring_disabled"
        [[ "$uring_probe" == "ok" ]] || kdetail+=" probe=$uring_probe"
        echo "[FAIL] kernel_io_uring: $kdetail"
        issues+=("kernel_io_uring: $kdetail")
    fi

    # 4. O_DIRECT on --data-dir (strictly read-only; never creates files)
    local odirect_ok=0 odirect_detail=""
    if [[ -z "$DATA_DIR" ]]; then
        odirect_detail="--data-dir not specified"
    elif [[ ! -d "$DATA_DIR" ]]; then
        odirect_detail="directory does not exist: $DATA_DIR"
    else
        local fstype=""
        if [[ -n "${CLOUD_FS_TYPE_OVERRIDE:-}" ]]; then
            fstype="$CLOUD_FS_TYPE_OVERRIDE"
        elif command -v findmnt >/dev/null 2>&1; then
            fstype="$(trim "$(findmnt -rn -T "$DATA_DIR" -o FSTYPE 2>/dev/null | head -n1 || true)")"
        fi
        if [[ -z "$fstype" ]] && command -v stat >/dev/null 2>&1; then
            fstype="$(trim "$(stat -fc %T -- "$DATA_DIR" 2>/dev/null || true)")"
        fi
        case "$fstype" in
        tmpfs | ramfs | overlay | overlayfs | 9p | vboxsf | virtiofs | fuse* | nfs* | cifs | smb*)
            odirect_detail="filesystem '$fstype' on $DATA_DIR does not support native O_DIRECT"
            ;;
        "")
            odirect_detail="cannot determine filesystem type for $DATA_DIR"
            ;;
        *)
            # If a readable regular file exists inside --data-dir, probe O_RDONLY|O_DIRECT.
            local probe_rc="ok"
            if [[ -n "${CLOUD_ODIRECT_PROBE:-}" ]]; then
                probe_rc="$CLOUD_ODIRECT_PROBE"
            else
                local sample_file="" f
                shopt -s nullglob
                for f in "$DATA_DIR"/*; do
                    if [[ -f "$f" && -r "$f" && ! -L "$f" ]]; then
                        sample_file="$f"
                        break
                    fi
                done
                shopt -u nullglob
                if [[ -n "$sample_file" ]] && command -v python3 >/dev/null 2>&1; then
                    probe_rc="$(python3 -I - "$sample_file" <<'PY'
import errno, os, sys
if not hasattr(os, "O_DIRECT"):
    print("no_odirect_flag")
    raise SystemExit(0)
try:
    fd = os.open(sys.argv[1], os.O_RDONLY | os.O_DIRECT)
    os.close(fd)
    print("ok")
except OSError as e:
    print("einval" if e.errno == errno.EINVAL else f"errno_{e.errno}")
PY
                    )" || probe_rc="probe_failed"
                fi
            fi
            if [[ "$probe_rc" == "ok" ]]; then
                odirect_ok=1
                odirect_detail="fstype=$fstype path=$DATA_DIR"
            else
                odirect_detail="O_DIRECT probe failed ($probe_rc) on fstype=$fstype path=$DATA_DIR"
            fi
            ;;
        esac
    fi
    if ((odirect_ok == 1)); then
        echo "[PASS] o_direct: $odirect_detail"
    else
        echo "[FAIL] o_direct: $odirect_detail"
        issues+=("o_direct: $odirect_detail")
    fi

    local data_disk=""
    if ! data_disk="$(checked_run_path "$DATA_DIR" disk)"; then
        echo "[FAIL] data_mount: --data-dir must be on a dedicated mounted NVMe filesystem"
        issues+=("data_mount: --data-dir must be on a dedicated mounted NVMe filesystem")
    fi

    # 5. Unmounted non-system local NVMe drive (must exist in sysfs)
    local verified_free_nvme=() d name why
    for d in "${DET_FREE_NVME[@]+"${DET_FREE_NVME[@]}"}"; do
        name="${d#/dev/}"
        if [[ "$name" == nvme* && -d "$SYS_ROOT/block/$name" && ! -e "$SYS_ROOT/block/$name/partition" ]]; then
            verified_free_nvme+=("$d")
        fi
    done

    if ((${#verified_free_nvme[@]} > 0)); then
        echo "[PASS] local_nvme: unmounted non-system NVMe available ($(IFS=,; echo "${verified_free_nvme[*]}"); root=${DET_ROOT_DISK:-unknown})"
    elif [[ -n "$data_disk" ]] &&
        { [[ -z "$ARG_DRIVES" ]] || printf '%s\n' "${DET_ALL_NVME[@]}" | grep -Fxq "/dev/$data_disk"; }; then
        echo "[PASS] local_nvme: /dev/$data_disk is mounted for non-wipe steps"
        local id
        for id in "${WIPE_STEPS[@]}"; do
            echo "[SKIP] $id: $NO_SECOND_DRIVE"
        done
    else
        local nvme_reason="no unmounted non-system local NVMe drive found (root=${DET_ROOT_DISK:-unknown})"
        if ((${#DET_ALL_NVME[@]} > 0)); then
            local details=()
            for d in "${DET_ALL_NVME[@]}"; do
                name="${d#/dev/}"
                if [[ ! -d "$SYS_ROOT/block/$name" ]]; then
                    details+=("$d=not_found")
                elif [[ "$name" != nvme* ]]; then
                    details+=("$d=not_nvme")
                elif system_disk "$name"; then
                    details+=("$d=system_drive")
                else
                    why="$(device_use_reason "$name")"
                    details+=("$d=${why:-in_use}")
                fi
            done
            nvme_reason+="; inspected: $(IFS=,; echo "${details[*]}")"
        fi
        echo "[FAIL] local_nvme: $nvme_reason"
        issues+=("local_nvme: $nvme_reason")
    fi

    # 6. Free space on --data-dir
    local free_gib=""
    if [[ -n "${CLOUD_FREE_GB_OVERRIDE:-}" ]]; then
        free_gib="$CLOUD_FREE_GB_OVERRIDE"
    elif [[ -n "$DATA_DIR" && -d "$DATA_DIR" ]] && command -v df >/dev/null 2>&1; then
        local free_bytes
        free_bytes="$(df -PB1 -- "$DATA_DIR" 2>/dev/null | awk 'NR == 2 { print $4 }' || true)"
        if [[ "$free_bytes" =~ ^[0-9]+$ ]]; then
            free_gib="$((free_bytes / 1073741824))"
        fi
    fi
    if [[ "$free_gib" =~ ^[0-9]+$ ]] && ((free_gib >= MIN_FREE_GIB)); then
        echo "[PASS] free_space: ${free_gib} GiB free on $DATA_DIR (minimum ${MIN_FREE_GIB} GiB)"
    else
        echo "[FAIL] free_space: ${free_gib:-unknown} GiB free on ${DATA_DIR:-<unset>} (need >= ${MIN_FREE_GIB} GiB for H8/soak)"
        issues+=("free_space: ${free_gib:-unknown} GiB free on ${DATA_DIR:-<unset>}, need >= ${MIN_FREE_GIB} GiB")
    fi

    # 7. cgroup v2 memory controller
    local cg_ctrl="$SYS_ROOT/fs/cgroup/cgroup.controllers"
    if [[ -r "$cg_ctrl" ]] && grep -qw memory "$cg_ctrl" 2>/dev/null; then
        echo "[PASS] cgroup_v2: memory controller available"
    else
        echo "[FAIL] cgroup_v2: missing cgroup v2 memory controller ($cg_ctrl)"
        issues+=("cgroup_v2: memory controller not available at $cg_ctrl")
    fi

    # 8. Required packages and binaries
    local req_cmds=(
        bash python3 awk sort df findmnt lsblk taskset tar git flock realpath
        systemd-run mkfs.ext4 blkdiscard wipefs mount umount sync
    )
    local missing=() cmd
    for cmd in "${req_cmds[@]}"; do
        if ! command -v "$cmd" >/dev/null 2>&1; then
            missing+=("$cmd")
        fi
    done
    if ! command -v zstd >/dev/null 2>&1 && ! command -v gzip >/dev/null 2>&1; then
        missing+=("zstd|gzip")
    fi
    if bash "$ROOT/scripts/bench-build.sh" verify "$BIN_DIR/emberkv-server" "$BIN_DIR/emberkv-bench" >/dev/null 2>&1; then
        echo "[PASS] binaries: release build receipt matches the checkout"
    else
        echo "[FAIL] binaries: run scripts/bench-build.sh build on the measurement machine"
        issues+=("missing, stale or unverified binaries under $BIN_DIR")
    fi

    if ((${#missing[@]} == 0)); then
        echo "[PASS] packages: all required tools available"
    else
        local mlist
        mlist="$(IFS=,; echo "${missing[*]}")"
        echo "[FAIL] packages: missing $mlist"
        issues+=("packages: missing $mlist")
    fi

    # 9. Virtualization note (informational; cloud VMs are expected to be VMs)
    if [[ -r "$PROC_ROOT/cpuinfo" ]] && grep -qE '^flags[[:space:]]*:.*\<hypervisor\>' "$PROC_ROOT/cpuinfo" 2>/dev/null; then
        notes+=("virtualized environment detected: label all results as VM numbers; scripts/report.sh marks VM runs non-bare-metal")
    fi

    local n
    for n in "${notes[@]+"${notes[@]}"}"; do
        echo "[NOTE] $n"
    done

    if ((${#issues[@]} > 0)); then
        echo ""
        echo "CHECK FAIL (${#issues[@]} issue(s)):"
        local item
        for item in "${issues[@]}"; do
            echo "  - $item"
        done
        exit 1
    fi

    echo ""
    echo "CHECK PASS"
}

# --- Step state helpers ---

step_status_file() { printf '%s/steps/%s.status' "$OUT_DIR" "$1"; }
step_meta_file()   { printf '%s/steps/%s.meta' "$OUT_DIR" "$1"; }
step_log_file()    { printf '%s/steps/%s.log' "$OUT_DIR" "$1"; }
step_cmd_file()    { printf '%s/steps/%s.cmd' "$OUT_DIR" "$1"; }

manual_step_complete() {
    local raw="$OUT_DIR/stage9/raw" names=()
    case "$1" in
    s9-emberkv-h5) names=(emberkv-h5-ycsb-{a,b,c}) ;;
    s9-emberkv-suite)
        names=(emberkv-tcp-durable-ycsb-a emberkv-ram-uniform-get emberkv-mixed-d30)
        if [[ -f "$TRACE_FILE_ARG" ]]; then names+=(emberkv-trace); fi
        ;;
    s9-compare-external)
        names=(rocksdb-h5-ycsb-{a,b,c} valkey-ram-uniform-get garnet-durable-ycsb-a valkey-rocksdb-mixed-d30)
        if [[ -f "$TRACE_FILE_ARG" ]]; then names+=(cachelib-trace); fi
        ;;
    *) return 0 ;;
    esac
    [[ -s "$raw/env.json" ]] || return 1
    python3 -I - "$raw" "${names[@]}" <<'PY'
import json
import sys
from pathlib import Path

raw = Path(sys.argv[1])
try:
    for name in sys.argv[2:]:
        result = raw / name
        with (result / "summary.json").open() as src:
            summary = json.load(src)
        runs = summary["runs_requested"]
        if (summary["name"] != name or summary["status"] != "ok"
                or summary["preparation"] not in ("mkfs", "blkdiscard", "both")
                or type(runs) is not int or runs < 3
                or len(list(result.glob("run-*-metrics"))) != runs):
            sys.exit(1)
        if "-h5-ycsb-" in name and (result / "config.json").stat().st_size == 0:
            sys.exit(1)
        for i in range(1, runs + 1):
            for suffix in ("metrics", "measure.log", "env.json"):
                if (result / f"run-{i}-{suffix}").stat().st_size == 0:
                    sys.exit(1)
except (OSError, ValueError, KeyError, TypeError):
    sys.exit(1)
PY
}

read_step_status() {
    local sf status
    sf="$(step_status_file "$1")"
    if [[ -r "$sf" ]]; then
        status="$(trim "$(cat "$sf" 2>/dev/null || true)")"
        if [[ "$status" == "done" ]] && ! manual_step_complete "$1"; then
            status=waiting
        fi
        printf '%s' "$status"
    else
        printf 'left'
    fi
}

read_meta_field() {
    local mf="$1" key="$2"
    [[ -r "$mf" ]] || return 0
    awk -F= -v k="$key" '$1 == k { sub(/^[^=]*=/, ""); print; exit }' "$mf" 2>/dev/null || true
}

completed_evidence_present() {
    case "$1" in
    env)       [[ -s "$OUT_DIR/raw/env.json" ]] ;;
    h6)
        local i name
        [[ -s "$OUT_DIR/raw/h6/h6-summary.json" && -s "$OUT_DIR/raw/h6/env.json" ]] || return 1
        for ((i = 1; i <= PROTOCOL_RUNS; i++)); do
            for name in "run-$i-env.json" "fsync-floor-run-$i.txt" "put-c1-run-$i.txt" \
                "put-c64-run-$i.txt" "put-half-run-$i.txt"; do
                [[ -s "$OUT_DIR/raw/h6/$name" ]] || return 1
            done
        done
        ;;
    soak)      grep -qx 'SOAK CHECK PASS' "$OUT_DIR/soak/soak-check.txt" 2>/dev/null ;;
    h4-repeat) legacy_evidence_present "$OUT_DIR/raw/h4" 2 "$RUNS" ;;
    h1 | h7 | h2-h3) legacy_evidence_present "$OUT_DIR/raw/$1" 1 "$RUNS" ;;
    *)         [[ -s "$OUT_DIR/raw/$1/run-1.log" && -s "$OUT_DIR/raw/$1/run-1-env.json" ]] ;;
    esac
}

legacy_evidence_present() {
    local dir="$1" start="$2" end="$3" i
    for ((i = start; i <= end; i++)); do
        [[ -s "$dir/run-$i.log" && -s "$dir/run-$i-env.json" ]] || return 1
    done
}

write_step_state() {
    local id="$1" status="$2" started_utc="$3" ended_utc="$4" start_ep="$5" end_ep="$6" elapsed="$7" rc="$8" note="$9"
    local sf mf tmp
    sf="$(step_status_file "$id")"
    mf="$(step_meta_file "$id")"
    mkdir -p -- "$OUT_DIR/steps"

    tmp="${mf}.tmp.$$"
    cat >"$tmp" <<EOF
started_utc=$started_utc
ended_utc=$ended_utc
start_epoch=$start_ep
end_epoch=$end_ep
elapsed_s=$elapsed
exit_code=$rc
note=$note
EOF
    mv -f -- "$tmp" "$mf"

    tmp="${sf}.tmp.$$"
    printf '%s\n' "$status" >"$tmp"
    mv -f -- "$tmp" "$sf"
}

record_command() {
    local id="$1" cmd="$2"
    printf '[%s] %s: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$id" "$cmd" >>"$OUT_DIR/commands.txt"
    cp -f -- "$OUT_DIR/commands.txt" "$OUT_DIR/raw/commands.txt"
}

cleanup_run() {
    if [[ -n "$ACTIVE_CHILD_PID" ]]; then
        kill -TERM -- "-$ACTIVE_CHILD_PID" 2>/dev/null || true
        wait "$ACTIVE_CHILD_PID" 2>/dev/null || true
    fi
}

on_run_signal() {
    local sig="$1"
    trap '' INT TERM HUP
    cleanup_run
    ACTIVE_CHILD_PID=""
    if [[ -n "$ACTIVE_STEP" ]]; then
        local now_utc now_ep start_ep started_utc elapsed
        now_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        now_ep="$(date +%s)"
        started_utc="$(read_meta_field "$(step_meta_file "$ACTIVE_STEP")" started_utc)"
        start_ep="$(read_meta_field "$(step_meta_file "$ACTIVE_STEP")" start_epoch)"
        elapsed=0
        if [[ "$start_ep" =~ ^[0-9]+$ ]]; then
            elapsed=$((now_ep - start_ep))
        fi
        write_step_state "$ACTIVE_STEP" "failed" "$started_utc" "$now_utc" \
            "${start_ep:-$now_ep}" "$now_ep" "$elapsed" "143" "interrupted by SIG$sig"
    fi
    echo "cloud-run: interrupted by SIG$sig; state saved in $OUT_DIR" >&2
    exit 143
}

# Check both trees before creating any campaign files. A verified local NVMe
# mount must already exist, even when the requested subdirectory does not.
checked_run_path() {
    local path real parent mount id fs disk line target unsafe
    path="$(realpath -ms -- "$1")" || return 1
    real="$(realpath -m -- "$1")" || return 1
    [[ "$path" == "$real" ]] || { echo "symlink in path: $1" >&2; return 1; }
    parent="$path"
    while [[ ! -e "$parent" ]]; do
        parent="${parent%/*}"
        parent="${parent:-/}"
    done
    [[ -d "$parent" && -n "$DET_ROOT_DISK" ]] || return 1
    mount="$(findmnt -n -T "$parent" -o MAJ:MIN,FSTYPE)" || return 1
    read -r id fs <<<"$mount"
    [[ "$fs" == ext4 || "$fs" == xfs ]] || return 1
    disk="$(disk_for_id "$id")" || return 1
    [[ "$disk" =~ ^nvme[0-9]+n[0-9]+$ ]] || return 1
    ! system_disk "$disk" || return 1

    while IFS= read -r line; do
        read -r _ _ _ _ target _ <<<"$line"
        target="$(printf '%b' "$target")"
        if [[ "$target" == "$path/"* ]]; then
            echo "nested mount under $path: $target" >&2
            return 1
        fi
    done <"$PROC_ROOT/self/mountinfo"

    if [[ -d "$path" ]]; then
        unsafe="$(find "$path" -xdev \( -type l -o -type b -o -type c -o -type p -o -type f -links +1 \) -print -quit)" ||
            return 1
        [[ -z "$unsafe" ]] || { echo "unsafe entry under $path: $unsafe" >&2; return 1; }
    fi
    if [[ "${2:-}" == disk ]]; then
        printf '%s' "$disk"
    else
        printf '%s' "$path"
    fi
}

run_legacy() {
    local sub="$1" dest="$2" start="$3" end="$4" i log snapshot rc
    local h3_pattern='[0-9]+\.[0-9]+' trace_seconds=86400 h4_min=3 h8_gb=80 h8_rounds=10
    shift 4
    if ((SMOKE)); then
        case "$sub" in
        h2)
            trace_seconds="$TRACE_SECONDS"
            h3_pattern+='|INCONCLUSIVE reason=cseg_freed_expired_plus_cseg_freed_evicted_is_0'
            ;;
        h4) h4_min="$H4_OVERWRITE_MULT" ;;
        h8) h8_gb="$H8_GB"; h8_rounds="$H8_ROUNDS" ;;
        esac
    fi
    mkdir -p -- "$dest"
    for ((i = start; i <= end; i++)); do
        if legacy_evidence_present "$dest" "$i" "$i"; then continue; fi
        verify_campaign_binaries
        log="$dest/.run-$i.log"
        if [[ -f "$dest/run-$i.log" ]]; then
            mv -fT -- "$dest/run-$i.log" "$dest/.previous-run-$i.log"
        fi
        rc=0
        env BENCH_BIN_DIR="$BIN_DIR" "$@" "$SCRIPTS_DIR/bench.sh" "$sub" >"$log" 2>&1 || rc=$?
        if ((rc != 0)); then
            cat -- "$log"
            echo "cloud-run: $sub run $i exited $rc" >&2
            return "$rc"
        fi
        case "$sub" in
        h1)   grep -Eq '^H1=[0-9]+\.[0-9]+ bytes per key$' "$log" ;;
        cold) grep -q '^cold: ram_hit=' "$log" ;;
        h2)   [[ "$(grep -Ec '^H2=[0-9]+\.[0-9]+$' "$log")" == 2 &&
                 "$(grep -Ec "^H3=($h3_pattern)$" "$log")" == 2 ]] &&
              awk -F'[= ]' -v s="$trace_seconds" '/^replayed_s=/ { if ($2 + 1 >= s * .95) n++ } END { exit n != 2 }' "$log" ;;
        h4)   grep -Eq '^H4_ZIPF099_TOTAL_WAF=[0-9]+\.[0-9]+$' "$log" &&
              grep -Eq '^H4_UNIFORM_TOTAL_WAF=[0-9]+\.[0-9]+$' "$log" &&
              grep -Eq '^h4: .* fill_pct=75 ' "$log" &&
              awk -F'[= ]' -v min="$h4_min" '/^h4: / { for (i = 1; i < NF; i++) if ($i == "overwrite_mult" && $(i+1) >= min) ok = 1 } END { exit !ok }' "$log" ;;
        h7)   grep -Eq '^(H7_4SHARDS_DEPTH1_RATIO|H7_SCALING_8_VS_1)=[0-9]' "$log" ;;
        h8)   awk -v gb="$h8_gb" '$1 == "h8:" { for (i = 2; i <= NF; i++) if ($i == "gb=" gb) ok = 1 } END { exit !ok }' "$log" &&
              [[ "$(grep -c '^round=' "$log")" -ge "$h8_rounds" ]] && grep -q '^H8_MEDIAN_S=' "$log" ;;
        esac || { cat -- "$log"; die "$sub run $i did not complete the campaign workload"; }
        snapshot="$dest/run-$i-env.json"
        "$SCRIPTS_DIR/bench-env.sh" --path "$DATA_DIR" --out "$snapshot"
        [[ -s "$snapshot" ]] || die "missing environment for $sub run $i"
        if ((SMOKE)); then mark_smoke_environments "$snapshot"; fi
        verify_campaign_binaries
        mv -fT -- "$log" "$dest/run-$i.log"
    done
}

# The report builder can emit INCONCLUSIVE rows for rejected metadata.
# Run its verifier on the environment before any workload has to produce data.
validate_environment() (
    local validation
    validation="$(mktemp -d -- "$OUT_DIR/steps/.env-check.XXXXXX")"
    trap 'rm -rf -- "$validation"' EXIT
    cp -- "$1" "$validation/env.json"
    build_report "$validation" "$validation/report.md"
)

capture_environment() (
    local reuse="$1" captured baseline="$OUT_DIR/raw/env.json" stage9="$OUT_DIR/stage9/raw"
    captured="$(mktemp -d -- "$OUT_DIR/steps/.env-capture.XXXXXX")"
    trap 'rm -rf -- "$captured"' EXIT
    "$SCRIPTS_DIR/bench-env.sh" --path "$DATA_DIR" --out "$captured/env.json"
    validate_environment "$captured/env.json"
    if ((reuse)); then
        validate_environment "$baseline"
    else
        if ((SMOKE)); then mark_smoke_environments "$captured/env.json"; fi
        mv -fT -- "$captured/env.json" "$baseline"
    fi
    if [[ -f "$stage9/env.json" ]]; then
        validate_environment "$stage9/env.json"
    elif [[ -d "$stage9" ]] && compgen -G "$stage9/*/summary.json" >/dev/null; then
        die "missing Stage 9 campaign environment: $stage9/env.json"
    fi
)

# Only mark snapshots in a staging directory, before publication.
mark_smoke_environments() {
    python3 -I - "$@" <<'PY'
import json
import sys
from pathlib import Path

for path in map(Path, sys.argv[1:]):
    data = json.loads(path.read_text(encoding="utf-8"))
    data.update(schema_version="cloud-smoke", campaign_mode="smoke")
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY
}

build_report() (
    local raw="$1" output="$2" tmp
    tmp="$(mktemp -- "${output}.XXXXXX")"
    trap 'rm -f -- "$tmp"' EXIT
    "$SCRIPTS_DIR/report.sh" build "$raw" >"$tmp"
    [[ -s "$tmp" ]] || die "report builder produced empty output"
    "$SCRIPTS_DIR/report.sh" check "$tmp" "$raw"
    mv -fT -- "$tmp" "$output"
)

build_smoke_report() (
    local raw="$OUT_DIR/raw" tmp rejection
    tmp="$(mktemp -- "$OUT_DIR/.smoke-report.XXXXXX")"
    trap 'rm -f -- "$tmp"' EXIT
    printf '# Cloud smoke run\n\nDiagnostic results only.\n\n' >"$tmp"
    "$SCRIPTS_DIR/report.sh" build "$raw" >>"$tmp"
    if rejection="$("$SCRIPTS_DIR/report.sh" check "$tmp" "$raw" 2>&1)"; then
        die "report.sh accepted smoke evidence"
    fi
    [[ "$rejection" == "report: campaign environment rejected: unsupported bench-env schema" ]] ||
        die "unexpected smoke report rejection: $rejection"
    mv -fT -- "$tmp" "$OUT_DIR/report.md"
)

cmd_report() {
    [[ -d "$OUT_DIR/raw" ]] || die "missing raw campaign evidence in $OUT_DIR"
    if [[ -f "$OUT_DIR/.cloud-smoke" ]]; then
        build_smoke_report
        return
    fi
    build_report "$OUT_DIR/raw" "$OUT_DIR/report.md"
    local raw="$OUT_DIR/stage9/raw"
    if [[ -f "$raw/env.json" ]]; then
        build_report "$raw" "$OUT_DIR/stage9/report.md"
    elif [[ -d "$raw" ]] && compgen -G "$raw/*/summary.json" >/dev/null; then
        die "missing Stage 9 campaign environment: $raw/env.json"
    fi
}

# Publish validated legacy repetitions as they finish. H6 and soak have their
# own state and publish their complete result as a unit.
exec_step_action() {
    local id="$1" reuse_env="$2" stage dest previous result=0 shard_args=() h6_args=() soak_args=()
    case "$id" in
    env)
        capture_environment "$reuse_env"
        return
        ;;
    report)
        cmd_report
        return
        ;;
    esac

    if ((SMOKE)); then
        local settings=()
        read -ra settings <<<"${SMOKE_SETTINGS[${id%-repeat}]:-}"
        if (("${#settings[@]}")); then export "${settings[@]}"; fi
        h6_args=("${SMOKE_H6_ARGS[@]}")
        soak_args=("${SMOKE_SOAK_CHECK_ARGS[@]}")
    fi
    dest="$OUT_DIR/raw/${id%-repeat}"
    if [[ "$id" == "soak" ]]; then dest="$OUT_DIR/soak"; fi
    case "$id" in
    h1)     run_legacy h1 "$dest" 1 "$RUNS"; return ;;
    cold)   run_legacy cold "$dest" 1 1 COLD_DIR="$DATA_DIR/cold-work"; return ;;
    h7)
        if ((DET_CORES < 16)); then shard_args=(H7_SHARDS=4); fi
        run_legacy h7 "$dest" 1 "$RUNS" H7_DIR="$DATA_DIR/h7-work" H7_OUT_DIR= "${shard_args[@]}"
        return ;;
    h4)     run_legacy h4 "$dest" 1 1 H4_DIR="$DATA_DIR/h4-work"; return ;;
    h4-repeat) run_legacy h4 "$dest" 2 "$RUNS" H4_DIR="$DATA_DIR/h4-work"; return ;;
    h8)     run_legacy h8 "$dest" 1 1 H8_DIR="$DATA_DIR/h8-work" H8_OWNER="$OUT_DIR"; return ;;
    h2-h3)
        local trace_identity
        trace_identity="$(stat -Lc '%d:%i:%s:%y' -- "$TRACE_FILE_ARG")"
        match_campaign_file "$OUT_DIR/steps/trace.identity" "$TRACE_FILE_ARG"$'\n'"$trace_identity"
        run_legacy h2 "$dest" 1 "$RUNS" TRACE_FILE="$TRACE_FILE_ARG" TRACE_DIR="$DATA_DIR/trace-work"
        return ;;
    esac
    stage="$OUT_DIR/steps/attempt-$id"
    if [[ "$id" == h6 && -f "$dest/.h6-identity" && ! -d "$stage" ]]; then
        mv -T -- "$dest" "$stage"
    elif [[ -d "$dest" ]]; then
        previous="$(mktemp -d -- "$OUT_DIR/steps/previous-$id.XXXXXX")"
        mv -T -- "$dest" "$previous/evidence"
    fi
    mkdir -p -- "$stage"
    case "$id" in
    h6)
        "$SCRIPTS_DIR/bench-h6.sh" --execute --work-dir "$DATA_DIR/h6-work" \
            --out-dir "$stage" --runs "$PROTOCOL_RUNS" --plp "$PLP" --bin-dir "$BIN_DIR" "${h6_args[@]}"
        python3 -I - "$stage" "$PROTOCOL_RUNS" "$SMOKE" <<'PYH6'
import configparser
import json
import sys
from decimal import Decimal
from pathlib import Path

root = Path(sys.argv[1])
runs = int(sys.argv[2])
with (root / "h6-summary.json").open() as src:
    summary = json.load(src)
validity = ("diagnostic_only",) if sys.argv[3] == "1" else ("vm", "bare_metal_ready")
if summary["validity"] not in validity or summary["runs"] != runs:
    sys.exit("H6 validity or run count does not match the campaign mode")
if (root / "env.json").stat().st_size == 0:
    sys.exit("empty H6 campaign environment")
for i in range(1, runs + 1):
    for name in (f"run-{i}-env.json", f"fsync-floor-run-{i}.txt",
                 f"put-c1-run-{i}.txt", f"put-c64-run-{i}.txt", f"put-half-run-{i}.txt"):
        if (root / name).stat().st_size == 0:
            sys.exit(f"empty H6 evidence: {name}")
    for level in ("c1", "c64", "half"):
        evidence = configparser.ConfigParser(interpolation=None)
        path = root / f"put-{level}-run-{i}.txt"
        with path.open() as src:
            evidence.read_file(src)
        requested = Decimal(evidence["params"]["seconds"])
        elapsed = Decimal(evidence["result"]["elapsed_s"])
        if requested <= 0 or elapsed < requested * Decimal("0.9"):
            sys.exit(f"short H6 measurement: {path.name}")
PYH6
        if ((SMOKE)); then mark_smoke_environments "$stage/env.json" "$stage"/run-*-env.json; fi
        ;;
    soak)
        local soak_dir="$DATA_DIR/soak-run" name
        mkdir -p -- "$soak_dir"
        if [[ -f "$soak_dir/state.env" && ! -f "$soak_dir/.cloud-owner" ]]; then
            die "existing soak has no campaign owner: $soak_dir"
        fi
        match_campaign_file "$soak_dir/.cloud-owner" "$OUT_DIR"$'\n'"$CAMPAIGN_BINARIES"
        if [[ ! -f "$soak_dir/state.env" ]] || ! grep -qx "PHASE='done'" "$soak_dir/state.env"; then
            BENCH_BIN_DIR="$BIN_DIR" "$SCRIPTS_DIR/soak.sh" run --dir "$soak_dir" || result=$?
        fi
        if ! "$SCRIPTS_DIR/soak.sh" check "$soak_dir" "${soak_args[@]}" >"$stage/soak-check.txt" 2>&1 ||
            ! grep -qx 'SOAK CHECK PASS' "$stage/soak-check.txt"; then
            if ((result == 0)); then result=1; fi
        fi
        for name in soak.csv verify.txt state.env; do
            if [[ -f "$soak_dir/$name" ]]; then cp -- "$soak_dir/$name" "$stage/"; fi
        done
        ;;
    *) die "internal error: no runner for step $id" ;;
    esac
    verify_campaign_binaries
    if [[ -d "$dest" ]]; then
        previous="$(mktemp -d -- "$OUT_DIR/steps/previous-$id.XXXXXX")"
        mv -T -- "$dest" "$previous/evidence"
    fi
    mv -T -- "$stage" "$dest"
    return "$result"
}

verify_campaign_binaries() {
    local current
    current="$(bash "$ROOT/scripts/bench-build.sh" verify \
        "$BIN_DIR/emberkv-server" "$BIN_DIR/emberkv-bench")" || return 1
    [[ "$current" == "$CAMPAIGN_BINARIES" ]] || die "checkout or binaries changed during the campaign"
}

match_campaign_file() {
    local file="$1" identity="$2"
    if [[ -e "$file" ]]; then
        [[ "$(<"$file")" == "$identity" ]] ||
            die "campaign inputs differ from $file; use a new output or work directory"
    else
        printf '%s\n' "$identity" >"$file.tmp"
        mv -fT -- "$file.tmp" "$file"
    fi
}

# --- Subcommand: run ---

prepare_smoke() {
    printf '%s\n' smoke >"$OUT_DIR/.cloud-smoke"
    DATA_DIR="$(mktemp -d -- "$DATA_DIR/cloud-smoke.XXXXXX")"
    TRACE_FILE_ARG="$DATA_DIR/smoke-trace.csv"
    awk 'BEGIN {
        for (s = 0; s < 8; s++) {
            for (i = 0; i < 128; i++) {
                printf "%d,smoke-%04d,10,256,1,set,20\n", s, i
                printf "%d,smoke-%04d,10,256,1,get,20\n", s, i
            }
        }
    }' >"$TRACE_FILE_ARG"
}

cmd_run() {
    detect_machine
    OUT_DIR="$(checked_run_path "$OUT_DIR")" || die "--out must be on a dedicated mounted NVMe filesystem"
    DATA_DIR="$(checked_run_path "$DATA_DIR")" || die "--data-dir must be on a dedicated mounted NVMe filesystem"
    BIN_DIR="$(realpath -e -- "$BIN_DIR")" || die "missing --bin-dir"
    [[ -x "$BIN_DIR/emberkv-server" && -x "$BIN_DIR/emberkv-bench" ]] ||
        die "--bin-dir must contain both prebuilt benchmark binaries"
    CAMPAIGN_BINARIES="$(bash "$ROOT/scripts/bench-build.sh" verify \
        "$BIN_DIR/emberkv-server" "$BIN_DIR/emberkv-bench")" || exit 1
    if [[ -f "$TRACE_FILE_ARG" ]]; then
        TRACE_FILE_ARG="$(realpath -e -- "$TRACE_FILE_ARG")"
    fi
    mkdir -p -- "$OUT_DIR"
    exec {LOCK_FD}>"$OUT_DIR/.cloud-run.lock"
    flock -n "$LOCK_FD" || die "another campaign operation is active in $OUT_DIR"
    [[ ! -e "$OUT_DIR/.cloud-smoke" ]] || die "choose a fresh --out directory for a new campaign"
    if ((SMOKE)); then
        local entry
        entry="$(find "$OUT_DIR" -mindepth 1 -maxdepth 1 ! -name .cloud-run.lock -print -quit)"
        [[ -z "$entry" ]] || die "--smoke requires a fresh --out directory"
    fi
    mkdir -p -- "$DATA_DIR"
    # Open directory descriptors keep the mounted filesystems busy during a run.
    local output_mount_fd data_mount_fd
    exec {output_mount_fd}<"$OUT_DIR"
    exec {data_mount_fd}<"$DATA_DIR"
    if [[ "$DATA_DIR" != "$OUT_DIR" ]]; then
        local data_lock_fd
        exec {data_lock_fd}>"$DATA_DIR/.cloud-run.lock"
        flock -n "$data_lock_fd" || die "another campaign operation is active in $DATA_DIR"
    fi
    if ((SMOKE)); then prepare_smoke; fi
    build_plan
    export TMPDIR="$DATA_DIR/.tmp"
    mkdir -p -- "$OUT_DIR/steps" "$OUT_DIR/raw" "$TMPDIR"
    if [[ -f "$OUT_DIR/raw/env.json" && ! -f "$OUT_DIR/steps/campaign.identity" ]]; then
        die "existing results have no campaign identity; use a new --out"
    fi
    local settings
    settings="$(env | LC_ALL=C sort | awk '/^(H[1-8]_|COLD_|SOAK_|TRACE_(SECONDS|SPEED|RAM_GB|SSD_GB|MAX_KEYS)=)/')"
    local machine mount
    machine="$(hostname; if [[ -r /etc/machine-id ]]; then cat /etc/machine-id; fi)"
    mount="$(findmnt -n -T "$DATA_DIR" -o MAJ:MIN,FSTYPE,OPTIONS)"
    local identity="$CAMPAIGN_BINARIES"$'\n'"$DATA_DIR"$'\n'"$machine"$'\n'"$mount"$'\n'\
"$RUNS/$PROTOCOL_RUNS/$PLP/$SMOKE/$DET_CORES/$DET_RAM_GIB/$MEM_LIMIT"
    if [[ -n "$settings" ]]; then identity+=$'\n'"$settings"; fi
    match_campaign_file "$OUT_DIR/steps/campaign.identity" "$identity"
    match_campaign_file "$OUT_DIR/raw/emberkv-build.txt" "$CAMPAIGN_BINARIES"
    trap cleanup_run EXIT
    trap 'on_run_signal INT' INT
    trap 'on_run_signal TERM' TERM
    trap 'on_run_signal HUP' HUP

    local any_failed=0 id cur_status mode cmd log_f cmd_f now_utc now_ep end_utc end_ep elapsed rc reuse_env
    for id in "${STEP_IDS[@]}"; do
        cur_status="$(read_step_status "$id")"
        mode="${STEP_MODE[$id]}"
        cmd="${STEP_CMD[$id]}"
        log_f="$(step_log_file "$id")"
        cmd_f="$(step_cmd_file "$id")"

        if [[ "$cur_status" == "done" && ( "$mode" == "wait" || "$id" == s9-* ) ]]; then
            echo "[skip] $id (marked done by operator)"
            continue
        fi
        reuse_env=0
        if [[ "$mode" == "run" && "$id" != "report" && -f "$cmd_f" && "$(<"$cmd_f")" == "$cmd" ]] &&
            completed_evidence_present "$id"; then
            if [[ "$id" == env ]]; then
                reuse_env=1
            elif [[ "$cur_status" == done ]]; then
                if [[ "$id" == h2-h3 ]]; then
                    match_campaign_file "$OUT_DIR/steps/trace.identity" \
                        "$TRACE_FILE_ARG"$'\n'"$(stat -Lc '%d:%i:%s:%y' -- "$TRACE_FILE_ARG")"
                fi
                echo "[skip] $id (already done)"
                continue
            fi
        fi

        printf '%s\n' "$cmd" >"$cmd_f"

        if [[ "$mode" == "skip" ]]; then
            now_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
            now_ep="$(date +%s)"
            printf 'SKIPPED: %s\n' "${STEP_NOTE[$id]}" >"$log_f"
            write_step_state "$id" "skipped" "$now_utc" "$now_utc" "$now_ep" "$now_ep" "0" "0" "${STEP_NOTE[$id]}"
            echo "[skip] $id (${STEP_NOTE[$id]})"
            continue
        fi

        if [[ "$mode" == "wait" || ( "$id" == "h4-repeat" && "$(read_step_status h4)" != "done" ) ]]; then
            if [[ "$mode" != "wait" ]]; then
                STEP_NOTE[$id]="first H4 run must complete before repetitions"
                cmd="Re-run cloud-run after addressing the first H4 run."
            fi
            now_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
            now_ep="$(date +%s)"
            {
                echo "WAITING FOR HUMAN ACTION: $id"
                echo "cloud-run.sh never formats or wipes a block device."
                echo "Run the following command manually, then mark $OUT_DIR/steps/$id.status as done:"
                echo ""
                echo "$cmd"
            } >"$log_f"
            write_step_state "$id" "waiting" "$now_utc" "-" "$now_ep" "" "0" "-" "${STEP_NOTE[$id]}"
            echo "[wait] $id (${STEP_NOTE[$id]})"
            echo "       human command: $cmd"
            continue
        fi

        record_command "$id" "$cmd"
        now_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        now_ep="$(date +%s)"
        ACTIVE_STEP="$id"
        write_step_state "$id" "running" "$now_utc" "-" "$now_ep" "" "0" "-" "${STEP_NOTE[$id]}"
        echo "[run ] $id (est ${STEP_EST_H[$id]} h; log: $log_f)"

        rc=0
        # Give this step and its children a private process group so a signal
        # reaches the foreground workload as well as its wrapper shell.
        set -m
        (
            set +m
            set -euo pipefail
            exec_step_action "$id" "$reuse_env"
        ) >"$log_f" 2>&1 &
        ACTIVE_CHILD_PID=$!
        set +m
        wait "$ACTIVE_CHILD_PID" || rc=$?
        ACTIVE_CHILD_PID=""
        ACTIVE_STEP=""

        end_utc="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        end_ep="$(date +%s)"
        elapsed=$((end_ep - now_ep))

        if ((rc == 0)); then
            write_step_state "$id" "done" "$now_utc" "$end_utc" "$now_ep" "$end_ep" "$elapsed" "0" "${STEP_NOTE[$id]}"
            echo "[done] $id (${elapsed}s)"
        else
            any_failed=1
            write_step_state "$id" "failed" "$now_utc" "$end_utc" "$now_ep" "$end_ep" "$elapsed" "$rc" "exit $rc (see $id.log)"
            if [[ "$id" == "env" ]]; then
                cat -- "$log_f" >&2
                echo "[fail] env (exit $rc; campaign stopped)" >&2
                break
            fi
            echo "[fail] $id (exit $rc after ${elapsed}s; see $log_f; continuing to next independent step)" >&2
        fi
    done

    echo ""
    cmd_status

    if ((any_failed != 0)); then
        exit 1
    fi
}

# --- Subcommand: status ---

cmd_status() {
    if [[ -f "$OUT_DIR/.cloud-smoke" ]]; then
        SMOKE=1
        RUNS="$SMOKE_RUNS"
        PROTOCOL_RUNS="$SMOKE_PROTOCOL_RUNS"
    fi
    build_plan
    local now_ep
    now_ep="$(date +%s)"

    printf '%-20s %-8s %-20s %-20s %9s %6s %5s  %s\n' \
        "STEP" "STATUS" "STARTED_UTC" "ENDED_UTC" "ELAPSED_S" "EST_H" "EXIT" "NOTE"
    printf '%-20s %-8s %-20s %-20s %9s %6s %5s  %s\n' \
        "--------------------" "--------" "--------------------" "--------------------" \
        "---------" "------" "-----" "----"

    local c_done=0 c_fail=0 c_run=0 c_wait=0 c_skip=0 c_left=0
    local id st mf s_utc e_utc s_ep el rc note
    for id in "${STEP_IDS[@]}"; do
        st="$(read_step_status "$id")"
        mf="$(step_meta_file "$id")"
        s_utc="$(read_meta_field "$mf" started_utc)"
        e_utc="$(read_meta_field "$mf" ended_utc)"
        s_ep="$(read_meta_field "$mf" start_epoch)"
        el="$(read_meta_field "$mf" elapsed_s)"
        rc="$(read_meta_field "$mf" exit_code)"
        note="$(read_meta_field "$mf" note)"

        s_utc="${s_utc:--}"
        e_utc="${e_utc:--}"
        rc="${rc:--}"
        note="${note:-${STEP_NOTE[$id]}}"

        if [[ "$st" == "running" && "$s_ep" =~ ^[0-9]+$ ]]; then
            el="$((now_ep - s_ep))"
        elif [[ "$st" == "left" || "$st" == "waiting" ]]; then
            el="-"
        else
            el="${el:--}"
        fi

        case "$st" in
        done)    c_done=$((c_done + 1)) ;;
        failed)  c_fail=$((c_fail + 1)) ;;
        running) c_run=$((c_run + 1)) ;;
        waiting) c_wait=$((c_wait + 1)) ;;
        skipped) c_skip=$((c_skip + 1)) ;;
        *)       st="left"; c_left=$((c_left + 1)) ;;
        esac

        printf '%-20s %-8s %-20s %-20s %9s %6s %5s  %s\n' \
            "$id" "$st" "$s_utc" "$e_utc" "$el" "${STEP_EST_H[$id]}" "$rc" "$note"
    done

    echo ""
    printf 'summary: done=%d failed=%d running=%d waiting=%d skipped=%d left=%d\n' \
        "$c_done" "$c_fail" "$c_run" "$c_wait" "$c_skip" "$c_left"
}

# --- Subcommand: pack ---

cmd_pack() {
    [[ -d "$OUT_DIR" ]] || die "output directory does not exist: $OUT_DIR"

    local fmt="$ARCHIVE_FMT"
    if [[ "$fmt" == "auto" ]]; then
        if command -v zstd >/dev/null 2>&1; then
            fmt="zst"
        elif command -v gzip >/dev/null 2>&1; then
            fmt="gz"
        else
            die "neither zstd nor gzip is available"
        fi
    elif [[ "$fmt" == "zst" ]]; then
        command -v zstd >/dev/null 2>&1 || die "zstd is required for --format zst"
    else
        command -v gzip >/dev/null 2>&1 || die "gzip is required for --format gz"
    fi

    if [[ -z "$ARCHIVE_PATH" ]]; then
        if [[ "$fmt" == "zst" ]]; then
            ARCHIVE_PATH="$OUT_DIR/emberkv-cloud-results.tar.zst"
        else
            ARCHIVE_PATH="$OUT_DIR/emberkv-cloud-results.tar.gz"
        fi
    fi

    PACK_STAGE="$(mktemp -d -- "$OUT_DIR/.pack.XXXXXX")"
    trap '[[ -n "${PACK_STAGE:-}" ]] && rm -rf -- "$PACK_STAGE"' EXIT

    local trace_base=""
    if [[ -n "$TRACE_FILE_ARG" ]]; then
        trace_base="$(basename -- "$TRACE_FILE_ARG")"
    fi

    python3 -I - "$OUT_DIR" "$PACK_STAGE/results" "$PROJECT_ID" "$trace_base" <<'PY'
import ipaddress
import os
import pwd
import re
import socket
import sys
from pathlib import Path

src_root = Path(sys.argv[1]).resolve()
dst_root = Path(sys.argv[2]).resolve()
extra_project = sys.argv[3].strip()
trace_base = sys.argv[4].strip()

STEPS = {
    "env", "h1", "cold", "h7", "h6", "h4", "h8", "h2-h3", "h4-repeat",
    "s9-emberkv-h5", "s9-emberkv-suite", "s9-compare-external", "soak", "report",
}
RAW_DIRS = {
    "h1", "cold", "h7", "h6", "h4", "h8", "h2-h3",
    "emberkv-tcp-durable-ycsb-a", "emberkv-ram-uniform-get", "emberkv-mixed-d30",
    "emberkv-trace", "valkey-ram-uniform-get", "valkey-rocksdb-mixed-d30",
    "garnet-durable-ycsb-a", "cachelib-trace",
} | {f"{system}-h5-ycsb-{w}" for system in ("emberkv", "rocksdb") for w in "abc"}
RE_RUN_FILE = re.compile(
    r"run-[1-9][0-9]*(?:\.log|-(?:env|h5-config)\.json|-metrics"
    r"|-(?:load|measure|warmup-[1-9][0-9]*)\.(?:log|err)"
    r"|-(?:emberkv-report|memory-peak|trace-summary|stats-before|stats-after)\.txt"
    r"|-rocksdb-(?:raw\.out|warmup\.out|intervals\.csv))"
    r"|(?:fsync-floor|put-c1|put-c64|put-half|emberkv-report|stats-before|stats-after)"
    r"-run-[1-9][0-9]*\.txt|server-run-[1-9][0-9]*\.log"
)

# Collect exact sensitive strings to redact.
hosts = set()
for h in (
    socket.gethostname(),
    os.uname().nodename,
    os.environ.get("HOSTNAME", ""),
    os.environ.get("CLOUD_REDACT_HOST", ""),
):
    h = h.strip()
    if h and h.lower() not in ("localhost", "localhost.localdomain"):
        hosts.add(h)
        short = h.split(".", 1)[0]
        if len(short) >= 3 and short.lower() != "localhost":
            hosts.add(short)

users = set()
try:
    account = pwd.getpwuid(os.getuid())
    users.add(account.pw_name)
    users.add(account.pw_gecos.split(",", 1)[0].strip())
except KeyError:
    pass
for u in (os.environ.get("USER", ""), os.environ.get("LOGNAME", ""),
          os.environ.get("SUDO_USER", ""), os.environ.get("CLOUD_REDACT_USER", "")):
    u = u.strip()
    if u:
        users.add(u)

projects = set()
for p in (
    extra_project,
    os.environ.get("GOOGLE_CLOUD_PROJECT", ""),
    os.environ.get("GCLOUD_PROJECT", ""),
    os.environ.get("CLOUDSDK_CORE_PROJECT", ""),
    os.environ.get("GCP_PROJECT", ""),
    os.environ.get("CLOUD_REDACT_PROJECT", ""),
):
    p = p.strip()
    if p:
        projects.add(p)

COMMON_SAFE_WORDS = {
    "bin", "dev", "dir", "env", "get", "key", "log", "mix", "out",
    "put", "raw", "run", "set", "ssd", "tmp", "var", "root", "user",
}

# A login that is also a word of this project (the cloud image's "bench") is only
# redacted where it names a person: a bare replacement turns "bench.sh" and
# "emberkv-bench" in the evidence into something else. Home paths are covered by
# RE_HOME_PATH.
PROJECT_WORDS = {
    "bench", "soak", "cloud", "test", "report", "client", "server", "data", "work", "emberkv",
}

RE_EMAIL = re.compile(r"(?<![A-Za-z0-9._%+-])[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b")
RE_GCP_HOST = re.compile(
    r"\b[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.(?:c\.[a-z][a-z0-9-]{4,29}\.internal|compute\.internal|google\.internal|googleusercontent\.com)\b"
)
RE_GCP_PROJ = re.compile(r"\bprojects/[a-z][a-z0-9-]{4,29}\b")
RE_PROJ_FIELD = re.compile(
    r"""(?i)((?<![\w.-])(?:(?:google_cloud_|gcloud_|cloudsdk_core_|gcp_)?project(?:_?id)?["']?[ \t]*[:=][ \t]*|"""
    r"""--project(?:-id)?(?:[ \t]*=[ \t]*|[ \t]+)))"""
    r"""(?:"(?:\\.|[^"\\])*"|'[^']*'|[^\s"',;})\]\\]+)"""
)
RE_ACCT_FIELD = re.compile(
    r"""(?i)((?<![\w.-])(?:account(?:_?id)?["']?[ \t]*[:=][ \t]*|"""
    r"""--account(?:[ \t]*=[ \t]*|[ \t]+)))"""
    r"""(?:"(?:\\.|[^"\\])*"|'[^']*'|[^\s"',;})\]\\]+)"""
)
RE_HOST_FIELD = re.compile(
    r"""(?i)((?<![\w.-])(?:host(?:_?name)?)["']?[ \t]*[:=][ \t]*["']?)"""
    r"""([A-Za-z0-9._-]+)"""
)
RE_MAC = re.compile(r"\b(?:[0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}\b")
RE_IPV4 = re.compile(
    r"(?<![A-Za-z0-9_.])(?:(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}"
    r"(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])(?![A-Za-z0-9_]|\.[A-Za-z0-9_])"
)
RE_IPV6 = re.compile(r"(?<![A-Za-z0-9:])[0-9A-Fa-f:]*:[0-9A-Fa-f:]*:[0-9A-Fa-f:.]*(?![A-Za-z0-9:])")
RE_HOME_PATH = re.compile(r"(/(?:home|Users)/)[^/\s'\"`,;:]+")


def scrub_ipv4(match):
    ip = match.group(0)
    if ip in ("127.0.0.1", "0.0.0.0"):
        return ip
    return "<REDACTED_IP>"


def scrub_ipv6(match):
    token = match.group(0)
    core = token.rstrip(".")
    suffix = token[len(core):]
    if core in ("::1", "::"):
        return token
    try:
        addr = ipaddress.IPv6Address(core)
    except ValueError:
        return token
    if addr.is_loopback or addr.is_unspecified:
        return token
    return "<REDACTED_IP6>" + suffix


def scrub_host_field(match):
    prefix, val = match.group(1), match.group(2)
    if val.lower() in ("127.0.0.1", "0.0.0.0", "localhost", "localhost.localdomain"):
        return match.group(0)
    if val.startswith("<REDACTED_"):
        return match.group(0)
    return prefix + "<REDACTED_HOST>"


def scrub_tagged_field(tag):
    def _replace(match):
        prefix = match.group(1)
        val = match.group(0)[len(prefix):]
        if val.strip("'\"").startswith("<REDACTED_"):
            return match.group(0)
        quote = val[0] if val[:1] in "'\"" else ""
        return prefix + quote + tag + quote
    return _replace


RE_PRIVATE_KEY = re.compile(
    r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----.*?(?:-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----|\Z)",
    re.DOTALL,
)
RE_AUTH = re.compile(r"""(?i)(\b(?:authorization|proxy-authorization)\s*[:=]\s*)(?:basic|bearer)\s+[^\s'"\\,;]+""")
RE_CREDENTIAL = re.compile(
    r"(?i)(\b(?:[\w.-]*[-_.])?(?:password|passwd|pwd|token|secret|api[-_]?key|"
    r"access[-_]?key(?:[-_]?id)?|client[-_]?secret|private[-_]?key|authorization)\b"
    r"""["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'[^']*'|[^\s"',;&]+)"""
)
RE_SECRET_FLAG = re.compile(
    r"""(?i)(--(?:password|passwd|token|secret|api[-_]?key|client[-_]?secret)\s+)(?:"[^"]*"|'[^']*'|[^\s;,]+)"""
)
RE_PERSON = re.compile(r"(?im)^(\s*(?:owner|author|user_?name|full_?name)\s*[:=]\s*)[^\r\n]+")
RE_NAME_FIELD = (
    r"""(?<![\w.-])(?i:owner|author|(?:sudo_)?user(?:_?name)?|log(?:in|name)(?:_?name)?|account(?:_?id)?|full_?name|name)"""
    r"""["']?[ \t]*[:=][ \t]*["']?"""
)
RE_URL_AUTH = re.compile(r"(\b[a-zA-Z][a-zA-Z0-9+.-]*://)[^\s/@]+@")
RE_KNOWN_TOKEN = re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AIza[A-Za-z0-9_-]{35})\b")


def redact_credential(match):
    value = match.group(0)[len(match.group(1)):]
    quote = value[0] if value[0] in "'\"" else ""
    return match.group(1) + quote + "<REDACTED_SECRET>" + quote


def sanitize_text(text):
    text = RE_PRIVATE_KEY.sub("<REDACTED_KEY>", text)
    text = RE_AUTH.sub(r"\1<REDACTED_SECRET>", text)
    text = RE_CREDENTIAL.sub(redact_credential, text)
    text = RE_SECRET_FLAG.sub(redact_credential, text)
    text = RE_PERSON.sub(r"\1<REDACTED_USER>", text)
    text = RE_URL_AUTH.sub(r"\1<REDACTED_SECRET>@", text)
    text = RE_KNOWN_TOKEN.sub("<REDACTED_SECRET>", text)
    text = RE_EMAIL.sub("<REDACTED_EMAIL>", text)
    text = RE_GCP_HOST.sub("<REDACTED_HOST>", text)
    text = RE_GCP_PROJ.sub("projects/<REDACTED_PROJECT>", text)
    text = RE_PROJ_FIELD.sub(scrub_tagged_field("<REDACTED_PROJECT>"), text)
    text = RE_ACCT_FIELD.sub(scrub_tagged_field("<REDACTED_USER>"), text)
    text = RE_MAC.sub("<REDACTED_MAC>", text)
    text = RE_IPV4.sub(scrub_ipv4, text)
    text = RE_IPV6.sub(scrub_ipv6, text)
    text = RE_HOST_FIELD.sub(scrub_host_field, text)
    text = RE_HOME_PATH.sub(r"\1<REDACTED_USER>", text)

    for p in sorted(projects, key=len, reverse=True):
        text = re.sub(re.escape(p), "<REDACTED_PROJECT>", text)
    for h in sorted(hosts, key=len, reverse=True):
        if h.lower() in PROJECT_WORDS:
            text = re.sub(r"(@)" + re.escape(h) + r"(?![A-Za-z0-9_.-])", r"\1<REDACTED_HOST>", text)
        else:
            text = re.sub(r"(?<![A-Za-z0-9_-])" + re.escape(h) + r"(?![A-Za-z0-9_-])", "<REDACTED_HOST>", text)
    for u in sorted(users, key=len, reverse=True):
        if not u or u.lower() in COMMON_SAFE_WORDS:
            continue
        name = re.escape(u)
        if u.lower() in PROJECT_WORDS:
            text = re.sub(r"(?<![\w.+@-])" + name + r"(?=@[A-Za-z0-9<])", "<REDACTED_USER>", text)
            text = re.sub("(" + RE_NAME_FIELD + ")" + name + r"""(?=$|[\s'",;})\]])""",
                          r"\1<REDACTED_USER>", text, flags=re.M)
            text = re.sub(r"(\b[ug]id=\d+\()" + name + r"(?=\))", r"\1<REDACTED_USER>", text)
            text = re.sub(r"(\bsudo:\s*)" + name + r"(?=\s*:)", r"\1<REDACTED_USER>", text)
        elif len(u) >= 3:
            text = re.sub(r"(?<![A-Za-z0-9_-])" + name + r"(?![A-Za-z0-9_-])", "<REDACTED_USER>", text)
        else:
            text = re.sub(r"((?<!/)/)" + name + r"""(?=$|[/\s'"\x60,;:)\]])""",
                          r"\1<REDACTED_USER>", text)
            text = re.sub(r"""(^|[\s='"\x60])""" + name + r"(?=/)", r"\1<REDACTED_USER>", text)
            text = re.sub(r"(?<![\w.+@-])" + name + r"(?=@[A-Za-z0-9<])", "<REDACTED_USER>", text)
            text = re.sub("(" + RE_NAME_FIELD + ")" + name + r"""(?=$|[\s'",;})\]])""",
                          r"\1<REDACTED_USER>", text)
    return text


def allowed_path(parts):
    if parts[:1] == ("stage9",):
        parts = parts[1:]
    if len(parts) == 1:
        return parts[0] in {"report.md", "commands.txt"}
    area = parts[0]
    name = parts[-1]
    if len(parts) == 2:
        if area == "raw":
            return name in {"env.json", "commands.txt", "emberkv-build.txt"}
        if area == "soak":
            return name in {"soak.csv", "verify.txt", "state.env", "soak-check.txt"}
        if area == "steps":
            step, _, suffix = name.rpartition(".")
            return step in STEPS and suffix in {"status", "meta", "log"}
    return (len(parts) == 3 and ((area == "raw" and parts[1] in RAW_DIRS)
            or (area == "steps" and parts[1] == "attempt-h6"))
            and (name in {"config.json", "summary.json", "env.json", "h6-summary.json",
                          "campaign.log", "selection.txt"} or RE_RUN_FILE.fullmatch(name)))


allowed_dirs = {(), ("raw",), ("soak",), ("steps",), ("steps", "attempt-h6"), ("stage9",), ("stage9", "raw")}
allowed_dirs.update((prefix + ("raw", name))
                    for prefix in ((), ("stage9",)) for name in RAW_DIRS)
dst_root.mkdir(parents=True, exist_ok=True)
count = 0
for dirpath, dirnames, filenames in os.walk(src_root):
    rel_dir = Path(dirpath).relative_to(src_root)
    dirnames[:] = sorted(d for d in dirnames if (*rel_dir.parts, d) in allowed_dirs)
    for fname in sorted(filenames):
        if fname == trace_base or not allowed_path((*rel_dir.parts, fname)):
            continue
        src_file = Path(dirpath) / fname
        if src_file.is_symlink() or not src_file.is_file():
            continue
        info = src_file.stat()
        if info.st_nlink != 1 or info.st_size > 16 * 1024 * 1024:
            sys.exit(f"pack: refusing linked or oversized evidence: {rel_dir / fname}")
        raw = src_file.read_bytes()
        if b"\x00" in raw:
            sys.exit(f"pack: refusing binary evidence: {rel_dir / fname}")
        clean = sanitize_text(raw.decode("utf-8", errors="replace"))
        out_file = dst_root / rel_dir / fname
        out_file.parent.mkdir(parents=True, exist_ok=True)
        out_file.write_text(clean, encoding="utf-8")
        count += 1

print(f"staged_files={count}")
PY

    mkdir -p -- "$(dirname -- "$ARCHIVE_PATH")"
    local tmp_arch
    tmp_arch="$(mktemp -- "${ARCHIVE_PATH}.XXXXXX")"
    trap 'rm -rf -- "$PACK_STAGE"; rm -f -- "$tmp_arch"' EXIT
    if [[ "$fmt" == "zst" ]]; then
        tar --owner=0 --group=0 --numeric-owner -cf - -C "$PACK_STAGE" results | zstd -q -c >"$tmp_arch"
    else
        tar --owner=0 --group=0 --numeric-owner -czf "$tmp_arch" -C "$PACK_STAGE" results
    fi
    mv -fT -- "$tmp_arch" "$ARCHIVE_PATH"
    rm -rf -- "$PACK_STAGE"
    PACK_STAGE=""
    trap - EXIT

    local bytes
    bytes="$(stat -c %s -- "$ARCHIVE_PATH" 2>/dev/null || wc -c <"$ARCHIVE_PATH")"
    echo "archive=$ARCHIVE_PATH"
    echo "archive_bytes=$bytes"
}

main() {
    parse_args "$@"
    if ((SMOKE)) && [[ "${CLOUD_SMOKE_TIMED:-}" != "$PPID" ]]; then
        # TERM reaches the runner's cleanup trap, which stops the active step.
        CLOUD_SMOKE_TIMED="$BASHPID" exec timeout --foreground --kill-after=90s 28m "$ROOT/scripts/cloud-run.sh" "$@"
    fi
    case "$SUBCMD" in
    plan)   cmd_plan ;;
    check)  cmd_check ;;
    run)    cmd_run ;;
    status) cmd_status ;;
    report)
        [[ -d "$OUT_DIR" ]] || die "output directory does not exist: $OUT_DIR"
        exec {LOCK_FD}>"$OUT_DIR/.cloud-run.lock"
        flock -n "$LOCK_FD" || die "another campaign operation is active in $OUT_DIR"
        cmd_report
        ;;
    pack)   cmd_pack ;;
    esac
}

main "$@"

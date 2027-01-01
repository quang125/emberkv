#!/usr/bin/env bash
# Offline test suite for scripts/bench-env.sh and scripts/bench-run.sh (T-9.2).
# Runs strictly with stub commands first on PATH under target/. Never touches
# real block devices, never runs real blkdiscard/mkfs/mount/umount/sudo.
set -euo pipefail

LC_ALL=C
export LC_ALL

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENV_SCRIPT="$ROOT/scripts/bench-env.sh"
RUN_SCRIPT="$ROOT/scripts/bench-run.sh"
H6_SCRIPT="$ROOT/scripts/bench-h6.sh"
SERVER_SCRIPT="$ROOT/scripts/bench-server.sh"

mkdir -p "$ROOT/target"
TMP="$(mktemp -d "$ROOT/target/bench-scripts-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

PASS_COUNT=0
FAIL_COUNT=0

pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "PASS: $1"
}

fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "FAIL: $1" >&2
}

assert_eq() {
    local name="$1" expected="$2" actual="$3"
    if [[ "$expected" == "$actual" ]]; then
        pass "$name"
    else
        fail "$name (expected '$expected', got '$actual')"
    fi
}

assert_contains() {
    local name="$1" needle="$2" haystack="$3"
    if [[ "$haystack" == *"$needle"* ]]; then
        pass "$name"
    else
        fail "$name (expected to contain '$needle')"
    fi
}

assert_not_contains() {
    local name="$1" needle="$2" haystack="$3"
    if [[ "$haystack" != *"$needle"* ]]; then
        pass "$name"
    else
        fail "$name (must NOT contain '$needle')"
    fi
}

# Build a clean fake stub environment under $TMP/$1.
make_stub_env() {
    local sub="$1"
    local d="$TMP/$sub"
    mkdir -p "$d/proc/self/ns" "$d/proc/1/ns" "$d/proc/1/fd" "$d/proc/1/map_files" "$d/sys/dev/block" "$d/sys/fs/cgroup" "$d/mnt"
    mkdir -p "$d/bin" "$d/proc/sys/kernel" "$d/sys/block/nvme0n1/device" \
        "$d/sys/block/nvme0n1/holders" "$d/sys/block/nvme0n1/nvme0n1p1/holders" \
        "$d/sys/devices/system/cpu/cpu0/cpufreq" "$d/dev" "$d/cg" "$d/log"

    # Sysfs and procfs topology for the isolated wipe entry point.
    mv "$d/sys/block/nvme0n1" "$d/sys/devices/nvme0n1"
    ln -s ../devices/nvme0n1 "$d/sys/block/nvme0n1"
    ln -s ../../devices/nvme0n1 "$d/sys/dev/block/259:0"
    ln -s ../../devices/nvme0n1/nvme0n1p1 "$d/sys/dev/block/259:1"
    printf '259:0\n' >"$d/sys/block/nvme0n1/dev"
    printf '259:1\n' >"$d/sys/block/nvme0n1/nvme0n1p1/dev"
    printf '1\n' >"$d/sys/block/nvme0n1/nvme0n1p1/partition"
    printf '100\n' >"$d/sys/block/nvme0n1/diskseq"
    : >"$d/proc/self/ns/mnt"
    ln "$d/proc/self/ns/mnt" "$d/proc/1/ns/mnt"
    printf '1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 0:2 / /tmp rw - tmpfs tmpfs rw\n' >"$d/proc/self/mountinfo"
    printf '0::/worker\n' >"$d/proc/self/cgroup"
    ln -s "$d/cg" "$d/sys/fs/cgroup/worker"

    # Fake /proc files
    cat >"$d/proc/cpuinfo" <<'EOF'
processor	: 0
physical id	: 0
core id		: 0
model name	: Stub CPU X1 3.0GHz
flags		: fpu hypervisor

processor	: 1
physical id	: 0
core id		: 1
model name	: Stub CPU X1 3.0GHz
flags		: fpu hypervisor

processor	: 2
physical id	: 0
core id		: 0
model name	: Stub CPU X1 3.0GHz
flags		: fpu hypervisor
EOF
    printf 'MemTotal:       8388608 kB\n' >"$d/proc/meminfo"
    printf '6.12.0-stub-generic\n' >"$d/proc/sys/kernel/osrelease"
    printf 'Linux version 6.12.0-stub (secretuser@secrethost) #1 SMP\n' >"$d/proc/version"
    cat >"$d/proc/swaps" <<'EOF'
Filename				Type		Size		Used		Priority
/dev/sda2                               partition	2097152		0		-2
EOF

    # Fake /sys files (including a secret serial file that must NEVER be read/emitted)
    printf 'StubSSD-990\n' >"$d/sys/block/nvme0n1/device/model"
    printf 'FW1.2.3\n' >"$d/sys/block/nvme0n1/device/firmware_rev"
    printf 'TOPSECRET-SERIAL-99999\n' >"$d/sys/block/nvme0n1/device/serial"
    printf 'performance\n' >"$d/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
    printf '0 0 0 0 0 0 1000 0 0 0 0\n' >"$d/sys/block/nvme0n1/stat"

    # Fake device placeholders (regular files; stub stat/lsblk classify them).
    : >"$d/dev/nvme0n1"
    : >"$d/dev/nvme0n1p1"
    : >"$d/dev/dm-0"

    # Safe recording stubs for destructive/privileged commands.
    local cmd
    for cmd in blkdiscard wipefs mkfs.ext4 mount umount sudo systemd-run; do
        cat >"$d/bin/$cmd" <<'STUB'
#!/bin/bash
set -eu
dir="$(cd -- "${0%/*}/.." && pwd)"
cmd="${0##*/}"
# A signature probe changes nothing: it is logged apart from destructive calls.
if [[ "$cmd" == wipefs && " $* " == *" --no-act "* ]]; then
    printf '%s\n' "$*" >>"$dir/log/probe.log"
    if [[ "${STUB_PROBE_FAIL:-0}" == 1 ]]; then
        echo "wipefs: error: probing failed" >&2
        exit 1
    fi
    # Pad the columns as util-linux does: each to its widest value, trailing
    # blanks included when a signature has no UUID.
    {
        if [[ -f "$dir/log/signatures" ]]; then /usr/bin/cat "$dir/log/signatures"; fi
        if [[ -f "$dir/log/disk_has_ext4" ]]; then
            uuid="$(/usr/bin/cat "$dir/log/disk_has_ext4")"
            printf 'ext4 0x438 %s\n' "${uuid:-0000-old}"
        fi
    } | /usr/bin/awk '{ row[NR] = $0; t[NR] = $1; o[NR] = $2; u[NR] = $3; n[NR] = NF
            if (length($1) > tw) tw = length($1); if (length($2) > ow) ow = length($2) }
        END { for (i = 1; i <= NR; i++)
            if (n[i] == 2 || n[i] == 3) printf "%-*s %-*s %s\n", tw, t[i], ow, o[i], u[i]; else print row[i] }'
    exit 0
fi
printf '%s %s\n' "$cmd" "$*" >>"$dir/log/invoked.log"
if [[ "${STUB_LOG_ENV:-0}" == 1 ]]; then
    /usr/bin/env >"$dir/log/${cmd}.env"
fi
case "$cmd" in
    systemd-run)
        for arg in "$@"; do
            if [[ "$arg" == MemoryMax=* ]]; then
                printf '%s\n' "${arg#MemoryMax=}" >"$dir/cg/memory.max"
            fi
        done
        printf '0\n' >"$dir/cg/memory.swap.max"
        : >"$dir/cg/cgroup.procs"
        for arg in "$@"; do
            if [[ "$arg" == --unit=* ]]; then
                printf '0::/%s.scope\n' "${arg#--unit=}" >"$dir/proc/self/cgroup"
                ln -sfn "$dir/cg" "$dir/sys/fs/cgroup/${arg#--unit=}.scope"
            fi
        done
        while [[ "$1" != -- ]]; do shift; done
        shift
        exec "$@" ;;
    mount)
        point="${!#}"
        point="${point//\\/\\134}"
        point="${point// /\\040}"
        printf '99 1 %s / %s rw - ext4 /dev/nvme0n1 rw\n' "${STUB_MOUNT_DEV:-259:0}" "$point" >>"$dir/proc/self/mountinfo"
        if [[ -n "${STUB_SIGNAL_IN_MOUNT:-}" ]]; then
            kill "-$STUB_SIGNAL_IN_MOUNT" "$PPID"
        fi ;;
    umount)
        if [[ "${STUB_UMOUNT_FAIL:-0}" == 1 ]]; then
            echo "umount: target is busy" >&2
            exit 1
        fi
        # Like the real one, fail while a recorded process still uses the mount.
        if [[ -f "$dir/log/holders" ]]; then
            while read -r holder; do
                if [[ -r "/proc/$holder/stat" ]] && ! grep -q ') [ZX] ' "/proc/$holder/stat"; then
                    echo "umount: target is busy" >&2
                    exit 1
                fi
            done <"$dir/log/holders"
        fi
        sed -i '/^99 /d' "$dir/proc/self/mountinfo" ;;
    wipefs)
        rm -f "$dir/log/disk_has_ext4" "$dir/log/signatures" ;;
    mkfs.ext4)
        if [[ -e "$dir/log/disk_has_ext4" && " $* " != *" -F "* ]]; then
            echo "mke2fs: contains a ext4 file system; refusing without -F" >&2
            exit 1
        fi
        printf 'uuid-%s\n' "$RANDOM" >"$dir/log/disk_has_ext4" ;;
    blkdiscard)
        if [[ "${STUB_NON_RZAT:-0}" != 1 ]]; then
            rm -f "$dir/log/disk_has_ext4" "$dir/log/signatures"
        fi
        if [[ -n "${STUB_PARTIAL_DISCARD:-}" ]]; then
            printf '%s\n' "$STUB_PARTIAL_DISCARD" >"$dir/log/signatures"
        fi
        if [[ -n "${STUB_SIGNAL_SECOND_DISCARD:-}" && "$(grep -c '^blkdiscard ' "$dir/log/invoked.log")" == 2 ]]; then
            kill "-$STUB_SIGNAL_SECOND_DISCARD" "$PPID"
        fi
        if [[ -n "${STUB_SIGNATURE_AFTER_DISCARD:-}" ]]; then
            printf '%s\n' "$STUB_SIGNATURE_AFTER_DISCARD" >"$dir/log/signatures"
        fi
        if [[ "${STUB_RETARGET_AFTER_DISCARD:-0}" == 1 ]]; then
            ln -sfn ./nvme1n1 "$dir/dev/by-id"
        fi
        if [[ "${STUB_REPLACE_NODE_AFTER_DISCARD:-0}" == 1 ]]; then
            mv -- "$dir/dev/nvme0n1" "$dir/dev/previous-node"
            : >"$dir/dev/nvme0n1"
        fi
        if [[ "${STUB_DISKSEQ_AFTER_DISCARD:-0}" == 1 ]]; then
            printf '101\n' >"$dir/sys/block/nvme0n1/diskseq"
        fi ;;
esac
STUB
        chmod +x "$d/bin/$cmd"
    done

    cat >"$d/bin/sync" <<'STUB'
#!/bin/bash
set -eu
dir="$(cd -- "${0%/*}/.." && pwd)"
printf 'sync %s\n' "$*" >>"$dir/log/sync.log"
if [[ -f "$dir/log/dirty_sectors" ]]; then
    dirty="$(cat "$dir/log/dirty_sectors")"
    if [[ "$dirty" =~ ^[0-9]+$ ]] && ((dirty > 0)); then
        cur="$(awk '{ print $7 }' "$dir/sys/block/nvme0n1/stat")"
        printf '0 0 0 0 0 0 %s 0 0 0 0\n' "$((cur + dirty))" >"$dir/sys/block/nvme0n1/stat"
        printf '0\n' >"$dir/log/dirty_sectors"
    fi
fi
STUB
    chmod +x "$d/bin/sync"

    ln -s /usr/bin/setsid "$d/bin/setsid"
    ln -s /usr/bin/sleep "$d/bin/sleep"
    ln -s /usr/bin/rm "$d/bin/rm"
    ln -s /usr/bin/mv "$d/bin/mv"
    ln -s /usr/bin/mkfifo "$d/bin/mkfifo"

    cat >"$d/bin/python3" <<'STUB'
#!/bin/bash
if [[ "$*" == *"signature-read-check"* ]]; then
    [[ "${STUB_READ_FAIL:-0}" == 1 ]] && exit 1
    exit 0
fi
if [[ "$*" == *"O_EXCL"* ]]; then
    [[ "${STUB_OEXCL_BUSY:-0}" == 1 ]] && exit 1
    exit 0
fi
if [[ "$*" == *"workload-supervisor"* && -n "${STUB_EMPTY_CGROUP:-}" ]]; then
    if [[ -s "$STUB_EMPTY_CGROUP" ]]; then
        echo "stub supervisor: stale cgroup membership" >&2
        exit 1
    fi
fi
exec /usr/bin/python3 "$@"
STUB
    chmod +x "$d/bin/python3"

    cat >"$d/bin/stat" <<'STUB'
#!/bin/bash
arg="${!#}"
case "${1:-} ${2:-}" in
    '-fc %T')
        case "$arg" in
            */proc) echo proc ;;
            */sys) echo sysfs ;;
            */cg|*/sys/fs/cgroup) echo "${STUB_CGROUP_TYPE:-cgroup2fs}" ;;
            *) exit 1 ;;
        esac ;;
    '-Lc %F:%Hr:%Lr')
        case "$arg" in
            */proc/*/fd/*|*/dev/nvme0n1) echo "${STUB_STAT_TYPE:-block special file}:259:0" ;;
            */dev/nvme0n1p1) echo 'block special file:259:1' ;;
            */dev/nvme1n1) echo 'block special file:259:9' ;;
            *) exit 1 ;;
        esac ;;
    '-Lc %Hd:%Ld %F:%Hr:%Lr')
        shift 2
        if [[ "${1:-}" == -- ]]; then shift; fi
        rc=0
        for arg in "$@"; do
            if [[ ( "$arg" == */proc/*/fd/* || "$arg" == */proc/*/map_files/* ) && -L "$arg" ]]; then
                arg="$(/usr/bin/readlink -- "$arg")"
            fi
            case "$arg" in
                /dev/sda2) echo '0:9 block special file:8:2' ;;
                /dev/nvme0n1|*/dev/nvme0n1) echo '0:9 block special file:259:0' ;;
                /dev/nvme0n1p1|*/dev/nvme0n1p1) echo '0:9 block special file:259:1' ;;
                /dev/dm-0|*/dev/dm-0) echo '0:9 block special file:253:0' ;;
                */swapfile|*/loopfile) echo '259:1 regular file:0:0' ;;
                */char_same_id) echo '0:9 character special file:259:0' ;;
                */benign*) echo '8:1 regular file:0:0' ;;
                *) rc=1 ;;
            esac
        done
        exit "$rc" ;;
    '-Lc %d:%i')
        case "$arg" in
            */proc/*/fd/*) echo '17:100' ;;
            */dev/nvme0n1)
                if [[ -e "${arg%/*}/previous-node" ]]; then echo '17:101'; else echo '17:100'; fi ;;
            */dev/nvme0n1p1) echo '17:102' ;;
            *) exit 1 ;;
        esac ;;
    *) exec /usr/bin/stat "$@" ;;
esac
STUB
    chmod +x "$d/bin/stat"

    cat >"$d/bin/cat" <<'STUB'
#!/bin/bash
if [[ "${1:-}" == -- && "${2:-}" == "${0%/bin/cat}/cg/cgroup.procs" ]]; then
    if [[ "${STUB_CGROUP_BUSY:-0}" == 1 ]]; then
        echo 42
    else
        # The real kernel removes departed members between runs.
        : >"$2"
    fi
    exit 0
fi
exec /usr/bin/cat "$@"
STUB
    chmod +x "$d/bin/cat"
    ln -s /usr/bin/ls "$d/bin/ls"

    # Default stub lsblk: clean unmounted whole disk nvme0n1 with partition nvme0n1p1
    cat >"$d/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
if [[ "${STUB_LSBLK_FAIL:-0}" == "1" ]]; then
    exit 1
fi
args="$*"
if [[ "$args" == *"TYPE,MAJ:MIN"* ]]; then
    if [[ "$args" == */nvme0n1p1 ]]; then echo 'part 259:1'; else echo 'disk 259:0'; fi
elif [[ "$args" == *"-o MODEL"* ]]; then
    printf 'StubSSD-990\n'
elif [[ "$args" == *"-o REV"* ]]; then
    printf 'FW1.2.3\n'
elif [[ "$args" == *"-o PKNAME"* ]]; then
    printf '%s\n' "${STUB_LSBLK_PKNAME:-}"
fi
exit 0
EOF
    chmod +x "$d/bin/lsblk"

    # Default stub findmnt
    cat >"$d/bin/findmnt" <<'EOF'
#!/usr/bin/env bash
args="$*"
if [[ "$args" == *"-o MAJ:MIN"* ]]; then
    printf '%s\n' "${STUB_FINDMNT_MAJMIN:-0:2}"
elif [[ "$args" == *"-T "* ]]; then
    printf '%s\n' "${STUB_FINDMNT_TARGET:-tmpfs tmpfs rw,nosuid}"
elif [[ "$args" == *"-S "* ]]; then
    exit 1
fi
exit 0
EOF
    chmod +x "$d/bin/findmnt"

    # Default stub systemd-detect-virt
    cat >"$d/bin/systemd-detect-virt" <<'EOF'
#!/usr/bin/env bash
if [[ -n "${STUB_VIRT:-}" ]]; then
    printf '%s\n' "$STUB_VIRT"
    [[ "$STUB_VIRT" == "none" ]] && exit 1
    exit 0
fi
printf 'kvm\n'
exit 0
EOF
    chmod +x "$d/bin/systemd-detect-virt"

    # Stub readlink that leaves fake /dev/* paths untouched so tests don't depend on real /dev
    cat >"$d/bin/readlink" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "-f" ]]; then
    shift
    [[ "${1:-}" == "--" ]] && shift
    printf '%s\n' "$1"
    exit 0
fi
exec /usr/bin/readlink "$@"
EOF
    chmod +x "$d/bin/readlink"

    # The installed script has no switch to enable fake roots or destructive tools.
    # Compile those paths into a private copy. Every destructive entry is a stub.
    python3 - "$RUN_SCRIPT" "$d" <<'PYTEST'
from pathlib import Path
from shlex import quote
import sys

source, fixture = map(Path, sys.argv[1:])
script = source.read_text()
for old, new in {
    "readonly SAFE_BIN=/usr/bin SAFE_SBIN=/usr/sbin":
        f"readonly SAFE_BIN={quote(str(fixture / 'bin'))} SAFE_SBIN={quote(str(fixture / 'bin'))}",
    "readonly LIVE_PROC_ROOT=/proc LIVE_SYS_ROOT=/sys":
        f"readonly LIVE_PROC_ROOT={quote(str(fixture / 'proc'))} LIVE_SYS_ROOT={quote(str(fixture / 'sys'))}",
    'exec -c "$@"': 'exec "$@"',
    # A regular file cannot give the kernel guarantee that a listed PID is
    # still ours. Confirm ancestry before sending a signal via a pidfd.
    "            signal.pidfd_send_signal(handle, number)": """            ancestor = pid
            while ancestor > 1 and ancestor != me:
                info = stat(ancestor)
                ancestor = info[1] if info is not None else 0
            if ancestor == me:
                signal.pidfd_send_signal(handle, number)""",
}.items():
    assert script.count(old) == 1, old
    script = script.replace(old, new)
runnable = fixture / "bench-run"
runnable.write_text(script)
runnable.chmod(0o700)
PYTEST

    cat >"$d/bench-env.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[[ "$3" == --out ]]
printf '{"target":{"argument":"%s","path":"%s"},"systems":{"rocksdb":"11.14.0"}}\n' "$1" "$2" >"$4"
STUB
    chmod +x "$d/bench-env.sh"
    ln -sf /usr/bin/env "$d/bin/env"

    printf '%s' "$d"
}

remove_stub_partitions() {
    rm -rf "$1/sys/devices/nvme0n1/nvme0n1p1" "$1/sys/dev/block/259:1"
}

assert_no_destructive_invoked() {
    local name="$1" d="$2"
    if [[ ! -s "$d/log/invoked.log" ]]; then
        pass "$name (no destructive stub invoked)"
    else
        fail "$name (unexpected stub invoked: $(cat "$d/log/invoked.log"))"
    fi
}

echo "=== syntax checks ==="
for s in "$ENV_SCRIPT" "$RUN_SCRIPT" "$H6_SCRIPT" "$SERVER_SCRIPT" "$ROOT/scripts/tests/bench-scripts.sh"; do
    if bash -n "$s"; then
        pass "bash -n $(basename "$s")"
    else
        fail "bash -n $(basename "$s")"
    fi
done
if command -v shellcheck >/dev/null 2>&1; then
    for s in "$ENV_SCRIPT" "$RUN_SCRIPT" "$H6_SCRIPT" "$SERVER_SCRIPT" "$ROOT/scripts/tests/bench-scripts.sh"; do
        if shellcheck "$s"; then
            pass "shellcheck $(basename "$s")"
        else
            fail "shellcheck $(basename "$s")"
        fi
    done
else
    echo "SKIP: shellcheck not installed"
fi

echo "=== bench-env.sh tests ==="
E="$(make_stub_env env1)"
ENV_JSON="$(
    USER="zz_secret_user_zz" LOGNAME="zz_secret_user_zz" HOSTNAME="zz_secret_host_zz" \
    PATH="$E/bin:$PATH" BENCH_PROC_ROOT="$E/proc" BENCH_SYS_ROOT="$E/sys" \
        "$ENV_SCRIPT" --device /dev/nvme0n1 \
        "goodsys=echo stubdb 1.2.3" \
        "badsys=false" \
        "missingsys=no_such_bench_cmd_xyz"
)"
python3 - "$ENV_JSON" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["schema_version"] == 1
assert d["cpu"]["model"] == "Stub CPU X1 3.0GHz", d["cpu"]
assert d["cpu"]["logical_cores"] == 3, d["cpu"]
assert d["cpu"]["physical_cores"] == 2, d["cpu"]
assert d["cpu"]["frequency_governor"] == "performance", d["cpu"]
assert d["ram"]["total_bytes"] == 8388608 * 1024, d["ram"]
assert d["virtualization"]["is_wsl"] is False, d["virtualization"]
assert d["virtualization"]["is_vm"] is True and d["virtualization"]["vm_type"] == "kvm", d["virtualization"]
assert d["target"]["device"] == "nvme0n1", d["target"]
assert d["target"]["ssd_model"] == "StubSSD-990", d["target"]
assert d["target"]["ssd_firmware"] == "FW1.2.3", d["target"]
assert d["target"]["filesystem"] is None and "target.filesystem" in d["reasons"], d["reasons"]
assert d["git"]["commit"] and len(d["git"]["commit"]) == 40, d["git"]
assert isinstance(d["git"]["dirty"], bool), d["git"]
assert d["systems"]["goodsys"] == "1.2.3", d["systems"]
assert d["systems"]["badsys"] is None and "systems.badsys" in d["reasons"], d["reasons"]
assert d["systems"]["missingsys"] is None and "systems.missingsys" in d["reasons"], d["reasons"]
print("ENV_JSON_OK")
PY
pass "bench-env.sh JSON schema, values, null+reasons, system versions"

# Privacy checks: no hostname, username, secret serial, raw /proc/version user@host
assert_not_contains "bench-env no serial" "TOPSECRET-SERIAL-99999" "$ENV_JSON"
assert_not_contains "bench-env no raw proc/version user" "secretuser" "$ENV_JSON"
assert_not_contains "bench-env no raw proc/version host" "secrethost" "$ENV_JSON"
assert_not_contains "bench-env no env username" "zz_secret_user_zz" "$ENV_JSON"
assert_not_contains "bench-env no env hostname" "zz_secret_host_zz" "$ENV_JSON"
assert_not_contains "bench-env no real hostname" "$(uname -n)" "$ENV_JSON"
REAL_USER="$(id -un)"
if ((${#REAL_USER} >= 3)); then
    assert_not_contains "bench-env no real username" "$REAL_USER" "$ENV_JSON"
fi

# WSL2 detection and missing governor/model
E2="$(make_stub_env env2)"
printf '6.18.58.1-microsoft-standard-WSL2\n' >"$E2/proc/sys/kernel/osrelease"
printf 'Linux version 6.18.58.1-microsoft-standard-WSL2 (builder@box) #1 SMP\n' >"$E2/proc/version"
rm -f "$E2/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
ENV_JSON2="$(
    PATH="$E2/bin:$PATH" BENCH_PROC_ROOT="$E2/proc" BENCH_SYS_ROOT="$E2/sys" STUB_VIRT="none" \
        "$ENV_SCRIPT" --path "$E2/dev"
)"
python3 - "$ENV_JSON2" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["virtualization"]["is_wsl"] is True and d["virtualization"]["wsl_version"] == 2, d["virtualization"]
assert d["virtualization"]["is_vm"] is True, d["virtualization"]
assert d["cpu"]["frequency_governor"] is None and "cpu.frequency_governor" in d["reasons"], d["reasons"]
assert d["target"]["filesystem"] == "tmpfs", d["target"]
assert d["target"]["ssd_model"] is None and "target.ssd_model" in d["reasons"], d["reasons"]
print("ENV_WSL_OK")
PY
pass "bench-env.sh WSL2 detection, missing governor, tmpfs path"

# Bind-mount/btrfs suffix in findmnt output must be stripped (never leak path suffix).
E3="$(make_stub_env env3)"
ENV_JSON3="$(
    PATH="$E3/bin:$PATH" BENCH_PROC_ROOT="$E3/proc" BENCH_SYS_ROOT="$E3/sys" \
        STUB_FINDMNT_TARGET='/dev/nvme0n1[/home/secretuser/wt/sub] ext4 rw,noatime' \
        "$ENV_SCRIPT" --path "$E3/dev"
)"
python3 - "$ENV_JSON3" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["target"]["device"] == "nvme0n1", d["target"]
assert d["target"]["ssd_model"] == "StubSSD-990", d["target"]
assert d["target"]["filesystem"] == "ext4", d["target"]
assert d["target"]["mount_options"] == "rw,noatime", d["target"]
print("ENV_BIND_OK")
PY
assert_not_contains "bench-env bind mount no path leak" "secretuser" "$ENV_JSON3"
pass "bench-env.sh strips bind-mount [...] suffix cleanly"

# Bad arguments to bench-env.sh
if "$ENV_SCRIPT" --bogus >/dev/null 2>&1; then
    fail "bench-env bad flag should exit non-zero"
else
    assert_eq "bench-env bad flag exit 2" "2" "$?"
fi
if "$ENV_SCRIPT" --path /a --device /dev/b >/dev/null 2>&1; then
    fail "bench-env both path and device should fail"
else
    assert_eq "bench-env both path+device exit 2" "2" "$?"
fi
if "$ENV_SCRIPT" "bad name=echo hi" >/dev/null 2>&1; then
    fail "bench-env invalid system name should fail"
else
    assert_eq "bench-env invalid system name exit 2" "2" "$?"
fi

echo "=== bench-run.sh unit tests (source helpers) ==="
# shellcheck source=scripts/bench-run.sh
source "$RUN_SCRIPT"

# Stable window logic (STABLE_WINDOW_COUNT=3, STABLE_SPREAD_PCT=5)
if is_stable_window 100 101 102; then pass "stable window 100/101/102"; else fail "stable window 100/101/102"; fi
if is_stable_window 97.5 100 102.5; then pass "stable window exact 5.0% boundary"; else fail "stable window exact 5.0% boundary"; fi
if is_stable_window 97 100 103; then fail "unstable window 97/100/103 should fail"; else pass "unstable window 97/100/103 rejected"; fi
if is_stable_window 100 104 108; then fail "monotonic drift 100/104/108 should fail"; else pass "monotonic drift 100/104/108 rejected"; fi
if is_stable_window 0 0 0; then fail "zero throughput should fail"; else pass "zero throughput rejected"; fi
if is_stable_window 100 100; then fail "wrong window count (2) should fail"; else pass "wrong window count (2) rejected"; fi
if is_stable_window -10 -10 -10; then fail "negative throughput should fail"; else pass "negative throughput rejected"; fi

# Median and range
assert_eq "stats odd unsorted" "110 100 120 20" "$(compute_stats 120 100 110)"
assert_eq "stats even unsorted" "115 100 130 30" "$(compute_stats 100 130 110 120)"
assert_eq "stats decimals" "11.25 10.5 12 1.5" "$(compute_stats 10.5 12.0 11.25)"

# Drive counter bytes written (normal, zero, backwards, 32-bit wrap, large delta)
assert_eq "sector_delta normal" "51200" "$(sector_delta_bytes 1000 1100)"
assert_eq "sector_delta zero" "0" "$(sector_delta_bytes 1000 1000)"
if sector_delta_bytes 2000 1500 >/dev/null 2>&1; then
    fail "sector_delta backwards should fail"
else
    pass "sector_delta backwards rejected"
fi
if sector_delta_bytes 4294967290 10 >/dev/null 2>&1; then
    fail "sector_delta 32-bit wrap should fail"
else
    pass "sector_delta 32-bit wrap rejected"
fi
# 20 GiB written in sectors = 41943040 sectors -> 21474836480 bytes
assert_eq "sector_delta large 20GiB" "21474836480" "$(sector_delta_bytes 100 41943140)"

echo "=== bench-run.sh argument validation & dry-run ==="
R="$(make_stub_env run_args)"
BASE_ARGS=(--name testcfg --drive /dev/nvme0n1 --mem-limit 1G --load-cmd "echo load" --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100")

# Missing required arg
if "$RUN_SCRIPT" --name x >/dev/null 2>&1; then
    fail "missing required args should fail"
else
    assert_eq "missing required args exit 2" "2" "$?"
fi
# runs < 3
if "$RUN_SCRIPT" "${BASE_ARGS[@]}" --runs 2 >/dev/null 2>&1; then
    fail "runs < 3 should fail"
else
    assert_eq "runs < 3 exit 2" "2" "$?"
fi
# cgroup-mode dir without cgroup-dir
if "$RUN_SCRIPT" "${BASE_ARGS[@]}" --cgroup-mode dir >/dev/null 2>&1; then
    fail "cgroup-mode dir without dir should fail"
else
    assert_eq "cgroup-mode dir without dir exit 2" "2" "$?"
fi
# invalid mem-limit
if "$RUN_SCRIPT" --name x --drive /dev/nvme0n1 --mem-limit bogus --load-cmd a --warmup-cmd b --measure-cmd c >/dev/null 2>&1; then
    fail "invalid mem-limit should fail"
else
    assert_eq "invalid mem-limit exit 2" "2" "$?"
fi

# Default is dry-run (no --execute, no --dry-run)
DRY_OUT="$(
    PATH="$R/bin:$PATH" BENCH_PROC_ROOT="$R/proc" BENCH_SYS_ROOT="$R/sys" \
        "$RUN_SCRIPT" "${BASE_ARGS[@]}" --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1 --mount-point "$R/mnt" --out-dir "$R/out"
)"
assert_contains "default dry-run banner" "# dry-run: no commands will be executed" "$DRY_OUT"
assert_contains "default dry-run prints blkdiscard" "blkdiscard -- /dev/nvme0n1" "$DRY_OUT"
assert_contains "default dry-run prints systemd-run MemoryMax" "MemoryMax=1073741824" "$DRY_OUT"
assert_no_destructive_invoked "default dry-run" "$R"

echo "=== bench-run.sh wipe safety refusals ==="
REF="$(make_stub_env refusal)"
DEV="$REF/dev/nvme0n1"
REF_ARGS=(--name refusal --drive "$DEV" --mem-limit 1G --out-dir "$REF/out"
    --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100"
    --execute --mount-point "$REF/mnt" --cgroup-mode dir --cgroup-dir "$REF/cg")
: >"$REF/cg/memory.max"
: >"$REF/cg/memory.swap.max"
: >"$REF/cg/cgroup.procs"
run_refusal_test() {
    local label="$1" expected="$2" err
    shift 2
    if err="$(PATH="$REF/bin:$PATH" "$REF/bench-run" "${REF_ARGS[@]}" "$@" 2>&1)"; then
        fail "refusal[$label] unexpectedly succeeded"
    else
        assert_contains "refusal[$label] message" "$expected" "$err"
    fi
    assert_no_destructive_invoked "refusal[$label]" "$REF"
}

CONFIRMED=(--wipe "$DEV" --i-know-this-erases "$DEV")
run_refusal_test missing_confirm "missing --i-know-this-erases" --wipe "$DEV"
run_refusal_test mismatch_confirm "does not match --wipe" --wipe "$DEV" --i-know-this-erases "$REF/dev/nvme1n1"
STUB_STAT_TYPE="regular file" run_refusal_test not_block_dev "not a block device" "${CONFIRMED[@]}"
PART="$REF/dev/nvme0n1p1"
run_refusal_test is_partition "not a whole block device" --wipe "$PART" --i-know-this-erases "$PART"
STUB_LSBLK_FAIL=1 run_refusal_test lsblk_fail "lsblk failed" "${CONFIRMED[@]}"

reset_mountinfo() {
    printf '1 0 8:1 / / rw - ext4 /dev/sda1 rw\n' >"$REF/proc/self/mountinfo"
}
for id in 259:0 259:1 253:0; do
    if [[ "$id" == 253:0 ]]; then
        mkdir -p "$REF/sys/devices/dm-0/holders"
        printf '253:0\n' >"$REF/sys/devices/dm-0/dev"
        ln -s "$REF/sys/devices/dm-0" "$REF/sys/block/nvme0n1/nvme0n1p1/holders/dm-0"
    fi
    reset_mountinfo
    printf '2 1 %s / /mnt/with\\040spaces rw - ext4 /dev/by-alias rw\n' "$id" >>"$REF/proc/self/mountinfo"
    run_refusal_test "mount $id" "is mounted" "${CONFIRMED[@]}"
    printf '1 0 %s / / rw - ext4 /dev/by-alias rw\n' "$id" >"$REF/proc/self/mountinfo"
    run_refusal_test "root $id" "root filesystem" "${CONFIRMED[@]}"
done
reset_mountinfo

mkdir -p "$REF/proc/82/task/82/ns"
ln -s 'mnt:[404]' "$REF/proc/82/task/82/ns/mnt"
printf '1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 259:1 / /external rw - ext4 /dev/alias rw\n' >"$REF/proc/82/task/82/mountinfo"
run_refusal_test other_namespace "is mounted" "${CONFIRMED[@]}"
rm "$REF/proc/82/task/82/mountinfo"
run_refusal_test unreadable_namespace "cannot read mountinfo of task" "${CONFIRMED[@]}"
rm -r "$REF/proc/82"
mkdir -p "$REF/proc/2/task/2/ns"
printf '2 (kthreadd) S 0 0 0 0 -1 2097152 0 0\n' >"$REF/proc/2/task/2/stat"
mv "$REF/proc/swaps" "$REF/hidden-swaps"
run_refusal_test kernel_thread "cannot read swaps" "${CONFIRMED[@]}"
mv "$REF/hidden-swaps" "$REF/proc/swaps"
rm -r "$REF/proc/2"


reset_swaps() {
    printf 'Filename Type Size Used Priority\n' >"$REF/proc/swaps"
}
for swap in /dev/nvme0n1 /dev/nvme0n1p1 /dev/dm-0; do
    reset_swaps
    printf '%s partition 1024 0 -2\n' "$swap" >>"$REF/proc/swaps"
    run_refusal_test "swap $swap" "active swap" "${CONFIRMED[@]}"
done
reset_swaps
printf '%s file 1024 0 -2\n' "$REF/swapfile" >>"$REF/proc/swaps"
run_refusal_test swapfile "active swap" "${CONFIRMED[@]}"
reset_swaps
printf '/dev/missing partition 1024 0 -2\n' >>"$REF/proc/swaps"
run_refusal_test missing_swap_identity "cannot identify active swap" "${CONFIRMED[@]}"
reset_swaps

rm -- "$REF/sys/block/nvme0n1/nvme0n1p1/holders/dm-0"
for holder in dm-0 md0; do
    mkdir -p "$REF/sys/devices/$holder/holders"
    printf '253:0\n' >"$REF/sys/devices/$holder/dev"
    ln -s "$REF/sys/devices/$holder" "$REF/sys/block/nvme0n1/nvme0n1p1/holders/$holder"
    run_refusal_test "idle holder $holder" "active holder" "${CONFIRMED[@]}" --prepare-mode blkdiscard
    rm -- "$REF/sys/block/nvme0n1/nvme0n1p1/holders/$holder"
    : >"$REF/log/invoked.log"
done

mkdir -p "$REF/sys/block/loop0/loop"
printf '%s\n' "$REF/loopfile" >"$REF/sys/block/loop0/loop/backing_file"
run_refusal_test loop_backing "loop0 uses a device in the wipe tree" "${CONFIRMED[@]}"
rm -r "$REF/sys/block/loop0"
mv "$REF/sys/block/nvme0n1/nvme0n1p1/holders" "$REF/hidden-holders"
run_refusal_test missing_holders "cannot read holders" "${CONFIRMED[@]}"
mv "$REF/hidden-holders" "$REF/sys/block/nvme0n1/nvme0n1p1/holders"

: >"$REF/proc/self/mountinfo"
run_refusal_test empty_mountinfo "malformed mountinfo" "${CONFIRMED[@]}"
reset_mountinfo
mv "$REF/proc/self/mountinfo" "$REF/hidden-mountinfo"
run_refusal_test missing_mountinfo "cannot read mountinfo" "${CONFIRMED[@]}"
mv "$REF/hidden-mountinfo" "$REF/proc/self/mountinfo"

run_refusal_test external_journal "unsupported mkfs option" "${CONFIRMED[@]}" --mkfs-opts "-J device=/dev/sda"
run_refusal_test force_wipe "unsupported mkfs option" "${CONFIRMED[@]}" --mkfs-opts "-F"
run_refusal_test mount_option "unsupported mount options" "${CONFIRMED[@]}" --mount-opts bind
STUB_CGROUP_TYPE=tmpfs run_refusal_test cgroup_v1 "cgroup v2 is required" "${CONFIRMED[@]}"

# Finding 1 (Blocker 1): whole disk with any unmounted partition is refused in every wipe mode.
for pmode in blkdiscard mkfs both; do
    run_refusal_test "partitioned_whole_disk_$pmode" "partition" "${CONFIRMED[@]}" --prepare-mode "$pmode"
done

# Remove stub partition before tests that expect open_wipe_device to succeed and reach blkdiscard.
remove_stub_partitions "$REF"

# Finding 3 (Blocker 3): open file descriptors in /proc/*/fd and O_EXCL check.
mkdir -p "$REF/proc/77/fd"
ln -s "$REF/dev/nvme0n1" "$REF/proc/77/fd/3"
run_refusal_test open_fd_whole_disk "holds a device in the wipe tree open" "${CONFIRMED[@]}"
rm -rf "$REF/proc/77"

mkdir -p "$REF/proc/78/fd"
chmod 000 "$REF/proc/78/fd"
run_refusal_test open_fd_unreadable_proc "cannot inspect open file descriptors" "${CONFIRMED[@]}"
chmod 700 "$REF/proc/78/fd"
rm -rf "$REF/proc/78"

STUB_OEXCL_BUSY=1 run_refusal_test o_excl_busy "O_EXCL" "${CONFIRMED[@]}"

# Finding 9b (Should Fix 9): non-empty mount point is refused.
: >"$REF/mnt/existing-file"
run_refusal_test non_empty_mount_point "mount point is not empty" "${CONFIRMED[@]}"
rm -f "$REF/mnt/existing-file"

# Finding 10c (Should Fix 10): additional safety refusal coverage.
printf '2 1 0:40 / /btrfs-mnt rw - btrfs /dev/nvme0n1 rw\n' >>"$REF/proc/self/mountinfo"
run_refusal_test btrfs_missing_sysfs "cannot read Btrfs mount membership" "${CONFIRMED[@]}"
mkdir -p "$REF/sys/fs/btrfs/uuid1/devices"
ln -s "$REF/sys/devices/nvme0n1" "$REF/sys/fs/btrfs/uuid1/devices/nvme0n1"
run_refusal_test btrfs_mounted_member "mounted Btrfs filesystem" "${CONFIRMED[@]}"
rm -rf "$REF/sys/fs/btrfs"
reset_mountinfo

printf '2 1 0:55 / /unknown-mnt rw - fuse.unknown src rw\n' >>"$REF/proc/self/mountinfo"
run_refusal_test unknown_anon_mount "cannot establish backing devices for fuse.unknown" "${CONFIRMED[@]}"
reset_mountinfo

: >"$REF/dev/nvme1n1"
run_refusal_test drive_wipe_mismatch "--drive and --wipe identify different devices" \
    --drive "$REF/dev/nvme1n1" "${CONFIRMED[@]}"

rm -f "$REF/proc/1/ns/mnt"
: >"$REF/proc/1/ns/mnt"
run_refusal_test pid1_ns_mismatch "same mount namespace as PID 1" "${CONFIRMED[@]}"
rm -f "$REF/proc/1/ns/mnt"
ln "$REF/proc/self/ns/mnt" "$REF/proc/1/ns/mnt"

printf '3 1 8:2 / %s rw - ext4 /dev/sda2 rw\n' "$REF/mnt" >>"$REF/proc/self/mountinfo"
run_refusal_test mount_point_already_mounted "mount point is already mounted" "${CONFIRMED[@]}"
reset_mountinfo

ln -s ./nvme0n1 "$REF/dev/by-id"
ALIAS="$REF/dev/by-id"
rc=0
err="$(PATH="$REF/bin:$PATH" STUB_RETARGET_AFTER_DISCARD=1 "$REF/bench-run" "${REF_ARGS[@]}" \
    --wipe "$ALIAS" --i-know-this-erases "$ALIAS" 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "retarget refused between tools" "wipe path changed" "$err" || fail "retarget unexpectedly succeeded"
assert_contains "discard used a descriptor" "$REF/proc/" "$(cat "$REF/log/invoked.log")"
assert_not_contains "no mkfs after retarget" "mkfs.ext4" "$(cat "$REF/log/invoked.log")"

: >"$REF/log/invoked.log"
rc=0
err="$(PATH="$REF/bin:$PATH" STUB_REPLACE_NODE_AFTER_DISCARD=1 "$REF/bench-run" "${REF_ARGS[@]}" \
    "${CONFIRMED[@]}" 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "replacement at same device number refused" "wipe device node changed" "$err" ||
    fail "device node replacement unexpectedly succeeded"
assert_not_contains "no mkfs after node replacement" "mkfs.ext4" "$(cat "$REF/log/invoked.log")"
rm -f "$REF/dev/previous-node"

: >"$REF/log/invoked.log"
printf '100\n' >"$REF/sys/block/nvme0n1/diskseq"
rc=0
err="$(PATH="$REF/bin:$PATH" STUB_DISKSEQ_AFTER_DISCARD=1 "$REF/bench-run" "${REF_ARGS[@]}" \
    "${CONFIRMED[@]}" 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "diskseq change refused between tools" "disk sequence number changed" "$err" ||
    fail "diskseq change unexpectedly succeeded"
assert_not_contains "no mkfs after diskseq change" "mkfs.ext4" "$(cat "$REF/log/invoked.log")"
assert_not_contains "no wipefs after diskseq change" "wipefs" "$(cat "$REF/log/invoked.log")"
printf '100\n' >"$REF/sys/block/nvme0n1/diskseq"

echo "=== bench-run.sh end-to-end execute with stubs ==="
EX="$(make_stub_env 'exec ok [disk]')"
remove_stub_partitions "$EX"
ln -s nvme0n1 "$EX/dev/by-id [SSD]"
mkdir -- "$EX/shadow"
for tool in blkdiscard wipefs mkfs.ext4 mount umount; do
    printf '#!/bin/bash\nprintf "unexpected PATH lookup\\n" >>%q\nexit 99\n' \
        "$EX/log/path-spoof" >"$EX/shadow/$tool"
    chmod +x "$EX/shadow/$tool"
done
# Fake cgroup v2 directory mode files
printf 'max\n' >"$EX/cg/memory.max"
printf 'max\n' >"$EX/cg/memory.swap.max"
printf '0\n' >"$EX/cg/memory.current"
: >"$EX/cg/memory.reclaim"
: >"$EX/cg/cgroup.procs"

# Counter file for warmup ramp-up and per-run measurement values
printf '0\n' >"$EX/log/warm_idx"
printf '0\n' >"$EX/log/meas_idx"

WARM_CMD="idx=\$(cat '$EX/log/warm_idx'); idx=\$((idx+1)); echo \$idx >'$EX/log/warm_idx'; vals=(0 100 140 180 198 200 202 100 101 102 100 100 100); echo ops_per_s=\${vals[\$idx]}"
MEAS_CMD="idx=\$(cat '$EX/log/meas_idx'); idx=\$((idx+1)); echo \$idx >'$EX/log/meas_idx'; vals=(0 1200 1000 1100); svals=(0 1100 1300 1450); echo \"0 0 0 0 0 0 \${svals[\$idx]} 0 0 0 0\" >'$EX/sys/block/nvme0n1/stat'; echo ops_per_s=\${vals[\$idx]}"

# Reset stat to 1000 before each load using load-cmd; capture active cgroup settings during run
LOAD_CMD="cat '$EX/cg/memory.max' >'$EX/log/during_mem_max'; cat '$EX/cg/memory.swap.max' >'$EX/log/during_swap_max'; echo '0 0 0 0 0 0 1000 0 0 0 0' >'$EX/sys/block/nvme0n1/stat'; echo loaded"

EXEC_OUT="$(
    PATH="$EX/shadow:$EX/bin:$PATH" \
        "$EX/bench-run" \
        --name e2e \
        --drive "$EX/dev/nvme0n1" \
        --mem-limit 2G \
        --cgroup-mode dir \
        --cgroup-dir "$EX/cg" \
        --runs 3 \
        --wipe "$EX/dev/by-id [SSD]" \
        --i-know-this-erases "$EX/dev/by-id [SSD]" \
        --mount-point "$EX/mnt" \
        --out-dir "$EX/out" \
        --load-cmd "$LOAD_CMD" \
        --warmup-cmd "$WARM_CMD" \
        --measure-cmd "$MEAS_CMD" \
        --execute
)"
assert_contains "e2e stabilized at window 6" "warm-up stabilized at window 6" "$EXEC_OUT"
assert_eq "e2e cgroup memory.max written" "2147483648" "$(cat "$EX/log/during_mem_max")"
assert_eq "e2e cgroup memory.swap.max written" "0" "$(cat "$EX/log/during_swap_max")"
assert_eq "e2e cleanup restores memory.max" "max" "$(cat "$EX/cg/memory.max")"
assert_eq "e2e cleanup restores memory.swap.max" "max" "$(cat "$EX/cg/memory.swap.max")"
assert_not_contains "e2e cleanup unmounts prepared mount" "$EX/mnt" "$(cat "$EX/proc/self/mountinfo")"
assert_contains "e2e wipe ran blkdiscard" "blkdiscard -- $EX/proc/" "$(cat "$EX/log/invoked.log")"
assert_contains "e2e wipe ran mkfs.ext4" "mkfs.ext4 -E lazy_itable_init=0,lazy_journal_init=0 -- $EX/proc/" "$(cat "$EX/log/invoked.log")"
assert_contains "e2e wipe ran mount" "mount -i -c -t ext4 -o noatime -- $EX/proc/" "$(cat "$EX/log/invoked.log")"
assert_contains "e2e umount between runs" "umount -i -c -- $EX/mnt" "$(cat "$EX/log/invoked.log")"
[[ ! -e "$EX/log/path-spoof" ]] && pass "wipe tools ignore PATH" || fail "wipe tools ignore PATH"

python3 - "$EX/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    d = json.load(f)
assert d["status"] == "ok" and d["preparation"] == "both", d
assert d["ops_per_s"]["runs"] == [1200, 1000, 1100], d["ops_per_s"]
assert d["ops_per_s"]["median"] == 1100, d["ops_per_s"]
assert d["ops_per_s"]["min"] == 1000 and d["ops_per_s"]["max"] == 1200 and d["ops_per_s"]["range"] == 200, d["ops_per_s"]
# Deltas from 1000 -> 1100 (100*512=51200), 1300 (300*512=153600), 1450 (450*512=230400)
assert d["bytes_written"]["runs"] == [51200, 153600, 230400], d["bytes_written"]
assert d["bytes_written"]["median"] == 153600, d["bytes_written"]
assert d["bytes_written"]["range"] == 179200, d["bytes_written"]
assert d["warmup_windows"] == [6, 3, 3], d["warmup_windows"]
print("E2E_SUMMARY_OK")
PY
pass "e2e summary.json verified (median, range, bytes_written, warmup_windows)"
assert_eq "summary uses normal output file permissions under sudo" \
    "$(printf '%o' $((0666 & ~8#$(umask))))" "$(stat -c %a "$EX/out/summary.json")"
for i in 1 2 3; do
    if [[ -f "$EX/out/run-$i-env.json" ]]; then
        assert_contains "e2e run $i snapshots the prepared mount" "\"argument\":\"--path\",\"path\":\"$EX/mnt\"" \
            "$(cat "$EX/out/run-$i-env.json")"
    else
        fail "e2e run $i snapshots the prepared mount"
    fi
done

# End-to-end counter goes backwards -> fails loudly and records error in summary.json
EB="$(make_stub_env exec_backwards)"
rc=0
err="$(
    PATH="$EB/bin:$PATH" \
        "$EB/bench-run" \
        --name back \
        --drive /dev/nvme0n1 \
        --mem-limit 1G \
        --runs 3 \
        --out-dir "$EB/out" \
        --load-cmd "echo '0 0 0 0 0 0 5000 0 0 0 0' >'$EB/sys/block/nvme0n1/stat'" \
        --warmup-cmd "echo ops_per_s=100" \
        --measure-cmd "echo '0 0 0 0 0 0 12 0 0 0 0' >'$EB/sys/block/nvme0n1/stat'; echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
if ((rc != 0)); then
    assert_contains "e2e counter backwards message" "went backwards or wrapped" "$err"
else
    fail "e2e counter backwards should have failed"
fi
python3 - "$EB/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    d = json.load(f)
assert d["status"] == "error", d
assert d["bytes_written"]["runs"] == [None], d["bytes_written"]
print("E2E_BACKWARDS_OK")
PY
pass "e2e backwards counter summary.json records status=error and null bytes_written"

# End-to-end warm-up never stabilizes -> fails cleanly without measuring
EU="$(make_stub_env exec_unstable)"
printf '0\n' >"$EU/log/idx"
UNST_WARM="i=\$(cat '$EU/log/idx'); i=\$((i+1)); echo \$i >'$EU/log/idx'; echo ops_per_s=\$((i * 50))"
rc=0
err="$(
    PATH="$EU/bin:$PATH" \
        "$EU/bench-run" \
        --name unstable \
        --drive /dev/nvme0n1 \
        --mem-limit 1G \
        --runs 3 \
        --warmup-max-windows 4 \
        --out-dir "$EU/out" \
        --load-cmd "true" \
        --warmup-cmd "$UNST_WARM" \
        --measure-cmd "echo should-not-run >>'$EU/log/measured'; echo ops_per_s=999" \
        --execute 2>&1
)" || rc=$?
if ((rc != 0)); then
    assert_contains "e2e unstable warmup message" "did not stabilize" "$err"
    if [[ ! -e "$EU/log/measured" ]]; then
        pass "e2e unstable warmup did not measure"
    else
        fail "e2e unstable warmup ran measure command"
    fi
else
    fail "e2e unstable warmup should have failed"
fi


echo "=== review regressions ==="
REV="$(make_stub_env 'review odd [dir]')"
for hook in BENCH_SYS_ROOT BENCH_PROC_ROOT; do
    for value in "" "$REV/sys"; do
        rc=0
        err="$(env -u BENCH_SYS_ROOT -u BENCH_PROC_ROOT "PATH=$REV/bin:$PATH" "$hook=$value" \
            "$REV/bench-run" "${BASE_ARGS[@]}" --execute --wipe "$REV/dev/nvme0n1" \
            --i-know-this-erases "$REV/dev/nvme0n1" --mount-point "$REV/mnt" --out-dir "$REV/out" 2>&1)" || rc=$?
        [[ "$rc" != 0 && "$err" == *"$hook"* ]] && pass "wipe rejects $hook" || fail "wipe rejects $hook"
    done
done
assert_no_destructive_invoked "wipe with root overrides" "$REV"

for drive in / /dev/. /dev/..; do
    if "$RUN_SCRIPT" "${BASE_ARGS[@]}" --drive "$drive" >/dev/null 2>&1; then
        fail "invalid drive name $drive is rejected"
    else
        pass "invalid drive name $drive is rejected"
    fi
done

printf 'printf compromised >%q\n' "$REV/log/startup" >"$REV/rc"
PATH="$REV/bin:$PATH" BASH_ENV="$REV/rc" "$RUN_SCRIPT" "${BASE_ARGS[@]}" >/dev/null
if [[ -e "$REV/log/startup" ]]; then
    fail "privileged Bash bypasses BASH_ENV startup injection"
else
    pass "privileged Bash bypasses BASH_ENV startup injection"
fi

assert_eq "sector counter past exact double precision" "512" "$(sector_delta_bytes 9007199254740992 9007199254740993)"
if sector_delta_bytes 9007199254740993 9007199254740992 >/dev/null 2>&1; then
    fail "single-sector counter decrease above 2^53 refused"
else
    pass "single-sector counter decrease above 2^53 refused"
fi
assert_eq "byte summary keeps exact digits" "1234568 1234567 1234569 2" "$(compute_stats 1234569 1234567 1234568)"
if is_stable_window 0.0000000000001 0.000000000001 0.000000000002; then
    fail "small, widely spaced throughput is unstable"
else
    pass "small, widely spaced throughput is unstable"
fi

LOG="$(cat "$EB/log/invoked.log")"
assert_eq "load, warm-up and measure share one systemd scope per run" "1" "$(grep -c '^systemd-run ' <<<"$LOG")"

privacy_json="$(
    PATH="$REV/bin:$PATH" BENCH_PROC_ROOT="$REV/proc" BENCH_SYS_ROOT="$REV/sys" \
    STUB_FINDMNT_TARGET='/dev/nvme0n1 ext4 rw,noatime,lowerdir=/home/secretuser,addr=192.0.2.13' \
        "$ENV_SCRIPT" --path "$REV/dev" 'db=echo "stubdb 1.2.3 host secretuser@secrethost serial X1-PRIVATE address 192.0.2.13 mac 00:11:22:33:44:55"'
)"
for secret in secretuser secrethost X1-PRIVATE 192.0.2.13 00:11:22:33:44:55; do
    assert_not_contains "metadata omits $secret" "$secret" "$privacy_json"
done

printf 'Strange "CPU" \\ tab\t umlaut \303\244 invalid \377\n' >"$REV/sys/block/nvme0n1/device/model"
if PATH="$REV/bin:$PATH" BENCH_PROC_ROOT="$REV/proc" BENCH_SYS_ROOT="$REV/sys" \
    "$ENV_SCRIPT" --device /dev/nvme0n1 >"$REV/odd.json" && \
    python3 -c 'import json,sys; json.load(open(sys.argv[1], encoding="utf-8"))' "$REV/odd.json"; then
    pass "odd model is valid UTF-8 JSON"
else
    fail "odd model is valid UTF-8 JSON"
fi

# A failed attempt cannot retain the preceding invocation's successful summary.
printf '{"status":"ok"}\n' >"$EU/out/summary.json"
rc=0
PATH="$EU/bin:$PATH" "$EU/bench-run" "${BASE_ARGS[@]}" --execute --out-dir "$EU/out" \
    --load-cmd false >"$EU/log/rerun" 2>&1 || rc=$?
if ((rc != 0)) && ! grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' "$EU/out/summary.json"; then
    pass "failed rerun cannot retain a successful summary"
else
    fail "failed rerun cannot retain a successful summary"
fi

mkdir -p "$REV/relative-output"
if (cd "$REV/relative-output" && PATH="$REV/bin:$PATH" BENCH_PROC_ROOT="$REV/proc" BENCH_SYS_ROOT="$REV/sys" \
    "$ENV_SCRIPT" --out "-odd [file].json" && [[ -s "./-odd [file].json" ]]); then
    pass "metadata output supports a leading dash"
else
    fail "metadata output supports a leading dash"
fi

# Dispatch the legacy hypotheses without building Rust or running a server.
mkdir -p "$REV/legacy-bin"
printf '#!/bin/bash\nprintf "legacy cargo: %%s\\n" "$*"\nexit 73\n' >"$REV/legacy-bin/cargo"
chmod +x "$REV/legacy-bin/cargo"
for subcommand in h1 cold; do
    rc=0
    err="$(PATH="$REV/legacy-bin:$PATH" "$ROOT/scripts/bench.sh" "$subcommand" 2>&1)" || rc=$?
    assert_eq "legacy $subcommand dispatch status" "73" "$rc"
    assert_contains "legacy $subcommand reaches its build" "legacy cargo: build" "$err"
done
for subcommand in h2 h3; do
    rc=0
    err="$(env -u TRACE_FILE "$ROOT/scripts/bench.sh" "$subcommand" 2>&1)" || rc=$?
    assert_eq "legacy $subcommand dispatch status" "3" "$rc"
    assert_contains "legacy $subcommand reports missing trace" "${subcommand^^}=INCONCLUSIVE" "$err"
done

printf '1 2 3 4 5 6 7\n' >"$REV/sys/block/nvme0n1/stat"
rc=0
err="$(PATH="$REV/bin:$PATH" "$REV/bench-run" "${BASE_ARGS[@]}" --execute --out-dir "$REV/short-stat" 2>&1)" || rc=$?
if ((rc != 0)); then
    assert_contains "short device stat is rejected" "malformed stat file" "$err"
else
    fail "short device stat is rejected"
fi

if [[ "$(extract_metric 'ops_per_s=100=unexpected' ops_per_s)" == 100 ]]; then
    fail "an extra equals sign cannot hide an invalid throughput value"
else
    pass "an extra equals sign cannot hide an invalid throughput value"
fi

echo "=== review T-9.2 (Gemini) tests ==="

# Helper to seed a clean unpartitioned cgroup-dir wipe environment.
make_clean_wipe_env() {
    local d
    d="$(make_stub_env "$1")"
    remove_stub_partitions "$d"
    printf 'max\n' >"$d/cg/memory.max"
    printf 'max\n' >"$d/cg/memory.swap.max"
    printf '0\n' >"$d/cg/memory.current"
    : >"$d/cg/memory.reclaim"
    : >"$d/cg/cgroup.procs"
    printf '%s' "$d"
}

# Finding 2 (Blocker 2): cleanup on failure, SIGTERM, SIGINT, only-changed settings, failed restore.
C1="$(make_clean_wipe_env cleanup_fail)"
printf '4294967296\n' >"$C1/cg/memory.max"
printf '1048576\n' >"$C1/cg/memory.swap.max"
rc=0
PATH="$C1/bin:$PATH" "$C1/bench-run" \
    --name cfail --drive "$C1/dev/nvme0n1" --mem-limit 1G \
    --cgroup-mode dir --cgroup-dir "$C1/cg" --runs 3 \
    --wipe "$C1/dev/nvme0n1" --i-know-this-erases "$C1/dev/nvme0n1" \
    --mount-point "$C1/mnt" --out-dir "$C1/out" \
    --load-cmd false --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
    --execute >/dev/null 2>&1 || rc=$?
[[ "$rc" != 0 ]] && pass "cleanup_on_failure exits non-zero" || fail "cleanup_on_failure exits non-zero"
assert_not_contains "cleanup_on_failure unmounts prepared mount" "$C1/mnt" "$(cat "$C1/proc/self/mountinfo")"
assert_eq "cleanup_on_failure restores memory.max" "4294967296" "$(cat "$C1/cg/memory.max")"
assert_eq "cleanup_on_failure restores memory.swap.max" "1048576" "$(cat "$C1/cg/memory.swap.max")"

for sig in TERM INT; do
    CS="$(make_clean_wipe_env "cleanup_sig_${sig}")"
    printf '4294967296\n' >"$CS/cg/memory.max"
    printf '2097152\n' >"$CS/cg/memory.swap.max"
    PATH="$CS/bin:$PATH" python3 -c \
        'import os, signal, sys; signal.signal(signal.SIGINT, signal.SIG_DFL); os.execvp(sys.argv[1], sys.argv[1:])' \
        "$CS/bench-run" \
        --name "csig_${sig}" --drive "$CS/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$CS/cg" --runs 3 \
        --wipe "$CS/dev/nvme0n1" --i-know-this-erases "$CS/dev/nvme0n1" \
        --mount-point "$CS/mnt" --out-dir "$CS/out" \
        --load-cmd "touch '$CS/log/started'; exec sleep 5" \
        --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute >"$CS/log/out" 2>&1 &
    bg_pid=$!
    waited=0
    while [[ ! -e "$CS/log/started" ]] && ((waited < 50)); do
        sleep 0.1
        waited=$((waited + 1))
    done
    kill "-$sig" "$bg_pid" 2>/dev/null || true
    rc=0
    wait "$bg_pid" || rc=$?
    [[ "$rc" != 0 ]] && pass "cleanup_on_sig${sig,,} exits non-zero" || fail "cleanup_on_sig${sig,,} exits non-zero"
    assert_not_contains "cleanup_on_sig${sig,,} unmounts prepared mount" "$CS/mnt" "$(cat "$CS/proc/self/mountinfo")"
    assert_eq "cleanup_on_sig${sig,,} restores memory.max" "4294967296" "$(cat "$CS/cg/memory.max")"
    assert_eq "cleanup_on_sig${sig,,} restores memory.swap.max" "2097152" "$(cat "$CS/cg/memory.swap.max")"
done

C2="$(make_clean_wipe_env cleanup_only_changed)"
printf '1073741824\n' >"$C2/cg/memory.max"
printf 'max\n' >"$C2/cg/memory.swap.max"
rc=0
err="$(
    PATH="$C2/bin:$PATH" "$C2/bench-run" \
        --name conly --drive "$C2/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$C2/cg" --runs 3 \
        --wipe "$C2/dev/nvme0n1" --i-know-this-erases "$C2/dev/nvme0n1" \
        --prepare-mode blkdiscard --out-dir "$C2/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" \
        --measure-cmd "chmod 444 '$C2/cg/memory.max'; echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
chmod 644 "$C2/cg/memory.max"
assert_eq "cleanup_only_changed_settings succeeds when unchanged setting is read-only" "0" "$rc"
assert_eq "cleanup_only_changed_settings restores changed memory.swap.max" "max" "$(cat "$C2/cg/memory.swap.max")"

C3="$(make_clean_wipe_env cleanup_fail_restore)"
printf 'max\n' >"$C3/cg/memory.max"
printf 'max\n' >"$C3/cg/memory.swap.max"
rc=0
err="$(
    PATH="$C3/bin:$PATH" "$C3/bench-run" \
        --name cfailrest --drive "$C3/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$C3/cg" --runs 3 \
        --wipe "$C3/dev/nvme0n1" --i-know-this-erases "$C3/dev/nvme0n1" \
        --prepare-mode blkdiscard --out-dir "$C3/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" \
        --measure-cmd "chmod 444 '$C3/cg/memory.max'; echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
chmod 644 "$C3/cg/memory.max"
[[ "$rc" != 0 ]] && assert_contains "cleanup_failed_cgroup_restore reports error and exits non-zero" "cannot restore" "$err" ||
    fail "cleanup_failed_cgroup_restore should fail non-zero"
assert_eq "cleanup_failed_cgroup_restore still restores swap" "max" "$(cat "$C3/cg/memory.swap.max")"

C4="$(make_clean_wipe_env cleanup_fail_umount)"
printf 'max\n' >"$C4/cg/memory.max"
printf 'max\n' >"$C4/cg/memory.swap.max"
rc=0
err="$(
    PATH="$C4/bin:$PATH" STUB_UMOUNT_FAIL=1 "$C4/bench-run" \
        --name cfailumount --drive "$C4/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$C4/cg" --runs 3 \
        --wipe "$C4/dev/nvme0n1" --i-know-this-erases "$C4/dev/nvme0n1" \
        --mount-point "$C4/mnt" --out-dir "$C4/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "cleanup_failed_umount reports error and exits non-zero" "unmount" "$err" ||
    fail "cleanup_failed_umount should fail non-zero"
assert_eq "cleanup_failed_umount still restores memory.max" "max" "$(cat "$C4/cg/memory.max")"

# Finding 4 (Blocker 4): mkfs multi-run wipes old signature on Run 2+, refuses pre-existing fs on Run 1, non-RZAT both succeeds.
M1="$(make_clean_wipe_env mkfs_multi)"
rc=0
err="$(
    PATH="$M1/bin:$PATH" "$M1/bench-run" \
        --name mkfs3 --drive "$M1/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$M1/cg" --runs 3 \
        --wipe "$M1/dev/nvme0n1" --i-know-this-erases "$M1/dev/nvme0n1" \
        --prepare-mode mkfs --mount-point "$M1/mnt" --out-dir "$M1/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "mkfs_mode_multi_run succeeds across 3 runs" "0" "$rc"
assert_eq "mkfs_mode_multi_run invokes wipefs twice (runs 2 and 3 only)" "2" "$(grep -c '^wipefs ' "$M1/log/invoked.log" || true)"
assert_not_contains "mkfs_mode_multi_run never passes -F" " -F" "$(cat "$M1/log/invoked.log")"

M2="$(make_clean_wipe_env mkfs_preexisting)"
: >"$M2/log/disk_has_ext4"
rc=0
err="$(
    PATH="$M2/bin:$PATH" "$M2/bench-run" \
        --name mkfspre --drive "$M2/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$M2/cg" --runs 3 \
        --wipe "$M2/dev/nvme0n1" --i-know-this-erases "$M2/dev/nvme0n1" \
        --prepare-mode mkfs --mount-point "$M2/mnt" --out-dir "$M2/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
[[ "$rc" != 0 ]] && pass "mkfs_mode_preexisting_fs_refused exits non-zero" || fail "mkfs_mode_preexisting_fs_refused exits non-zero"
assert_not_contains "mkfs_mode_preexisting_fs_refused never invokes wipefs" "wipefs" "$(cat "$M2/log/invoked.log")"
assert_not_contains "mkfs_mode_preexisting_fs_refused never passes -F" " -F" "$(cat "$M2/log/invoked.log")"

M3="$(make_clean_wipe_env both_non_rzat)"
rc=0
err="$(
    PATH="$M3/bin:$PATH" STUB_NON_RZAT=1 "$M3/bench-run" \
        --name nonrzat --drive "$M3/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$M3/cg" --runs 3 \
        --wipe "$M3/dev/nvme0n1" --i-know-this-erases "$M3/dev/nvme0n1" \
        --prepare-mode both --mount-point "$M3/mnt" --out-dir "$M3/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "both_mode_non_rzat_multi_run succeeds across 3 runs" "0" "$rc"
assert_contains "both_mode_non_rzat_multi_run invokes wipefs" "wipefs -a --lock=nonblock -- $M3/proc/" "$(cat "$M3/log/invoked.log")"
assert_not_contains "both_mode_non_rzat_multi_run never passes -F" " -F" "$(cat "$M3/log/invoked.log")"

# Finding 5 (Should Fix 5): sync flushes dirty pages before sec_before and before sec_after.
S5="$(make_clean_wipe_env sync_dirty)"
printf '0\n' >"$S5/log/dirty_sectors"
rc=0
err="$(
    PATH="$S5/bin:$PATH" "$S5/bench-run" \
        --name syncflush --drive "$S5/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$S5/cg" --runs 3 \
        --wipe "$S5/dev/nvme0n1" --i-know-this-erases "$S5/dev/nvme0n1" \
        --prepare-mode both --mount-point "$S5/mnt" --out-dir "$S5/out" \
        --load-cmd "printf '0\n' >'$S5/log/dirty_sectors'" \
        --warmup-cmd "printf '50\n' >'$S5/log/dirty_sectors'; echo ops_per_s=100" \
        --measure-cmd "printf '200\n' >'$S5/log/dirty_sectors'; echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "sync_flushes_dirty_writes exits 0" "0" "$rc"
assert_contains "sync_flushes_dirty_writes uses sync -f on mount point" "sync -f -- $S5/mnt" "$(cat "$S5/log/sync.log" 2>/dev/null || true)"
if python3 - "$S5/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    d = json.load(f)
assert d["status"] == "ok", d
assert d["bytes_written"]["runs"] == [102400, 102400, 102400], d["bytes_written"]
PY
then
    pass "sync_flushes_dirty_writes measures exact flushed measure bytes (102400)"
else
    fail "sync_flushes_dirty_writes measures exact flushed measure bytes (102400)"
fi

# Finding 6 (Should Fix 6): mountinfo with empty mount source (double space) and binfmt_misc allowed.
S6="$(make_clean_wipe_env mountinfo_valid)"
cat >"$S6/proc/self/mountinfo" <<'EOF'
1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 0:86 / /proc rw,nosuid,nodev,noexec,relatime - proc  rw
3 1 0:30 / /proc/sys/fs/binfmt_misc rw,relatime - binfmt_misc binfmt_misc rw
EOF
rc=0
err="$(
    PATH="$S6/bin:$PATH" "$S6/bench-run" \
        --name mvalid --drive "$S6/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$S6/cg" --runs 3 \
        --wipe "$S6/dev/nvme0n1" --i-know-this-erases "$S6/dev/nvme0n1" \
        --prepare-mode blkdiscard --out-dir "$S6/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "mountinfo_empty_source_and_binfmt_misc succeeds" "0" "$rc"

# Finding 7 (Should Fix 7): cgroup-mode dir reclaims clean page cache; verify_worker_cgroup checks ancestor limits.
S7A="$(make_clean_wipe_env cg_reclaim)"
printf '536870912\n' >"$S7A/cg/memory.current"
rc=0
err="$(
    PATH="$S7A/bin:$PATH" "$S7A/bench-run" \
        --name cgreclaim --drive "$S7A/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$S7A/cg" --runs 3 \
        --out-dir "$S7A/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "cgroup_dir_reclaim succeeds" "0" "$rc"
assert_eq "cgroup_dir_reclaim writes memory.current to memory.reclaim" "536870912" "$(cat "$S7A/cg/memory.reclaim")"

S7B="$(make_clean_wipe_env cg_ancestor)"
mkdir -p "$S7B/sys/fs/cgroup/parent"
printf '536870912\n' >"$S7B/sys/fs/cgroup/parent/memory.max"
ln -s "$S7B/cg" "$S7B/sys/fs/cgroup/parent/worker"
printf '0::/parent/worker\n' >"$S7B/proc/self/cgroup"
rc=0
err="$(
    PATH="$S7B/bin:$PATH" "$S7B/bench-run" \
        --name cganc --drive "$S7B/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$S7B/cg" --runs 3 \
        --out-dir "$S7B/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "cgroup_ancestor_tighter_limit refused" "tighter memory.max" "$err" ||
    fail "cgroup_ancestor_tighter_limit should be refused"

# Finding 8 (Should Fix 8): non-wipe --execute resolves symlink/partition --drive and validates stat before load.
S8="$(make_stub_env nonwipe_drive)"
ln -s nvme0n1 "$S8/dev/by-id-ssd"
rc=0
err="$(
    PATH="$S8/bin:$PATH" "$S8/bench-run" \
        --name nwsym --drive "$S8/dev/by-id-ssd" --mem-limit 1G --runs 3 --out-dir "$S8/out1" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "non_wipe_drive_symlink resolves and succeeds" "0" "$rc"

rc=0
err="$(
    PATH="$S8/bin:$PATH" "$S8/bench-run" \
        --name nwpart --drive "$S8/dev/nvme0n1p1" --mem-limit 1G --runs 3 --out-dir "$S8/out2" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
assert_eq "non_wipe_drive_partition resolves to whole disk and succeeds" "0" "$rc"

rc=0
err="$(
    PATH="$S8/bin:$PATH" "$S8/bench-run" \
        --name nwbad --drive "$S8/dev/no-such-drive" --mem-limit 1G --runs 3 --out-dir "$S8/out3" \
        --load-cmd "touch '$S8/log/load-ran'" \
        --warmup-cmd "touch '$S8/log/warm-ran'; echo ops_per_s=100" \
        --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
[[ "$rc" != 0 ]] && pass "non_wipe_drive_invalid_fails_before_load exits non-zero" || fail "non_wipe_drive_invalid_fails_before_load exits non-zero"
[[ ! -e "$S8/log/load-ran" && ! -e "$S8/log/warm-ran" ]] &&
    pass "non_wipe_drive_invalid_fails_before_load skips load and warmup" ||
    fail "non_wipe_drive_invalid_fails_before_load ran load or warmup"

# Finding 9a (Should Fix 9): bench-env.sh --path resolves /proc/<pid>/fd/<n> mounts via MAJ:MIN.
E9="$(make_stub_env env_procfd)"
PATH="$E9/bin:$PATH" BENCH_PROC_ROOT="$E9/proc" BENCH_SYS_ROOT="$E9/sys" \
    STUB_FINDMNT_TARGET='/proc/12345/fd/10 ext4 rw,noatime' \
    STUB_FINDMNT_MAJMIN='259:0' \
    "$ENV_SCRIPT" --path "$E9/mnt" >"$E9/out.json"
if python3 - "$E9/out.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    d = json.load(f)
assert d["target"]["device"] == "nvme0n1", d["target"]
assert d["target"]["ssd_model"] == "StubSSD-990", d["target"]
assert d["target"]["ssd_firmware"] == "FW1.2.3", d["target"]
assert d["target"]["filesystem"] == "ext4", d["target"]
assert d["target"]["mount_options"] == "rw,noatime", d["target"]
PY
then
    pass "bench_env_proc_fd_mount resolves device, model, firmware"
else
    fail "bench_env_proc_fd_mount resolves device, model, firmware"
fi

# Finding 10a (Should Fix 10): direct unit tests for compute_byte_stats above 2^53.
assert_eq "compute_byte_stats_gt_2p53 odd" \
    "9007199254740994 9007199254740993 9007199254740995 2" \
    "$(compute_byte_stats 9007199254740995 9007199254740993 9007199254740994)"
assert_eq "compute_byte_stats_gt_2p53 even exact" \
    "9007199254740996 9007199254740993 9007199254740999 6" \
    "$(compute_byte_stats 9007199254740999 9007199254740993 9007199254740997 9007199254740995)"
assert_eq "compute_byte_stats_gt_2p53 even half" \
    "9007199254740993.5 9007199254740993 9007199254740994 1" \
    "$(compute_byte_stats 9007199254740994 9007199254740993)"

# Finding 10b (Should Fix 10): clean_exec actually clears inherited environment via exec -c.
CLEAN_ENV_OUT="$(POISON_TEST_VAR=leaked_secret clean_exec /usr/bin/env)"
assert_not_contains "clean_exec_clears_env unit" "POISON_TEST_VAR" "$CLEAN_ENV_OUT"

CE="$(make_clean_wipe_env clean_exec_e2e)"
python3 - "$RUN_SCRIPT" "$CE" <<'PYTEST'
from pathlib import Path
from shlex import quote
import sys
source, fixture = map(Path, sys.argv[1:])
script = source.read_text()
for old, new in {
    "readonly SAFE_BIN=/usr/bin SAFE_SBIN=/usr/sbin":
        f"readonly SAFE_BIN={quote(str(fixture / 'bin'))} SAFE_SBIN={quote(str(fixture / 'bin'))}",
    "readonly LIVE_PROC_ROOT=/proc LIVE_SYS_ROOT=/sys":
        f"readonly LIVE_PROC_ROOT={quote(str(fixture / 'proc'))} LIVE_SYS_ROOT={quote(str(fixture / 'sys'))}",
}.items():
    assert script.count(old) == 1, old
    script = script.replace(old, new)
runnable = fixture / "bench-run-cleanenv"
runnable.write_text(script)
runnable.chmod(0o700)
PYTEST
cat >"$CE/bin/blkdiscard" <<'STUB'
#!/bin/bash
set -eu
dir="$(cd -- "${0%/*}/.." && pwd)"
/usr/bin/env >"$dir/log/blkdiscard.env"
STUB
chmod +x "$CE/bin/blkdiscard"
rc=0
POISON_TEST_VAR=leaked_secret PATH="$CE/bin:$PATH" "$CE/bench-run-cleanenv" \
    --name cleanenv --drive "$CE/dev/nvme0n1" --mem-limit 1G \
    --cgroup-mode dir --cgroup-dir "$CE/cg" --runs 3 \
    --wipe "$CE/dev/nvme0n1" --i-know-this-erases "$CE/dev/nvme0n1" \
    --prepare-mode blkdiscard --out-dir "$CE/out" \
    --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
    --execute >/dev/null 2>&1 || rc=$?
assert_eq "clean_exec_clears_env e2e exits 0" "0" "$rc"
assert_not_contains "clean_exec_clears_env strips POISON_TEST_VAR" "POISON_TEST_VAR" "$(cat "$CE/log/blkdiscard.env" 2>/dev/null || true)"

# Finding 10c (Should Fix 10): replaced mount before umount & STUB_CGROUP_BUSY=1.
RMNT="$(make_clean_wipe_env replaced_mount)"
rc=0
err="$(
    PATH="$RMNT/bin:$PATH" "$RMNT/bench-run" \
        --name repmnt --drive "$RMNT/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$RMNT/cg" --runs 3 \
        --wipe "$RMNT/dev/nvme0n1" --i-know-this-erases "$RMNT/dev/nvme0n1" \
        --mount-point "$RMNT/mnt" --out-dir "$RMNT/out" \
        --load-cmd "sed -i 's/^99 /100 /' '$RMNT/proc/self/mountinfo'" \
        --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "replaced_mount_before_umount refused" "prepared mount was replaced" "$err" ||
    fail "replaced_mount_before_umount should fail"
assert_not_contains "replaced_mount_before_umount never calls umount" "umount " "$(cat "$RMNT/log/invoked.log")"

CBUSY="$(make_clean_wipe_env cg_busy)"
rc=0
err="$(
    PATH="$CBUSY/bin:$PATH" STUB_CGROUP_BUSY=1 "$CBUSY/bench-run" \
        --name cgbusy --drive "$CBUSY/dev/nvme0n1" --mem-limit 1G \
        --cgroup-mode dir --cgroup-dir "$CBUSY/cg" --runs 3 \
        --out-dir "$CBUSY/out" \
        --load-cmd true --warmup-cmd "echo ops_per_s=100" --measure-cmd "echo ops_per_s=100" \
        --execute 2>&1
)" || rc=$?
[[ "$rc" != 0 ]] && assert_contains "cgroup_busy refused" "cgroup already contains processes" "$err" ||
    fail "cgroup_busy should fail"

echo "=== bench-h6.sh tests (T-9.4) ==="
echo "=== benchmark store paths and H7 topology ==="
bench_dir_test="$TMP/bench-dir"
mkdir -p "$bench_dir_test/bin"
cat >"$bench_dir_test/bin/emberkv-server" <<'STUB'
#!/usr/bin/env bash
[[ "$1" == format && "$2" == --dir ]] || exit 99
if [[ -n "${H8_OWNER:-}" ]]; then
    [[ "$(<"$3/.cloud-h8-owner")" == "$H8_OWNER" ]] || exit 98
fi
printf '%s\n' "$3" >&2
exit "${FORMAT_RC:-71}"
STUB
chmod +x "$bench_dir_test/bin/emberkv-server"
touch "$bench_dir_test/trace.csv"
for sub in cold h2 h3; do
    rc=0
    test_out="$(BENCH_BIN_DIR="$bench_dir_test/bin" COLD_DIR="$bench_dir_test/cold work" \
        TRACE_DIR="$bench_dir_test/trace work" TRACE_FILE="$bench_dir_test/trace.csv" \
        "$ROOT/scripts/bench.sh" "$sub" 2>&1)" || rc=$?
    assert_eq "$sub reaches stub format and propagates its failure" 71 "$rc"
    if [[ "$sub" == cold ]]; then
        assert_contains "$sub puts store under COLD_DIR" "$bench_dir_test/cold work/bench-cold." "$test_out"
    else
        assert_contains "$sub puts store under TRACE_DIR" "$bench_dir_test/trace work/bench-trace." "$test_out"
    fi
done

# Stop after CPU assignment, before launching the server.
awk '/^case "\$\{1:-\}" in/ {exit}
     /^    "\$\{server_prefix\[@\]\}" "\$SERVER_BIN" run/ {print "    exit 0"}
     {print}' "$ROOT/scripts/bench.sh" >"$bench_dir_test/functions"
test_h7_pin() {
    FORMAT_RC=0 BENCH_BIN_DIR="$bench_dir_test/bin" H7_DIR="$bench_dir_test" H7_SHARDS="${2-4}" \
        bash -c '
    source "$1"
    detect_cpus() {
        mapfile -t PHYS_CPUS < <(seq 0 "$last_cpu")
        LOGICAL_CPUS=("${PHYS_CPUS[@]}")
        CORE_CPUS=("${PHYS_CPUS[@]}")
        if [[ "$topology" == smt ]]; then
            local cpu
            for cpu in "${PHYS_CPUS[@]}"; do
                LOGICAL_CPUS+=("$((cpu + 8))")
                CORE_CPUS[$cpu]="$cpu,$((cpu + 8))"
            done
        fi
    }
    last_cpu="$2"
    topology="$3"
    free_port_range() { echo 10001; }
    bench_h7
' _ "$bench_dir_test/functions" "$1" "${3:-}"
}
h7_pin="$(test_h7_pin 7)"
assert_contains "H7-only mode starts four shards" "h7_config=h7_4shards shards=4 port=10001 cores_separated=yes" "$h7_pin"
assert_contains "H7 assigns disjoint physical cores" "server_cores=0,1,2,3 gen_cores=4,5,6,7" "$h7_pin"
h7_pin="$(test_h7_pin 7 "" smt)"
assert_contains "H7 default on eight physical cores leaves CPUs for the generator" \
    "h7_config=h7_4shards shards=4 port=10001 cores_separated=yes" "$h7_pin"
assert_contains "H7 keeps the server's SMT siblings away from the generator" \
    "server_cores=0,1,2,3 gen_cores=4,12,5,13,6,14,7,15" "$h7_pin"
h7_pin="$(test_h7_pin 15)"
assert_contains "H7 keeps the eight-shard split at 16 cores" \
    "server_cores=0,1,2,3,4,5,6,7 gen_cores=8,9,10,11,12,13,14,15" "$h7_pin"
h7_summary="$(BENCH_BIN_DIR="$bench_dir_test/bin" H7_SHARDS=4 bash -c '
    source "$1"
    detect_cpus() { PHYS_CPUS=(0 1 2 3 4 5 6 7); LOGICAL_CPUS=("${PHYS_CPUS[@]}"); }
    h7_run_config() {
        echo "measured_shards=$1"
        H7_LAST_UNIFORM=100 H7_LAST_ZIPF=90 H7_LAST_RATIO=0.9000 H7_LAST_LIMIT=server
        H7_LAST_D1_RATIO=0.8000 H7_LAST_D1_LIMIT=server
    }
    bench_h7
' _ "$bench_dir_test/functions")"
assert_contains "four-shard H7 supplies report numbers" "H7_4SHARDS_DEPTH1_RATIO=0.8000" "$h7_summary"
assert_contains "four-shard H7 remains inconclusive" "H7_NOTE=INCONCLUSIVE" "$h7_summary"
assert_not_contains "four-shard H7 leaves out 8 and 1" "H7_8SHARDS" "$h7_summary"

h8_parent="$bench_dir_test/h8-work"
mkdir -p "$h8_parent/"{bench-h8.owned1,bench-h8.other1,bench-h8.manual}
printf '%s\n' "$bench_dir_test/campaign" >"$h8_parent/bench-h8.owned1/.cloud-h8-owner"
printf '%s\n' "$bench_dir_test/other" >"$h8_parent/bench-h8.other1/.cloud-h8-owner"
rc=0
H8_OWNER="$bench_dir_test/campaign" H8_DIR="$h8_parent" H8_GB=0.075 H8_ROUNDS=1 H8_KILL_MAX_S=5 \
    BENCH_BIN_DIR="$bench_dir_test/bin" "$ROOT/scripts/bench.sh" h8 >"$bench_dir_test/h8.log" 2>&1 || rc=$?
assert_eq "H8 marks the new store before calling format" 71 "$rc"
if [[ ! -e "$h8_parent/bench-h8.owned1" && -d "$h8_parent/bench-h8.other1" &&
      -d "$h8_parent/bench-h8.manual" ]]; then
    pass "H8 removes only its campaign's previously marked store"
else
    fail "H8 removes only its campaign's previously marked store"
fi

trace_smoke_report="$(bash -c '
    source "$1"
    RUN_BEFORE_RC=0 RUN_TRACE_RC=0 RUN_STATS_RC=0 RUN_SERVER_STOP_RC=0
    RUN_CLIENT_BYTES=100 RUN_SSD_BYTES=0 RUN_EXPIRED=0 RUN_EVICTED=0
    RUN_CORRUPT=0 RUN_ERR_READ=0 RUN_ERR_FULL=0 RUN_DROP=0
    RUN_SPAN=7 RUN_BEHIND=0 RUN_SENT=1 RUN_TOTAL=1 RUN_SKIPPED_PCT=0
    TRACE_SECONDS=8 TRACE_SPEED=1
    for smoke in 0 1; do
        RUN_INCONCLUSIVE=0
        TRACE_SMOKE="$smoke" trace_report on h2
        echo "smoke=$smoke incomplete=$RUN_INCONCLUSIVE"
    done
    RUN_INCONCLUSIVE=0 RUN_CORRUPT=1
    TRACE_SMOKE=1 trace_report on h2
    echo "smoke=1 corrupt_incomplete=$RUN_INCONCLUSIVE"
' _ "$bench_dir_test/functions")"
assert_contains "regular trace still requires reclaimed segments" "smoke=0 incomplete=1" "$trace_smoke_report"
assert_contains "smoke trace runs with an undefined H3 ratio" "smoke=1 incomplete=0" "$trace_smoke_report"
assert_contains "smoke trace still rejects corruption" "smoke=1 corrupt_incomplete=1" "$trace_smoke_report"

h5_cfg="$TMP/h5-config"
mkdir -p "$h5_cfg"
for i in 1 2 3; do
    cat >"$h5_cfg/run-$i-emberkv-report.txt" <<EOF
[params]
command=ycsb
workload=B
transport=embedded
durable_pct=100
zipf=0.99
dir=$h5_cfg/store
keys=12345
key_size=23
value_size=823
EOF
done
h5_config() {
    (OUT_DIR="$h5_cfg"; RUN_NAME="$1"; RUNS=3; write_h5_config)
}
h5_config emberkv-h5-ycsb-b
assert_contains "H5 config derives dataset from measured parameters" '"data_bytes": 10443870' "$(cat "$h5_cfg/config.json")"
assert_eq "H5 config uses normal output file permissions" \
    "$(printf '%o' $((0666 & ~8#$(umask))))" "$(stat -c %a "$h5_cfg/config.json")"
sed -i 's/^keys=12345$/keys=12344/' "$h5_cfg/run-2-emberkv-report.txt"
if h5_config emberkv-h5-ycsb-b >/dev/null 2>&1; then
    fail "H5 config rejects mixed dataset sizes"
else
    pass "H5 config rejects mixed dataset sizes"
fi
for i in 1 2 3; do
    printf '{"keys":12345,"key_size":23,"value_size":823,"workload":"B","zipf":0.99,"transport":"embedded","durability":"fsync-before-ack"}\n' >"$h5_cfg/run-$i-h5-config.json"
    printf '{"systems":{"rocksdb":"11.14.0"}}\n' >"$h5_cfg/run-$i-env.json"
done
h5_config rocksdb-h5-ycsb-b
assert_contains "RocksDB H5 config uses external driver evidence" '"record_bytes": 846' "$(cat "$h5_cfg/config.json")"
rm -- "$h5_cfg/run-3-h5-config.json"
if h5_config rocksdb-h5-ycsb-b >/dev/null 2>&1; then
    fail "H5 config refuses absent external evidence"
else
    pass "H5 config refuses absent external evidence"
fi

# Unit tests for H6 math helpers in a clean subshell.
assert_eq "h6 compute_half_rate normal" "4200.50" "$(bash -c 'source "$1"; compute_half_rate 8401' _ "$H6_SCRIPT")"
assert_eq "h6 compute_half_rate floor" "1.00" "$(bash -c 'source "$1"; compute_half_rate 0.5' _ "$H6_SCRIPT")"
if bash -c 'source "$1"; compute_half_rate 0' _ "$H6_SCRIPT" >/dev/null 2>&1; then
    fail "h6 compute_half_rate 0 should fail"
else
    pass "h6 compute_half_rate 0 rejected"
fi
assert_eq "h6 compute_h6_ratio normal" "1.500" "$(bash -c 'source "$1"; compute_h6_ratio 300 200' _ "$H6_SCRIPT")"
if bash -c 'source "$1"; compute_h6_ratio 300 0' _ "$H6_SCRIPT" >/dev/null 2>&1; then
    fail "h6 compute_h6_ratio zero denom should fail"
else
    pass "h6 compute_h6_ratio zero denom rejected"
fi

# CLI validation & dry-run
H6D="$TMP/h6_cli"
mkdir -p "$H6D"
for bad_case in \
    "missing_workdir:" \
    "runs_lt_3_no_smoke:--work-dir $H6D/w --runs 2" \
    "buffered_no_smoke:--work-dir $H6D/w --allow-buffered" \
    "unaligned_block:--work-dir $H6D/w --fsync-block-size 5000" \
    "bad_plp:--work-dir $H6D/w --plp maybe"; do
    label="${bad_case%%:*}"
    rest="${bad_case#*:}"
    # shellcheck disable=SC2086
    if "$H6_SCRIPT" $rest >/dev/null 2>&1; then
        fail "h6 cli[$label] should exit 2"
    else
        assert_eq "h6 cli[$label] exit 2" "2" "$?"
    fi
done

H6_DRY="$("$H6_SCRIPT" --work-dir "$H6D/work" --out-dir "$H6D/out" --plp yes)"
assert_contains "h6 dry-run banner" "# dry-run: no commands will be executed" "$H6_DRY"
assert_contains "h6 dry-run has fsync-floor both" "fsync-floor --file" "$H6_DRY"
assert_contains "h6 dry-run has level 1" "--conns 1 --mode closed" "$H6_DRY"
assert_contains "h6 dry-run has level 2" "--conns 64 --mode closed" "$H6_DRY"
assert_contains "h6 dry-run has level 3 open" "--conns 64 --mode open" "$H6_DRY"
if [[ -e "$H6D/work" || -e "$H6D/out" ]]; then
    fail "h6 dry-run must not create directories"
else
    pass "h6 dry-run creates no directories"
fi

# Summarize synthetic bare-metal runs (verify H6 uses fallocate p99, not overwrite p99).
H6S="$TMP/h6_summarize"
mkdir -p "$H6S"
cat >"$H6S/env.json" <<'EOF'
{"virtualization": {"is_wsl": false, "is_vm": false}}
EOF
for r in 1 2 3; do
    fa_p99=$((190 + r * 10))      # 200, 210, 220 -> median 210
    ow_p99=$((90 + r * 10))       # 100, 110, 120 -> median 110
    half_p99=$((300 + r * 15))    # 315, 330, 345 -> median 330 -> H6 = 330/210 = 1.571
    cat >"$H6S/fsync-floor-run-$r.txt" <<EOF
[params]
command=fsync-floor
mode=both
iters=100000
block_size=4096
[result]
mode=both
iters=100000
block_size=4096
o_direct=true
overwrite_p50_us=80.0
overwrite_p99_us=${ow_p99}.0
overwrite_p999_us=150.0
fallocate_p50_us=150.0
fallocate_p99_us=${fa_p99}.0
fallocate_p999_us=280.0
EOF
    cat >"$H6S/put-c1-run-$r.txt" <<EOF
[params]
conns=1
[result]
ops=45000
elapsed_s=10.000000
ops_per_s=4500
p50_us=200.0
p99_us=260.0
p999_us=310.0
err_full=0
err_corrupt=0
latency_over_100s=0
EOF
    cat >"$H6S/put-c64-run-$r.txt" <<EOF
[params]
conns=64
[result]
ops=1200000
elapsed_s=10.000000
ops_per_s=120000
p50_us=450.0
p99_us=600.0
p999_us=800.0
err_full=0
err_corrupt=0
latency_over_100s=0
EOF
    cat >"$H6S/put-half-run-$r.txt" <<EOF
[params]
conns=64
mode=open
rate=60000.00
[result]
ops=600000
elapsed_s=10.000000
ops_per_s=60000
p50_us=240.0
p99_us=${half_p99}.0
p999_us=410.0
err_full=0
err_corrupt=0
latency_over_100s=0
EOF
done

H6_SUM_OUT="$("$H6_SCRIPT" --summarize "$H6S" --plp yes)"
assert_contains "h6 summarize validity bare_metal_ready" "validity=bare_metal_ready" "$H6_SUM_OUT"
assert_contains "h6 summarize uses fallocate ratio" "H6_ratio=1.571" "$H6_SUM_OUT"
assert_contains "h6 summarize prints overwrite ref ratio" "H6_ratio_vs_overwrite=3.000" "$H6_SUM_OUT"
assert_contains "h6 summarize records plp" "plp=yes" "$H6_SUM_OUT"
python3 - "$H6S/h6-summary.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["runs"] == 3, d
assert d["validity"] == "bare_metal_ready", d
assert d["plp"] == "yes", d
assert d["o_direct"] is True, d
assert abs(d["h6_ratio"] - 1.571) < 1e-6, d
assert abs(d["h6_ratio_vs_overwrite"] - 3.0) < 1e-6, d
assert d["fsync_floor"]["fallocate"]["p99_us_median"] == 210, d
assert d["fsync_floor"]["fallocate"]["p99_us_range"] == 20, d
assert d["durable_put"]["half_max_open"]["p99_us_median"] == 330, d
PY
pass "h6 summarize JSON schema and median/range/ratio math"

# WSL env.json forces diagnostic_only validity.
cat >"$H6S/env.json" <<'EOF'
{"virtualization": {"is_wsl": true, "is_vm": true}}
EOF
H6_WSL_OUT="$("$H6_SCRIPT" --summarize "$H6S" --plp unknown)"
assert_contains "h6 summarize flags WSL as diagnostic_only" "validity=diagnostic_only" "$H6_WSL_OUT"
assert_contains "h6 summarize records wsl_guest reason" "wsl_guest" "$H6_WSL_OUT"
printf '{"virtualization":{"is_vm":true,"is_wsl":false}}\n' >"$H6S/env.json"
H6_VM_OUT="$("$H6_SCRIPT" --summarize "$H6S" --plp yes)"
assert_contains "h6 clean VM reports validity=vm" "validity=vm" "$H6_VM_OUT"
H6_VM_SMOKE_OUT="$("$H6_SCRIPT" --summarize "$H6S" --plp yes --smoke)"
assert_contains "h6 VM with another diagnostic remains diagnostic_only" "validity=diagnostic_only" "$H6_VM_SMOKE_OUT"

# Stubbed end-to-end --execute with embedded transport verifies half-rate handoff.
H6E="$TMP/h6_stub_exec"
mkdir -p "$H6E/bin" "$H6E/work" "$H6E/out"
cat >"$H6E/bin/emberkv-server" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf 'server %s\n' "$*" >>"$(dirname "$0")/../invoked.log"
STUB
cat >"$H6E/bin/emberkv-bench" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf 'bench %s\n' "$*" >>"$(dirname "$0")/../invoked.log"
sub="$1"; shift
out_file="" conns="" mode="" rate="" iters="" block_size=""
while (($# > 0)); do
    case "$1" in
    --out) out_file="$2"; shift 2 ;;
    --conns) conns="$2"; shift 2 ;;
    --mode) mode="$2"; shift 2 ;;
    --rate) rate="$2"; shift 2 ;;
    --iters) iters="$2"; shift 2 ;;
    --block-size) block_size="$2"; shift 2 ;;
    --allow-buffered|--embedded|--no-prefill|--keep-file) shift ;;
    *) shift 2 ;;
    esac
done
if [[ "$sub" == fsync-floor ]]; then
    body=$'[params]\ncommand=fsync-floor\n[result]\nmode=both\niters='"$iters"$'\nblock_size='"$block_size"$'\no_direct=true\noverwrite_p50_us=90.0\noverwrite_p99_us=120.0\noverwrite_p999_us=150.0\nfallocate_p50_us=160.0\nfallocate_p99_us=200.0\nfallocate_p999_us=250.0'
    [[ -n "$out_file" ]] && printf '%s\n' "$body" >"$out_file"
    printf '%s\n' "$body"
elif [[ "$sub" == mix ]]; then
    if [[ "$mode" == open ]]; then
        ops="$rate"; p99="300.0"
    elif [[ "$conns" == 1 ]]; then
        ops="4000"; p99="220.0"
    else
        ops="40000"; p99="520.0"
    fi
    body=$'[params]\nconns='"$conns"$'\nmode='"$mode"$'\nrate='"$rate"$'\n[result]\nops=10000\nelapsed_s=10.000000\nops_per_s='"$ops"$'\np50_us=180.0\np99_us='"$p99"$'\np999_us=400.0\nerr_full=0\nerr_corrupt=0\nlatency_over_100s=0'
    [[ -n "$out_file" ]] && printf '%s\n' "$body" >"$out_file"
    printf 'ops_per_s=%s\np50_us=180.0\np99_us=%s\np999_us=400.0\n' "$ops" "$p99"
fi
STUB
chmod +x "$H6E/bin/emberkv-server" "$H6E/bin/emberkv-bench"

H6_EXEC_OUT="$("$H6_SCRIPT" \
    --work-dir "$H6E/work" \
    --out-dir "$H6E/out" \
    --bin-dir "$H6E/bin" \
    --transport embedded \
    --runs 3 \
    --warmup-seconds 0 \
    --seconds 1 \
    --plp no \
    --execute)"
assert_contains "h6 stub exec computes H6_ratio 1.500" "H6_ratio=1.500" "$H6_EXEC_OUT"
assert_contains "h6 stub exec passes half max rate 20000.00" "--mode open --zipf 0 --rate 20000.00" "$(cat "$H6E/invoked.log")"
assert_contains "h6 stub exec records plp=no" "plp=no" "$H6_EXEC_OUT"
if [[ -s "$H6E/out/run-1-env.json" && -s "$H6E/out/run-2-env.json" && -s "$H6E/out/run-3-env.json" ]]; then
    pass "h6 stub exec writes per-run env snapshots"
else
    fail "h6 stub exec writes per-run env snapshots"
fi

# F4: embedded warm-up runs in one process via --warmup-seconds; TCP warm-up uses a different seed.
H6_F4="$TMP/h6_f4"
mkdir -p "$H6_F4/work" "$H6_F4/out"
: >"$H6E/invoked.log"
"$H6_SCRIPT" \
    --work-dir "$H6_F4/work" \
    --out-dir "$H6_F4/out" \
    --bin-dir "$H6E/bin" \
    --transport embedded \
    --runs 1 \
    --smoke \
    --warmup-seconds 2 \
    --seconds 10 \
    --plp no \
    --execute >/dev/null
f4_mix_count="$(grep -c '^bench mix ' "$H6E/invoked.log")"
assert_eq "F4: embedded warm-up invokes mix once per level (3 total, not 6)" "3" "$f4_mix_count"
assert_contains "F4: embedded mix receives --warmup-seconds 2" "--warmup-seconds 2" "$(cat "$H6E/invoked.log")"
assert_contains "F4: embedded mix receives explicit --seed" "--seed 11" "$(cat "$H6E/invoked.log")"

# F4 TCP: run_put_level uses distinct seeds for warm-up and measurement.
H6_F4_TCP="$TMP/h6_f4_tcp.log"
bash -c '
    source "$1"
    BENCH_BIN="$2"
    KEYS=100 KEY_SIZE=16 VALUE_SIZE=128 WARMUP_SECONDS=2 SECONDS_PER_LEVEL=10
    run_put_level tcp 19999 "" 1 closed "" "$3/out.txt" 11 1000011 >/dev/null
' _ "$H6_SCRIPT" "$H6E/bin/emberkv-bench" "$H6_F4"
tcp_seeds="$(grep '^bench mix ' "$H6E/invoked.log" | tail -n 2 | sed -n 's/.*--seed \([0-9]*\).*/\1/p' | tr '\n' ',')"
assert_eq "F4: TCP warm-up and measurement use different seeds" "1000011,11," "$tcp_seeds"

# F5: --summarize checks every run (run-1 bad with runs 2-3 good still fails validity).
for f5_case in \
    "elapsed_lt_10:put-c1-run-1.txt:s/^elapsed_s=10.000000$/elapsed_s=9.500000/:elapsed_below_10s" \
    "ops_lt_1000:put-c1-run-1.txt:s/^ops=45000$/ops=999/:ops_below_1000" \
    "rate_off_gt_2pct:put-half-run-1.txt:s/^ops_per_s=60000$/ops_per_s=61300/:open_rate_outside_2pct" \
    "iters_bad_run1:fsync-floor-run-1.txt:s/^iters=100000$/iters=100/:fsync_iters_not_100000" \
    "err_full_run1:put-c64-run-1.txt:s/^err_full=0$/err_full=1/:put_errors_nonzero"; do
    IFS=':' read -r f5_name f5_file f5_sed f5_reason <<<"$f5_case"
    f5_dir="$TMP/h6_f5_$f5_name"
    cp -R "$H6S" "$f5_dir"
    printf '{"virtualization":{"is_vm":false,"is_wsl":false}}\n' >"$f5_dir/env.json"
    sed -i "$f5_sed" "$f5_dir/$f5_file"
    f5_out="$("$H6_SCRIPT" --summarize "$f5_dir" --plp yes)"
    assert_contains "F5[$f5_name] marks diagnostic_only" "validity=diagnostic_only" "$f5_out"
    assert_contains "F5[$f5_name] records $f5_reason" "$f5_reason" "$f5_out"
done
f5_ok="$TMP/h6_f5_rate_2pct_ok"
cp -R "$H6S" "$f5_ok"
printf '{"virtualization":{"is_vm":false,"is_wsl":false}}\n' >"$f5_ok/env.json"
sed -i 's/^ops_per_s=60000$/ops_per_s=61200/' "$f5_ok/put-half-run-1.txt"
f5_ok_out="$("$H6_SCRIPT" --summarize "$f5_ok" --plp yes)"
assert_contains "F5[rate_at_2pct] stays bare_metal_ready" "validity=bare_metal_ready" "$f5_ok_out"

echo "=== review T-9.3 tests (BENCH_RUN_INDEX) ==="
RI="$(make_clean_wipe_env run_index_env)"
rc=0
PATH="$RI/bin:$PATH" "$RI/bench-run" \
    --name runidx --drive "$RI/dev/nvme0n1" --mem-limit 1G \
    --cgroup-mode dir --cgroup-dir "$RI/cg" --runs 3 \
    --out-dir "$RI/out" \
    --load-cmd "printf 'load:%s\n' \"\$BENCH_RUN_INDEX\" >'$RI/out/load-run-'\"\$BENCH_RUN_INDEX\".txt" \
    --warmup-cmd "printf 'warm:%s\n' \"\$BENCH_RUN_INDEX\" >>'$RI/out/warm-run-'\"\$BENCH_RUN_INDEX\".txt; echo ops_per_s=100" \
    --measure-cmd "printf 'meas:%s\n' \"\$BENCH_RUN_INDEX\" >'$RI/out/meas-run-'\"\$BENCH_RUN_INDEX\".txt; echo ops_per_s=100" \
    --execute >/dev/null 2>&1 || rc=$?
assert_eq "bench_run_index exits 0" "0" "$rc"
for idx in 1 2 3; do
    assert_eq "bench_run_index load file $idx" "load:$idx" "$(cat "$RI/out/load-run-${idx}.txt" 2>/dev/null || true)"
    assert_eq "bench_run_index warmup file $idx lines" "3" "$(grep -cx "warm:$idx" "$RI/out/warm-run-${idx}.txt" 2>/dev/null || echo 0)"
    assert_eq "bench_run_index measure file $idx" "meas:$idx" "$(cat "$RI/out/meas-run-${idx}.txt" 2>/dev/null || true)"
done

echo "=== review T-9.2-3 tests ==="

# One wipe run on a clean fake disk; extra arguments override the defaults.
# SIG_WRAP restores the default SIGINT action however the suite was started.
# (nohup and some runners start the suite with SIGHUP ignored, which Bash
# cannot trap afterwards.)
SIG_WRAP=(python3 -c 'import os, signal, sys
for name in ("SIGINT", "SIGHUP", "SIGTERM", "SIGQUIT", "SIGPIPE"):
    signal.signal(getattr(signal, name), signal.SIG_DFL)
os.execvp(sys.argv[1], sys.argv[1:])')
wipe_args() {
    local d="$1"
    WIPE_ARGS=(--name t --drive "$d/dev/nvme0n1" --mem-limit 1G --cgroup-mode dir --cgroup-dir "$d/cg"
        --runs 3 --wipe "$d/dev/nvme0n1" --i-know-this-erases "$d/dev/nvme0n1" --mount-point "$d/mnt"
        --out-dir "$d/out" --load-cmd true --warmup-cmd "echo ops_per_s=100"
        --measure-cmd "echo ops_per_s=100" --execute)
}
wipe_run() {
    local d="$1"
    shift
    wipe_args "$d"
    rc=0
    err="$(PATH="$d/bin:$PATH" "${SIG_WRAP[@]}" "$d/bench-run" "${WIPE_ARGS[@]}" "$@" 2>&1)" || rc=$?
}
assert_refused() {
    local name="$1" needle="$2" d="$3"
    [[ "$rc" != 0 ]] && pass "$name exits non-zero" || fail "$name exits non-zero"
    assert_contains "$name message" "$needle" "$err"
    assert_no_destructive_invoked "$name" "$d"
}

# Blocker 1: on-disk signatures are probed before anything destructive.
for mode in blkdiscard mkfs both; do
    d="$(make_clean_wipe_env "sig_$mode")"
    printf 'zfs_member 0x3f000 1234567\n' >"$d/log/signatures"
    wipe_run "$d" --prepare-mode "$mode"
    assert_refused "signature_refused_$mode" "carries on-disk signatures: zfs_member" "$d"
    assert_contains "signature_refused_$mode probes the opened device" "-- $d/proc/" "$(cat "$d/log/probe.log" 2>/dev/null || true)"
done

d="$(make_clean_wipe_env sig_wrong_name)"
printf 'linux_raid_member 0x1000 aa-bb\n' >"$d/log/signatures"
wipe_run "$d" --erase-signature ext4
assert_refused erase_signature_wrong_name "does not match the signatures found: linux_raid_member" "$d"

d="$(make_clean_wipe_env sig_partial)"
printf 'gpt 0x200\ngpt 0x3fffe00\nPMBR 0x1fe\n' >"$d/log/signatures"
wipe_run "$d" --erase-signature gpt
assert_refused erase_signature_partial_list "does not match the signatures found: PMBR,gpt" "$d"
wipe_run "$d" --erase-signature gpt,PMBR
assert_eq "erase_signature naming every type wipes" "0" "$rc"
assert_contains "erase_signature ran blkdiscard" "blkdiscard -- " "$(cat "$d/log/invoked.log" 2>/dev/null || true)"

d="$(make_clean_wipe_env sig_blind)"
wipe_run "$d" --erase-signature ext4
assert_refused erase_signature_on_blank_disk "but no signature was found" "$d"

d="$(make_clean_wipe_env sig_probe_fail)"
STUB_PROBE_FAIL=1 wipe_run "$d"
assert_refused signature_probe_failure "signature probe failed" "$d"
STUB_READ_FAIL=1 wipe_run "$d"
assert_refused signature_unreadable_device "cannot read both ends" "$d"
printf 'something unexpected here\n' >"$d/log/signatures"
wipe_run "$d"
assert_refused signature_probe_garbage "unexpected output" "$d"
rm -f "$d/log/signatures" "$d/bin/wipefs"
wipe_run "$d"
assert_refused signature_probe_missing "signature probe failed" "$d"

d="$(make_clean_wipe_env sig_appears)"
STUB_SIGNATURE_AFTER_DISCARD='LVM2_member 0x218 abc-def' wipe_run "$d"
[[ "$rc" != 0 ]] && pass "signature after discard exits non-zero" || fail "signature after discard exits non-zero"
assert_contains "signature after discard message" "unexpected LVM2_member signature" "$err"
assert_not_contains "signature after discard skips wipefs -a" "wipefs -a" "$(cat "$d/log/invoked.log")"
assert_not_contains "signature after discard skips mkfs" "mkfs.ext4" "$(cat "$d/log/invoked.log")"

d="$(make_clean_wipe_env sig_between_runs)"
wipe_run "$d" --prepare-mode mkfs \
    --load-cmd "printf 'ext4 0x438 foreign-uuid\n' >'$d/log/signatures'"
[[ "$rc" != 0 ]] && pass "foreign file system between runs exits non-zero" || fail "foreign file system between runs exits non-zero"
assert_contains "foreign file system between runs message" "unexpected ext4 signature" "$err"
assert_eq "foreign file system between runs is not erased" "1" "$(grep -c '^mkfs\.ext4 ' "$d/log/invoked.log")"

d="$(make_clean_wipe_env sig_second_campaign)"
wipe_run "$d" --prepare-mode mkfs
assert_eq "first mkfs campaign succeeds" "0" "$rc"
wipe_run "$d" --prepare-mode mkfs
[[ "$rc" != 0 ]] && assert_contains "second campaign asks for the signature" "add --erase-signature ext4" "$err" ||
    fail "second campaign without --erase-signature should be refused"
wipe_run "$d" --prepare-mode mkfs --erase-signature ext4
assert_eq "second mkfs campaign succeeds with --erase-signature ext4" "0" "$rc"

rc=0
err="$("$RUN_SCRIPT" "${BASE_ARGS[@]}" --erase-signature ext4 2>&1)" || rc=$?
assert_eq "erase_signature without --wipe is a usage error" "2" "$rc"

head -c 4096 /dev/zero >"$TMP/readable-device"
: >"$TMP/empty-device"
if /usr/bin/python3 -I -S -c "$READ_CHECK_PY" "$TMP/readable-device" &&
    ! /usr/bin/python3 -I -S -c "$READ_CHECK_PY" "$TMP/empty-device"; then
    pass "read check accepts a readable device and rejects an empty one"
else
    fail "read check accepts a readable device and rejects an empty one"
fi

# Blocker 2: the whole workload stops before cleanup; a signal in mount unmounts.
pid_running() {
    local task line
    for task in /proc/"$1"/task/*/stat; do
        { IFS= read -r line <"$task"; } 2>/dev/null || continue
        [[ "${line##*) }" == [ZXx]' '* ]] || return 0
    done
    return 1
}
# Check that the recorded workload processes are gone, then stop any left over.
assert_holders_stopped() {
    local name="$1" d="$2" pid left=0 count=0
    while read -r pid; do
        count=$((count + 1))
        if pid_running "$pid"; then
            left=1
            kill -KILL "$pid" 2>/dev/null || true
        fi
    done <"$d/log/holders"
    ((count > 0 && !left)) && pass "$name stops every workload process" || fail "$name stops every workload process"
}
assert_machine_restored() {
    local name="$1" d="$2"
    assert_not_contains "$name unmounts" "$d/mnt" "$(cat "$d/proc/self/mountinfo")"
    assert_eq "$name restores memory.max" "max" "$(cat "$d/cg/memory.max")"
}
signal_run() {
    local d="$1" sig="$2" bg_pid waited=0
    shift 2
    wipe_args "$d"
    PATH="$d/bin:$PATH" "${SIG_WRAP[@]}" "$d/bench-run" "${WIPE_ARGS[@]}" "$@" >"$d/log/out" 2>&1 &
    bg_pid=$!
    while [[ ! -e "$d/log/started" ]] && ((waited < 100)); do
        sleep 0.1
        waited=$((waited + 1))
    done
    kill "-$sig" "$bg_pid" 2>/dev/null || true
    rc=0
    wait "$bg_pid" || rc=$?
}
grandchild_load() {
    printf '%s' "sleep 20 & echo \$! >'$1/log/holders'; touch '$1/log/started'; wait"
}
escapee_load() {
    printf '%s' "setsid sleep 20 >/dev/null 2>&1 & echo \$! >'$1/log/holders'; cat '$1/log/holders' >>'$1/cg/cgroup.procs'; touch '$1/log/started'; wait"
}

for sig in TERM INT HUP; do
    d="$(make_clean_wipe_env "grandchild_$sig")"
    signal_run "$d" "$sig" --load-cmd "$(grandchild_load "$d")"
    [[ "$rc" != 0 ]] && pass "grandchild_$sig exits non-zero" || fail "grandchild_$sig exits non-zero"
    assert_holders_stopped "grandchild_$sig" "$d"
    assert_machine_restored "grandchild_$sig" "$d"
done

d="$(make_clean_wipe_env grandchild_systemd)"
signal_run "$d" TERM --cgroup-mode systemd --load-cmd "$(grandchild_load "$d")"
assert_eq "grandchild_systemd exit status" "143" "$rc"
assert_holders_stopped grandchild_systemd "$d"
assert_not_contains "grandchild_systemd unmounts" "$d/mnt" "$(cat "$d/proc/self/mountinfo")"

for cg_mode in dir systemd; do
    d="$(make_clean_wipe_env "escapee_$cg_mode")"
    signal_run "$d" TERM --cgroup-mode "$cg_mode" --load-cmd "$(escapee_load "$d")"
    assert_eq "escapee_$cg_mode exit status" "143" "$rc"
    assert_holders_stopped "escapee_$cg_mode (left the process group)" "$d"
    assert_not_contains "escapee_$cg_mode unmounts" "$d/mnt" "$(cat "$d/proc/self/mountinfo")"
done

d="$(make_clean_wipe_env ignores_term)"
sed -i 's/^readonly STOP_TERM_TENTHS=100$/readonly STOP_TERM_TENTHS=5/' "$d/bench-run"
signal_run "$d" TERM --load-cmd "trap '' TERM; $(grandchild_load "$d")"
assert_holders_stopped "ignores_term (needs SIGKILL)" "$d"
assert_machine_restored ignores_term "$d"

d="$(make_clean_wipe_env leftover_after_run)"
wipe_run "$d" --load-cmd "sleep 20 >/dev/null 2>&1 & echo \$! >>'$d/log/holders'"
assert_eq "leftover background process does not break the next run" "0" "$rc"
assert_holders_stopped leftover_after_run "$d"

d="$(make_clean_wipe_env unstoppable)"
sed -i -e 's/^readonly STOP_TERM_TENTHS=100$/readonly STOP_TERM_TENTHS=3/' \
    -e 's/^readonly STOP_KILL_TENTHS=100$/readonly STOP_KILL_TENTHS=3/' "$d/bench-run"
# PID 1 is never signalled, so it stands for a process that will not stop.
wipe_run "$d" --load-cmd "echo 1 >>'$d/cg/cgroup.procs'"
[[ "$rc" != 0 ]] && pass "unstoppable workload exits non-zero" || fail "unstoppable workload exits non-zero"
assert_contains "unstoppable workload message" "cannot confirm that the workload stopped" "$err"
assert_eq "unstoppable workload prevents the next run" "1" "$(grep -c '^blkdiscard ' "$d/log/invoked.log")"

for sig in TERM INT; do
    d="$(make_clean_wipe_env "signal_in_mount_$sig")"
    STUB_SIGNAL_IN_MOUNT="$sig" wipe_run "$d" --load-cmd "touch '$d/log/loaded'"
    [[ "$rc" != 0 ]] && pass "signal_in_mount_$sig exits non-zero" || fail "signal_in_mount_$sig exits non-zero"
    assert_contains "signal_in_mount_$sig mounted first" "mount -i -c " "$(cat "$d/log/invoked.log")"
    assert_machine_restored "signal_in_mount_$sig" "$d"
    [[ ! -e "$d/log/loaded" ]] && pass "signal_in_mount_$sig runs no load" || fail "signal_in_mount_$sig runs no load"
done

d="$(make_clean_wipe_env signal_in_mount_foreign)"
STUB_SIGNAL_IN_MOUNT=TERM STUB_MOUNT_DEV=8:9 wipe_run "$d"
assert_contains "unrecognized mount is reported" "not recognized as the new mount" "$err"
assert_not_contains "unrecognized mount is not unmounted" "umount " "$(cat "$d/log/invoked.log")"

# Should fix 3: zombies, mappings without a descriptor.
d="$(make_clean_wipe_env zombie)"
mkdir -p "$d/proc/99/fd" "$d/proc/99/task/99"
printf '99 (defunct) Z 1 1 1 0 -1 4194304 0 0\n' >"$d/proc/99/task/99/stat"
chmod 000 "$d/proc/99/fd"
wipe_run "$d" --prepare-mode blkdiscard
assert_eq "zombie process does not block a wipe" "0" "$rc"
rm -f "$d/log/invoked.log" "$d/log/disk_has_ext4"
mkdir -p "$d/proc/99/task/100/ns"
ln "$d/proc/self/ns/mnt" "$d/proc/99/task/100/ns/mnt"
printf '100 (worker) S 1 1 1 0 -1 4194304 0 0\n' >"$d/proc/99/task/100/stat"
wipe_run "$d" --prepare-mode blkdiscard
assert_refused zombie_leader_with_live_thread "cannot inspect open file descriptors" "$d"
chmod 700 "$d/proc/99/fd"

d="$(make_clean_wipe_env mapped_device)"
mkdir -p "$d/proc/79/fd" "$d/proc/79/map_files"
ln -s "$d/dev/nvme0n1" "$d/proc/79/map_files/7f0000000000-7f0000001000"
wipe_run "$d"
assert_refused mmap_without_descriptor "maps a device in the wipe tree" "$d"
rm "$d/proc/79/map_files/7f0000000000-7f0000001000"
chmod 000 "$d/proc/79/map_files"
wipe_run "$d"
assert_refused unreadable_map_files "cannot inspect open file descriptors or mappings (map_files)" "$d"
chmod 700 "$d/proc/79/map_files"
rmdir "$d/proc/79/map_files"
wipe_run "$d"
assert_refused missing_map_files "cannot inspect open file descriptors or mappings (map_files)" "$d"

# Should fix 4: mkfs leaves nothing to initialise in the background.
d="$(make_clean_wipe_env lazy_init)"
wipe_run "$d" --mkfs-opts "-b 4096"
assert_contains "mkfs disables lazy initialisation" \
    "mkfs.ext4 -E lazy_itable_init=0,lazy_journal_init=0 -b 4096 -- " "$(cat "$d/log/invoked.log")"
assert_contains "dry run shows the mkfs default" "mkfs.ext4 -E lazy_itable_init=0\\,lazy_journal_init=0" \
    "$("$RUN_SCRIPT" "${BASE_ARGS[@]}" --wipe /dev/nvme0n1 --mount-point /mnt)"

# Should fix 5: results of two invocations never mix; --name is not a path.
d="$(make_clean_wipe_env stale_results)"
wipe_run "$d" --runs 4
assert_eq "first campaign with 4 runs succeeds" "0" "$rc"
wipe_run "$d" --erase-signature ext4 --measure-cmd "echo ops_per_s=200"
assert_eq "second campaign with 3 runs succeeds" "0" "$rc"
[[ ! -e "$d/out/run-4-metrics" && ! -e "$d/out/run-4-measure.log" ]] &&
    pass "no result of the earlier run 4 is left beside the new ones" ||
    fail "no result of the earlier run 4 is left beside the new ones"
old_metrics=("$d/out"/previous.*/run-4-metrics "$d/out"/previous.*/summary.json)
[[ -f "${old_metrics[0]}" && -f "${old_metrics[1]}" ]] && pass "earlier results are kept" || fail "earlier results are kept"
for name in a/b .. .; do
    rc=0
    "$RUN_SCRIPT" "${BASE_ARGS[@]}" --name "$name" >/dev/null 2>&1 || rc=$?
    assert_eq "--name $name is a usage error" "2" "$rc"
done

# Should fix 6: --device finds a mount made through /proc/<pid>/fd/<n>.
d="$(make_stub_env env_device_procfd)"
out="$(PATH="$d/bin:$PATH" BENCH_PROC_ROOT="$d/proc" BENCH_SYS_ROOT="$d/sys" \
    STUB_FINDMNT_MAJMIN='259:0 ext4 rw,noatime,data=writeback,nobarrier,errors=remount-ro' \
    "$ENV_SCRIPT" --device /dev/nvme0n1)"
assert_contains "bench_env --device reports the file system" '"filesystem": "ext4"' "$out"
assert_contains "bench_env keeps durability mount flags" '"mount_options": "rw,noatime,data=writeback,nobarrier"' "$out"

# Notes: metadata output, duplicate names, help text, leading zeros.
printf 'old\n' >"$d/meta.json"
ln "$d/meta.json" "$d/meta.link"
PATH="$d/bin:$PATH" BENCH_PROC_ROOT="$d/proc" BENCH_SYS_ROOT="$d/sys" "$ENV_SCRIPT" --out "$d/meta.json"
assert_eq "bench_env --out replaces the file instead of truncating it" "old" "$(cat "$d/meta.link")"
assert_contains "bench_env --out writes the new file" '"schema_version": 1' "$(cat "$d/meta.json")"
rc=0
PATH="$d/bin:$PATH" BENCH_PROC_ROOT="$d/proc" BENCH_SYS_ROOT="$d/sys" \
    "$ENV_SCRIPT" 'db=echo 1.0' 'db=echo 2.0' >/dev/null 2>&1 || rc=$?
assert_eq "bench_env rejects a system named twice" "2" "$rc"
assert_not_contains "help claims no latency percentiles" "p999_us" "$("$RUN_SCRIPT" --help)"
assert_eq "byte stats read leading zeros as decimal" "9 8 10 2" "$(compute_byte_stats 08 09 10)"

echo "=== review T-9.2-4 tests ==="

# The controller sends no signal: record any "kill" it runs.
record_kills() {
    sed -i "s|^set -euo pipefail\$|set -euo pipefail\nkill() { printf '%s\\\\n' \"\$*\" >>'$1/log/kill.log'; builtin kill \"\$@\"; }|" "$1/bench-run"
}
assert_no_kill() {
    local name="$1" d="$2"
    [[ ! -e "$d/log/kill.log" ]] && pass "$name: the controller signals nothing" ||
        fail "$name: the controller signalled: $(tr '\n' ';' <"$d/log/kill.log")"
}

d="$(make_clean_wipe_env between_runs)"
record_kills "$d"
STUB_SIGNAL_SECOND_DISCARD=TERM wipe_run "$d"
assert_eq "signal between two runs exit status" "143" "$rc"
assert_eq "signal between two runs reached the second preparation" "2" "$(grep -c '^blkdiscard ' "$d/log/invoked.log")"
assert_no_kill "signal between two runs" "$d"
assert_machine_restored "signal between two runs" "$d"

# A second fork that does not happen leaves "$!" naming the first supervisor.
d="$(make_clean_wipe_env no_fork)"
record_kills "$d"
sed -i 's/^launch_supervisor() {$/launch_supervisor() {\n    (($2 != 2)) || return 0/' "$d/bench-run"
wipe_run "$d"
[[ "$rc" != 0 ]] && pass "failed fork exits non-zero" || fail "failed fork exits non-zero"
assert_contains "failed fork message" "could not start the workload supervisor" "$err"
assert_no_kill "failed fork" "$d"
assert_machine_restored "failed fork" "$d"

d="$(make_clean_wipe_env no_worker_fork)"
sed -i 's/^    worker = os.fork()$/    raise OSError("Resource temporarily unavailable")/' "$d/bench-run"
wipe_run "$d"
[[ "$rc" != 0 ]] && pass "failed worker fork exits non-zero" || fail "failed worker fork exits non-zero"
assert_contains "failed worker fork message" "cannot start the workload" "$err"
assert_machine_restored "failed worker fork" "$d"

# Orphans under a parent that never reaps them (a container init, for example).
NO_REAP=(python3 -c 'import ctypes, os, sys
ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)
child = os.fork()
if child == 0:
    os.execvp(sys.argv[1], sys.argv[1:])
code = os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
sys.exit(code if code >= 0 else 128 - code)')
d="$(make_clean_wipe_env zombie_orphan)"
wipe_args "$d"
rc=0
err="$(PATH="$d/bin:$PATH" "${NO_REAP[@]}" "${SIG_WRAP[@]}" "$d/bench-run" "${WIPE_ARGS[@]}" \
    --load-cmd "sleep 20 >/dev/null 2>&1 & echo \$! >>'$d/log/holders'" 2>&1)" || rc=$?
assert_eq "zombie left in the group does not fail the run" "0" "$rc"
assert_not_contains "zombie left in the group is not reported as running" "cannot confirm" "$err"
assert_holders_stopped zombie_orphan "$d"

# A zombie that stays in the group: its parent left the group and never reaps.
d="$(make_clean_wipe_env zombie_held)"
sed -i -e 's/^readonly STOP_TERM_TENTHS=100$/readonly STOP_TERM_TENTHS=5/' \
    -e 's/^readonly STOP_KILL_TENTHS=100$/readonly STOP_KILL_TENTHS=5/' "$d/bench-run"
cat >"$d/hold_zombie.py" <<'PY'
import os, sys, time
if os.fork() == 0:
    os._exit(0)
os.setpgid(0, 0)
with open(sys.argv[1], "w") as out:
    out.write("%d\n" % os.getpid())
time.sleep(8)
PY
wipe_run "$d" --load-cmd "python3 '$d/hold_zombie.py' '$d/log/holders' >/dev/null 2>&1 & sleep 1"
assert_not_contains "a held zombie counts as stopped" "cannot confirm" "$err"
assert_contains "the escaped holder is reported" "outside the workload process group" "$err"
[[ "$rc" != 0 ]] && pass "an escaped process fails the run" || fail "an escaped process fails the run"
holder="$(cat "$d/log/holders")"
pid_running "$holder" && pass "an escaped process is not hunted" || fail "an escaped process is not hunted"
assert_eq "an escaped process prevents the next run" "1" "$(grep -c '^blkdiscard ' "$d/log/invoked.log")"
kill -KILL "$holder" 2>/dev/null || true

# Killing the script itself still stops the workload (the control pipe closes).
d="$(make_clean_wipe_env controller_killed)"
signal_run "$d" KILL --load-cmd "$(grandchild_load "$d")"
waited=0
while pid_running "$(cat "$d/log/holders")" && ((waited < 50)); do
    sleep 0.1
    waited=$((waited + 1))
done
assert_holders_stopped "SIGKILL of bench-run" "$d"

# Nothing found on PATH takes part in a decision about wiping.
for tool in awk sort paste tr grep sed cut; do
    d="$(make_clean_wipe_env "shadow_$tool")"
    mkdir -p "$d/shadow"
    printf '#!/bin/sh\n/usr/bin/cat >/dev/null\nexit 0\n' >"$d/shadow/$tool"
    chmod +x "$d/shadow/$tool"
    printf 'zfs_member 0x3f000 1234567\n' >"$d/log/signatures"
    wipe_args "$d"
    rc=0
    err="$(PATH="$d/shadow:$d/bin:$PATH" "$d/bench-run" "${WIPE_ARGS[@]}" </dev/null 2>&1)" || rc=$?
    assert_refused "shadowed_$tool" "carries on-disk signatures: zfs_member" "$d"
done

rc=0
err="$(bash -c 'source "$1"
    probe_signatures() { SIGNATURES="   "$'\''\n'\''; }
    WIPE_DEV=/fake/disk
    authorize_signatures
    echo AUTHORIZED' _ "$RUN_SCRIPT" 2>&1)" || rc=$?
assert_contains "signatures that cannot be named are refused" "cannot name the signatures" "$err"
assert_not_contains "signatures that cannot be named are not authorized" "AUTHORIZED" "$err"

# wipefs pads its columns, so a partial discard changes the text of a line.
d="$(make_clean_wipe_env padded)"
printf 'gpt 0x200\ngpt 0x13ffffe00\nPMBR 0x1fe\n' >"$d/log/signatures"
STUB_PARTIAL_DISCARD='gpt 0x200' wipe_run "$d" --prepare-mode blkdiscard --erase-signature gpt,PMBR
assert_eq "a surviving authorized signature is recognized whatever the padding" "0" "$rc"
[[ "$rc" == 0 ]] || tail -n 8 <<<"$err" >&2

# --device given as a by-id link.
d="$(make_stub_env env_device_link)"
ln -s nvme0n1 "$d/dev/by-id-ssd"
rm "$d/bin/readlink" # the stub does not follow links
out="$(PATH="$d/bin:$PATH" BENCH_PROC_ROOT="$d/proc" BENCH_SYS_ROOT="$d/sys" \
    STUB_FINDMNT_MAJMIN='259:0 ext4 rw,noatime' STUB_LSBLK_PKNAME='' \
    "$ENV_SCRIPT" --device "$d/dev/by-id-ssd")"
assert_contains "bench_env --device follows a link" '"filesystem": "ext4"' "$out"

echo "=== review T-9.2-5 tests ==="

# Check the fake membership file before the next worker can overwrite it.
d="$(make_clean_wipe_env cgroup_reset)"
STUB_EMPTY_CGROUP="$d/cg/cgroup.procs" wipe_run "$d" --prepare-mode blkdiscard
assert_eq "fake cgroup starts empty in all three runs" "0" "$rc"
assert_not_contains "supervisor startup sees no stale PIDs" "stale cgroup membership" "$err"

# A workload can reopen a leaked control FIFO as a writer. Unrelated inherited
# fds must also be gone, even when the caller left them inheritable.
d="$(make_clean_wipe_env workload_fds)"
exec {extra_fd}<"$d/dev/nvme0n1"
wipe_run "$d" --prepare-mode blkdiscard --load-cmd "ls -l /proc/self/fd >'$d/log/fds'"
exec {extra_fd}<&-
assert_eq "workload fd probe succeeds" "0" "$rc"
assert_not_contains "workload cannot reopen the control FIFO" ".control." "$(cat "$d/log/fds")"
assert_not_contains "workload inherits no device descriptor" "$d/dev/nvme0n1" "$(cat "$d/log/fds")"

# Wait for the leader to become a zombie before announcing that the helper is
# ready. The live thread has a bounded lifetime even if cleanup fails.
cat >"$TMP/threaded.py" <<'PY'
import ctypes, os, pathlib, sys, threading, time

mode, ready, release = sys.argv[1:]
if mode == "escaped":
    os.setsid()

def run():
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        with open("/proc/self/stat", "rb") as source:
            if source.read().rsplit(b")", 1)[1].split()[0] == b"Z":
                pathlib.Path(ready).write_text("%d\n" % os.getpid())
                break
        time.sleep(0.01)
    while time.monotonic() < deadline and not os.path.exists(release):
        time.sleep(0.02)
    os._exit(0)

threading.Thread(target=run).start()
ctypes.CDLL(None).pthread_exit(None)
PY
for mode in group escaped; do
    d="$(make_clean_wipe_env "threaded_$mode")"
    wipe_run "$d" --prepare-mode blkdiscard \
        --load-cmd "rm -f '$d/log/ready'; python3 '$TMP/threaded.py' '$mode' '$d/log/ready' '$d/log/release' &
            for ((tries = 0; tries < 100; tries++)); do
                if [[ -s '$d/log/ready' ]]; then cat '$d/log/ready' >>'$d/log/pids'; exit 0; fi
                sleep 0.02
            done
            exit 1"
    if [[ "$mode" == group ]]; then
        assert_eq "threaded workload is stopped successfully" "0" "$rc"
        assert_contains "zombie leaders with live threads trigger shutdown" \
            "stopping workload processes that are still running" "$err"
        live=0
        if [[ -s "$d/log/pids" ]]; then
            while read -r pid; do
                if pid_running "$pid"; then live=$((live + 1)); fi
            done <"$d/log/pids"
            assert_eq "no thread in the workload group survives" "0" "$live"
        else
            fail "the threaded workload recorded no PIDs"
        fi
    else
        assert_eq "escaped live thread makes the run fail" "1" "$rc"
        assert_contains "escaped live thread is reported" "outside the workload process group" "$err"
    fi
    touch "$d/log/release"
done

if python3 - "$RUN_SCRIPT" "$TMP" <<'PY'
import ctypes, errno, io, os, pathlib, signal, subprocess, sys, time, traceback
from unittest.mock import patch

source = pathlib.Path(sys.argv[1]).read_text()
directory = pathlib.Path(sys.argv[2])
supervisor = source.split("readonly SUPERVISOR_PY='", 1)[1].split("\n'\n", 1)[0]
args = ["", "", "", "", str(directory / "stopped"), "5", "5", str(os.getpid())]
sys.argv[1:] = args
scope = {}
exec(supervisor.split("\nquiet =", 1)[0], scope)


def read_proc():
    with patch("builtins.open", side_effect=PermissionError()):
        assert scope["stat"](2) is None
    with patch("builtins.open", return_value=io.BytesIO(b"1 (truncated)")):
        assert scope["stat"](2) is None
    with patch("os.listdir", return_value=["42"]), patch("builtins.open", side_effect=PermissionError()):
        assert scope["running"](42), "an unreadable task cannot be confirmed stopped"


def open_pidfd():
    for code in (errno.ENOENT, errno.EINVAL):
        with patch.dict(scope, stat=lambda pid: ("S", 1, 1, b"100")), \
                patch("os.pidfd_open", side_effect=OSError(code, os.strerror(code))):
            scope["signal_member"](42, signal.SIGTERM)


def reap_orphans():
    assert ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0
    read_end, write_end = os.pipe()
    worker = os.fork()
    if worker == 0:
        os.close(read_end)
        orphan = os.fork()
        if orphan == 0:
            os._exit(0)
        os.write(write_end, str(orphan).encode())
        os._exit(0)
    os.close(write_end)
    with os.fdopen(read_end) as ready:
        orphan = int(ready.read())
    try:
        for child in (worker, orphan):
            os.waitid(os.P_PID, child, os.WEXITED | os.WNOWAIT)
        scope["worker"] = worker
        scope["reap_orphans"]()
        assert not pathlib.Path("/proc", str(orphan)).exists(), "the orphan was not reaped"
        assert os.waitid(os.P_PID, worker, os.WEXITED | os.WNOWAIT).si_pid == worker
    finally:
        for child in (worker, orphan):
            try:
                os.waitpid(child, 0)
            except ChildProcessError:
                pass


def stop_threaded_worker():
    ready = directory / "worker-ready"
    release = directory / "worker-release"
    with subprocess.Popen([sys.executable, "-I", "-S", "-c", supervisor, *args,
                           sys.executable, str(directory / "threaded.py"), "group",
                           str(ready), str(release)], stdin=subprocess.PIPE) as parent:
        try:
            deadline = time.monotonic() + 3
            while not ready.exists() and time.monotonic() < deadline:
                time.sleep(0.02)
            assert ready.exists(), "the worker leader did not exit"
            parent.stdin.close()
            try:
                assert parent.wait(timeout=2) == 143
            except subprocess.TimeoutExpired:
                raise AssertionError("the supervisor did not stop the threaded worker") from None
            assert (directory / "stopped").read_text() == "stopped\n"
        finally:
            release.touch()


failed = False
for check in (read_proc, open_pidfd, reap_orphans, stop_threaded_worker):
    try:
        check()
    except Exception:
        print("Failed " + check.__name__, file=sys.stderr, flush=True)
        traceback.print_exc()
        failed = True
sys.exit(failed)
PY
then
    pass "supervisor handles proc races, reaps orphans, and stops a threaded worker"
else
    fail "supervisor handles proc races, reaps orphans, and stops a threaded worker"
fi

d="$(make_clean_wipe_env reused_supervisor)"
# Simulate the kernel assigning the previous background PID to a live job.
sed -i '/^    ) <\&"\$CONTROL_READ_FD" \&$/a\    PREVIOUS_BACKGROUND="$!"' "$d/bench-run"
wipe_run "$d" --prepare-mode blkdiscard
assert_eq "a live supervisor with a reused PID is adopted" "0" "$rc"

d="$(make_clean_wipe_env reaped_supervisor)"
sed -i '/^me = os.getpid()$/a\os._exit(126)' "$d/bench-run"
# Simulate an unrelated process appearing at the reaped supervisor PID.
sed -i '/^stop_workload() {$/i\supervisor_is_running() { echo "polled a reaped supervisor" >\&2; return 1; }' "$d/bench-run"
wipe_run "$d" --prepare-mode blkdiscard
assert_contains "supervisor without a status fails closed" "did not confirm" "$err"
assert_not_contains "a waited supervisor is never polled" "polled a reaped supervisor" "$err"

for phase in warmup measure; do
    d="$(make_clean_wipe_env "${phase}_stderr")"
    wipe_run "$d" --prepare-mode blkdiscard --"${phase}"-cmd \
        "rm -f '$d/log/ready'
         setsid bash -c 'touch \"\$1\"; for ((i=0; i<100; i++)); do
             if [[ -e \"\$2\" ]]; then break; fi; sleep 0.03
         done; touch \"\$3\"' _ '$d/log/ready' '$d/log/release' '$d/log/finished' >/dev/null &
         for ((i=0; i<100; i++)); do
             if [[ -e '$d/log/ready' ]]; then echo ops_per_s=100; exit 0; fi; sleep 0.01
         done
         exit 1"
    assert_contains "escaped $phase child is reported" "outside the workload process group" "$err"
    [[ ! -e "$d/log/finished" ]] && pass "escaped $phase child does not hold caller stderr" ||
        fail "escaped $phase child does not hold caller stderr"
    touch "$d/log/release"
done

d="$(make_stub_env env_mapper_link)"
mkdir -p "$d/sys/block/dm-0"
printf '253:0\n' >"$d/sys/block/dm-0/dev"
ln -s dm-0 "$d/dev/mapper-ssd"
rm "$d/bin/readlink"
out="$(PATH="$d/bin:$PATH" BENCH_PROC_ROOT="$d/proc" BENCH_SYS_ROOT="$d/sys" \
    STUB_FINDMNT_MAJMIN='253:0 ext4 rw,noatime' STUB_LSBLK_PKNAME=nvme0n1 \
    "$ENV_SCRIPT" --device "$d/dev/mapper-ssd")"
assert_contains "bench_env finds the mount for a device-mapper link" '"filesystem": "ext4"' "$out"

echo "=== review-tools Part A tests (A1..A6) ==="

# A1, A3 (atomic status), A5 (thread turnover): supervisor unit checks
if python3 - "$RUN_SCRIPT" "$TMP" <<'PY'
import errno, io, os, pathlib, signal, sys, time, traceback
from unittest.mock import patch

source = pathlib.Path(sys.argv[1]).read_text()
directory = pathlib.Path(sys.argv[2])
supervisor = source.split("readonly SUPERVISOR_PY='", 1)[1].split("\n'\n", 1)[0]
status_file = directory / "a3-status"
args = ["", "", "", "", str(status_file), "5", "5", str(os.getpid())]
sys.argv[1:] = args
scope = {}
exec(supervisor.split("\nquiet =", 1)[0], scope)


def a1_listdir_eintr_retried():
    calls = {"n": 0}
    def flaky_listdir(path):
        calls["n"] += 1
        if calls["n"] == 1:
            raise InterruptedError(errno.EINTR, "Interrupted system call", path)
        return ["1"]
    with patch("os.listdir", side_effect=flaky_listdir):
        assert scope["processes"]() == [1]

    calls2 = {"n": 0}
    def flaky_tasks(path):
        calls2["n"] += 1
        if calls2["n"] == 1:
            raise InterruptedError(errno.EINTR, "Interrupted system call", path)
        return ["42"]
    with patch("os.listdir", side_effect=flaky_tasks), \
            patch.dict(scope, read_stat=lambda p: ("S", 1, 1, b"100")):
        assert scope["running"](42) is True


def a1_sigchld_sa_restart():
    assert "signal.siginterrupt(signal.SIGCHLD, False)" in supervisor, \
        "SUPERVISOR_PY must set SA_RESTART on SIGCHLD"


def a3_atomic_status_write():
    replaced = []
    real_replace = os.replace
    def spy_replace(src, dst):
        replaced.append((src, dst))
        return real_replace(src, dst)
    with patch("os.replace", side_effect=spy_replace), \
            patch("os._exit", side_effect=SystemExit(0)):
        try:
            scope["finish"]("stopped", 0)
        except SystemExit as exc:
            assert exc.code == 0
    assert len(replaced) == 1, f"expected atomic os.replace, got {replaced}"
    assert replaced[0][0] != str(status_file) and replaced[0][1] == str(status_file)
    assert status_file.read_text() == "stopped\n"


def a5_running_thread_turnover():
    snapshots = iter([["42", "43"], ["42", "44"]])
    def fake_stat(path):
        if path.endswith("/42/stat"):
            return ("Z", 1, 1, b"100")
        if path.endswith("/43/stat"):
            return None
        if path.endswith("/44/stat"):
            return ("S", 1, 1, b"101")
        return None
    with patch("os.listdir", side_effect=lambda p: next(snapshots)), \
            patch.dict(scope, read_stat=fake_stat):
        assert scope["running"](42) is True, \
            "retiring thread 43 must trigger rescan to find replacement thread 44"


failed = False
for check in (a1_listdir_eintr_retried, a1_sigchld_sa_restart, a3_atomic_status_write, a5_running_thread_turnover):
    try:
        check()
    except Exception:
        print("Failed " + check.__name__, file=sys.stderr, flush=True)
        traceback.print_exc()
        failed = True
sys.exit(failed)
PY
then
    pass "A1/A3/A5: supervisor EINTR retry, SA_RESTART, atomic status rename, thread turnover"
else
    fail "A1/A3/A5: supervisor EINTR retry, SA_RESTART, atomic status rename, thread turnover"
fi

# A1: EINTR during shutdown must not skip SIGKILL / cgroup.kill
d="$(make_clean_wipe_env a1_eintr_shutdown)"
sed -i 's/^readonly STOP_TERM_TENTHS=100$/readonly STOP_TERM_TENTHS=5/' "$d/bench-run"
wipe_run "$d" --prepare-mode blkdiscard --load-cmd \
    "setsid bash -c 'trap \"\" TERM; exec sleep 20' </dev/null >/dev/null 2>&1 &
     daemon=\$!
     echo \"\$daemon\" >>'$d/log/holders'
     echo \"\$daemon\" >>'$d/cg/cgroup.procs'
     for _ in \$(seq 1 15); do sleep 0.2 >/dev/null 2>&1 & done
     sleep 20 >/dev/null 2>&1 &
     echo \$! >>'$d/log/holders'"
assert_eq "A1: a1_eintr_during_shutdown_cgroup_kill exits 0" "0" "$rc"
assert_not_contains "A1: no Interrupted system call error" "Interrupted system call" "$err"
assert_holders_stopped "A1: a1_eintr_during_shutdown_cgroup_kill" "$d"

# A2: final run must not write status=ok before final unmount or cgroup restore
d="$(make_clean_wipe_env a2_final_mount)"
wipe_run "$d" --load-cmd \
    "if [ \"\$BENCH_RUN_INDEX\" = 3 ]; then sed -i 's/^99 /100 /' '$d/proc/self/mountinfo'; fi"
[[ "$rc" != 0 ]] && pass "A2: a2_final_run_replaced_mount_not_ok exits non-zero" ||
    fail "A2: a2_final_run_replaced_mount_not_ok exits non-zero"
assert_contains "A2: a2_final_run_replaced_mount_not_ok message" "prepared mount was replaced" "$err"
if python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); assert d["status"] != "ok", d' "$d/out/summary.json"; then
    pass "A2: a2_final_run_replaced_mount_not_ok summary status is not ok"
else
    fail "A2: a2_final_run_replaced_mount_not_ok summary status is not ok"
fi

d="$(make_clean_wipe_env a2_final_cgroup)"
wipe_run "$d" --prepare-mode blkdiscard \
    --measure-cmd "chmod 444 '$d/cg/memory.max'; echo ops_per_s=100"
chmod 644 "$d/cg/memory.max"
[[ "$rc" != 0 ]] && pass "A2: a2_final_run_cgroup_restore_fail_not_ok exits non-zero" ||
    fail "A2: a2_final_run_cgroup_restore_fail_not_ok exits non-zero"
assert_contains "A2: a2_final_run_cgroup_restore_fail_not_ok message" "cannot restore" "$err"
if python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); assert d["status"] != "ok", d' "$d/out/summary.json"; then
    pass "A2: a2_final_run_cgroup_restore_fail_not_ok summary status is not ok"
else
    fail "A2: a2_final_run_cgroup_restore_fail_not_ok summary status is not ok"
fi

# A3: jobs -r -p ignores exited (Done) job; controller reaps supervisor before exiting on signal
if bash -c '
    source "$1"
    rc=0
    check_done() {
        if supervisor_is_running "$p"; then rc=1; fi
    }
    trap check_done USR1
    true &
    p=$!
    while kill -0 "$p" 2>/dev/null; do :; done
    kill -USR1 "$$"
    wait "$p" 2>/dev/null || true
    exit "$rc"
' _ "$RUN_SCRIPT"; then
    pass "A3: a3_jobs_r_p ignores exited Done job"
else
    fail "A3: a3_jobs_r_p ignores exited Done job"
fi

d="$(make_clean_wipe_env a3_reap_sup)"
python3 - "$d/bench-run" "$d/log/sup_pid" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
sup_file = json.dumps(sys.argv[2])
txt = p.read_text()
old1 = "me = os.getpid()"
new1 = f"me = os.getpid()\nwith open({sup_file}, \"w\") as _sf:\n    _sf.write(\"%d\\n\" % me)"
old2 = "    os._exit(code)"
new2 = "    time.sleep(0.4)\n    os._exit(code)"
assert txt.count(old1) == 1 and txt.count(old2) == 1
p.write_text(txt.replace(old1, new1, 1).replace(old2, new2, 1))
PY
signal_run "$d" TERM --load-cmd "$(grandchild_load "$d")"
assert_eq "A3: a3_supervisor_reaped_before_exit status" "143" "$rc"
sup_pid="$(cat "$d/log/sup_pid" 2>/dev/null || true)"
if [[ -n "$sup_pid" ]] && ! pid_running "$sup_pid"; then
    pass "A3: a3_supervisor_reaped_before_exit supervisor gone on controller exit"
else
    fail "A3: a3_supervisor_reaped_before_exit supervisor still running (pid=$sup_pid)"
fi
assert_holders_stopped "A3: a3_supervisor_reaped_before_exit" "$d"
assert_machine_restored "A3: a3_supervisor_reaped_before_exit" "$d"

# A4: zero measurement throughput is rejected
for zero_val in 0 0.0; do
    d="$(make_clean_wipe_env "a4_zero_${zero_val//./_}")"
    wipe_run "$d" --prepare-mode blkdiscard --measure-cmd "echo ops_per_s=$zero_val"
    [[ "$rc" != 0 ]] && pass "A4: a4_zero_measure_ops_rejected ($zero_val) exits non-zero" ||
        fail "A4: a4_zero_measure_ops_rejected ($zero_val) exits non-zero"
    if python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); assert d["status"] != "ok", d' "$d/out/summary.json"; then
        pass "A4: a4_zero_measure_ops_rejected ($zero_val) summary status is not ok"
    else
        fail "A4: a4_zero_measure_ops_rejected ($zero_val) summary status is not ok"
    fi
done

# A6: SIGQUIT handled like other signals; state flags set before writing cgroup limits
d="$(make_clean_wipe_env a6_sigquit)"
signal_run "$d" QUIT --load-cmd "$(grandchild_load "$d")"
assert_eq "A6: a6_sigquit_cleanup exit status" "131" "$rc"
assert_holders_stopped "A6: a6_sigquit_cleanup" "$d"
assert_machine_restored "A6: a6_sigquit_cleanup" "$d"

d="$(make_clean_wipe_env a6_flag_order)"
if bash -c '
    source "$1"
    CGROUP_MODE=dir
    CGROUP_DIR="$2/cg"
    MEM_LIMIT_BYTES=1073741824
    CHANGED_CGROUP_MEM_MAX=0
    CHANGED_CGROUP_SWAP_MAX=0
    mem_checked=0
    swap_checked=0
    bad=0
    check_flag() {
        case "$BASH_COMMAND" in
            *"memory.max"*)
                if [[ "$BASH_COMMAND" == *printf* ]]; then
                    mem_checked=1
                    ((CHANGED_CGROUP_MEM_MAX == 1)) || bad=1
                fi ;;
            *"memory.swap.max"*)
                if [[ "$BASH_COMMAND" == *printf* ]]; then
                    swap_checked=1
                    ((CHANGED_CGROUP_SWAP_MAX == 1)) || bad=1
                fi ;;
        esac
    }
    set -T
    trap check_flag DEBUG
    prepare_cgroup_dir_for_run
    trap - DEBUG
    ((bad == 0 && mem_checked == 1 && swap_checked == 1))
' _ "$RUN_SCRIPT" "$d"; then
    pass "A6: a6_cgroup_flag_before_write sets flags before writing limits"
else
    fail "A6: a6_cgroup_flag_before_write sets flags before writing limits"
fi

echo "=== bench-server.sh tests (Findings 1, 2, 3, 6, 7, 9, Note 10) ==="
BS="$TMP/bench-server"
mkdir -p "$BS/out" "$BS/proc/self" "$BS/sys/block/nvme0n1" "$BS/sys/fs/cgroup/bench-test.scope"

# Harmless fake TCP server written in Python:
#   fake_server.py <port> <mode> [pid_out_file]
# Modes: normal | ignore_term | no_bind | exit_fast
cat >"$BS/fake_server.py" <<'PY'
import os
import signal
import socket
import sys
import time

port = int(sys.argv[1])
mode = sys.argv[2]
pid_marker = sys.argv[3] if len(sys.argv) > 3 else ""

if pid_marker:
    with open(pid_marker, "w") as f:
        f.write(f"{os.getpid()}\n")

if mode == "exit_fast":
    sys.exit(1)

if mode == "ignore_term":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
elif mode == "exit_1_on_term":
    def _fail_stop(_sig, _frame):
        sys.exit(1)
    signal.signal(signal.SIGTERM, _fail_stop)
else:
    def _stop(_sig, _frame):
        sys.exit(0)
    signal.signal(signal.SIGTERM, _stop)

if mode == "no_bind":
    time.sleep(30)
    sys.exit(0)

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", port))
srv.listen(8)
srv.settimeout(0.2)
while True:
    try:
        conn, _ = srv.accept()
        conn.close()
    except socket.timeout:
        pass
PY

pick_free_port() {
    python3 - <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

# 1. Start, identity (exact server PID + starttime), readiness, and clean stop.
P1="$(pick_free_port)"
PID1="$BS/out/run-1-fake.pid"
LOG1="$BS/out/run-1-fake.log"
MARK1="$BS/fake1.pid"
"$SERVER_SCRIPT" start --pid-file "$PID1" --log "$LOG1" --port "$P1" --ready-timeout 5 \
    -- python3 "$BS/fake_server.py" "$P1" normal "$MARK1"
read -r saved_pid saved_start <"$PID1"
real_pid="$(cat "$MARK1")"
assert_eq "bench-server start records server own PID (not a subshell)" "$real_pid" "$saved_pid"
actual_start="$(awk -F') ' '{ split($NF, a, " "); print a[20] }' "/proc/$real_pid/stat")"
assert_eq "bench-server start records /proc/<pid>/stat starttime" "$actual_start" "$saved_start"
"$SERVER_SCRIPT" stop --pid-file "$PID1" --timeout 5
assert_eq "bench-server stop removes pid file" "0" "$([[ -e "$PID1" ]] && echo 1 || echo 0)"
if pid_running "$real_pid"; then
    kill -KILL "$real_pid" 2>/dev/null || true
    fail "bench-server stop left server process running"
else
    pass "bench-server stop terminated server cleanly"
fi

# 2. Custom --ready-cmd succeeds when server is alive and ready.
P2="$(pick_free_port)"
PID2="$BS/out/run-2-fake.pid"
LOG2="$BS/out/run-2-fake.log"
"$SERVER_SCRIPT" start --pid-file "$PID2" --log "$LOG2" --port "$P2" --ready-timeout 5 \
    --ready-cmd "python3 -c 'import socket; s=socket.create_connection((\"127.0.0.1\", $P2), 0.2); s.close()'" \
    -- python3 "$BS/fake_server.py" "$P2" normal
"$SERVER_SCRIPT" stop --pid-file "$PID2" --timeout 5
pass "bench-server start/stop with custom --ready-cmd"

# 3. Port already in use is refused BEFORE launching the new server (Finding 9).
P3="$(pick_free_port)"
python3 "$BS/fake_server.py" "$P3" normal </dev/null >/dev/null 2>&1 &
occ_pid=$!
for _ in $(seq 1 40); do
    python3 -c "import socket; s=socket.create_connection(('127.0.0.1', $P3), 0.1); s.close()" 2>/dev/null && break
    sleep 0.05
done
MARK3="$BS/should-not-start.pid"
rc=0
err="$("$SERVER_SCRIPT" start --pid-file "$BS/out/run-3-fake.pid" --log "$BS/out/run-3-fake.log" \
    --port "$P3" --ready-timeout 2 -- python3 "$BS/fake_server.py" "$P3" normal "$MARK3" 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server refuses busy port" || fail "bench-server refuses busy port"
assert_contains "bench-server busy port message" "already in use" "$err"
assert_eq "bench-server did not launch new server on busy port" "0" "$([[ -e "$MARK3" ]] && echo 1 || echo 0)"
if kill -0 "$occ_pid" 2>/dev/null; then
    pass "bench-server left existing listener untouched"
else
    fail "bench-server disturbed existing listener"
fi
kill -TERM "$occ_pid" 2>/dev/null || true
wait "$occ_pid" 2>/dev/null || true

# 4. Server that crashes immediately fails fast without waiting for timeout.
P4="$(pick_free_port)"
rc=0
err="$("$SERVER_SCRIPT" start --pid-file "$BS/out/run-4-fake.pid" --log "$BS/out/run-4-fake.log" \
    --port "$P4" --ready-timeout 10 -- python3 "$BS/fake_server.py" "$P4" exit_fast 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server start fails when server crashes early" || fail "bench-server start fails when server crashes early"
assert_contains "bench-server early crash message" "exited" "$err"
assert_eq "bench-server cleans pid file after early crash" "0" "$([[ -e "$BS/out/run-4-fake.pid" ]] && echo 1 || echo 0)"

# 5. Readiness timeout cleans up the started server and fails.
P5="$(pick_free_port)"
MARK5="$BS/timeout5.pid"
rc=0
err="$("$SERVER_SCRIPT" start --pid-file "$BS/out/run-5-fake.pid" --log "$BS/out/run-5-fake.log" \
    --port "$P5" --ready-timeout 0.3 -- python3 "$BS/fake_server.py" "$P5" no_bind "$MARK5" 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server start fails on readiness timeout" || fail "bench-server start fails on readiness timeout"
assert_contains "bench-server timeout message" "did not become ready" "$err"
assert_eq "bench-server removes pid file on timeout" "0" "$([[ -e "$BS/out/run-5-fake.pid" ]] && echo 1 || echo 0)"
if [[ -f "$MARK5" ]] && pid_running "$(cat "$MARK5")"; then
    kill -KILL "$(cat "$MARK5")" 2>/dev/null || true
    fail "bench-server left timed-out server running"
else
    pass "bench-server stopped timed-out server"
fi

# 6. Server that died earlier: stop MUST return nonzero error (Finding 2).
P6="$(pick_free_port)"
PID6="$BS/out/run-6-fake.pid"
"$SERVER_SCRIPT" start --pid-file "$PID6" --log "$BS/out/run-6-fake.log" --port "$P6" --ready-timeout 5 \
    -- python3 "$BS/fake_server.py" "$P6" normal
read -r pid6 _ <"$PID6"
kill -KILL "$pid6" 2>/dev/null || true
for _ in $(seq 1 40); do
    pid_running "$pid6" || break
    sleep 0.05
done
rc=0
err="$("$SERVER_SCRIPT" stop --pid-file "$PID6" --timeout 2 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server stop fails if server died earlier" || fail "bench-server stop fails if server died earlier"
assert_contains "bench-server died earlier message" "not running" "$err"

# 7. PID reuse / starttime mismatch: stop refuses to signal unrelated process (Finding 2).
sleep 30 </dev/null >/dev/null 2>&1 &
innocent_pid=$!
PID7="$BS/out/run-7-fake.pid"
printf '%s 9999999999999\n' "$innocent_pid" >"$PID7"
rc=0
err="$("$SERVER_SCRIPT" stop --pid-file "$PID7" --timeout 2 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server stop fails on starttime mismatch" || fail "bench-server stop fails on starttime mismatch"
if kill -0 "$innocent_pid" 2>/dev/null; then
    pass "bench-server stop did not signal unrelated process on PID reuse"
else
    fail "bench-server stop killed unrelated process!"
fi
kill -TERM "$innocent_pid" 2>/dev/null || true
wait "$innocent_pid" 2>/dev/null || true

# 8. Server ignores SIGTERM: bounded wait then SIGKILL with ERROR exit (Finding 2).
P8="$(pick_free_port)"
PID8="$BS/out/run-8-fake.pid"
MARK8="$BS/ignore8.pid"
"$SERVER_SCRIPT" start --pid-file "$PID8" --log "$BS/out/run-8-fake.log" --port "$P8" --ready-timeout 5 \
    -- python3 "$BS/fake_server.py" "$P8" ignore_term "$MARK8"
pid8="$(cat "$MARK8")"
rc=0
err="$("$SERVER_SCRIPT" stop --pid-file "$PID8" --timeout 0.4 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server stop returns error when SIGKILL is needed" || fail "bench-server stop returns error when SIGKILL is needed"
assert_contains "bench-server SIGKILL message" "sent SIGKILL" "$err"
if pid_running "$pid8"; then
    kill -KILL "$pid8" 2>/dev/null || true
    fail "bench-server SIGKILL failed to terminate stubborn server"
else
    pass "bench-server SIGKILL terminated stubborn server"
fi

# 8b. Server TERM handler exits 1 during shutdown: stop MUST fail (Blocker 3).
P8B="$(pick_free_port)"
PID8B="$BS/out/run-8b-fake.pid"
MARK8B="$BS/failstop8b.pid"
"$SERVER_SCRIPT" start --pid-file "$PID8B" --log "$BS/out/run-8b-fake.log" --port "$P8B" --ready-timeout 5 \
    -- python3 "$BS/fake_server.py" "$P8B" exit_1_on_term "$MARK8B"
pid8b="$(cat "$MARK8B")"
rc=0
err="$("$SERVER_SCRIPT" stop --pid-file "$PID8B" --timeout 5 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server stop fails when server exits 1 during shutdown" || fail "bench-server stop fails when server exits 1 during shutdown"
assert_contains "bench-server shutdown failure message" "failed during shutdown" "$err"
assert_contains "bench-server shutdown failure reports exit 1" "exit 1" "$err"
assert_eq "bench-server stop removes pid file after shutdown failure" "0" "$([[ -e "$PID8B" ]] && echo 1 || echo 0)"
if pid_running "$pid8b"; then
    kill -KILL "$pid8b" 2>/dev/null || true
    fail "bench-server stop left exit_1_on_term server running"
else
    pass "bench-server stop waited for exit_1_on_term server to exit"
fi

# 8c. bench-server.sh signals strictly through pidfds, never numeric kill (Blocker 4).
if grep -Eq 'kill -(TERM|KILL)\b' "$SERVER_SCRIPT"; then
    fail "bench-server.sh must not signal by numeric PID"
else
    pass "bench-server.sh has no numeric kill -TERM / kill -KILL"
fi
if grep -q 'pidfd_open' "$SERVER_SCRIPT" && grep -q 'pidfd_send_signal' "$SERVER_SCRIPT"; then
    pass "bench-server.sh uses pidfd_open and pidfd_send_signal"
else
    fail "bench-server.sh missing pidfd_open/pidfd_send_signal"
fi

# 8d. Missing control file without a holder stops the verified process via pidfd
#     but MUST fail nonzero because clean exit status cannot be proved.
P8D="$(pick_free_port)"
MARK8D="$BS/direct8d.pid"
python3 "$BS/fake_server.py" "$P8D" normal "$MARK8D" </dev/null >/dev/null 2>&1 &
direct_pid=$!
for _ in $(seq 1 40); do
    [[ -s "$MARK8D" ]] && break
    sleep 0.05
done
direct_start="$(awk -F') ' '{ split($NF, a, " "); print a[20] }' "/proc/$direct_pid/stat")"
PID8D="$BS/out/run-8d-fake.pid"
printf '%s %s\n' "$direct_pid" "$direct_start" >"$PID8D"
rc=0
err="$("$SERVER_SCRIPT" stop --pid-file "$PID8D" --timeout 5 2>&1)" || rc=$?
wait "$direct_pid" 2>/dev/null || true
[[ "$rc" != 0 ]] && pass "bench-server stop fails when control socket is missing and clean exit is unproved" || fail "bench-server stop must fail without control socket and holder"
assert_contains "bench-server missing ctl message" "could not be proved" "$err"
if pid_running "$direct_pid"; then
    kill -KILL "$direct_pid" 2>/dev/null || true
    fail "fallback pidfd stop left process running"
else
    pass "fallback pidfd stop still terminated verified process"
fi

# 8f. Removing .ctl on an exit_1_on_term server MUST still make stop fail.
P8F="$(pick_free_port)"
PID8F="$BS/out/run-8f-fake.pid"
MARK8F="$BS/failstop8f.pid"
"$SERVER_SCRIPT" start --pid-file "$PID8F" --log "$BS/out/run-8f-fake.log" --port "$P8F" --ready-timeout 5 \
    -- python3 "$BS/fake_server.py" "$P8F" exit_1_on_term "$MARK8F"
pid8f="$(cat "$MARK8F")"
rm -f "${PID8F}.ctl"
rc=0
err="$("$SERVER_SCRIPT" stop --pid-file "$PID8F" --timeout 5 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server stop fails on exit_1_on_term even when .ctl is removed" || fail "bench-server stop returned 0 on exit_1_on_term after removing .ctl"
if pid_running "$pid8f"; then
    kill -KILL "$pid8f" 2>/dev/null || true
    fail "bench-server stop left exit_1_on_term server running after .ctl removal"
else
    pass "bench-server stop terminated exit_1_on_term server after .ctl removal"
fi

# 8g. 108-byte PID filename is rejected BEFORE launching the server stub.
P8G="$(pick_free_port)"
LONG_NAME="$(python3 -c 'print("a" * 104 + ".pid")')"
PID8G="$BS/out/$LONG_NAME"
MARK8G="$BS/should-not-launch-8g.pid"
rc=0
err="$("$SERVER_SCRIPT" start --pid-file "$PID8G" --log "$BS/out/run-8g-fake.log" --port "$P8G" --ready-timeout 2 \
    -- python3 "$BS/fake_server.py" "$P8G" normal "$MARK8G" 2>&1)" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server start rejects 108-byte PID filename" || fail "bench-server start accepted 108-byte PID filename"
assert_contains "bench-server long socket filename message" "too long" "$err"
assert_eq "bench-server did not launch stub when PID filename is too long" "0" "$([[ -e "$MARK8G" ]] && echo 1 || echo 0)"

# 8h. SIGTERM during readiness wait stops BOTH the stub and the holder and cleans sidecars.
P8H="$(pick_free_port)"
PID8H="$BS/out/run-8h-fake.pid"
LOG8H="$BS/out/run-8h-fake.log"
MARK8H="$BS/readyterm8h.pid"
"$SERVER_SCRIPT" start --pid-file "$PID8H" --log "$LOG8H" --port "$P8H" --ready-timeout 15 \
    -- python3 "$BS/fake_server.py" "$P8H" no_bind "$MARK8H" >/dev/null 2>&1 &
start8h_pid=$!
for _ in $(seq 1 100); do
    [[ -s "$PID8H" && -s "$MARK8H" ]] && break
    sleep 0.02
done
stub8h_pid="$(cat "$MARK8H" 2>/dev/null || true)"
holder8h_pid="$(awk '/^PPid:/ { print $2 }' "/proc/$stub8h_pid/status" 2>/dev/null || true)"
kill -TERM "$start8h_pid" 2>/dev/null || true
rc=0
wait "$start8h_pid" || rc=$?
[[ "$rc" != 0 ]] && pass "bench-server start exits nonzero on SIGTERM during readiness" || fail "bench-server start returned 0 on SIGTERM"
for _ in $(seq 1 100); do
    if [[ -n "$stub8h_pid" ]] && ! pid_running "$stub8h_pid" && { [[ -z "$holder8h_pid" ]] || ! pid_running "$holder8h_pid"; }; then
        break
    fi
    sleep 0.02
done
if [[ -n "$stub8h_pid" ]] && pid_running "$stub8h_pid"; then
    kill -KILL "$stub8h_pid" 2>/dev/null || true
    fail "SIGTERM during readiness left stub server running"
else
    pass "SIGTERM during readiness stopped stub server"
fi
if [[ -n "$holder8h_pid" ]] && pid_running "$holder8h_pid"; then
    kill -KILL "$holder8h_pid" 2>/dev/null || true
    fail "SIGTERM during readiness left holder running"
else
    pass "SIGTERM during readiness stopped holder"
fi
assert_eq "SIGTERM during readiness cleaned pid and ctl files" "0" "$([[ -e "$PID8H" || -e "${PID8H}.ctl" ]] && echo 1 || echo 0)"

# 8e. CacheLib runbook trace wrapper rejects short 1-second trace with MAX_SEC=86400 (Should Fix 1).
python3 - "$ROOT/docs/bench/cachelib.md" "$BS" <<'PY'
import re, subprocess, sys
from pathlib import Path

doc = Path(sys.argv[1]).read_text()
work = Path(sys.argv[2])
m = re.search(r"replayed_s=.*?printf \\\"ops_per_s=%.0f\\\\n\\\", s/dt\}'", doc, re.S)
assert m, "cachelib.md missing replayed_s/behind_s trace check"

def run_check(summary_text, max_sec=86400, speed=60):
    sf = work / "trace-summary.txt"
    sf.write_text(summary_text)
    script = f"""
set -euo pipefail
sent=$(awk -F= '$1=="sent"{{print $2}}' "{sf}")
err_full=$(awk -F= '$1=="err_full"{{print $2}}' "{sf}")
replayed_s=$(awk -F= '$1=="replayed_s"{{print $2}}' "{sf}")
behind_s=$(awk -F= '$1=="behind_s"{{print $2}}' "{sf}")
if [ "${{sent:-0}}" -le 0 ] || [ "${{err_full:-0}}" -gt 0 ] || \\
  ! awk -v span="${{replayed_s:-}}" -v beh="${{behind_s:-}}" -v max_s="{max_sec}" -v spd="{speed}" \\
    'BEGIN {{
      if (span !~ /^[0-9]+$/ || beh !~ /^[0-9]+(\\.[0-9]+)?$/) exit 1;
      if (max_s > 0 && (span + 1) * 100 < max_s * 95) exit 1;
      if (max_s > 0 && beh * spd * 100 > max_s * 5) exit 1;
      exit 0;
    }}'; then
  exit 1
fi
exit 0
"""
    return subprocess.run(["/bin/bash", "-c", script]).returncode

assert run_check("sent=10\nerr_full=0\nreplayed_s=1\nbehind_s=0.000\n") != 0, "1s trace must fail"
assert run_check("sent=10\nerr_full=0\nreplayed_s=86400\nbehind_s=72.001\n") != 0, "late trace must fail"
assert run_check("sent=10\nerr_full=0\nreplayed_s=86400\nbehind_s=0.125\n") == 0, "valid trace must pass"
PY
pass "cachelib.md trace wrapper rejects short 1s trace and excessive lag under MAX_SEC=86400"

# 9. sectors subcommand records field 7 endpoints for shutdown-flush separation (Finding 6).
printf '0 0 0 0 0 0 1000 0 0 0 0\n' >"$BS/sys/block/nvme0n1/stat"
BENCH_SYS_ROOT="$BS/sys" "$SERVER_SCRIPT" sectors --drive /dev/nvme0n1 --out "$BS/out/run-1-sectors-before-measure.txt"
printf '0 0 0 0 0 0 1500 0 0 0 0\n' >"$BS/sys/block/nvme0n1/stat"
BENCH_SYS_ROOT="$BS/sys" "$SERVER_SCRIPT" sectors --drive nvme0n1 --out "$BS/out/run-1-sectors-before-stop.txt"
printf '0 0 0 0 0 0 1620 0 0 0 0\n' >"$BS/sys/block/nvme0n1/stat"
BENCH_SYS_ROOT="$BS/sys" "$SERVER_SCRIPT" sectors --drive nvme0n1 --out "$BS/out/run-1-sectors-after-stop.txt"
assert_eq "sectors before measure" "1000" "$(cat "$BS/out/run-1-sectors-before-measure.txt")"
assert_eq "sectors before stop" "1500" "$(cat "$BS/out/run-1-sectors-before-stop.txt")"
assert_eq "sectors after stop" "1620" "$(cat "$BS/out/run-1-sectors-after-stop.txt")"

# 10. mem-peak subcommand reads memory.peak of own cgroup (Finding 7).
printf '0::/bench-test.scope\n' >"$BS/proc/self/cgroup"
printf '134217728\n' >"$BS/sys/fs/cgroup/bench-test.scope/memory.peak"
printf '67108864\n' >"$BS/sys/fs/cgroup/bench-test.scope/memory.current"
BENCH_PROC_ROOT="$BS/proc" BENCH_SYS_ROOT="$BS/sys" \
    "$SERVER_SCRIPT" mem-peak --out "$BS/out/run-1-memory-peak.txt"
mem_out="$(cat "$BS/out/run-1-memory-peak.txt")"
assert_contains "mem-peak records memory_peak_bytes" "memory_peak_bytes=134217728" "$mem_out"
assert_contains "mem-peak records memory_current_bytes" "memory_current_bytes=67108864" "$mem_out"
rm -f "$BS/sys/fs/cgroup/bench-test.scope/memory.peak"
rc=0
BENCH_PROC_ROOT="$BS/proc" BENCH_SYS_ROOT="$BS/sys" \
    "$SERVER_SCRIPT" mem-peak --out "$BS/out/run-1-memory-peak-fail.txt" >/dev/null 2>&1 || rc=$?
[[ "$rc" != 0 ]] && pass "mem-peak fails when memory.peak is missing" || fail "mem-peak fails when memory.peak is missing"

# 11. Per-run filename convention run-<index>-<kind>.<ext> is archived by bench-run.sh (Finding 3).
ARC_DIR="$BS/archive-test"
mkdir -p "$ARC_DIR"
for f in run-1-emberkv.pid run-1-emberkv-server.log run-1-emberkv-report.txt \
         run-1-sectors-before-measure.txt run-1-sectors-before-stop.txt \
         run-1-sectors-after-stop.txt run-1-memory-peak.txt run-1-valkey.conf summary.json; do
    printf 'old\n' >"$ARC_DIR/$f"
done
OUT_DIR="$ARC_DIR" archive_previous_results >/dev/null
leftover="$(find "$ARC_DIR" -maxdepth 1 -type f | wc -l)"
assert_eq "archive_previous_results moves all run-<index>-<kind>.<ext> files" "0" "$leftover"
archived="$(find "$ARC_DIR"/previous.* -maxdepth 1 -type f | wc -l)"
assert_eq "archive_previous_results preserves all 9 files in previous.*" "9" "$archived"

# 12. Valkey RESP loader awk snippet handles val_bytes=0 and val_bytes=16 (Note 10).
awk -v n=2 -v vs=0 'BEGIN {
    val = (vs > 0) ? sprintf("%0*d", vs, 0) : ""
    for (i = 0; i < n; i++) printf "*3\r\n$3\r\nSET\r\n$16\r\nkey:%012d\r\n$%d\r\n%s\r\n", i, vs, val
}' >"$BS/resp0.bin"
python3 - "$BS/resp0.bin" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
expected = (
    b"*3\r\n$3\r\nSET\r\n$16\r\nkey:000000000000\r\n$0\r\n\r\n"
    b"*3\r\n$3\r\nSET\r\n$16\r\nkey:000000000001\r\n$0\r\n\r\n"
)
assert data == expected, f"got {data!r}"
PY
pass "valkey awk loader emits exact 0-byte RESP bulk strings for val_bytes=0"
awk -v n=1 -v vs=4 'BEGIN {
    val = (vs > 0) ? sprintf("%0*d", vs, 0) : ""
    for (i = 0; i < n; i++) printf "*3\r\n$3\r\nSET\r\n$16\r\nkey:%012d\r\n$%d\r\n%s\r\n", i, vs, val
}' >"$BS/resp4.bin"
python3 - "$BS/resp4.bin" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
expected = b"*3\r\n$3\r\nSET\r\n$16\r\nkey:000000000000\r\n$4\r\n0000\r\n"
assert data == expected, f"got {data!r}"
PY
pass "valkey awk loader emits exact 4-byte RESP bulk string for val_bytes=4"

# 13. Runbook structural checks (Findings 1, 2, 3, 6, 7).
python3 - "$ROOT" <<'PY'
from pathlib import Path
import re, sys

root = Path(sys.argv[1])
runbooks = ["rocksdb.md", "garnet.md", "cachelib.md", "valkey.md"]
for name in runbooks:
    p = root / "docs/bench" / name
    text = p.read_text()
    for lineno, line in enumerate(text.splitlines(), 1):
        for m in re.finditer(r'\$OUT/[^\s"\'`]+', line):
            tok = m.group(0)
            assert tok.startswith(r'$OUT/run-\$BENCH_RUN_INDEX-'), f"{name}:{lineno}: bad per-run path {tok}"
        assert "kill -TERM" not in line and "kill -KILL" not in line, f"{name}:{lineno}: raw kill in runbook"
    assert "bench-server.sh mem-peak" in text, f"{name}: missing mem-peak capture"
for name in ["garnet.md", "cachelib.md", "valkey.md"]:
    text = (root / "docs/bench" / name).read_text()
    assert "bench-server.sh start" in text, f"{name}: missing bench-server.sh start"
    assert "bench-server.sh stop" in text, f"{name}: missing bench-server.sh stop"
    for ep in ["sectors-before-measure.txt", "sectors-before-stop.txt", "sectors-after-stop.txt"]:
        assert ep in text, f"{name}: missing {ep}"
PY
pass "runbook templates use bench-server.sh, run-<index>-* names, 3 sector endpoints, and mem-peak"

echo "=== results: $PASS_COUNT passed, $FAIL_COUNT failed ==="
((FAIL_COUNT == 0))

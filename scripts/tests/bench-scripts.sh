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
    mkdir -p "$d/bin" "$d/proc/sys/kernel" "$d/sys/block/nvme0n1/device" \
        "$d/sys/block/nvme0n1/holders" "$d/sys/block/nvme0n1/nvme0n1p1/holders" \
        "$d/sys/devices/system/cpu/cpu0/cpufreq" "$d/dev" "$d/cg" "$d/log"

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
    cat >"$d/proc/mounts" <<'EOF'
/dev/sda1 / ext4 rw,relatime 0 0
tmpfs /tmp tmpfs rw,nosuid 0 0
EOF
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

    # Fake device placeholders (regular files; stub stat/lsblk classify them)
    : >"$d/dev/nvme0n1"
    : >"$d/dev/nvme0n1p1"
    : >"$d/dev/dm-0"

    # Safe recording stubs for destructive/privileged commands
    local cmd
    for cmd in blkdiscard mkfs.ext4 mount umount sudo systemd-run; do
        cat >"$d/bin/$cmd" <<EOF
#!/usr/bin/env bash
printf '%s %s\n' '$cmd' "\$*" >>"$d/log/invoked.log"
if [[ '$cmd' == "systemd-run" ]]; then
    while ((\$# > 0)); do
        if [[ "\$1" == "--" ]]; then
            shift
            exec "\$@"
        fi
        shift
    done
fi
exit 0
EOF
        chmod +x "$d/bin/$cmd"
    done

    # Default stub stat: reports fake /dev/* as block special file
    cat >"$d/bin/stat" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "-c" && "${2:-}" == "%F" ]]; then
    shift 2
    [[ "${1:-}" == "--" ]] && shift
    case "${STUB_STAT_TYPE:-block special file}" in
    *) printf '%s\n' "${STUB_STAT_TYPE:-block special file}"; exit 0 ;;
    esac
fi
exec /usr/bin/stat "$@"
EOF
    chmod +x "$d/bin/stat"

    # Default stub lsblk: clean unmounted whole disk nvme0n1 with partition nvme0n1p1
    cat >"$d/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
if [[ "${STUB_LSBLK_FAIL:-0}" == "1" ]]; then
    exit 1
fi
args="$*"
if [[ "$args" == *"-o MODEL"* ]]; then
    printf 'StubSSD-990\n'
elif [[ "$args" == *"-o REV"* ]]; then
    printf 'FW1.2.3\n'
elif [[ "$args" == *"-o TYPE"* ]]; then
    printf '%s\n' "${STUB_LSBLK_TYPE:-disk}"
elif [[ "$args" == *"-o PKNAME"* ]]; then
    printf '%s\n' "${STUB_LSBLK_PKNAME:-}"
elif [[ "$args" == *"-o KNAME,PATH"* ]]; then
    if [[ -n "${STUB_LSBLK_TREE:-}" ]]; then
        printf '%b' "$STUB_LSBLK_TREE"
    else
        printf 'nvme0n1 /dev/nvme0n1\nnvme0n1p1 /dev/nvme0n1p1\n'
    fi
elif [[ "$args" == *"-o PATH,MOUNTPOINT"* ]]; then
    if [[ -n "${STUB_LSBLK_MP:-}" ]]; then
        printf '%b' "$STUB_LSBLK_MP"
    else
        printf '/dev/nvme0n1\n/dev/nvme0n1p1\n'
    fi
fi
exit 0
EOF
    chmod +x "$d/bin/lsblk"

    # Default stub findmnt
    cat >"$d/bin/findmnt" <<'EOF'
#!/usr/bin/env bash
if [[ "${STUB_FINDMNT_FAIL:-0}" == "1" ]]; then
    exit 1
fi
args="$*"
if [[ "$args" == *"-o SOURCE /"* ]]; then
    printf '%s\n' "${STUB_ROOT_SRC:-/dev/sda1}"
elif [[ "$args" == *"-o SOURCE,TARGET"* ]]; then
    if [[ -n "${STUB_FINDMNT_ALL:-}" ]]; then
        printf '%b' "$STUB_FINDMNT_ALL"
    else
        printf '/dev/sda1 /\ntmpfs /tmp\n'
    fi
elif [[ "$args" == *"-T "* ]]; then
    printf '%s\n' "${STUB_FINDMNT_TARGET:-tmpfs tmpfs rw,nosuid}"
elif [[ "$args" == *"-S "* ]]; then
    exit 1
fi
exit 0
EOF
    chmod +x "$d/bin/findmnt"

    # Default stub swapon
    cat >"$d/bin/swapon" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "${STUB_SWAPON:-/dev/sda2}"
exit 0
EOF
    chmod +x "$d/bin/swapon"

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

    printf '%s' "$d"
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
for s in "$ENV_SCRIPT" "$RUN_SCRIPT" "$ROOT/scripts/tests/bench-scripts.sh"; do
    if bash -n "$s"; then
        pass "bash -n $(basename "$s")"
    else
        fail "bash -n $(basename "$s")"
    fi
done
if command -v shellcheck >/dev/null 2>&1; then
    for s in "$ENV_SCRIPT" "$RUN_SCRIPT" "$ROOT/scripts/tests/bench-scripts.sh"; do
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
assert d["systems"]["goodsys"] == "stubdb 1.2.3", d["systems"]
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
run_refusal_test() {
    local label="$1" expected_msg="$2"
    shift 2
    local d
    d="$(make_stub_env "ref_$label")"
    local rc=0 err=""
    err="$(
        PATH="$d/bin:$PATH" BENCH_PROC_ROOT="$d/proc" BENCH_SYS_ROOT="$d/sys" \
            "$RUN_SCRIPT" "${BASE_ARGS[@]}" --execute --mount-point "$d/mnt" --out-dir "$d/out" "$@" 2>&1
    )" || rc=$?
    if ((rc != 0)); then
        assert_contains "refusal[$label] message" "$expected_msg" "$err"
    else
        fail "refusal[$label] unexpectedly succeeded"
    fi
    assert_no_destructive_invoked "refusal[$label]" "$d"
}

run_refusal_test "missing_confirm" "missing --i-know-this-erases" \
    --wipe /dev/nvme0n1

run_refusal_test "mismatch_confirm" "does not match --wipe" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme9n9

STUB_STAT_TYPE="regular file" run_refusal_test "not_block_dev" "not a block device" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_LSBLK_TYPE="part" STUB_LSBLK_PKNAME="nvme0n1" run_refusal_test "is_partition" "not a whole block device" \
    --wipe /dev/nvme0n1p1 --i-know-this-erases /dev/nvme0n1p1

STUB_FINDMNT_ALL='/dev/sda1 /\n/dev/nvme0n1 /mnt/data\n' run_refusal_test "device_mounted" "is mounted" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_FINDMNT_ALL='/dev/sda1 /\n/dev/nvme0n1p1 /mnt/data\n' run_refusal_test "partition_mounted" "is mounted" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_LSBLK_TREE='nvme0n1 /dev/nvme0n1\nnvme0n1p1 /dev/nvme0n1p1\ndm-0 /dev/mapper/crypt0\n' \
STUB_FINDMNT_ALL='/dev/sda1 /\n/dev/mapper/crypt0 /mnt/crypt\n' \
    run_refusal_test "holder_mounted" "is mounted" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_SWAPON='/dev/nvme0n1' run_refusal_test "device_swap" "active swap" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_SWAPON='/dev/nvme0n1p1' run_refusal_test "partition_swap" "active swap" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

# Holder via sysfs holders directory being swap
DSW="$(make_stub_env ref_holder_swap)"
: >"$DSW/sys/block/nvme0n1/nvme0n1p1/holders/dm-0"
err=""
rc=0
err="$(
    PATH="$DSW/bin:$PATH" BENCH_PROC_ROOT="$DSW/proc" BENCH_SYS_ROOT="$DSW/sys" STUB_SWAPON='/dev/dm-0' \
        "$RUN_SCRIPT" "${BASE_ARGS[@]}" --execute --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1 --mount-point "$DSW/mnt" --out-dir "$DSW/out" 2>&1
)" || rc=$?
if ((rc != 0)); then
    assert_contains "refusal[holder_swap] message" "active swap" "$err"
else
    fail "refusal[holder_swap] unexpectedly succeeded"
fi
assert_no_destructive_invoked "refusal[holder_swap]" "$DSW"

STUB_ROOT_SRC='/dev/nvme0n1' run_refusal_test "device_root" "root filesystem" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_ROOT_SRC='/dev/nvme0n1p1' run_refusal_test "partition_root" "root filesystem" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_LSBLK_TREE='nvme0n1 /dev/nvme0n1\nnvme0n1p1 /dev/nvme0n1p1\ndm-0 /dev/dm-0\n' \
STUB_ROOT_SRC='/dev/dm-0' \
    run_refusal_test "holder_root" "root filesystem" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

STUB_LSBLK_FAIL=1 run_refusal_test "lsblk_fail" "lsblk failed" \
    --wipe /dev/nvme0n1 --i-know-this-erases /dev/nvme0n1

echo "=== bench-run.sh end-to-end execute with stubs ==="
EX="$(make_stub_env exec_ok)"
# Fake cgroup v2 directory mode files
: >"$EX/cg/memory.max"
: >"$EX/cg/memory.swap.max"
: >"$EX/cg/cgroup.procs"

# Counter file for warmup ramp-up and per-run measurement values
printf '0\n' >"$EX/log/warm_idx"
printf '0\n' >"$EX/log/meas_idx"

WARM_CMD="idx=\$(cat '$EX/log/warm_idx'); idx=\$((idx+1)); echo \$idx >'$EX/log/warm_idx'; vals=(0 100 140 180 198 200 202 100 101 102 100 100 100); echo ops_per_s=\${vals[\$idx]}"
MEAS_CMD="idx=\$(cat '$EX/log/meas_idx'); idx=\$((idx+1)); echo \$idx >'$EX/log/meas_idx'; vals=(0 1200 1000 1100); svals=(0 1100 1300 1450); echo \"0 0 0 0 0 0 \${svals[\$idx]} 0 0 0 0\" >'$EX/sys/block/nvme0n1/stat'; echo ops_per_s=\${vals[\$idx]}"

# Reset stat to 1000 before each load using load-cmd
LOAD_CMD="echo '0 0 0 0 0 0 1000 0 0 0 0' >'$EX/sys/block/nvme0n1/stat'; echo loaded"

EXEC_OUT="$(
    PATH="$EX/bin:$PATH" BENCH_PROC_ROOT="$EX/proc" BENCH_SYS_ROOT="$EX/sys" \
        "$RUN_SCRIPT" \
        --name e2e \
        --drive /dev/nvme0n1 \
        --mem-limit 2G \
        --cgroup-mode dir \
        --cgroup-dir "$EX/cg" \
        --runs 3 \
        --wipe /dev/nvme0n1 \
        --i-know-this-erases /dev/nvme0n1 \
        --mount-point "$EX/mnt" \
        --out-dir "$EX/out" \
        --load-cmd "$LOAD_CMD" \
        --warmup-cmd "$WARM_CMD" \
        --measure-cmd "$MEAS_CMD" \
        --execute
)"
assert_contains "e2e stabilized at window 6" "warm-up stabilized at window 6" "$EXEC_OUT"
assert_eq "e2e cgroup memory.max written" "2147483648" "$(cat "$EX/cg/memory.max")"
assert_eq "e2e cgroup memory.swap.max written" "0" "$(cat "$EX/cg/memory.swap.max")"
assert_contains "e2e wipe ran blkdiscard" "blkdiscard -- /dev/nvme0n1" "$(cat "$EX/log/invoked.log")"
assert_contains "e2e wipe ran mkfs.ext4" "mkfs.ext4 -- /dev/nvme0n1" "$(cat "$EX/log/invoked.log")"
assert_contains "e2e wipe ran mount" "mount -t ext4 -o noatime -- /dev/nvme0n1 $EX/mnt" "$(cat "$EX/log/invoked.log")"
assert_contains "e2e umount between runs" "umount -- $EX/mnt" "$(cat "$EX/log/invoked.log")"

python3 - "$EX/out/summary.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    d = json.load(f)
assert d["status"] == "ok", d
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

# End-to-end counter goes backwards -> fails loudly and records error in summary.json
EB="$(make_stub_env exec_backwards)"
rc=0
err="$(
    PATH="$EB/bin:$PATH" BENCH_PROC_ROOT="$EB/proc" BENCH_SYS_ROOT="$EB/sys" \
        "$RUN_SCRIPT" \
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
    PATH="$EU/bin:$PATH" BENCH_PROC_ROOT="$EU/proc" BENCH_SYS_ROOT="$EU/sys" \
        "$RUN_SCRIPT" \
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

echo "=== results: $PASS_COUNT passed, $FAIL_COUNT failed ==="
((FAIL_COUNT == 0))

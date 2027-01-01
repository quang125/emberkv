#!/usr/bin/env bash
# Offline test suite for scripts/cloud-run.sh using fake commands and synthetic
# /proc and /sys fixtures. Never touches real block devices, never wipes or
# formats anything, never invokes cargo, gcloud, or root.
set -euo pipefail

LC_ALL=C
export LC_ALL

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CLOUD_SCRIPT="$ROOT/scripts/cloud-run.sh"

mkdir -p "$ROOT/target"
TMP="$(mktemp -d "$ROOT/target/cloud-run-test.XXXXXX")"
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

# Build a synthetic machine fixture under $TMP/$1.
make_fixture() {
    local sub="$1" cores="${2:-8}" ram_gib="${3:-64}" kernel="${4:-6.8.0-generic}"
    local uring_disabled="${5:-0}" nvme_mode="${6:-free}"
    local d="$TMP/$sub"
    mkdir -p "$d/proc/sys/kernel" "$d/proc/self" \
        "$d/sys/block/sda" "$d/sys/block/nvme0n1/holders" \
        "$d/sys/fs/cgroup" "$d/sys/dev/block" "$d/sys/block/nvme0n2" \
        "$d/bin" "$d/scripts" "$d/data" "$d/release" "$d/log"

    # CPU info: $cores physical cores, 2 threads each (like n2-standard-16).
    : >"$d/proc/cpuinfo"
    local c p=0
    for ((c = 0; c < cores; c++)); do
        cat >>"$d/proc/cpuinfo" <<EOF
processor	: $p
physical id	: 0
core id		: $c
model name	: Fake Cloud CPU
flags		: fpu hypervisor

processor	: $((p + 1))
physical id	: 0
core id		: $c
model name	: Fake Cloud CPU
flags		: fpu hypervisor

EOF
        p=$((p + 2))
    done

    # MemTotal in KiB (slightly above $ram_gib GiB).
    printf 'MemTotal:       %d kB\n' "$((ram_gib * 1048576 + 65536))" >"$d/proc/meminfo"
    printf '%s\n' "$kernel" >"$d/proc/sys/kernel/osrelease"
    printf '%s\n' "$uring_disabled" >"$d/proc/sys/kernel/io_uring_disabled"
    printf 'Filename\tType\tSize\tUsed\tPriority\n' >"$d/proc/swaps"
    printf 'memory cpu io pids\n' >"$d/sys/fs/cgroup/cgroup.controllers"

    printf '8:0\n' >"$d/sys/block/sda/dev"
    printf '259:0\n' >"$d/sys/block/nvme0n1/dev"
    printf '259:2\n' >"$d/sys/block/nvme0n2/dev"
    ln -s ../../block/nvme0n2 "$d/sys/dev/block/259:2"

    case "$nvme_mode" in
    free)
        printf '1 0 8:1 / / rw - ext4 /dev/sda1 rw\n' >"$d/proc/self/mountinfo"
        ;;
    mounted)
        printf '1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 259:0 / /mnt/data rw - ext4 /dev/nvme0n1 rw\n' >"$d/proc/self/mountinfo"
        ;;
    root)
        printf '1 0 259:0 / / rw - ext4 /dev/nvme0n1 rw\n' >"$d/proc/self/mountinfo"
        ;;
    none)
        rm -rf "$d/sys/block/nvme0n1"
        printf '1 0 8:1 / / rw - ext4 /dev/sda1 rw\n' >"$d/proc/self/mountinfo"
        ;;
    esac
    printf '3 1 259:2 / %s rw - ext4 /dev/nvme0n2 rw\n' "$d" >>"$d/proc/self/mountinfo"
    cat >"$d/bin/findmnt" <<EOF
#!/usr/bin/env bash
if [[ "\${FAKE_SYSTEM_MOUNT:-0}" == 1 ]]; then
    echo "8:0 ext4"
else
    echo "259:2 ext4"
fi
EOF
    ln -s ../../block/sda "$d/sys/dev/block/8:0"
    chmod +x "$d/bin/findmnt"

    # Fake prebuilt release binaries so check does not require cargo.
    printf '#!/usr/bin/env bash\nexit 0\n' >"$d/release/emberkv-server"
    printf '#!/usr/bin/env bash\nexit 0\n' >"$d/release/emberkv-bench"
    chmod +x "$d/release/emberkv-server" "$d/release/emberkv-bench"
    bash "$ROOT/scripts/bench-build.sh" fingerprint "$d/release/emberkv-server" "$d/release/emberkv-bench" >"$d/release/emberkv-build.txt"

    # Recording traps for destructive/privileged tools: must NEVER be called.
    local tool
    for tool in blkdiscard wipefs mkfs.ext4 mount umount sudo systemd-run; do
        cat >"$d/bin/$tool" <<EOF
#!/usr/bin/env bash
printf '%s %s\n' "$tool" "\$*" >>"$d/log/forbidden.log"
echo "ERROR: forbidden tool invoked: $tool \$*" >&2
exit 99
EOF
        chmod +x "$d/bin/$tool"
    done

    # Fake repo scripts under $d/scripts that record call order and create valid outputs.
    cat >"$d/scripts/bench-env.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
out=""
while ((\$# > 0)); do
    case "\$1" in
    --out) out="\$2"; shift 2 ;;
    *) shift ;;
    esac
done
echo "bench-env \$*" >>"$d/log/calls.log"
mkdir -p "\$(dirname "\$out")"
cat >"\$out" <<JSON
{"schema_version":1,"timestamp_utc":"2027-01-01T00:00:00Z",
 "virtualization":{"is_vm":\${FAKE_VM:-true},"is_wsl":false},
 "git":{"commit":"0123456789012345678901234567890123456789","dirty":\${FAKE_DIRTY:-false}},
 "cpu":{"model":"Fake Cloud CPU","logical_cores":16,"physical_cores":8,"frequency_governor":null},
 "ram":{"total_bytes":68719476736},"kernel":{"release":"6.8.0","machine":"x86_64"},
 "target":{"device":"nvme0n2","ssd_model":"Fake SSD","ssd_firmware":"1","filesystem":"ext4","mount_options":"rw"},
 "systems":{}}
JSON
EOF

    cat >"$d/scripts/bench.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
sub="\${1:-}"
echo "bench \$sub" >>"$d/log/calls.log"
printf '%s %s %s %s\n' "\$sub" "\${COLD_DIR:-}" "\${TRACE_DIR:-}" "\${H7_SHARDS:-}" >>"$d/log/bench-args.log"
if [[ "\${FAKE_FAIL_H1_NUMBER:-0}" != 0 && "\$sub" == h1 &&
    "\$(grep -c '^bench h1$' "$d/log/calls.log")" == "\$FAKE_FAIL_H1_NUMBER" ]]; then
    exit 19
fi
if [[ "\${FAKE_FAIL_STEP:-}" == "\$sub" ]]; then
    echo "simulated failure on \$sub" >&2
    exit 3
fi
if [[ "\${FAKE_SHORT_STEP:-}" == "\$sub" ]]; then
    exit 0
fi
if [[ "\${FAKE_INTERRUPT_STEP:-}" == "\$sub" ]]; then
    trap 'echo terminated >"$d/log/terminated"; exit 143' TERM
    touch "$d/log/started"
    while :; do sleep 1; done
fi
case "\$sub" in
h1) echo 'H1=13.0000 bytes per key' ;;
cold) echo 'cold: ram_hit=0.5' ;;
h7) echo 'H7_4SHARDS_DEPTH1_RATIO=0.9000 limit=server' ;;
h4) printf '%s\n' "h4: shard_gb=\${H4_SHARD_GB:-8} fill_pct=75 overwrite_mult=\${H4_OVERWRITE_MULT:-3} " \
        'H4_ZIPF099_TOTAL_WAF=1.5000' 'H4_UNIFORM_TOTAL_WAF=2.1000' ;;
h8) echo "h8: gb=\${H8_GB:-80} rounds=\${H8_ROUNDS:-10}"; for i in \$(seq 1 "\${H8_ROUNDS:-10}"); do echo "round=\$i"; done; echo 'H8_MEDIAN_S=1' ;;
h2) printf '%s\n' "replayed_s=\${TRACE_SECONDS:-86400} behind_s=0" 'H2=0.6000' 'H3=70.00' \
        "replayed_s=\${TRACE_SECONDS:-86400} behind_s=0" 'H2=0.6000' 'H3=70.00' ;;
esac
EOF

    cat >"$d/scripts/bench-h6.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
out_dir=""
runs=0
validity=vm
seconds=30
while ((\$# > 0)); do
    case "\$1" in
    --out-dir) out_dir="\$2"; shift 2 ;;
    --runs) runs="\$2"; shift 2 ;;
    --smoke) validity=diagnostic_only; shift ;;
    --seconds) seconds="\$2"; shift 2 ;;
    *) shift ;;
    esac
done
echo "bench-h6" >>"$d/log/calls.log"
if [[ "\${FAKE_FAIL_STEP:-}" == "h6" ]]; then
    echo "simulated failure on h6" >&2
    exit 1
fi
mkdir -p "\$out_dir"
printf '{"schema_version":1,"validity":"%s","runs":%s}\n' "\$validity" "\$runs" >"\$out_dir/h6-summary.json"
echo '{}' >"\$out_dir/env.json"
for ((i = 1; i <= runs; i++)); do
    for file in "run-\$i-env.json" "fsync-floor-run-\$i.txt" "put-c1-run-\$i.txt" "put-c64-run-\$i.txt" "put-half-run-\$i.txt"; do
        if [[ "\$file" == put-* ]]; then
            elapsed="\$seconds"
            if [[ "\${FAKE_SHORT_STEP:-}" == h6 ]]; then elapsed=1; fi
            printf '[params]\nseconds=%s\n[result]\nelapsed_s=%s\n' "\$seconds" "\$elapsed" >"\$out_dir/\$file"
        elif [[ "\$file" == *env.json ]]; then
            echo '{}' >"\$out_dir/\$file"
        else
            echo evidence >"\$out_dir/\$file"
        fi
    done
done
echo "H6_ratio=1.200"
EOF

    cat >"$d/scripts/bench-run.sh" <<EOF
#!/usr/bin/env bash
printf 'bench-run %s\n' "\$*" >>"$d/log/forbidden.log"
echo "ERROR: bench-run.sh must not be executed automatically by cloud-run.sh" >&2
exit 99
EOF

    cat >"$d/scripts/soak.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
sub="\${1:-}"
echo "soak \$sub" >>"$d/log/calls.log"
if [[ "\$sub" == "run" ]]; then
    dir="\${SOAK_DIR:-\$3}"
    if [[ -f "\$dir/state.env" ]]; then
        exit 1
    fi
    mkdir -p "\$dir/mixed-store"
    printf 'timestamp_utc,phase,elapsed_s\n2027-01-01T00:00:00Z,mixed,0\n' >"\$dir/soak.csv"
    printf 'checked=1000000\nok=1000000\n' >"\$dir/verify.txt"
    printf "PHASE='done'\n" >"\$dir/state.env"
    printf 'binary-store-bytes' >"\$dir/mixed-store/shard-000.dat"
    printf 'record-bytes' >"\$dir/durable.rec"
    if [[ "\${FAKE_FAIL_STEP:-}" == soak ]]; then
        printf "PHASE='failed'\n" >"\$dir/state.env"
        exit 17
    fi
elif [[ "\$sub" == "check" ]]; then
    if grep -qx "PHASE='failed'" "\$2/state.env"; then
        echo "SOAK CHECK FAIL"
        exit 1
    fi
    echo "SOAK CHECK PASS"
fi
EOF

    cat >"$d/scripts/report.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
if [[ "\${!#}" == */.env-check.* || -e "$d/log/use-real-report" ]]; then
    exec "$ROOT/scripts/report.sh" "\$@"
fi
echo "report \$1" >>"$d/log/calls.log"
if [[ "\$1" == check ]]; then
    grep -q '^# Final measurement report' "\$2"
    exit
fi
echo "# Final measurement report"
echo "Generated from \$2"
if [[ -s "\$2/rocksdb-h5-ycsb-a/summary.json" ]]; then
    echo 'Included RocksDB bench-run evidence'
fi
EOF

    chmod +x "$d"/scripts/*.sh
}

# =========================================================================
# 1. Usage error checks (exit code 2)
# =========================================================================
rc=0; "$CLOUD_SCRIPT" >/dev/null 2>&1 || rc=$?
assert_eq "usage: missing subcommand exits 2" "2" "$rc"

rc=0; "$CLOUD_SCRIPT" bogus >/dev/null 2>&1 || rc=$?
assert_eq "usage: unknown subcommand exits 2" "2" "$rc"

rc=0; "$CLOUD_SCRIPT" run >/dev/null 2>&1 || rc=$?
assert_eq "usage: run without --out exits 2" "2" "$rc"

rc=0; "$CLOUD_SCRIPT" status >/dev/null 2>&1 || rc=$?
assert_eq "usage: status without --out exits 2" "2" "$rc"

rc=0; "$CLOUD_SCRIPT" pack >/dev/null 2>&1 || rc=$?
assert_eq "usage: pack without --out exits 2" "2" "$rc"

rc=0; "$CLOUD_SCRIPT" plan --cores abc >/dev/null 2>&1 || rc=$?
assert_eq "usage: non-numeric --cores exits 2" "2" "$rc"

rc=0; "$CLOUD_SCRIPT" plan --plp maybe >/dev/null 2>&1 || rc=$?
assert_eq "usage: invalid --plp exits 2" "2" "$rc"

# =========================================================================
# 2. Plan order, estimates, 4-shard note, and missing vs present trace
# =========================================================================
make_fixture plan_env 8 64
plan_no_trace="$(CLOUD_PROC_ROOT="$TMP/plan_env/proc" CLOUD_SYS_ROOT="$TMP/plan_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/plan_env/scripts" TRACE_FILE="" \
    "$CLOUD_SCRIPT" plan --cores 8 --ram-gb 64 --drives /dev/nvme0n1 --data-dir "$TMP/plan_env/data" --out "$TMP/plan_env/out")"

assert_contains "plan: header shows 8 cores and 64 GiB" "physical_cores=8 ram_gib=64" "$plan_no_trace"
assert_contains "plan: 4-shard note for <16 cores" "4-shard" "$plan_no_trace"
assert_contains "plan: h2-h3 skipped when TRACE_FILE unset" "[skip] h2-h3 (est 0.00 h)" "$plan_no_trace"
assert_contains "plan: prints total estimated hours" "estimated_hours_total=" "$plan_no_trace"
assert_contains "plan: Stage 9 wipe steps marked wait" "[wait] s9-emberkv-h5" "$plan_no_trace"
assert_contains "plan: external comparison marked wait" "[wait] s9-compare-external" "$plan_no_trace"

# Verify strict step order in plan: short/risky first, soak last before report.
plan_order="$(printf '%s\n' "$plan_no_trace" | awk '/^[[:space:]]*[0-9]+\. \[/ { print $3 }' | paste -sd, -)"
assert_eq "plan: exact step order" \
    "env,h1,cold,h7,h6,h4,h8,h2-h3,h4-repeat,s9-emberkv-h5,s9-emberkv-suite,s9-compare-external,soak,report" \
    "$plan_order"
assert_contains "plan: first H4 budget covers both workloads" "[run] h4 (est 8.00 h)" "$plan_no_trace"
assert_contains "plan: remaining H4 repetitions each budget eight hours" "[run] h4-repeat (est 16.00 h)" "$plan_no_trace"
assert_contains "plan: four-shard mode reaches bench.sh" "H7_SHARDS=4" "$plan_no_trace"

# With TRACE_FILE present, h2-h3 is scheduled to run.
touch "$TMP/plan_env/twitter-trace.csv"
plan_with_trace="$(CLOUD_PROC_ROOT="$TMP/plan_env/proc" CLOUD_SYS_ROOT="$TMP/plan_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/plan_env/scripts" \
    "$CLOUD_SCRIPT" plan --cores 8 --ram-gb 64 --drives /dev/nvme0n1 \
    --trace-file "$TMP/plan_env/twitter-trace.csv" --data-dir "$TMP/plan_env/data" --out "$TMP/plan_env/out")"
assert_contains "plan: h2-h3 runs when TRACE_FILE present" "[run] h2-h3 (est 2.40 h)" "$plan_with_trace"

# =========================================================================
# 3. Check subcommand: fit machine (read-only) and unfit machine cases
# =========================================================================
make_fixture fit_env 8 64 6.8.0-generic 0 free
before_files="$(ls -A "$TMP/fit_env/data" | wc -l)"
check_fit_rc=0
check_fit_out="$(PATH="$TMP/fit_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/fit_env/proc" CLOUD_SYS_ROOT="$TMP/fit_env/sys" \
    CLOUD_IO_URING_PROBE=ok CLOUD_FS_TYPE_OVERRIDE=ext4 CLOUD_ODIRECT_PROBE=ok CLOUD_FREE_GB_OVERRIDE=300 \
    "$CLOUD_SCRIPT" check --data-dir "$TMP/fit_env/data" --bin-dir "$TMP/fit_env/release" 2>&1)" || check_fit_rc=$?
after_files="$(ls -A "$TMP/fit_env/data" | wc -l)"

assert_eq "check: fit machine exits 0" "0" "$check_fit_rc"
assert_contains "check: prints CHECK PASS" "CHECK PASS" "$check_fit_out"
assert_contains "check: notes VM status" "virtualized environment detected" "$check_fit_out"
assert_eq "check: strictly read-only (no files created in data-dir)" "$before_files" "$after_files"

make_fixture single_nvme 8 64 6.8.0-generic 0 none
rc=0
single_out="$(PATH="$TMP/single_nvme/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/single_nvme/proc" CLOUD_SYS_ROOT="$TMP/single_nvme/sys" \
    CLOUD_IO_URING_PROBE=ok CLOUD_FS_TYPE_OVERRIDE=ext4 CLOUD_ODIRECT_PROBE=ok CLOUD_FREE_GB_OVERRIDE=325 \
    "$CLOUD_SCRIPT" check --data-dir "$TMP/single_nvme/data" --bin-dir "$TMP/single_nvme/release" 2>&1)" || rc=$?
assert_eq "check: one mounted local NVMe is fit" 0 "$rc"
for step in s9-emberkv-h5 s9-emberkv-suite s9-compare-external; do
    assert_contains "check: identifies skipped $step" "[SKIP] $step: needs a second, unmounted NVMe drive" "$single_out"
done

# Unfit machine: 3 cores, 16 GiB RAM, old kernel + io_uring disabled, tmpfs,
# mounted NVMe, insufficient free space, missing cgroup v2 memory, missing tools.
make_fixture unfit_env 3 16 5.4.0-generic 2 mounted
rm -f "$TMP/unfit_env/sys/fs/cgroup/cgroup.controllers"
mkdir -p "$TMP/unfit_env/empty_path"
# Symlink only bash, awk, grep, tr, head, wc, cat, dirname, basename, date, rm, mkdir, mv, cp, stat, python3
for base_cmd in bash awk grep tr head wc cat dirname basename date rm mkdir mv cp stat python3 ls sort; do
    p="$(command -v "$base_cmd" || true)"
    [[ -n "$p" ]] && ln -sf "$p" "$TMP/unfit_env/empty_path/$base_cmd"
done

check_unfit_rc=0
check_unfit_out="$(PATH="$TMP/unfit_env/empty_path" \
    CLOUD_PROC_ROOT="$TMP/unfit_env/proc" CLOUD_SYS_ROOT="$TMP/unfit_env/sys" \
    CLOUD_IO_URING_PROBE=eperm CLOUD_FS_TYPE_OVERRIDE=tmpfs CLOUD_FREE_GB_OVERRIDE=50 \
    "$CLOUD_SCRIPT" check --data-dir "$TMP/unfit_env/data" --bin-dir "$TMP/unfit_env/release" 2>&1)" || check_unfit_rc=$?

assert_eq "check: unfit machine exits 1" "1" "$check_unfit_rc"
assert_contains "check: unfit lists physical_cores" "physical_cores:" "$check_unfit_out"
assert_contains "check: unfit lists ram_gib" "ram_gib:" "$check_unfit_out"
assert_contains "check: unfit lists kernel_io_uring" "kernel_io_uring:" "$check_unfit_out"
assert_contains "check: unfit lists o_direct tmpfs" "does not support native O_DIRECT" "$check_unfit_out"
assert_contains "check: unfit lists mounted NVMe" "mounted at /mnt/data" "$check_unfit_out"
assert_contains "check: unfit lists free_space" "free_space:" "$check_unfit_out"
assert_contains "check: unfit lists cgroup_v2" "cgroup_v2:" "$check_unfit_out"
assert_contains "check: unfit lists missing packages" "packages: missing" "$check_unfit_out"

# Also verify NVMe as root/system drive is rejected.
make_fixture root_nvme_env 8 64 6.8.0-generic 0 root
root_nvme_rc=0
root_nvme_out="$(PATH="$TMP/root_nvme_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/root_nvme_env/proc" CLOUD_SYS_ROOT="$TMP/root_nvme_env/sys" \
    CLOUD_IO_URING_PROBE=ok CLOUD_FS_TYPE_OVERRIDE=ext4 CLOUD_ODIRECT_PROBE=ok CLOUD_FREE_GB_OVERRIDE=300 \
    "$CLOUD_SCRIPT" check --data-dir "$TMP/root_nvme_env/data" --bin-dir "$TMP/root_nvme_env/release" \
        --drive /dev/nvme0n1 2>&1)" || root_nvme_rc=$?
assert_eq "check: system-drive NVMe exits 1" "1" "$root_nvme_rc"
assert_contains "check: flags NVMe as system_drive" "system_drive" "$root_nvme_out"

# =========================================================================
# 4. Run order, missing trace skip, waiting steps never wipe, skip on restart
# =========================================================================
make_fixture run_env 8 64
run1_rc=0
run1_out="$(PATH="$TMP/run_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/run_env/proc" CLOUD_SYS_ROOT="$TMP/run_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" TRACE_FILE="" \
    "$CLOUD_SCRIPT" run --out "$TMP/run_env/out" --data-dir "$TMP/run_env/data" \
    --runs 2 --bin-dir "$TMP/run_env/release" --plp no 2>&1)" || run1_rc=$?

assert_eq "run: succeeds with waiting wipe steps and missing trace" "0" "$run1_rc"
assert_contains "run: skips h2-h3 with reason" "[skip] h2-h3 (skipped: TRACE_FILE not set)" "$run1_out"
assert_contains "run: marks s9-emberkv-h5 waiting" "[wait] s9-emberkv-h5" "$run1_out"
assert_contains "run: marks s9-compare-external waiting" "[wait] s9-compare-external" "$run1_out"
assert_contains "run: prints human command for waiting step" "human command: HUMAN_ACTION" "$run1_out"
python3 - "$TMP/run_env/out/steps/s9-emberkv-h5.cmd" "$ROOT/docs/bench/cloud.md" <<'PY' &&
import pathlib
import re
import subprocess
import sys

cmd_path, doc_path = map(pathlib.Path, sys.argv[1:])
cmd = cmd_path.read_text()
doc = doc_path.read_text()
assert re.search(r'(?m)^\s*systemd-run .* -p KillMode=process', doc)
assert "workloads B and C" in doc and "--erase-signature ext4" in doc
# The function records arguments and never invokes the template's runner.
loop = cmd[cmd.index("for w in "):]
lines = subprocess.check_output(
    ["bash", "-c", 'sudo() { echo "$*"; }; eval "$1"', "_", loop], text=True
).splitlines()
assert len(lines) == 3
for workload, line in zip("abc", lines):
    assert f"--name emberkv-h5-ycsb-{workload} " in line
    assert ("--erase-signature ext4" in line) == (workload != "a")
PY
    pass "manual H5 authorizes the ext4 signature after A and the detached unit uses KillMode" ||
    fail "manual H5 authorizes the ext4 signature after A and the detached unit uses KillMode"

# Nothing ever wipes or calls bench-run.sh!
if [[ -e "$TMP/run_env/log/forbidden.log" ]]; then
    fail "nothing ever wipes (forbidden tools invoked: $(cat "$TMP/run_env/log/forbidden.log"))"
else
    pass "nothing ever wipes (zero wipe/format/mount/sudo/bench-run calls)"
fi

# Verify exact execution order of fake scripts.
actual_calls="$(awk '!/^bench-env / { print }' "$TMP/run_env/log/calls.log" | paste -sd, -)"
expected_calls="bench h1,bench h1,bench cold,bench h7,bench h7,bench-h6,bench h4,bench h8,bench h4,soak run,soak check,report build,report check"
assert_eq "run: calls existing scripts in exact order (no h2 when trace missing)" "$expected_calls" "$actual_calls"

# Verify status table has done, waiting, skipped, and times.
status_out="$(CLOUD_PROC_ROOT="$TMP/run_env/proc" CLOUD_SYS_ROOT="$TMP/run_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" TRACE_FILE="" \
    "$CLOUD_SCRIPT" status --out "$TMP/run_env/out" --data-dir "$TMP/run_env/data")"
assert_contains "status: shows done for h1" "h1                   done" "$status_out"
assert_contains "status: shows skipped for h2-h3" "h2-h3                skipped" "$status_out"
assert_contains "status: shows waiting for s9-emberkv-h5" "s9-emberkv-h5        waiting" "$status_out"
assert_contains "status: summary counts match" "done=10 failed=0 running=0 waiting=3 skipped=1 left=0" "$status_out"
assert_contains "run: cold writes to data-dir" "cold $TMP/run_env/data/cold-work" "$(cat "$TMP/run_env/log/bench-args.log")"
assert_contains "run: H7 selects four shards" "h7   4" "$(cat "$TMP/run_env/log/bench-args.log")"

# Restart test: re-running skips all done steps!
before_count="$(wc -l <"$TMP/run_env/log/calls.log")"
run2_rc=0
run2_out="$(PATH="$TMP/run_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/run_env/proc" CLOUD_SYS_ROOT="$TMP/run_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" TRACE_FILE="" \
    "$CLOUD_SCRIPT" run --out "$TMP/run_env/out" --data-dir "$TMP/run_env/data" \
    --runs 2 --bin-dir "$TMP/run_env/release" --plp no 2>&1)" || run2_rc=$?
after_count="$(wc -l <"$TMP/run_env/log/calls.log")"

assert_eq "restart: second run exits 0" "0" "$run2_rc"
assert_eq "restart: rechecks the environment, skips measurements and refreshes the report" "$((before_count + 3))" "$after_count"
assert_contains "restart: logs skip message for h1" "[skip] h1 (already done)" "$run2_out"

# Now supply TRACE_FILE and re-run: only h2-h3 should execute!
touch "$TMP/run_env/trace.csv"
run3_rc=0
PATH="$TMP/run_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/run_env/proc" CLOUD_SYS_ROOT="$TMP/run_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" \
    "$CLOUD_SCRIPT" run --out "$TMP/run_env/out" --data-dir "$TMP/run_env/data" \
    --runs 2 --bin-dir "$TMP/run_env/release" --plp no --trace-file "$TMP/run_env/trace.csv" >/dev/null 2>&1 || run3_rc=$?
assert_eq "restart with trace: exits 0" "0" "$run3_rc"
h2_calls="$(grep -c '^bench h2$' "$TMP/run_env/log/calls.log" || true)"
assert_eq "restart with trace: runs h2-h3 exactly 2 times" "2" "$h2_calls"
assert_eq "restart with trace: h2-h3 status is now done" "done" "$(cat "$TMP/run_env/out/steps/h2-h3.status")"
assert_contains "restart with trace: writes below data-dir" "h2  $TMP/run_env/data/trace-work" "$(cat "$TMP/run_env/log/bench-args.log")"

# A failure on repetition two leaves repetition one usable on the next run.
make_fixture partial_env 4 31
rc=0
partial_args=(--out "$TMP/partial_env/out" --data-dir "$TMP/partial_env/data"
    --runs 2 --bin-dir "$TMP/partial_env/release")
partial_run=(env PATH="$TMP/partial_env/bin:$PATH" CLOUD_PROC_ROOT="$TMP/partial_env/proc"
    CLOUD_SYS_ROOT="$TMP/partial_env/sys" CLOUD_SCRIPTS_DIR="$TMP/partial_env/scripts"
    TRACE_FILE= "$CLOUD_SCRIPT" run "${partial_args[@]}")
FAKE_FAIL_H1_NUMBER=2 "${partial_run[@]}" >"$TMP/partial_env/log/first" 2>&1 || rc=$?
assert_eq "partial run records the failed repetition" 1 "$rc"
[[ -s "$TMP/partial_env/out/raw/h1/run-1.log" ]] && pass "first repetition published" || fail "first repetition lost"
rc=0
"${partial_run[@]}" >"$TMP/partial_env/log/retry" 2>&1 || rc=$?
assert_eq "partial campaign resumes" 0 "$rc"
assert_eq "only the failed H1 repetition was rerun" 3 "$(grep -c '^bench h1$' "$TMP/partial_env/log/calls.log")"
printf '
# replaced binary
' >>"$TMP/partial_env/release/emberkv-server"
rc=0
stale="$("${partial_run[@]}" 2>&1)" || rc=$?
assert_eq "changed binary invalidates the build receipt" 1 "$rc"
assert_contains "changed binary is diagnosed before benchmark work" "stale or unverified binaries" "$stale"

for size in small large; do
    if [[ "$size" == small ]]; then cores=4 ram=31 drives=2; else cores=16 ram=127 drives=4; fi
    make_fixture "n2-$size" "$cores" "$ram" 6.8.0-generic 0 mounted
    d="$TMP/n2-$size"
    # All local disks are already mounted. The nominated data disk is dedicated.
    for ((n = 3; n <= drives; n++)); do
        mkdir -p "$d/sys/block/nvme0n$n"
        printf '259:%s\n' "$n" >"$d/sys/block/nvme0n$n/dev"
        printf '%s 1 259:%s / /mnt/nvme%s rw - ext4 /dev/nvme0n%s rw\n' "$((n + 10))" "$n" "$n" "$n" >>"$d/proc/self/mountinfo"
    done
    rc=0
    result="$(PATH="$d/bin:$PATH" CLOUD_PROC_ROOT="$d/proc" CLOUD_SYS_ROOT="$d/sys" \
        CLOUD_IO_URING_PROBE=ok CLOUD_FS_TYPE_OVERRIDE=ext4 CLOUD_ODIRECT_PROBE=ok CLOUD_FREE_GB_OVERRIDE=325 \
        "$CLOUD_SCRIPT" check --data-dir "$d/data" --bin-dir "$d/release" 2>&1)" || rc=$?
    assert_eq "n2-$size mounted SSDs and guest RAM pass automated preflight" 0 "$rc"
done

# =========================================================================
# 5. Failed step recorded and next independent step continues
# =========================================================================
make_fixture fail_env 8 64
fail_rc=0
fail_out="$(PATH="$TMP/fail_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/fail_env/proc" CLOUD_SYS_ROOT="$TMP/fail_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/fail_env/scripts" TRACE_FILE="" FAKE_FAIL_STEP="h4" \
    "$CLOUD_SCRIPT" run --out "$TMP/fail_env/out" --data-dir "$TMP/fail_env/data" \
    --runs 1 --bin-dir "$TMP/fail_env/release" 2>&1)" || fail_rc=$?

assert_eq "failed step: run exits 1 when a step fails" "1" "$fail_rc"
assert_eq "failed step: h4 recorded as failed" "failed" "$(cat "$TMP/fail_env/out/steps/h4.status")"
assert_contains "failed step: h4 meta preserves the benchmark's exit code" "exit_code=3" "$(cat "$TMP/fail_env/out/steps/h4.meta")"
assert_eq "failed step: independent step h8 still ran and succeeded" "done" "$(cat "$TMP/fail_env/out/steps/h8.status")"
assert_eq "failed step: soak still ran and succeeded" "done" "$(cat "$TMP/fail_env/out/steps/soak.status")"
assert_eq "failed step: report still ran and succeeded" "done" "$(cat "$TMP/fail_env/out/steps/report.status")"
assert_contains "failed step: status shows failed=1" "done=8 failed=1 running=0 waiting=3 skipped=2 left=0" "$fail_out"

# Simulate mid-step interruption (running status) and verify resume re-runs it.
printf 'running\n' >"$TMP/fail_env/out/steps/h8.status"
rm -f "$TMP/fail_env/out/steps/soak.status"
interrupted_status="$(CLOUD_PROC_ROOT="$TMP/fail_env/proc" CLOUD_SYS_ROOT="$TMP/fail_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/fail_env/scripts" \
    "$CLOUD_SCRIPT" status --out "$TMP/fail_env/out" --data-dir "$TMP/fail_env/data")"
assert_contains "status: displays running step" "h8                   running" "$interrupted_status"
assert_contains "status: displays left step" "soak                 left" "$interrupted_status"

run_fixture() {
    local fixture="$1"
    shift
    PATH="$TMP/$fixture/bin:$PATH" CLOUD_PROC_ROOT="$TMP/$fixture/proc" \
        CLOUD_SYS_ROOT="$TMP/$fixture/sys" CLOUD_SCRIPTS_DIR="$TMP/$fixture/scripts" \
        "$CLOUD_SCRIPT" run --out "$TMP/$fixture/out" --data-dir "$TMP/$fixture/data" \
        --bin-dir "$TMP/$fixture/release" "$@"
}

for invalid_env in dirty governor; do
    make_fixture "$invalid_env"
    rc=0
    if [[ "$invalid_env" == dirty ]]; then
        expected="dirty or unknown checkout"
        result="$(FAKE_DIRTY=true run_fixture "$invalid_env" --runs 1 2>&1)" || rc=$?
    else
        expected="missing or invalid machine metadata cpu.frequency_governor"
        result="$(FAKE_VM=false run_fixture "$invalid_env" --runs 1 2>&1)" || rc=$?
    fi
    assert_eq "preflight: $invalid_env exits 1" 1 "$rc"
    assert_contains "preflight: $invalid_env prints report.sh reason" "$expected" "$result"
    assert_not_contains "preflight: $invalid_env starts no benchmarks" "bench h1" "$(cat "$TMP/$invalid_env/log/calls.log")"
done
assert_eq "preflight: VM without a governor passes" done "$(cat "$TMP/run_env/out/steps/env.status")"

rc=0
resumed_dirty="$(FAKE_DIRTY=true run_fixture run_env --runs 2 --plp no 2>&1)" || rc=$?
assert_eq "preflight: a dirty resume exits 1" 1 "$rc"
assert_contains "preflight: a dirty resume stops at env" "[fail] env (exit 1; campaign stopped)" "$resumed_dirty"
assert_not_contains "preflight: a dirty resume does not rebuild the report" "[run ] report" "$resumed_dirty"

rc=0
single_run_out="$(run_fixture single_nvme --runs 1 2>&1)" || rc=$?
assert_eq "run: automated steps succeed with one drive" 0 "$rc"
for step in s9-emberkv-h5 s9-emberkv-suite s9-compare-external; do
    assert_contains "run: one drive skips $step" "[skip] $step (" "$single_run_out"
done

make_fixture smoke
touch "$TMP/smoke/log/use-real-report"
rc=0
smoke_out="$(run_fixture smoke --smoke 2>&1)" || rc=$?
assert_eq "smoke: succeeds with prebuilt stubs and no supplied trace" 0 "$rc"
for step in env h1 cold h7 h6 h4 h8 h2-h3 h4-repeat soak report; do
    assert_contains "smoke: completes $step" "[done] $step (" "$smoke_out"
done
if ((rc == 0)); then
    smoke_root="$TMP/smoke/out"
    assert_contains "smoke: runs the small H8 workload" "gb=0.075 rounds=2" "$(cat "$smoke_root/raw/h8/run-1.log")"
    assert_contains "smoke: H6 is diagnostic" '"validity":"diagnostic_only"' "$(cat "$smoke_root/raw/h6/h6-summary.json")"
    assert_contains "smoke: writes a diagnostic report" "# Cloud smoke run" "$(cat "$smoke_root/report.md")"
    rc=0
    rejection="$("$ROOT/scripts/report.sh" check "$smoke_root/report.md" "$smoke_root/raw" 2>&1)" || rc=$?
    assert_eq "smoke: report.sh rejects its evidence" 1 "$rc"
    assert_contains "smoke: report.sh rejects its environment schema" "unsupported bench-env schema" "$rejection"
    if python3 - "$smoke_root/raw" <<'PY'
import json
import sys
from pathlib import Path

snapshots = list(Path(sys.argv[1]).rglob("*env.json"))
assert len(snapshots) > 10
for snapshot in snapshots:
    assert json.loads(snapshot.read_text())["schema_version"] == "cloud-smoke", snapshot
PY
    then
        pass "smoke: every environment snapshot is diagnostic"
    else
        fail "smoke: every environment snapshot is diagnostic"
    fi
    rc=0
    run_fixture smoke --runs 1 >"$TMP/smoke/log/reuse" 2>&1 || rc=$?
    assert_eq "smoke: real campaign cannot reuse its output directory" 1 "$rc"
    rc=0
    run_fixture run_env --smoke >"$TMP/run_env/log/smoke-reuse" 2>&1 || rc=$?
    assert_eq "smoke: refuses an existing campaign directory" 1 "$rc"
fi

# A signal between completion of the soak and publishing its results must
# leave the store available for verification on the next invocation.
printf 'running\n' >"$TMP/run_env/out/steps/soak.status"
rc=0
run_fixture run_env --runs 2 --plp no --trace-file "$TMP/run_env/trace.csv" >"$TMP/run_env/log/recheck" 2>&1 || rc=$?
assert_eq "completed soak is rechecked after an interrupted publication" 0 "$rc"
assert_eq "completed soak workload ran once" 1 "$(grep -c '^soak run$' "$TMP/run_env/log/calls.log")"
assert_eq "rechecked soak is done" done "$(cat "$TMP/run_env/out/steps/soak.status")"

rm -- "$TMP/run_env/out/raw/h4/run-2-env.json"
rc=0
run_fixture run_env --runs 2 --plp no --trace-file "$TMP/run_env/trace.csv" >"$TMP/run_env/log/repeat" 2>&1 || rc=$?
assert_eq "missing H4 evidence causes the repetition to run again" 0 "$rc"
assert_eq "retry preserves first H4 and runs one repetition" 3 "$(grep -c '^bench h4$' "$TMP/run_env/log/calls.log")"
[[ -s "$TMP/run_env/out/raw/h4/run-2-env.json" ]] && pass "retry restores missing H4 snapshot" ||
    fail "retry restores missing H4 snapshot"

make_fixture short_env
rc=0
FAKE_SHORT_STEP=h4 run_fixture short_env --runs 2 >"$TMP/short_env/log/output" 2>&1 || rc=$?
assert_eq "short H4: cloud run exits unsuccessfully" 1 "$rc"
assert_eq "short H4: zero-exit truncated result is failed" failed "$(cat "$TMP/short_env/out/steps/h4.status")"
assert_eq "short H4: repetitions wait for the first successful run" waiting "$(cat "$TMP/short_env/out/steps/h4-repeat.status")"
[[ ! -e "$TMP/short_env/out/raw/h4/run-1.log" ]] && pass "short H4 is excluded from report input" ||
    fail "short H4 is excluded from report input"

make_fixture short_h6
rc=0
FAKE_SHORT_STEP=h6 run_fixture short_h6 --runs 1 >"$TMP/short_h6/log/output" 2>&1 || rc=$?
assert_eq "short H6: zero-exit short measurement is failed" failed "$(cat "$TMP/short_h6/out/steps/h6.status")"

make_fixture failed_soak
rc=0
FAKE_FAIL_STEP=soak run_fixture failed_soak --runs 1 >"$TMP/failed_soak/log/output" 2>&1 || rc=$?
assert_eq "failed soak makes the campaign unsuccessful" 1 "$rc"
assert_eq "failed soak records the original exit code" "17" \
    "$(sed -n 's/^exit_code=//p' "$TMP/failed_soak/out/steps/soak.meta")"
assert_contains "failed durable phase keeps the earlier verification evidence" "checked=1000000" \
    "$(cat "$TMP/failed_soak/out/soak/verify.txt")"
assert_eq "report still runs after a soak failure" done "$(cat "$TMP/failed_soak/out/steps/report.status")"

make_fixture system_mount
rc=0
FAKE_SYSTEM_MOUNT=1 run_fixture system_mount --runs 1 >"$TMP/system_mount/log/output" 2>&1 || rc=$?
assert_eq "run declines a system filesystem" 1 "$rc"
[[ ! -e "$TMP/system_mount/out" ]] && pass "run rejects unsafe mount before writing output" ||
    fail "run rejects unsafe mount before writing output"
printf '4 1 259:2 / /boot rw - ext4 /dev/nvme0n2 rw\n' >>"$TMP/system_mount/proc/self/mountinfo"
rc=0
run_fixture system_mount --runs 1 >"$TMP/system_mount/log/boot-output" 2>&1 || rc=$?
assert_eq "run also declines a disk backing a separate boot mount" 1 "$rc"
[[ ! -e "$TMP/system_mount/out" ]] && pass "boot disk rejected before output creation" ||
    fail "boot disk rejected before output creation"
sed -i '\| /boot |d' "$TMP/system_mount/proc/self/mountinfo"
mkdir -p "$TMP/system_mount/out" "$TMP/system_mount/system-dir"
ln -s "$TMP/system_mount/system-dir" "$TMP/system_mount/data/cold-work"
rc=0
run_fixture system_mount --runs 1 >"$TMP/system_mount/log/symlink-output" 2>&1 || rc=$?
assert_eq "run declines a symlinked store path" 1 "$rc"
[[ ! -e "$TMP/system_mount/out/steps" ]] && pass "symlink is rejected before starting steps" ||
    fail "symlink is rejected before starting steps"
unsafe_plan="$(CLOUD_PROC_ROOT="$TMP/root_nvme_env/proc" CLOUD_SYS_ROOT="$TMP/root_nvme_env/sys" \
    "$CLOUD_SCRIPT" plan --drive /dev/nvme0n1)"
assert_not_contains "plan never offers a wipe of the root disk" "--wipe /dev/nvme0n1" "$unsafe_plan"

make_fixture signal_env
PATH="$TMP/signal_env/bin:$PATH" CLOUD_PROC_ROOT="$TMP/signal_env/proc" \
    CLOUD_SYS_ROOT="$TMP/signal_env/sys" CLOUD_SCRIPTS_DIR="$TMP/signal_env/scripts" \
    FAKE_INTERRUPT_STEP=h1 "$CLOUD_SCRIPT" run --out "$TMP/signal_env/out" \
    --data-dir "$TMP/signal_env/data" --bin-dir "$TMP/signal_env/release" --runs 1 \
    >"$TMP/signal_env/log/output" 2>&1 &
runner=$!
for ((i = 0; i < 150; i++)); do
    [[ ! -f "$TMP/signal_env/log/started" ]] || break
    sleep .02
done
kill -TERM "$runner"
rc=0
wait "$runner" || rc=$?
assert_eq "TERM interrupts the campaign" 143 "$rc"
assert_eq "TERM leaves interrupted work failed" failed "$(cat "$TMP/signal_env/out/steps/h1.status")"
for ((i = 0; i < 100; i++)); do
    [[ ! -f "$TMP/signal_env/log/terminated" ]] || break
    sleep .02
done
[[ -f "$TMP/signal_env/log/terminated" ]] && pass "TERM reaches the active benchmark child" ||
    fail "TERM reaches the active benchmark child"

mkdir -p "$TMP/run_env/out/stage9/raw/rocksdb-h5-ycsb-a"
cp "$TMP/run_env/out/raw/env.json" "$TMP/run_env/out/stage9/raw/env.json"
printf '{"status":"ok"}\n' >"$TMP/run_env/out/stage9/raw/rocksdb-h5-ycsb-a/summary.json"
CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" "$CLOUD_SCRIPT" report --out "$TMP/run_env/out"
assert_contains "report consumes actual Stage 9 output directory" "Included RocksDB bench-run evidence" \
    "$(cat "$TMP/run_env/out/stage9/report.md")"
printf 'done\n' >"$TMP/run_env/out/steps/s9-compare-external.status"
manual_status="$(CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" "$CLOUD_SCRIPT" status --out "$TMP/run_env/out")"
assert_contains "a manual done flag with missing evidence stays waiting" "s9-compare-external  waiting" "$manual_status"

# =========================================================================
# 6. Pack: exclusions (store files, traces) and PII/secret redaction
# =========================================================================
# Plant store files, trace CSV, and sensitive data inside $TMP/run_env/out.
mkdir -p "$TMP/run_env/out/mixed-store"
printf 'STORE_BYTES' >"$TMP/run_env/out/mixed-store/shard-000.dat"
printf 'RAW_BIN' >"$TMP/run_env/out/raw/h6/fsync-floor-run-1.bin"
printf 'REC_BIN' >"$TMP/run_env/out/soak/durable.rec"
printf '0,secretkey,16,64,1,get,60\n' >"$TMP/run_env/out/twitter-trace.csv"
cat >>"$TMP/run_env/out/steps/h1.log" <<'EOF'
host=gcp-bench-vm-01
fqdn=gcp-bench-vm-01.us-central1-a.c.my-cloud-proj-42.internal
project_path=projects/other-proj-999/zones/us-central1-a
user_path=/home/alice_bench/emberkv/target
ip_pub=34.120.45.67
ip_sentence=Connected to 34.120.45.68.
ip_priv=10.128.0.42
ip_loop=127.0.0.1
host_loop=localhost
host=127.0.0.1
hostname=remote-vm-09
ip6=2001:db8:85a3::8a2e:370:7334
ip6_sentence=Peer at 2001:db8::99.
mac=aa:bb:cc:dd:ee:ff
email=alice@secret-company.example
account=acct_secret_99
gcloud --account ops_acct_77 --project unlisted-proj-8 compute
{"project_id": "unlisted-proj-7", "account_id": "acct-json-42"}
prose=This project directory must account for overhead.
ts=2027-01-01T12:34:56Z
token=secret-token-value
Authorization: Bearer sensitive-bearer
url=https://someuser:secret-password@example.com/
owner=Example Person
full_name=Another Example
ran on a virtual machine and it worked
login_path=/srv/a/output
remote=it@relay
{"username": "a", "owner": "it"}
sudo_invoker=fixture_sudo_login
cmd=scripts/bench.sh h1 emberkv-bench
login=bench@relay uid=1000(bench) user=bench LOGNAME=bench (user=bench) sudo: bench : TTY=pts/0
command --password 'secret flag value'
-----BEGIN PRIVATE KEY-----
secret-key-body
-----END PRIVATE KEY-----
EOF
mkdir -p "$TMP/run_env/out/raw/Example Person"
printf '%s\n' unexpected_secret >"$TMP/run_env/out/raw/Example Person/config.json"

pack_arch="$TMP/run_env/packed.tar.gz"
pack_out="$(USER=a LOGNAME=it SUDO_USER=fixture_sudo_login \
    CLOUD_REDACT_HOST="gcp-bench-vm-01" CLOUD_REDACT_USER="Example Person" \
    CLOUD_REDACT_PROJECT="my-cloud-proj-42" \
    "$CLOUD_SCRIPT" pack --out "$TMP/run_env/out" --archive "$pack_arch" --format gz \
    --project-id "my-cloud-proj-42" --trace-file "$TMP/run_env/out/twitter-trace.csv")"

assert_contains "pack: prints archive path" "archive=$pack_arch" "$pack_out"
if [[ -f "$pack_arch" ]]; then
    pass "pack: archive created"
else
    fail "pack: archive missing at $pack_arch"
fi

mkdir -p "$TMP/unpack"
tar -xzf "$pack_arch" -C "$TMP/unpack"

# Required files present
for must_have in \
    results/raw/env.json \
    results/raw/h1/run-1.log \
    results/soak/soak.csv \
    results/report.md \
    results/steps/h1.log; do
    if [[ -f "$TMP/unpack/$must_have" ]]; then
        pass "pack: includes $must_have"
    else
        fail "pack: missing $must_have"
    fi
done

# Excluded files absent
for must_not in \
    results/mixed-store/shard-000.dat \
    results/raw/h6/fsync-floor-run-1.bin \
    results/soak/durable.rec \
    "results/raw/Example Person" \
    results/twitter-trace.csv; do
    if [[ ! -e "$TMP/unpack/$must_not" ]]; then
        pass "pack: excludes $must_not"
    else
        fail "pack: must NOT include $must_not"
    fi
done

# Redaction verified
pii_clean="$(cat "$TMP/unpack/results/steps/h1.log")"
assert_not_contains "pack: redacts hostname" "gcp-bench-vm-01" "$pii_clean"
assert_not_contains "pack: redacts GCP project ID" "my-cloud-proj-42" "$pii_clean"
assert_not_contains "pack: redacts projects/<id>" "other-proj-999" "$pii_clean"
assert_not_contains "pack: redacts username" "alice_bench" "$pii_clean"
assert_not_contains "pack: redacts public IP" "34.120.45.67" "$pii_clean"
assert_not_contains "pack: redacts sentence-final IPv4" "34.120.45.68" "$pii_clean"
assert_not_contains "pack: redacts private IP" "10.128.0.42" "$pii_clean"
assert_not_contains "pack: redacts IPv6" "2001:db8" "$pii_clean"
assert_not_contains "pack: redacts hostname field from remote host" "remote-vm-09" "$pii_clean"
assert_not_contains "pack: redacts account field" "acct_secret_99" "$pii_clean"
assert_not_contains "pack: redacts --account flag" "ops_acct_77" "$pii_clean"
assert_not_contains "pack: redacts --project flag" "unlisted-proj-8" "$pii_clean"
assert_not_contains "pack: redacts JSON project_id" "unlisted-proj-7" "$pii_clean"
assert_not_contains "pack: redacts JSON account_id" "acct-json-42" "$pii_clean"
assert_contains "pack: preserves prose words project and account" "prose=This project directory must account for overhead." "$pii_clean"
assert_contains "pack: preserves host=127.0.0.1" "host=127.0.0.1" "$pii_clean"
assert_not_contains "pack: redacts MAC" "aa:bb:cc:dd:ee:ff" "$pii_clean"
assert_not_contains "pack: redacts email" "alice@secret-company.example" "$pii_clean"
for secret in secret-token-value sensitive-bearer secret-password "Example Person" "Another Example" "secret flag value" secret-key-body; do
    assert_not_contains "pack: redacts sensitive value $secret" "$secret" "$pii_clean"
done
assert_contains "pack: preserves loopback 127.0.0.1" "127.0.0.1" "$pii_clean"
assert_contains "pack: preserves ISO timestamp" "2027-01-01T12:34:56Z" "$pii_clean"
assert_contains "pack: preserves ordinary uses of short logins" "ran on a virtual machine and it worked" "$pii_clean"
assert_contains "pack: redacts short login in a path" "login_path=/srv/<REDACTED_USER>/output" "$pii_clean"
assert_contains "pack: redacts short login in user@host" "remote=<REDACTED_USER>@relay" "$pii_clean"
assert_contains "pack: redacts short logins in JSON name fields" '{"username": "<REDACTED_USER>", "owner": "<REDACTED_USER>"}' "$pii_clean"
bench_arch="$TMP/run_env/packed-bench.tar.gz"
USER=bench LOGNAME=bench "$CLOUD_SCRIPT" pack --out "$TMP/run_env/out" \
    --archive "$bench_arch" --format gz >/dev/null
bench_clean="$(tar -xzOf "$bench_arch" --wildcards '*steps/h1.log')"
assert_contains "pack: a login that is a project word leaves script names alone" "cmd=scripts/bench.sh h1 emberkv-bench" "$bench_clean"
assert_contains "pack: redacts a project-word login where it names a person" "login=<REDACTED_USER>@relay uid=1000(<REDACTED_USER>) user=<REDACTED_USER> LOGNAME=<REDACTED_USER> (user=<REDACTED_USER>) sudo: <REDACTED_USER> : TTY=pts/0" "$bench_clean"
assert_not_contains "pack: redacts invoking user recorded by sudo" "fixture_sudo_login" "$pii_clean"

# Verify tar headers do not leak local username (numeric 0/0 ownership).
tar_owners="$(tar -tzvf "$pack_arch" | awk '{ print $2 }' | sort -u | paste -sd, -)"
assert_eq "pack: tar headers use numeric 0/0 ownership" "0/0" "$tar_owners"

echo ""
echo "=== summary: PASS=$PASS_COUNT FAIL=$FAIL_COUNT ==="
if ((FAIL_COUNT > 0)); then
    exit 1
fi
echo "CLOUD RUN TESTS OK"

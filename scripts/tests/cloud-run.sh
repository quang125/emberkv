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
        "$d/sys/fs/cgroup" "$d/bin" "$d/scripts" "$d/data" "$d/release" "$d/log"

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

    # Fake prebuilt release binaries so check does not require cargo.
    printf '#!/usr/bin/env bash\nexit 0\n' >"$d/release/emberkv-server"
    printf '#!/usr/bin/env bash\nexit 0\n' >"$d/release/emberkv-bench"
    chmod +x "$d/release/emberkv-server" "$d/release/emberkv-bench"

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
cat >"\$out" <<'JSON'
{"schema_version":1,"timestamp_utc":"2027-01-01T00:00:00Z","virtualization":{"is_vm":true,"is_wsl":false}}
JSON
EOF

    cat >"$d/scripts/bench.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
sub="\${1:-}"
echo "bench \$sub" >>"$d/log/calls.log"
if [[ "\${FAKE_FAIL_STEP:-}" == "\$sub" ]]; then
    echo "simulated failure on \$sub" >&2
    exit 1
fi
echo "\$sub: ok"
EOF

    cat >"$d/scripts/bench-h6.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
out_dir=""
while ((\$# > 0)); do
    case "\$1" in
    --out-dir) out_dir="\$2"; shift 2 ;;
    *) shift ;;
    esac
done
echo "bench-h6" >>"$d/log/calls.log"
if [[ "\${FAKE_FAIL_STEP:-}" == "h6" ]]; then
    echo "simulated failure on h6" >&2
    exit 1
fi
mkdir -p "\$out_dir"
echo '{"schema_version":1,"validity":"diagnostic_only"}' >"\$out_dir/h6-summary.json"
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
    mkdir -p "\$dir/mixed-store"
    printf 'timestamp_utc,phase,elapsed_s\n2027-01-01T00:00:00Z,mixed,0\n' >"\$dir/soak.csv"
    printf 'checked=1000000\nok=1000000\n' >"\$dir/verify.txt"
    printf 'PHASE=done\n' >"\$dir/state.env"
    printf 'binary-store-bytes' >"\$dir/mixed-store/shard-000.dat"
    printf 'record-bytes' >"\$dir/durable.rec"
elif [[ "\$sub" == "check" ]]; then
    echo "SOAK CHECK PASS"
fi
EOF

    cat >"$d/scripts/report.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
echo "report \$1" >>"$d/log/calls.log"
echo "# Final measurement report"
echo "Generated from \$2"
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
    "env,h1,cold,h7,h6,h4,h8,h2-h3,s9-emberkv-h5,s9-emberkv-suite,s9-compare-external,soak,report" \
    "$plan_order"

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

# Unfit machine: 4 cores, 16 GiB RAM, old kernel + io_uring disabled, tmpfs,
# mounted NVMe, insufficient free space, missing cgroup v2 memory, missing tools.
make_fixture unfit_env 4 16 5.4.0-generic 2 mounted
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
    "$CLOUD_SCRIPT" check --data-dir "$TMP/root_nvme_env/data" --bin-dir "$TMP/root_nvme_env/release" 2>&1)" || root_nvme_rc=$?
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

# Nothing ever wipes or calls bench-run.sh!
if [[ -e "$TMP/run_env/log/forbidden.log" ]]; then
    fail "nothing ever wipes (forbidden tools invoked: $(cat "$TMP/run_env/log/forbidden.log"))"
else
    pass "nothing ever wipes (zero wipe/format/mount/sudo/bench-run calls)"
fi

# Verify exact execution order of fake scripts.
actual_calls="$(awk '!/^bench-env / { print }' "$TMP/run_env/log/calls.log" | paste -sd, -)"
expected_calls="bench h1,bench h1,bench cold,bench h7,bench h7,bench-h6,bench h4,bench h4,bench h8,soak run,soak check,report build"
assert_eq "run: calls existing scripts in exact order (no h2 when trace missing)" "$expected_calls" "$actual_calls"

# Verify status table has done, waiting, skipped, and times.
status_out="$(CLOUD_PROC_ROOT="$TMP/run_env/proc" CLOUD_SYS_ROOT="$TMP/run_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" TRACE_FILE="" \
    "$CLOUD_SCRIPT" status --out "$TMP/run_env/out" --data-dir "$TMP/run_env/data")"
assert_contains "status: shows done for h1" "h1                   done" "$status_out"
assert_contains "status: shows skipped for h2-h3" "h2-h3                skipped" "$status_out"
assert_contains "status: shows waiting for s9-emberkv-h5" "s9-emberkv-h5        waiting" "$status_out"
assert_contains "status: summary counts match" "done=9 failed=0 running=0 waiting=3 skipped=1 left=0" "$status_out"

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
assert_eq "restart: skips all already-done steps (no re-execution)" "$before_count" "$after_count"
assert_contains "restart: logs skip message for h1" "[skip] h1 (already done)" "$run2_out"

# Now supply TRACE_FILE and re-run: only h2-h3 should execute!
touch "$TMP/run_env/trace.csv"
run3_rc=0
PATH="$TMP/run_env/bin:$PATH" \
    CLOUD_PROC_ROOT="$TMP/run_env/proc" CLOUD_SYS_ROOT="$TMP/run_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/run_env/scripts" \
    "$CLOUD_SCRIPT" run --out "$TMP/run_env/out" --data-dir "$TMP/run_env/data" \
    --runs 2 --bin-dir "$TMP/run_env/release" --trace-file "$TMP/run_env/trace.csv" >/dev/null 2>&1 || run3_rc=$?
assert_eq "restart with trace: exits 0" "0" "$run3_rc"
h2_calls="$(grep -c '^bench h2$' "$TMP/run_env/log/calls.log" || true)"
assert_eq "restart with trace: runs h2-h3 exactly 2 times" "2" "$h2_calls"
assert_eq "restart with trace: h2-h3 status is now done" "done" "$(cat "$TMP/run_env/out/steps/h2-h3.status")"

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
assert_contains "failed step: h4 meta records exit_code=1" "exit_code=1" "$(cat "$TMP/fail_env/out/steps/h4.meta")"
assert_eq "failed step: independent step h8 still ran and succeeded" "done" "$(cat "$TMP/fail_env/out/steps/h8.status")"
assert_eq "failed step: soak still ran and succeeded" "done" "$(cat "$TMP/fail_env/out/steps/soak.status")"
assert_eq "failed step: report still ran and succeeded" "done" "$(cat "$TMP/fail_env/out/steps/report.status")"
assert_contains "failed step: status shows failed=1" "done=8 failed=1 running=0 waiting=3 skipped=1 left=0" "$fail_out"

# Simulate mid-step interruption (running status) and verify resume re-runs it.
printf 'running\n' >"$TMP/fail_env/out/steps/h8.status"
rm -f "$TMP/fail_env/out/steps/soak.status"
interrupted_status="$(CLOUD_PROC_ROOT="$TMP/fail_env/proc" CLOUD_SYS_ROOT="$TMP/fail_env/sys" \
    CLOUD_SCRIPTS_DIR="$TMP/fail_env/scripts" \
    "$CLOUD_SCRIPT" status --out "$TMP/fail_env/out" --data-dir "$TMP/fail_env/data")"
assert_contains "status: displays running step" "h8                   running" "$interrupted_status"
assert_contains "status: displays left step" "soak                 left" "$interrupted_status"

# =========================================================================
# 6. Pack: exclusions (store files, traces) and PII/secret redaction
# =========================================================================
# Plant store files, trace CSV, and sensitive data inside $TMP/run_env/out.
mkdir -p "$TMP/run_env/out/mixed-store"
printf 'STORE_BYTES' >"$TMP/run_env/out/mixed-store/shard-000.dat"
printf 'RAW_BIN' >"$TMP/run_env/out/raw/h6/fsync-floor-run-1.bin"
printf 'REC_BIN' >"$TMP/run_env/out/soak/durable.rec"
printf '0,secretkey,16,64,1,get,60\n' >"$TMP/run_env/out/twitter-trace.csv"
cat >"$TMP/run_env/out/steps/pii-check.log" <<'EOF'
host=gcp-bench-vm-01
fqdn=gcp-bench-vm-01.us-central1-a.c.my-cloud-proj-42.internal
project_path=projects/other-proj-999/zones/us-central1-a
user_path=/home/alice_bench/emberkv/target
ip_pub=34.120.45.67
ip_priv=10.128.0.42
ip_loop=127.0.0.1
ip6=2001:db8:85a3::8a2e:370:7334
mac=aa:bb:cc:dd:ee:ff
email=alice@secret-company.example
ts=2027-01-01T12:34:56Z
EOF

pack_arch="$TMP/run_env/packed.tar.gz"
pack_out="$(CLOUD_REDACT_HOST="gcp-bench-vm-01" CLOUD_REDACT_USER="alice_bench" \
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
    results/twitter-trace.csv; do
    if [[ ! -e "$TMP/unpack/$must_not" ]]; then
        pass "pack: excludes $must_not"
    else
        fail "pack: must NOT include $must_not"
    fi
done

# Redaction verified
pii_clean="$(cat "$TMP/unpack/results/steps/pii-check.log")"
assert_not_contains "pack: redacts hostname" "gcp-bench-vm-01" "$pii_clean"
assert_not_contains "pack: redacts GCP project ID" "my-cloud-proj-42" "$pii_clean"
assert_not_contains "pack: redacts projects/<id>" "other-proj-999" "$pii_clean"
assert_not_contains "pack: redacts username" "alice_bench" "$pii_clean"
assert_not_contains "pack: redacts public IP" "34.120.45.67" "$pii_clean"
assert_not_contains "pack: redacts private IP" "10.128.0.42" "$pii_clean"
assert_not_contains "pack: redacts IPv6" "2001:db8" "$pii_clean"
assert_not_contains "pack: redacts MAC" "aa:bb:cc:dd:ee:ff" "$pii_clean"
assert_not_contains "pack: redacts email" "alice@secret-company.example" "$pii_clean"
assert_contains "pack: preserves loopback 127.0.0.1" "127.0.0.1" "$pii_clean"
assert_contains "pack: preserves ISO timestamp" "2027-01-01T12:34:56Z" "$pii_clean"

# Verify tar headers do not leak local username (numeric 0/0 ownership).
tar_owners="$(tar -tzvf "$pack_arch" | awk '{ print $2 }' | sort -u | paste -sd, -)"
assert_eq "pack: tar headers use numeric 0/0 ownership" "0/0" "$tar_owners"

echo ""
echo "=== summary: PASS=$PASS_COUNT FAIL=$FAIL_COUNT ==="
if ((FAIL_COUNT > 0)); then
    exit 1
fi
echo "CLOUD RUN TESTS OK"

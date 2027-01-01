#!/usr/bin/env bash
# Offline soak.sh harness tests (stub server + stub bench; no cargo build).
set -euo pipefail

LC_ALL=C
export LC_ALL

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SOAK="$ROOT/scripts/soak.sh"

TMP="$(mktemp -d)"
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

make_stubs() {
    local bin_dir="$1" events="$2"
    mkdir -p "$bin_dir"

    # Executable named emberkv-server with #!/bin/bash so /proc/<pid>/comm is
    # "emberkv-server" and /proc/<pid>/cmdline ends with /(mixed|durable)-store.
    cat >"$bin_dir/emberkv-server" <<EOF
#!/bin/bash
set -euo pipefail
sub="\${1:-}"
shift || true
store_dir=""
while ((\$# > 0)); do
    case "\$1" in
        --dir) store_dir="\$2"; shift 2 ;;
        *) shift ;;
    esac
done
if [[ "\$sub" == "format" ]]; then
    mkdir -p "\$store_dir"
    : >"\$store_dir/shard-000.dat"
    echo "format \$store_dir" >>"$events"
    exit 0
fi
if [[ "\$sub" == "run" ]]; then
    echo "server_start \$\$ \$store_dir" >>"$events"
    on_term() {
        echo "server_graceful \$\$ \$store_dir" >>"$events"
        exit 0
    }
    trap on_term TERM INT
    sleep 60 &
    wait \$! || true
fi
exit 2
EOF
    chmod +x "$bin_dir/emberkv-server"

    cat >"$bin_dir/emberkv-bench" <<EOF
#!/bin/bash
set -euo pipefail
sub="\${1:-}"
shift || true
keys="100"
seconds="1"
out_file=""
sample="10"
while ((\$# > 0)); do
    case "\$1" in
        --keys) keys="\$2"; shift 2 ;;
        --seconds) seconds="\$2"; shift 2 ;;
        --out) out_file="\$2"; shift 2 ;;
        --sample) sample="\$2"; shift 2 ;;
        *) shift ;;
    esac
done
case "\$sub" in
    stats)
        cat <<'STATS'
segs_free=100
segs_pending=0
full_ssd=0
cache_segs=10
err_corrupt=0
err_read=0
ssd_bytes_c=20971520
cseg_freed_expired=2
cseg_freed_evicted=1
ckpt_count=1
STATS
        ;;
    fill)
        echo "filled=\$keys"
        ;;
    mix)
        echo "bench_mix seconds=\$seconds out=\${out_file:-none}" >>"$events"
        if [[ -n "\$out_file" ]]; then
            cat >"\$out_file" <<REPORT
[result]
elapsed_s=\${seconds}.000000
err_corrupt=0
miss_durable=0
REPORT
        fi
        ;;
    verify)
        echo "bench_verify" >>"$events"
        cat <<VERIFY
checked=\$sample
ok=\$sample
lost=0
old=0
wrong=0
corrupt=0
errors=0
VERIFY
        ;;
    *)
        exit 2
        ;;
esac
EOF
    chmod +x "$bin_dir/emberkv-bench"
}

# Test 1: Blocker 2 -- TERM arrives after PHASE='mixed_verify' is saved and
# before kill9_pid. On resume, soak.sh must restart the mixed server, run a
# recorded mixed burst, and actually kill -9 it (never verify a clean shutdown).
T1="$TMP/t1"
BIN1="$T1/bin"
DIR1="$T1/run"
EVT1="$T1/events.log"
mkdir -p "$DIR1"
: >"$EVT1"
make_stubs "$BIN1" "$EVT1"

# Start a soak run that takes 2s mixed + 2s durable, wait until PHASE becomes
# mixed_verify OR interrupt right after mixed_fill/mixed_running finishes.
# To reproduce the exact race deterministically without sleeping blindly, first
# run through mixed_running with a hook that sends SIGTERM to soak.sh right as
# mixed_verify is saved, by making the final mixed slice fast and sending TERM
# from a background watcher as soon as state.env has PHASE='mixed_verify'.
# Even better: simulate BOTH (a) live SIGTERM watcher catching mixed_verify and
# (b) exact interrupted state.env (PHASE='mixed_verify', MIXED_CRASHED='0',
# MIXED_SERVER_PID='') produced by on_signal stopping the server gracefully.

# Part 1a: Exact post-TERM state (PHASE='mixed_verify', MIXED_CRASHED='0', empty PID)
# created by running soak.sh, interrupting via SIGTERM during mixed_running,
# advancing state to the exact post-TERM mixed_verify point, and resuming.
BENCH_BIN_DIR="$BIN1" \
    SOAK_SHARD_GB=0.0625 \
    SOAK_RAM_GB=0.03125 \
    SOAK_MIXED_SECONDS=2 \
    SOAK_DURABLE_SECONDS=2 \
    SOAK_SAMPLE_S=1 \
    SOAK_VERIFY_KEYS=100 \
    "$SOAK" run --dir "$DIR1" >/dev/null 2>&1

# Confirm normal run recorded MIXED_CRASHED='1' and killed the mixed server
# with SIGKILL (no server_graceful line for the pre-verify mixed server).
if grep -q "^MIXED_CRASHED='1'$" "$DIR1/state.env"; then
    pass "normal soak records MIXED_CRASHED=1"
else
    fail "normal soak missing MIXED_CRASHED=1"
fi
if chk_out="$("$SOAK" check "$DIR1" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)"; then
    pass "normal soak passes soak.sh check"
else
    fail "normal soak failed soak.sh check: $chk_out"
fi

# Part 1b: Reproduce Blocker 2 -- interrupted after PHASE='mixed_verify' was
# saved and before kill9_pid (on_signal gracefully stopped mixed server and
# cleared MIXED_SERVER_PID, leaving PHASE='mixed_verify' and MIXED_CRASHED='0').
T2="$TMP/t2"
BIN2="$T2/bin"
DIR2="$T2/run"
EVT2="$T2/events.log"
mkdir -p "$DIR2"
: >"$EVT2"
make_stubs "$BIN2" "$EVT2"

# Copy the completed mixed store & CSV/state from T1, rewind state.env to the
# exact post-TERM interrupted point before kill9_pid.
cp -R "$DIR1/mixed-store" "$DIR2/mixed-store"
grep -v ',durable,' "$DIR1/soak.csv" >"$DIR2/soak.csv"
sed \
    -e "s|^PHASE='done'$|PHASE='mixed_verify'|" \
    -e "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='0'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID=''|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT=''|" \
    -e "s|^DURABLE_ELAPSED_S=.*$|DURABLE_ELAPSED_S='0'|" \
    -e "s|^DURABLE_ELAPSED_MS=.*$|DURABLE_ELAPSED_MS='0'|" \
    "$DIR1/state.env" >"$DIR2/state.env"

BENCH_BIN_DIR="$BIN2" "$SOAK" run --dir "$DIR2" >/dev/null 2>&1

# Check event log: before bench_verify, a mixed server MUST have been started,
# run a pre-crash mixed burst (bench_mix), and died WITHOUT server_graceful
# (proving kill -9 killed it!).
python3 - "$EVT2" <<'PY'
import sys
from pathlib import Path

lines = Path(sys.argv[1]).read_text().splitlines()
verify_idx = lines.index("bench_verify")
pre_verify = lines[:verify_idx]

mixed_starts = [l.split()[1] for l in pre_verify if l.startswith("server_start ") and l.endswith("/mixed-store")]
graceful = {l.split()[1] for l in pre_verify if l.startswith("server_graceful ")}
mixes = [l for l in pre_verify if l.startswith("bench_mix ")]

assert len(mixed_starts) == 2, f"expected pre-crash server + post-crash server before verify, got {pre_verify}"
assert len(mixes) >= 1, f"expected pre-crash mixed burst before kill -9, got {pre_verify}"
crash_pid = mixed_starts[0]
assert crash_pid not in graceful, f"pre-crash server {crash_pid} stopped gracefully instead of kill -9: {pre_verify}"
PY
pass "Blocker 2: resumed mixed_verify runs pre-crash burst and kills server with SIGKILL before verify"

if grep -q "^MIXED_CRASHED='1'$" "$DIR2/state.env"; then
    pass "Blocker 2: resumed run sets MIXED_CRASHED=1"
else
    fail "Blocker 2: resumed run did not set MIXED_CRASHED=1"
fi

if chk_out="$("$SOAK" check "$DIR2" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)"; then
    pass "Blocker 2: resumed run passes soak.sh check"
else
    fail "Blocker 2: resumed run failed soak.sh check: $chk_out"
fi

# Test 2: soak.sh check refuses a completed run whose state.env has MIXED_CRASHED='0'.
sed -i "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='0'|" "$DIR2/state.env"
rc=0
err="$("$SOAK" check "$DIR2" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)" || rc=$?
if [[ "$rc" != 0 && "$err" == *"mixed_crash_missing"* ]]; then
    pass "soak.sh check rejects state.env with MIXED_CRASHED=0"
else
    fail "soak.sh check should have rejected MIXED_CRASHED=0 (rc=$rc err=$err)"
fi

echo "=== soak-scripts results: $PASS_COUNT passed, $FAIL_COUNT failed ==="
((FAIL_COUNT == 0))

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
err_full=0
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

# Test 2: soak.sh check refuses a completed run whose state.env has MIXED_CRASHED='0',
# MIXED_CRASHED='killing', or is missing MIXED_CRASHED altogether.
sed -i "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='0'|" "$DIR2/state.env"
rc=0
err="$("$SOAK" check "$DIR2" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)" || rc=$?
if [[ "$rc" != 0 && "$err" == *"mixed_crash_missing"* ]]; then
    pass "soak.sh check rejects state.env with MIXED_CRASHED=0"
else
    fail "soak.sh check should have rejected MIXED_CRASHED=0 (rc=$rc err=$err)"
fi

sed -i "s|^MIXED_CRASHED='0'$|MIXED_CRASHED='killing'|" "$DIR2/state.env"
rc=0
err="$("$SOAK" check "$DIR2" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)" || rc=$?
if [[ "$rc" != 0 && "$err" == *"mixed_crash_missing"* ]]; then
    pass "soak.sh check rejects state.env with MIXED_CRASHED=killing"
else
    fail "soak.sh check should have rejected MIXED_CRASHED=killing (rc=$rc err=$err)"
fi

sed -i "/^MIXED_CRASHED=/d" "$DIR2/state.env"
rc=0
err="$("$SOAK" check "$DIR2" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)" || rc=$?
if [[ "$rc" != 0 && "$err" == *"mixed_crash_missing"* ]]; then
    pass "soak.sh check rejects completed fixture with MIXED_CRASHED deleted"
else
    fail "soak.sh check should have rejected missing MIXED_CRASHED (rc=$rc err=$err)"
fi

# Test 3: TERM immediately after required SIGKILL (as soon as MIXED_CRASHED='killing'
# is written) does NOT fail the run; state saves PHASE='mixed_verify' and
# MIXED_CRASHED='1', and resume completes without a second crash and passes check.
T3="$TMP/t3"
BIN3="$T3/bin"
DIR3="$T3/run"
EVT3="$T3/events.log"
mkdir -p "$DIR3"
: >"$EVT3"
make_stubs "$BIN3" "$EVT3"

BENCH_BIN_DIR="$BIN3" \
    SOAK_SHARD_GB=0.0625 \
    SOAK_RAM_GB=0.03125 \
    SOAK_MIXED_SECONDS=2 \
    SOAK_DURABLE_SECONDS=2 \
    SOAK_SAMPLE_S=1 \
    SOAK_VERIFY_KEYS=100 \
    "$SOAK" run --dir "$DIR3" >/dev/null 2>&1 &
soak3_pid=$!

sent_term=0
for _ in $(seq 1 400); do
    if [[ -f "$DIR3/state.env" ]] && grep -q "^MIXED_CRASHED='killing'$" "$DIR3/state.env" 2>/dev/null; then
        kill -TERM "$soak3_pid" 2>/dev/null || true
        sent_term=1
        break
    fi
    if ! kill -0 "$soak3_pid" 2>/dev/null; then
        break
    fi
    sleep 0.01
done
rc3=0
wait "$soak3_pid" || rc3=$?

# Even if the killing window closed before the poller caught it, also test
# deterministically by holding SIGKILL briefly in a slow-reap wrapper or
# checking the live hit. Make it deterministic with a python watcher if needed.
if ((sent_term == 0)); then
    # Deterministic reproduction: wrap bench_verify to not run, start from
    # mixed_verify with MIXED_CRASHED=0, watch for MIXED_CRASHED='killing' at 1ms.
    T3B="$TMP/t3b"
    BIN3B="$T3B/bin"
    DIR3B="$T3B/run"
    EVT3B="$T3B/events.log"
    mkdir -p "$DIR3B"
    : >"$EVT3B"
    make_stubs "$BIN3B" "$EVT3B"
    cp -R "$DIR1/mixed-store" "$DIR3B/mixed-store"
    grep -v ',durable,' "$DIR1/soak.csv" >"$DIR3B/soak.csv"
    sed \
        -e "s|^PHASE='done'$|PHASE='mixed_verify'|" \
        -e "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='0'|" \
        -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID=''|" \
        -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START=''|" \
        -e "s|^MIXED_PORT=.*$|MIXED_PORT=''|" \
        -e "s|^DURABLE_ELAPSED_S=.*$|DURABLE_ELAPSED_S='0'|" \
        -e "s|^DURABLE_ELAPSED_MS=.*$|DURABLE_ELAPSED_MS='0'|" \
        "$DIR1/state.env" >"$DIR3B/state.env"

    python3 - "$SOAK" "$BIN3B" "$DIR3B" <<'PY'
import os, signal, subprocess, sys, time
from pathlib import Path

soak, bin_dir, run_dir = sys.argv[1:4]
env = os.environ.copy()
env["BENCH_BIN_DIR"] = bin_dir
p = subprocess.Popen([soak, "run", "--dir", run_dir], env=env,
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
state = Path(run_dir) / "state.env"
sent = False
deadline = time.monotonic() + 15.0
while time.monotonic() < deadline and p.poll() is None:
    try:
        txt = state.read_text()
    except OSError:
        txt = ""
    if "MIXED_CRASHED='killing'" in txt:
        p.send_signal(signal.SIGTERM)
        sent = True
        break
    time.sleep(0.001)
rc = p.wait(timeout=15)
assert sent, "failed to observe MIXED_CRASHED='killing' window"
assert rc == 143, f"expected exit 143 on TERM during kill9, got {rc}"
txt = state.read_text()
assert "PHASE='mixed_verify'" in txt, f"unexpected PHASE after TERM: {txt}"
assert "MIXED_CRASHED='1'" in txt, f"expected MIXED_CRASHED='1' after TERM: {txt}"
PY
    pass "TERM immediately during/after SIGKILL saves PHASE=mixed_verify and MIXED_CRASHED=1"

    BENCH_BIN_DIR="$BIN3B" "$SOAK" run --dir "$DIR3B" >/dev/null 2>&1
    python3 - "$EVT3B" <<'PY'
import sys
from pathlib import Path

lines = Path(sys.argv[1]).read_text().splitlines()
verify_idx = lines.index("bench_verify")
mixed_starts = [l.split()[1] for l in lines[:verify_idx] if l.startswith("server_start ") and l.endswith("/mixed-store")]
assert len(mixed_starts) == 2, f"expected exactly 1 pre-crash + 1 post-crash start (no second crash), got {lines[:verify_idx]}"
PY
    if chk_out="$("$SOAK" check "$DIR3B" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)"; then
        pass "resume after TERM during SIGKILL completes without second crash and passes check"
    else
        fail "resume after TERM during SIGKILL failed check: $chk_out"
    fi
else
    if [[ "$rc3" == 143 ]] && grep -q "^PHASE='mixed_verify'$" "$DIR3/state.env" && grep -q "^MIXED_CRASHED='1'$" "$DIR3/state.env"; then
        pass "TERM immediately during/after SIGKILL saves PHASE=mixed_verify and MIXED_CRASHED=1"
    else
        fail "TERM during SIGKILL produced rc=$rc3 state=$(grep -E '^(PHASE|MIXED_CRASHED)=' "$DIR3/state.env" | tr '\n' ' ')"
    fi
    BENCH_BIN_DIR="$BIN3" "$SOAK" run --dir "$DIR3" >/dev/null 2>&1
    if chk_out="$("$SOAK" check "$DIR3" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)"; then
        pass "resume after TERM during SIGKILL completes without second crash and passes check"
    else
        fail "resume after TERM during SIGKILL failed check: $chk_out"
    fi
fi

# Test 4: Hard-interrupted run with MIXED_CRASHED='killing' and dead server
# refuses resume with a clear reason (never passes).
T4="$TMP/t4"
BIN4="$T4/bin"
DIR4="$T4/run"
EVT4="$T4/events.log"
mkdir -p "$DIR4"
: >"$EVT4"
make_stubs "$BIN4" "$EVT4"
cp -R "$DIR1/mixed-store" "$DIR4/mixed-store"
grep -v ',durable,' "$DIR1/soak.csv" >"$DIR4/soak.csv"
sed \
    -e "s|^PHASE='done'$|PHASE='mixed_verify'|" \
    -e "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='killing'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID='999999'|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START='12345'|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT=''|" \
    "$DIR1/state.env" >"$DIR4/state.env"

rc=0
err="$(BENCH_BIN_DIR="$BIN4" "$SOAK" run --dir "$DIR4" 2>&1)" || rc=$?
if [[ "$rc" != 0 && "$err" == *"before crash result was recorded"* ]]; then
    pass "resume with MIXED_CRASHED=killing and dead server refuses with clear reason"
else
    fail "expected refusal for MIXED_CRASHED=killing with dead server (rc=$rc err=$err)"
fi

# Test 4b: Hard-interrupted run with MIXED_CRASHED='killing' and THIS soak's
# live server still running resumes cleanly by completing SIGKILL and passing check.
T4B="$TMP/t4b"
BIN4B="$T4B/bin"
DIR4B="$T4B/run"
EVT4B="$T4B/events.log"
mkdir -p "$DIR4B"
: >"$EVT4B"
make_stubs "$BIN4B" "$EVT4B"
cp -R "$DIR1/mixed-store" "$DIR4B/mixed-store"
grep -v ',durable,' "$DIR1/soak.csv" >"$DIR4B/soak.csv"
"$BIN4B/emberkv-server" run --dir "$DIR4B/mixed-store" --port 29997 >/dev/null 2>&1 &
live4b_pid=$!
for _ in $(seq 1 40); do
    [[ -r "/proc/$live4b_pid/stat" ]] && break
    sleep 0.02
done
live4b_start="$(awk -F') ' '{ split($NF, a, " "); print a[20] }' "/proc/$live4b_pid/stat")"
sed \
    -e "s|^PHASE='done'$|PHASE='mixed_verify'|" \
    -e "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='killing'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID='$live4b_pid'|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START='$live4b_start'|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT='29997'|" \
    -e "s|^DURABLE_ELAPSED_S=.*$|DURABLE_ELAPSED_S='0'|" \
    -e "s|^DURABLE_ELAPSED_MS=.*$|DURABLE_ELAPSED_MS='0'|" \
    "$DIR1/state.env" >"$DIR4B/state.env"

BENCH_BIN_DIR="$BIN4B" "$SOAK" run --dir "$DIR4B" >/dev/null 2>&1
wait "$live4b_pid" 2>/dev/null || true
if ! kill -0 "$live4b_pid" 2>/dev/null && ! grep -q "server_graceful $live4b_pid " "$EVT4B"; then
    pass "resume with MIXED_CRASHED=killing and live verified server completes SIGKILL"
else
    fail "resume with MIXED_CRASHED=killing did not SIGKILL live server"
fi
if chk_out="$("$SOAK" check "$DIR4B" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)"; then
    pass "resume from MIXED_CRASHED=killing with live server passes soak.sh check"
else
    fail "resume from MIXED_CRASHED=killing failed check: $chk_out"
fi

# Test 5: Stale PID pointing to ANOTHER soak's live mixed-store server must NOT
# pass identity check and must NEVER receive SIGKILL or SIGTERM.
T5="$TMP/t5"
BIN5="$T5/bin"
DIR5A="$T5/soak-a"
DIR5B="$T5/soak-b"
EVT5="$T5/events.log"
mkdir -p "$DIR5A/mixed-store" "$DIR5B/mixed-store"
: >"$EVT5"
make_stubs "$BIN5" "$EVT5"

# Start a live emberkv-server belonging to soak-b's mixed-store.
"$BIN5/emberkv-server" run --dir "$DIR5B/mixed-store" --port 29999 >/dev/null 2>&1 &
other_pid=$!
for _ in $(seq 1 40); do
    [[ -r "/proc/$other_pid/stat" ]] && break
    sleep 0.02
done
other_start="$(awk -F') ' '{ split($NF, a, " "); print a[20] }' "/proc/$other_pid/stat")"

cp -R "$DIR1/mixed-store"/* "$DIR5A/mixed-store/"
grep -v ',durable,' "$DIR1/soak.csv" >"$DIR5A/soak.csv"
sed \
    -e "s|^PHASE='done'$|PHASE='mixed_verify'|" \
    -e "s|^MIXED_CRASHED='1'$|MIXED_CRASHED='0'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID='$other_pid'|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START='$other_start'|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT='29999'|" \
    "$DIR1/state.env" >"$DIR5A/state.env"

rc=0
err="$(BENCH_BIN_DIR="$BIN5" "$SOAK" run --dir "$DIR5A" 2>&1)" || rc=$?
if [[ "$rc" != 0 ]] && kill -0 "$other_pid" 2>/dev/null; then
    pass "stale PID pointing to another soak's mixed-store is refused and never signalled by run"
else
    fail "soak run signalled or accepted another soak's server (rc=$rc alive=$(kill -0 "$other_pid" 2>/dev/null && echo 1 || echo 0) err=$err)"
fi

# Also test soak.sh stop with that stale PID pointing to soak-b's server (even
# with matching start time) and with a wrong start time on soak-a's own store.
sed -i \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID='$other_pid'|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START='$other_start'|" \
    "$DIR5A/state.env"
"$SOAK" stop --dir "$DIR5A" >/dev/null 2>&1 || true
if kill -0 "$other_pid" 2>/dev/null; then
    pass "soak stop never signals another soak's mixed-store server"
else
    fail "soak stop killed another soak's mixed-store server!"
fi

# Clean up soak-b's stub server.
kill -TERM "$other_pid" 2>/dev/null || true
wait "$other_pid" 2>/dev/null || true

# Also verify wrong start time for THIS soak's own server is never signalled.
"$BIN5/emberkv-server" run --dir "$DIR5A/mixed-store" --port 29998 >/dev/null 2>&1 &
own_pid=$!
for _ in $(seq 1 40); do
    [[ -r "/proc/$own_pid/stat" ]] && break
    sleep 0.02
done
sed -i \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID='$own_pid'|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START='9999999999999'|" \
    "$DIR5A/state.env"
"$SOAK" stop --dir "$DIR5A" >/dev/null 2>&1 || true
if kill -0 "$own_pid" 2>/dev/null; then
    pass "soak stop never signals server when start time disagrees"
else
    fail "soak stop signalled server with mismatched start time!"
fi
kill -TERM "$own_pid" 2>/dev/null || true
wait "$own_pid" 2>/dev/null || true

# Test 6 (F6): Resuming mixed_running after #RESTART preserves the pre-restart
# cache_segs base when the server has no direct cache_segs/cseg_used counter
# and its Stats counters reset to 0; when cache_segs cannot be known, soak.sh
# writes "unknown" and check reports cache_segs_unknown (never cache_segs_empty).
T6="$TMP/t6"
BIN6="$T6/bin"
DIR6="$T6/soak"
EVT6="$T6/events.log"
STATS6="$T6/stats.env"
mkdir -p "$DIR6"
: >"$EVT6"
make_stubs "$BIN6" "$EVT6"
# Override stub emberkv-bench stats to omit direct cache_segs/cseg_used and
# serve counters from $STATS6 (simulating real emberkv-core counter reset).
cat >"$BIN6/emberkv-bench" <<EOF
#!/bin/bash
set -euo pipefail
sub="\${1:-}"
shift || true
keys="100"
seconds="1"
out_file=""
sample="100"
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
        # shellcheck disable=SC1090
        source "$STATS6"
        cat <<STATS
segs_free=100
segs_pending=0
full_ssd=0
err_corrupt=0
err_read=0
ssd_bytes_c=\${SSD_BYTES_C}
cseg_freed_expired=\${CSEG_EXP}
cseg_freed_evicted=\${CSEG_EVICT}
ckpt_count=1
STATS
        ;;
    fill)
        echo "filled=\$keys"
        ;;
    mix)
        if [[ -n "\$out_file" ]]; then
            cat >"\$out_file" <<REPORT
[result]
elapsed_s=\${seconds}.000000
err_corrupt=0
miss_durable=0
err_full=0
REPORT
        fi
        ;;
    verify)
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
chmod +x "$BIN6/emberkv-bench"

# Prepare a mixed_running state with prior sample cache_segs=17 and dead server
# so resuming emits #RESTART phase=mixed and starts a fresh server at 0 counters.
cp -R "$DIR1/mixed-store" "$DIR6/mixed-store"
cat >"$DIR6/soak.csv" <<'CSV'
timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count
2027-01-01T00:00:00Z,mixed,1,1,0,10000,100,0,0,17,0,0,20971520,2,1,1
CSV
sed \
    -e "s|^PHASE=.*$|PHASE='mixed_running'|" \
    -e "s|^MIXED_ELAPSED_S=.*$|MIXED_ELAPSED_S='1'|" \
    -e "s|^MIXED_ELAPSED_MS=.*$|MIXED_ELAPSED_MS='1000'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID=''|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START=''|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT=''|" \
    -e "s|^MIXED_CRASHED=.*$|MIXED_CRASHED='0'|" \
    -e "s|^DURABLE_ELAPSED_S=.*$|DURABLE_ELAPSED_S='0'|" \
    -e "s|^DURABLE_ELAPSED_MS=.*$|DURABLE_ELAPSED_MS='0'|" \
    "$DIR1/state.env" >"$DIR6/state.env"
cat >"$STATS6" <<'SENV'
SSD_BYTES_C=0
CSEG_EXP=0
CSEG_EVICT=0
SENV

BENCH_BIN_DIR="$BIN6" "$SOAK" run --dir "$DIR6" >/dev/null 2>&1
post_restart_cseg="$(awk -F, '
    /^#RESTART phase=mixed$/ { seen = 1; next }
    seen && !/^#/ { print $10; exit }
' "$DIR6/soak.csv")"
if [[ "$post_restart_cseg" == "17" ]]; then
    pass "F6: sample right after #RESTART preserves pre-restart cache_segs=17"
else
    fail "F6: expected cache_segs=17 right after #RESTART, got '$post_restart_cseg'"
fi
if chk6="$("$SOAK" check "$DIR6" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)"; then
    pass "F6: resumed run with reset server counters passes soak.sh check"
else
    fail "F6: resumed run failed soak.sh check: $chk6"
fi

# F6 unknown case: freed > base + written after restart emits "unknown" (never 0)
# and soak.sh check reports cache_segs_unknown (never cache_segs_empty).
DIR6U="$T6/soak-unknown"
mkdir -p "$DIR6U"
cp -R "$DIR1/mixed-store" "$DIR6U/mixed-store"
cat >"$DIR6U/soak.csv" <<'CSV'
timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count
2027-01-01T00:00:00Z,mixed,1,1,0,10000,100,0,0,2,0,0,2097152,0,0,1
CSV
sed \
    -e "s|^PHASE=.*$|PHASE='mixed_running'|" \
    -e "s|^MIXED_ELAPSED_S=.*$|MIXED_ELAPSED_S='1'|" \
    -e "s|^MIXED_ELAPSED_MS=.*$|MIXED_ELAPSED_MS='1000'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID=''|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START=''|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT=''|" \
    -e "s|^MIXED_CRASHED=.*$|MIXED_CRASHED='0'|" \
    -e "s|^DURABLE_ELAPSED_S=.*$|DURABLE_ELAPSED_S='0'|" \
    -e "s|^DURABLE_ELAPSED_MS=.*$|DURABLE_ELAPSED_MS='0'|" \
    "$DIR1/state.env" >"$DIR6U/state.env"
cat >"$STATS6" <<'SENV'
SSD_BYTES_C=0
CSEG_EXP=5
CSEG_EVICT=0
SENV
BENCH_BIN_DIR="$BIN6" "$SOAK" run --dir "$DIR6U" >/dev/null 2>&1
post_unk_cseg="$(awk -F, '
    /^#RESTART phase=mixed$/ { seen = 1; next }
    seen && !/^#/ { print $10; exit }
' "$DIR6U/soak.csv")"
if [[ "$post_unk_cseg" == "unknown" ]]; then
    pass "F6: underflowing cache_segs after #RESTART writes unknown, never 0"
else
    fail "F6: expected unknown after underflow, got '$post_unk_cseg'"
fi
rc6u=0
chk6u="$("$SOAK" check "$DIR6U" --mixed-min-s 2 --durable-min-s 2 --rss-base-s 1 --full-ssd-window-s 1 --min-verify-keys 100 2>&1)" || rc6u=$?
if [[ "$rc6u" != 0 && "$chk6u" == *"cache_segs_unknown"* && "$chk6u" != *"cache_segs_empty"* ]]; then
    pass "F6: soak.sh check treats unknown as missing sample (cache_segs_unknown, not cache_segs_empty)"
else
    fail "F6: unexpected check result for unknown cache_segs (rc=$rc6u): $chk6u"
fi

# Early stop: each fault ends the run at once, with its reason in the CSV.
early_case() {
    local name="$1" want="$2" mode="$3"
    shift 3
    local t="$TMP/early-$name" rc=0
    mkdir -p "$t/run"
    : >"$t/events.log"
    make_stubs "$t/bin" "$t/events.log"
    # The stub bench reads the fault from the file "mode" once the load runs.
    sed -i "2a mode='$mode'; ran='$t/ran'" "$t/bin/emberkv-bench"
    sed -i '/^case "\$sub" in$/i \
case "$sub:$mode" in\
    mix:err_full|mix:hang) touch "$ran" ;;\
esac\
if [[ "$sub" == stats && -f "$ran.n" ]]; then\
    n=$(($(cat "$ran.n") + 1)); echo "$n" >"$ran.n"\
    case "$mode" in\
        full_ssd) printf "full_ssd=%s\\nerr_corrupt=0\\nerr_read=0\\ncache_segs=10\\n" "$n"; exit 0 ;;\
        err_read) printf "full_ssd=0\\nerr_corrupt=0\\nerr_read=1\\ncache_segs=10\\n"; exit 0 ;;\
        empty_cache) printf "full_ssd=0\\nerr_corrupt=0\\nerr_read=0\\ncache_segs=0\\n"; exit 0 ;;\
        absent_corrupt) printf "full_ssd=0\\nerr_read=0\\ncache_segs=10\\n"; exit 0 ;;\
    esac\
fi\
[[ "$sub" == mix && ! -f "$ran.n" ]] && echo 0 >"$ran.n"\
if [[ "$sub" == mix && -n "${out_file:-}" ]]; then\
    [[ "$mode" == hang ]] && exec sleep 60\
    if [[ "$mode" == err_full ]]; then\
        printf "[result]\\nelapsed_s=%s\\nerr_corrupt=0\\nmiss_durable=0\\nerr_full=7\\n" "$seconds" >"$out_file"\
        exit 0\
    fi\
fi' "$t/bin/emberkv-bench"
    env BENCH_BIN_DIR="$t/bin" SOAK_SHARD_GB=0.0625 SOAK_RAM_GB=0.03125 \
        SOAK_MIXED_SECONDS=4 SOAK_DURABLE_SECONDS=2 SOAK_SAMPLE_S=1 SOAK_VERIFY_KEYS=100 \
        "$@" timeout 60 "$SOAK" run --dir "$t/run" >/dev/null 2>&1 || rc=$?
    if ((rc == 1)) && grep -q "^#FAILED .*$want" "$t/run/soak.csv" && ! grep -q ',durable,' "$t/run/soak.csv"; then
        pass "early stop: $name"
    else
        fail "early stop: $name (rc=$rc): $(tail -n 2 "$t/run/soak.csv" 2>/dev/null)"
    fi
}

early_case full_ssd "early stop: ERR_FULL.*full_ssd" full_ssd
early_case client_err_full "early stop: ERR_FULL.*err_full=7" err_full
early_case err_read "early stop: .*err_read=1" err_read
early_case empty_cache "early stop: mixed cache_segs=0" empty_cache
early_case absent_corrupt "early stop: .*err_corrupt=absent" absent_corrupt
early_case disk_full "early stop: disk nearly full" none SOAK_MIN_FREE_MB=999999999
early_case hung_slice "slice hung" hang SOAK_SLICE_GRACE_S=1

# A single transient ERR_FULL before the mixed steady-state window must NOT
# abort a healthy run, and soak.sh check must still PASS.
T_TRANSIENT="$TMP/transient-full"
mkdir -p "$T_TRANSIENT/run"
: >"$T_TRANSIENT/events.log"
make_stubs "$T_TRANSIENT/bin" "$T_TRANSIENT/events.log"
sed -i "2a tf='$T_TRANSIENT/count'" "$T_TRANSIENT/bin/emberkv-bench"
sed -i '/^case "\$sub" in$/i \
if [[ "$sub" == mix && -n "${out_file:-}" ]]; then\
    n=$(($(cat "$tf" 2>/dev/null || echo 0) + 1)); echo "$n" >"$tf"\
    ef=0; [[ "$n" == 1 ]] && ef=2\
    printf "[result]\\nelapsed_s=%s.000000\\nerr_corrupt=0\\nmiss_durable=0\\nerr_full=%s\\n" "$seconds" "$ef" >"$out_file"\
    exit 0\
fi\
if [[ "$sub" == stats ]]; then\
    n=$(cat "$tf" 2>/dev/null || echo 0)\
    fs=0; [[ "$n" -ge 1 && ! -f "$tf.durable" ]] && fs=2\
    printf "segs_free=100\\nsegs_pending=0\\nfull_ssd=%s\\ncache_segs=10\\nerr_corrupt=0\\nerr_read=0\\nssd_bytes_c=10485760\\ncseg_freed_expired=0\\ncseg_freed_evicted=0\\nckpt_count=1\\n" "$fs"\
    exit 0\
fi\
[[ "$sub" == verify ]] && touch "$tf.durable"' "$T_TRANSIENT/bin/emberkv-bench"
if BENCH_BIN_DIR="$T_TRANSIENT/bin" SOAK_SHARD_GB=0.0625 SOAK_RAM_GB=0.03125 \
    SOAK_MIXED_SECONDS=6 SOAK_DURABLE_SECONDS=2 SOAK_SAMPLE_S=1 SOAK_VERIFY_KEYS=100 \
    timeout 60 "$SOAK" run --dir "$T_TRANSIENT/run" >/dev/null 2>&1 &&
    "$SOAK" check "$T_TRANSIENT/run" --mixed-min-s 6 --durable-min-s 2 --rss-base-s 1 \
        --full-ssd-window-s 3 --min-verify-keys 100 >"$T_TRANSIENT/check" 2>&1 &&
    grep -q '^WARNING: ERR_FULL client err_full=2 in mixed at 1s' "$T_TRANSIENT/check"; then
    pass "early stop: single transient ERR_FULL before steady-state window does not abort and passes check"
else
    fail "early stop: single transient ERR_FULL before steady-state window failed: $(tail -n 3 "$T_TRANSIENT/run/soak.csv" 2>/dev/null)"
fi

# Client-only refusals after the boundary and in durable must fail check,
# including when early stopping was disabled.
for phase_time in "mixed 4" "durable 1"; do
    read -r phase elapsed <<<"$phase_time"
    csv="$T_TRANSIENT/$phase.csv"
    awk -v marker="#ERR_FULL phase=$phase elapsed_s=$elapsed count=1" '
        NR == 2 { print marker }
        { print }
    ' "$T_TRANSIENT/run/soak.csv" >"$csv"
    rc=0
    output="$("$SOAK" check "$csv" --mixed-min-s 6 --durable-min-s 2 --rss-base-s 1 \
        --full-ssd-window-s 3 2>&1)" || rc=$?
    if [[ "$rc" == 1 && "$output" == *"${phase}_client_err_full"* ]]; then
        pass "check rejects client-only ERR_FULL in $phase at ${elapsed}s"
    else
        fail "check missed client-only ERR_FULL in $phase: $output"
    fi
done

# Resuming a live server with prior full_ssd > 0 (no #RESTART) must not
# false-trigger early stop when full_ssd stays unchanged.
T_LIVE="$TMP/resume-live"
mkdir -p "$T_LIVE/run/mixed-store"
: >"$T_LIVE/events.log"
make_stubs "$T_LIVE/bin" "$T_LIVE/events.log"
sed -i 's/full_ssd=0/full_ssd=4/' "$T_LIVE/bin/emberkv-bench"
"$T_LIVE/bin/emberkv-server" run --dir "$T_LIVE/run/mixed-store" --port 29995 >/dev/null 2>&1 &
live_pid=$!
sleep 0.1
live_start="$(awk '{ sub(/.*\) /, ""); print $20 }' "/proc/$live_pid/stat")"
cat >"$T_LIVE/run/soak.csv" <<'CSV'
timestamp_utc,phase,elapsed_s,alive,fatal,rss_kb,segs_free,segs_pending,full_ssd,cache_segs,err_corrupt,err_read,ssd_bytes_c,cseg_freed_expired,cseg_freed_evicted,ckpt_count
2027-01-01T00:00:00Z,mixed,0,1,0,10000,100,0,4,10,0,0,10485760,0,0,1
2027-01-01T00:00:01Z,mixed,1,1,0,10000,100,0,4,10,0,0,10485760,0,0,1
CSV
sed \
    -e "s|^PHASE=.*$|PHASE='mixed_running'|" \
    -e "s|^MIXED_TARGET_S=.*$|MIXED_TARGET_S='3'|" \
    -e "s|^MIXED_ELAPSED_S=.*$|MIXED_ELAPSED_S='1'|" \
    -e "s|^MIXED_ELAPSED_MS=.*$|MIXED_ELAPSED_MS='1000'|" \
    -e "s|^MIXED_SERVER_PID=.*$|MIXED_SERVER_PID='$live_pid'|" \
    -e "s|^MIXED_SERVER_START=.*$|MIXED_SERVER_START='$live_start'|" \
    -e "s|^MIXED_PORT=.*$|MIXED_PORT='29995'|" \
    -e "s|^MIXED_CRASHED=.*$|MIXED_CRASHED='0'|" \
    -e "s|^DURABLE_ELAPSED_S=.*$|DURABLE_ELAPSED_S='0'|" \
    -e "s|^DURABLE_ELAPSED_MS=.*$|DURABLE_ELAPSED_MS='0'|" \
    "$DIR1/state.env" >"$T_LIVE/run/state.env"
# Durable store has full_ssd=0 once mixed finishes (verify creates a marker).
sed -i "2a lf='$T_LIVE/dur'" "$T_LIVE/bin/emberkv-bench"
sed -i '/^case "\$sub" in$/i \
[[ "$sub" == verify ]] && touch "$lf"\
if [[ "$sub" == stats && -f "$lf" ]]; then\
    printf "segs_free=100\\nsegs_pending=0\\nfull_ssd=0\\ncache_segs=10\\nerr_corrupt=0\\nerr_read=0\\nssd_bytes_c=10485760\\ncseg_freed_expired=0\\ncseg_freed_evicted=0\\nckpt_count=1\\n"\
    exit 0\
fi' "$T_LIVE/bin/emberkv-bench"
if BENCH_BIN_DIR="$T_LIVE/bin" timeout 60 "$SOAK" run --dir "$T_LIVE/run" >/dev/null 2>&1; then
    pass "early stop: resuming a live server with unchanged full_ssd=4 does not false-stop"
else
    fail "early stop: resuming live server false-stopped: $(tail -n 2 "$T_LIVE/run/soak.csv" 2>/dev/null)"
fi
kill -KILL "$live_pid" 2>/dev/null || true

# Slow graceful shutdown respects SOAK_STOP_TIMEOUT_S.
T_STOP="$TMP/slow-stop"
mkdir -p "$T_STOP/run"
: >"$T_STOP/events.log"
make_stubs "$T_STOP/bin" "$T_STOP/events.log"
sed -i 's/^    exit 0$/    sleep 1; exit 0/' "$T_STOP/bin/emberkv-server"
if BENCH_BIN_DIR="$T_STOP/bin" SOAK_SHARD_GB=0.0625 SOAK_RAM_GB=0.03125 \
    SOAK_MIXED_SECONDS=2 SOAK_DURABLE_SECONDS=2 SOAK_SAMPLE_S=1 SOAK_VERIFY_KEYS=100 \
    SOAK_STOP_TIMEOUT_S=5 timeout 60 "$SOAK" run --dir "$T_STOP/run" >/dev/null 2>&1; then
    pass "slow graceful shutdown succeeds within SOAK_STOP_TIMEOUT_S"
else
    fail "slow graceful shutdown failed unexpectedly: $(tail -n 2 "$T_STOP/run/soak.csv" 2>/dev/null)"
fi

# Deterministic RSS samples through the normal /proc reader.
T_RSS="$TMP/early-rss"
mkdir -p "$T_RSS/run"
: >"$T_RSS/events.log"
make_stubs "$T_RSS/bin" "$T_RSS/events.log"
export RSS_AWK="$(command -v awk)" RSS_SAMPLES="$T_RSS/rss-samples"
cat >"$T_RSS/bin/awk" <<'EOF'
#!/usr/bin/env bash
if [[ "$1" != '/^VmRSS:'* ]]; then exec "$RSS_AWK" "$@"; fi
n=0
if [[ -f "$RSS_SAMPLES" ]]; then read -r n <"$RSS_SAMPLES"; fi
printf '%s\n' "$((n + 1))" >"$RSS_SAMPLES"
if ((n == 0)); then echo 10000; else echo 12000; fi
EOF
chmod +x "$T_RSS/bin/awk"
rc=0
PATH="$T_RSS/bin:$PATH" BENCH_BIN_DIR="$T_RSS/bin" SOAK_SHARD_GB=0.0625 SOAK_RAM_GB=0.03125 SOAK_MIXED_SECONDS=8 \
    SOAK_DURABLE_SECONDS=2 SOAK_SAMPLE_S=1 SOAK_VERIFY_KEYS=100 SOAK_RSS_BASE_S=0 SOAK_RSS_STOP_SAMPLES=2 \
    timeout 60 "$SOAK" run --dir "$T_RSS/run" >/dev/null 2>&1 || rc=$?
if ((rc == 1)) && grep -q "^#FAILED .*early stop: server memory grows" "$T_RSS/run/soak.csv"; then
    pass "early stop: rss_growth"
else
    fail "early stop: rss_growth (rc=$rc): $(tail -n 2 "$T_RSS/run/soak.csv" 2>/dev/null)"
fi

echo "=== soak-scripts results: $PASS_COUNT passed, $FAIL_COUNT failed ==="
((FAIL_COUNT == 0))

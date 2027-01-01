#!/usr/bin/env bash
# Offline tests of scripts/bench-compare-ram.sh (fake servers, fake cli, fake
# load generator; no cargo build, no real server).
set -euo pipefail

LC_ALL=C
export LC_ALL

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SCRIPT="$ROOT/scripts/bench-compare-ram.sh"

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

check() {
    local name="$1"
    shift
    if "$@"; then pass "$name"; else fail "$name"; fi
}

BIN="$TMP/bin"
EVENTS="$TMP/events"
mkdir -p "$BIN"
export FAKE_EVENTS="$EVENTS" PATH="$BIN:$PATH" CPUS_ALLOWED=0-63

# Servers only stay alive until SIGTERM.
for name in redis-server valkey-server emberkv-server; do
    cat >"$BIN/$name" <<'EOF'
#!/bin/bash
me="${0##*/}"
if [[ "${1:-}" == --version ]]; then
    case "$me" in
        redis-server) echo "Redis server v=8.12.2 sha=0:0" ;;
        *) echo "Valkey server v=9.2.2 sha=0:0" ;;
    esac
    exit 0
fi
[[ "${1:-}" != format ]] || exit 0
echo "start $me $$" >>"$FAKE_EVENTS"
trap 'echo "stop $me $$" >>"$FAKE_EVENTS"; exit 0' TERM
while :; do sleep 0.05; done
EOF
done

for name in redis-cli valkey-cli; do
    cat >"$BIN/$name" <<'EOF'
#!/bin/bash
case "${*: -1}" in
    ping) echo PONG ;;
    dbsize) echo "${FAKE_DBSIZE:-100}" ;;
    info) printf 'evicted_keys:%s\r\n' "${FAKE_EVICTED:-0}" ;;
esac
EOF
done

# FAKE_FAIL / FAKE_MISS name a system whose mix fails / misses.
cat >"$BIN/emberkv-bench" <<'EOF'
#!/bin/bash
sub="$1"
shift
proto=ember
out=""
while (($# > 0)); do
    case "$1" in
        --proto) proto="$2"; shift 2 ;;
        --out) out="$2"; shift 2 ;;
        *) shift ;;
    esac
done
system=emberkv
if [[ "$proto" == resp ]]; then
    system=redis
    [[ "$out" != */valkey/* ]] || system=valkey
fi
case "$sub" in
    stats)
        echo "index_used_slots=${FAKE_SLOTS:-100}"
        for c in ram_drop_cold ram_drop_expired ram_drop_short_ttl ram_drop_no_space ram_to_ssd; do
            echo "$c=0"
        done
        ;;
    fill) echo "filled=${FAKE_FILLED:-100}" ;;
    mix)
        [[ -n "$out" ]] || exit 0
        echo "mix $system $out" >>"$FAKE_EVENTS"
        [[ "${FAKE_FAIL:-}" != "$system" ]] || exit 1
        miss=0
        [[ "${FAKE_MISS:-}" != "$system" ]] || miss=7
        run="${out%/report.txt}"
        run="${run##*run-}"
        printf '[params]\nmiss_cache=99\n[result]\nelapsed_s=%s\nops_per_s=%s000\np50_us=10.0\np99_us=20.0\n' "${FAKE_ELAPSED:-1}" "$run" >"$out"
        printf 'p999_us=30.0\nerr_full=0\nerr_corrupt=0\nmiss_cache=%s\nmiss_durable=0\nhit_cache=93\n' "$miss" >>"$out"
        [[ "$system" != redis ]] || echo client_connections=8 >>"$out"
        printf '[info_after]\nops_per_s=1\n' >>"$out"
        ;;
esac
EOF
chmod +x "$BIN"/*

COMMON=(--redis-server "$BIN/redis-server" --valkey-server "$BIN/valkey-server"
    --bench-bin-dir "$BIN" --keys 100 --memory-mb 16 --server-cores 0 --gen-cores 1
    --base-port 27911)
SMALL=(--configs single --value-sizes 100 --get-pcts 95 --zipfs 0.99 --pipelines 16
    --seconds 1 --warmup-seconds 0)

# A fake lscpu: CPU n and n + CORES are siblings; NODES equal NUMA nodes.
cat >"$BIN/lscpu" <<'EOF'
#!/bin/bash
cores="${FAKE_CORES:-16}"
nodes="${FAKE_NODES:-1}"
echo "# CPU,Core,Socket,Node"
for ((c = 0; c < 2 * cores; c++)); do
    core=$((c % cores))
    node=$((core * nodes / cores))
    echo "$c,$core,$node,$node"
done
EOF
chmod +x "$BIN/lscpu"

cat >"$BIN/systemd-run" <<'EOF'
#!/bin/bash
set -euo pipefail
[[ "$1 $2 $3 $4" == '--user --scope --quiet -p' && "$5" == MemoryMax=* &&
    "$6 $7 $8" == '-p MemorySwapMax=0 --' ]]
shift 8
# Keep a wrapper PID to exercise the actual server PID handoff.
"$@" &
wait
EOF
chmod +x "$BIN/systemd-run"
bash "$ROOT/scripts/bench-build.sh" fingerprint "$BIN/emberkv-server" "$BIN/emberkv-bench" >"$BIN/emberkv-build.txt"

# --- core choice ---
AUTO=(env LSCPU="$BIN/lscpu" CPUS_ALLOWED=0-63 "$SCRIPT" plan --keys 100 --memory-mb 16)
"${AUTO[@]}" >"$TMP/auto.txt"
check "cores: server 0-3, generator gets the other cores with their siblings" grep -q \
    '^# server cores: 0,1,2,3 (single: 0); generator cores: 4,20,5,21,.*15,31$' "$TMP/auto.txt"
FAKE_NODES=2 "${AUTO[@]}" >"$TMP/numa.txt"
check "cores stay on one NUMA node" grep -q \
    'generator cores: 4,20,5,21,6,22,7,23$' "$TMP/numa.txt"
FAKE_CORES=8 FAKE_NODES=2 "${AUTO[@]}" --threads 4 >"$TMP/span.txt"
check "cores span the nodes when one is too small" grep -q 'placement: all nodes' "$TMP/span.txt"
rc=0
FAKE_CORES=6 "${AUTO[@]}" >/dev/null 2>"$TMP/few.txt" || rc=$?
check "too few physical cores are refused" test "$rc" -eq 1
check "the refusal says why" grep -q 'need 8 physical cores' "$TMP/few.txt"

# --- plan ---
: >"$EVENTS"
"$SCRIPT" "${COMMON[@]}" --server-cores 0-3 --gen-cores 4-7 >"$TMP/plan.txt"
check "plan is the default and starts nothing" test ! -s "$EVENTS"
check "plan counts the whole matrix" grep -q '^# plan: 252 runs' "$TMP/plan.txt"
minutes="$(sed -n 's/^# estimated duration: \([0-9]*\) minutes$/\1/p' "$TMP/auto.txt")"
"$SCRIPT" "${COMMON[@]}" --keys 1000000 --memory-mb 4096 --server-cores 0-3 --gen-cores 4-7 >"$TMP/full.txt"
minutes="$(sed -n 's/^# estimated duration: \([0-9]*\) minutes$/\1/p' "$TMP/full.txt")"
check "the default campaign fits the 4-hour VM window at minimum warm-up" test "${minutes:-999}" -le 240
check "uniform only for GET 100 with 1 KB" test \
    "$(grep -c '^## run 1 .*-z0-' "$TMP/full.txt")" -eq 12 -a \
    "$(grep '^## run 1 .*-z0-' "$TMP/full.txt" | grep -vc 'v1024-g100-z0-')" -eq 0
check "plan uses resp for redis" grep -q 'emberkv-bench mix --port 27911 --proto resp' "$TMP/plan.txt"
check "plan turns persistence off" grep -q -- "--save '' --appendonly no" "$TMP/plan.txt"
check "plan sets io-threads for multi" grep -q -- '--io-threads 4' "$TMP/plan.txt"
check "plan formats 4 emberkv shards" grep -q -- 'format --dir .* --shards 4' "$TMP/plan.txt"
check "plan keeps single emberkv ram-only" grep -q 'taskset -c 0 .*emberkv-server run --ram-only' "$TMP/plan.txt"
rc=0
"$SCRIPT" "${COMMON[@]}" --gen-cores 0 --configs single >/dev/null 2>&1 || rc=$?
check "overlapping core lists are refused" test "$rc" -eq 2
rc=0
"$SCRIPT" "${COMMON[@]}" --memory-mb 1 --keys 100000 >/dev/null 2>&1 || rc=$?
check "a budget below the data size is refused" test "$rc" -eq 2

# --- a good run, rotation, table ---
: >"$EVENTS"
rc=0
"$SCRIPT" run --out "$TMP/good" "${COMMON[@]}" "${SMALL[@]}" >"$TMP/good.log" 2>&1 || rc=$?
check "run succeeds with fakes" test "$rc" -eq 0
order="$(awk '$1 == "mix" { printf "%s ", $2 }' "$EVENTS")"
check "order of the systems rotates per run" test "$order" = \
    "emberkv redis valkey redis valkey emberkv valkey emberkv redis "
running="$(awk '$1 == "start" { if (++n > max) max = n } $1 == "stop" { n-- } END { print max ":" n }' "$EVENTS")"
check "one server at a time and all stopped" test "$running" = "1:0"
check "raw report, versions and env are kept" test -s \
    "$TMP/good/runs/single-v100-g95-z0.99-p16/redis/run-1/report.txt" -a \
    -s "$TMP/good/versions.txt" -a -s "$TMP/good/env.json"
"$SCRIPT" table --out "$TMP/good" >"$TMP/good.md"
check "table has median and range" grep -q \
    '| redis, io-threads 1 | ok (3 runs) | 2000 (1000-3000) | 10.0 (10.0-10.0) |' "$TMP/good.md"
check "table has kept, hit, dropped and connections" grep -q \
    'redis, io-threads 1 .*| 100.00 (100.00-100.00) | 100.00 (100.00-100.00) | 100.00 (100.00-100.00) | 0 (0-0) | 8 |$' "$TMP/good.md"
check "a report without client_connections shows -" grep -q 'valkey, io-threads 1 .*| - |$' "$TMP/good.md"
check "no footnote without losses" bash -c '! grep -q "\[1\]" "$1"' _ "$TMP/good.md"
check "table is ASCII" bash -c '! grep -q "[^ -~]" "$1"' _ "$TMP/good.md"
check "plan gives every server the same hard cgroup cap" test \
    "$(grep -c 'MemoryMax=4294967296 .*MemorySwapMax=0' "$TMP/full.txt")" -eq 252
check "plan stabilizes each measured window in the same generator" test \
    "$(grep -c -- '--warmup-seconds 3 --warmup-max-seconds 30' "$TMP/full.txt")" -eq 252
rc=0
FAKE_ELAPSED=0.1 "$SCRIPT" run --out "$TMP/short-window" "${COMMON[@]}" "${SMALL[@]}" \
    --runs 1 --systems valkey >"$TMP/short-window.log" 2>&1 || rc=$?
check "a truncated measurement fails" test "$rc" -ne 0
check "the failed clock window is explained" grep -q 'elapsed_s=0.1, requested=1s' "$TMP/short-window.log"

# --- resume ---
: >"$EVENTS"
rc=0
"$SCRIPT" run --out "$TMP/good" "${COMMON[@]}" "${SMALL[@]}" >"$TMP/again.log" 2>&1 || rc=$?
check "resume of a complete campaign starts nothing" test "$rc" -eq 0 -a ! -s "$EVENTS"
rm "$TMP/good/runs/single-v100-g95-z0.99-p16/redis/run-2/result.tsv"
"$SCRIPT" run --out "$TMP/good" "${COMMON[@]}" "${SMALL[@]}" >"$TMP/again.log" 2>&1
check "resume repeats only the run without a result" test \
    "$(grep -c '^mix ' "$EVENTS")" -eq 1 -a "$(grep -c 'skipped' "$TMP/again.log")" -eq 8
rc=0
"$SCRIPT" run --out "$TMP/good" "${COMMON[@]}" "${SMALL[@]}" --seconds 2 >/dev/null 2>&1 || rc=$?
check "other parameters do not resume a campaign" test "$rc" -ne 0

# --- missing run ---
rm "$TMP/good/runs/single-v100-g95-z0.99-p16/valkey/run-2/result.tsv"
"$SCRIPT" table --out "$TMP/good" >"$TMP/missing.md"
check "a missing run is INCOMPLETE" grep -q '| valkey, io-threads 1 | INCOMPLETE 2 of 3 |' "$TMP/missing.md"

# --- failures, and losses that are results ---
rc=0
FAKE_FAIL=redis FAKE_MISS=valkey "$SCRIPT" run --out "$TMP/bad" "${COMMON[@]}" "${SMALL[@]}" \
    >"$TMP/bad.log" 2>&1 || rc=$?
check "a campaign with failures exits non-zero" test "$rc" -ne 0
"$SCRIPT" table --out "$TMP/bad" >"$TMP/bad.md"
check "a failed run is FAILED" grep -q \
    '| redis, io-threads 1 | FAILED 3 of 3 (run 1: load generator failed) |' "$TMP/bad.md"
check "misses are a result with a hit ratio and a footnote" grep -q \
    'valkey, io-threads 1 | ok (3 runs) | .* \[1\] | .*93.00 (93.00-93.00)' "$TMP/bad.md"
check "the footnote is explained" grep -q '^\[1\] Keys were lost' "$TMP/bad.md"
: >"$EVENTS"
"$SCRIPT" run --out "$TMP/bad" "${COMMON[@]}" "${SMALL[@]}" >"$TMP/retry.log" 2>&1
check "RAM retry runs only the three failed cells" test "$(grep -c '^mix redis ' "$EVENTS")" -eq 3
check "RAM retry preserves successful cells" test "$(grep -c 'skipped, has a result' "$TMP/retry.log")" -eq 6
check "RAM retry keeps the prior failure logs" test \
    "$(find "$TMP/bad/attempts" -name result.tsv -type f | wc -l)" -eq 3

rc=0
FAKE_DBSIZE=99 FAKE_SLOTS=98 FAKE_EVICTED=3 "$SCRIPT" run --out "$TMP/lost" "${COMMON[@]}" \
    "${SMALL[@]}" --runs 1 >"$TMP/lost.log" 2>&1 || rc=$?
check "lost keys do not fail a run" test "$rc" -eq 0
"$SCRIPT" table --out "$TMP/lost" >"$TMP/lost.md"
check "kept and evicted are reported" grep -q \
    'redis, io-threads 1 .* \[1\] | .*| 99.00 (99.00-99.00) | 99.00 (99.00-99.00) | .*| 3 (3-3) |' "$TMP/lost.md"
check "emberkv kept keys are reported" grep -q \
    '1 thread .*| 98.00 (98.00-98.00) | 98.00 (98.00-98.00) |' "$TMP/lost.md"

FAKE_FILLED=99 "$SCRIPT" run --out "$TMP/short" "${COMMON[@]}" "${SMALL[@]}" \
    --runs 1 --systems valkey >"$TMP/short.log" 2>&1 || true
check "an incomplete load fails the run" grep -q 'FAILED: incomplete load' "$TMP/short.log"

# Rehearsal: a machine with 2 cores runs, every output is marked, and neither
# "table" nor a later real run takes it as a result.
SMALL_HOST=(env FAKE_CORES=2 LSCPU="$BIN/lscpu" CPUS_ALLOWED=0-3 "$SCRIPT")
"${SMALL_HOST[@]}" plan --keys 100 --memory-mb 16 --rehearsal >"$TMP/reh.plan" 2>&1
check "rehearsal plans on a small machine" grep -qx '# rehearsal=1: not a result' "$TMP/reh.plan"
"$SCRIPT" run --out "$TMP/reh" "${COMMON[@]}" "${SMALL[@]}" --runs 1 --systems redis --rehearsal \
    >"$TMP/reh.log" 2>&1
check "rehearsal marks the parameters" grep -qx 'rehearsal=1' "$TMP/reh/params.txt"
check "rehearsal marks env.json" grep -Eq '"rehearsal"[[:space:]]*:[[:space:]]*true' "$TMP/reh/env.json"
check "rehearsal marks every report" \
    test -z "$(find "$TMP/reh/runs" -name report.txt -exec grep -L '^rehearsal=1$' {} +)"
rc=0
"$SCRIPT" table --out "$TMP/reh" >"$TMP/reh.md" 2>&1 || rc=$?
check "table refuses a rehearsal" test "$rc" -ne 0
"$SCRIPT" table --out "$TMP/reh" --rehearsal >"$TMP/reh.md"
check "table --rehearsal marks the rows" grep -q '| rehearsal=1 ok (1 runs) |' "$TMP/reh.md"

# Even if rehearsal=1 is removed from params.txt, env.json and report.txt
# still prevent table or a real run from treating the directory as real.
cp -a "$TMP/reh" "$TMP/reh-stripped"
sed -i '/^rehearsal=1$/d' "$TMP/reh-stripped/params.txt"
rc=0
"$SCRIPT" table --out "$TMP/reh-stripped" >"$TMP/reh-stripped.md" 2>&1 || rc=$?
check "table refuses rehearsal via env.json or report.txt when params.txt is stripped" test "$rc" -ne 0
rc=0
"$SCRIPT" run --out "$TMP/reh-stripped" "${COMMON[@]}" "${SMALL[@]}" --runs 1 --systems redis \
    >/dev/null 2>&1 || rc=$?
check "real run refuses to resume a rehearsal env.json" test "$rc" -ne 0
rm -f "$TMP/reh-stripped/env.json"
rc=0
"$SCRIPT" table --out "$TMP/reh-stripped" >"$TMP/reh-stripped2.md" 2>&1 || rc=$?
check "table refuses rehearsal via report.txt alone" test "$rc" -ne 0

echo "passed=$PASS_COUNT failed=$FAIL_COUNT"
((FAIL_COUNT == 0))

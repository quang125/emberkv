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
export FAKE_EVENTS="$EVENTS"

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
    fill) echo filled=100 ;;
    mix)
        echo "mix $system $out" >>"$FAKE_EVENTS"
        [[ "${FAKE_FAIL:-}" != "$system" ]] || exit 1
        miss=0
        [[ "${FAKE_MISS:-}" != "$system" ]] || miss=7
        run="${out%/report.txt}"
        run="${run##*run-}"
        printf '[params]\nmiss_cache=99\n[result]\nops_per_s=%s000\np50_us=10.0\np99_us=20.0\n' "$run" >"$out"
        printf 'p999_us=30.0\nerr_full=0\nerr_corrupt=0\nmiss_cache=%s\nmiss_durable=0\n' "$miss" >>"$out"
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

# --- plan ---
: >"$EVENTS"
"$SCRIPT" "${COMMON[@]}" --server-cores 0-3 --gen-cores 4-7 >"$TMP/plan.txt"
check "plan is the default and starts nothing" test ! -s "$EVENTS"
check "plan counts the whole matrix" grep -q '^# plan: 432 runs' "$TMP/plan.txt"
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
check "table is ASCII" bash -c '! grep -q "[^ -~]" "$1"' _ "$TMP/good.md"
rc=0
"$SCRIPT" run --out "$TMP/good" "${COMMON[@]}" "${SMALL[@]}" >/dev/null 2>&1 || rc=$?
check "an existing campaign is not overwritten" test "$rc" -ne 0

# --- missing run ---
rm "$TMP/good/runs/single-v100-g95-z0.99-p16/valkey/run-2/result.tsv"
"$SCRIPT" table --out "$TMP/good" >"$TMP/missing.md"
check "a missing run is INCOMPLETE" grep -q '| valkey, io-threads 1 | INCOMPLETE 2 of 3 |' "$TMP/missing.md"

# --- failed run, misses, eviction ---
rc=0
FAKE_FAIL=redis FAKE_MISS=valkey "$SCRIPT" run --out "$TMP/bad" "${COMMON[@]}" "${SMALL[@]}" \
    >"$TMP/bad.log" 2>&1 || rc=$?
check "a campaign with failures exits non-zero" test "$rc" -ne 0
"$SCRIPT" table --out "$TMP/bad" >"$TMP/bad.md"
check "a failed run is FAILED" grep -q \
    '| redis, io-threads 1 | FAILED 3 of 3 (run 1: load generator failed) |' "$TMP/bad.md"
check "misses fail the run" grep -q \
    '| valkey, io-threads 1 | FAILED 3 of 3 (run 1: miss_cache=7) |' "$TMP/bad.md"
check "the other system is still measured" grep -q '1 thread | ok (3 runs)' "$TMP/bad.md"

FAKE_DBSIZE=99 FAKE_SLOTS=98 "$SCRIPT" run --out "$TMP/short" "${COMMON[@]}" "${SMALL[@]}" \
    --runs 1 >"$TMP/short.log" 2>&1 || true
check "a short DBSIZE fails the run" grep -q 'redis run 1: FAILED: key count after-load is 99' "$TMP/short.log"
check "lost emberkv keys fail the run" grep -q 'emberkv run 1: FAILED: key count after-load is 98' "$TMP/short.log"
FAKE_EVICTED=3 "$SCRIPT" run --out "$TMP/evict" "${COMMON[@]}" "${SMALL[@]}" \
    --runs 1 --systems valkey >"$TMP/evict.log" 2>&1 || true
check "evictions fail the run" grep -q 'FAILED: keys left memory after-load: 3' "$TMP/evict.log"

echo "passed=$PASS_COUNT failed=$FAIL_COUNT"
((FAIL_COUNT == 0))

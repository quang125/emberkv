#!/usr/bin/env bash
# Offline tests for the H6 retry boundary and the H7/H8 entry points.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT

# Use the normal H6 controller with fake load/floor operations and no TCP.
(
    source "$root/scripts/bench-h6.sh"
    WORK_DIR="$tmp/work"
    OUT_DIR="$tmp/h6"
    RUNS=3
    TRANSPORT=embedded
    invocation=(--execute --work-dir "$WORK_DIR" --out-dir "$OUT_DIR" --runs 3)
    resolve_bins() { BENCH_BIN=/bin/true; SERVER_BIN=/bin/true; }
    summarize_results() { echo "summarized" >"$1/test-summary"; }
    run_with_mem_limit() {
        local file="${*: -1}"
        while (($# > 1)); do
            if [[ "$1" == --out ]]; then file="$2"; break; fi
            shift
        done
        echo "${file##*/}" >>"$tmp/floors"
        if [[ "$file" == *run-2.txt && ! -f "$tmp/retry" ]]; then return 19; fi
        printf '%s\n' result >"$file"
    }
    run_put_level() {
        printf '[result]\nops_per_s=10000\n' >"$7"
    }
    # Run in a subshell so errexit sees the simulated failure as a real exit.
    set +e
    (set -e; execute_campaign)
    rc=$?
    set -e
    [[ $rc == 19 && -f "$OUT_DIR/.run-1-complete" && ! -f "$OUT_DIR/.run-2-complete" ]]
    touch "$tmp/retry"
    (execute_campaign)
    [[ $(grep -c '^fsync-floor-run-1.txt$' "$tmp/floors") == 1 ]]
    [[ $(grep -c '^fsync-floor-run-2.txt$' "$tmp/floors") == 2 ]]
    [[ -s "$OUT_DIR/test-summary" ]]
)

# Stop before the H7 workload and stand in for the H8 server and ready probes.
awk '/^case "\$\{1:-\}" in/ {exit} {print}' "$root/scripts/bench.sh" >"$tmp/bench-functions"
(
    source "$tmp/bench-functions"
    export BENCH_BIN_DIR="$tmp"
    detect_cpus() {
        PHYS_CPUS=(0 2 4 6)
        LOGICAL_CPUS=(0 1 2 3 4 5 6 7)
        CORE_CPUS=(0,1 2,3 4,5 6,7)
    }
    h7_run_config() {
        [[ "$1" == 4 ]]
        echo "WORKLOAD shards=$1"
        H7_LAST_UNIFORM=100 H7_LAST_ZIPF=90 H7_LAST_RATIO=0.9 H7_LAST_LIMIT=client
        H7_LAST_D1_UNIFORM=50 H7_LAST_D1_ZIPF=45 H7_LAST_D1_RATIO=0.9 H7_LAST_D1_LIMIT=client
    }
    bench_h7 >"$tmp/h7.log"
    grep -qx 'WORKLOAD shards=4' "$tmp/h7.log"
    grep -q '^H7_NOTE=INCONCLUSIVE ' "$tmp/h7.log"

    free_port() { echo 27980; }
    monotonic_ns() { echo 1000000000; }
    SERVER_BIN=/bin/true
    BENCH_BIN="$tmp/probe"
    DATA_DIR="$tmp"
    H8_READY_TIMEOUT_S=1
    H8_RAM_GB=1
    H8_SERVER_FLAGS=()
    cat >"$BENCH_BIN" <<'FAKE'
#!/usr/bin/env bash
case "$1" in
    stats) echo recover_replayed=1 ;;
    mix)
        [[ " $* " == *" --get-pct 100 "* && " $* " == *" --ops 1 "* ]]
        echo got >>"$H8_TEST_EVENTS"
        [[ "${FAIL_H8_GET:-0}" == 0 ]]
        ;;
    *) exit 99 ;;
esac
FAKE
    chmod +x "$BENCH_BIN"
    export H8_TEST_EVENTS="$tmp/h8-events"
    h8_start "$tmp/ready" 100
    grep -qx recover_replayed=1 "$tmp/ready"
    grep -qx got "$H8_TEST_EVENTS"
    rc=0
    (FAIL_H8_GET=1 h8_start "$tmp/ready" 100) >"$tmp/h8-fail" 2>&1 || rc=$?
    [[ "$rc" == 3 ]]
    grep -q 'recovered_store_failed_GET' "$tmp/h8-fail"
)

mkdir -p "$tmp/cold-bin"
cat >"$tmp/cold-bin/emberkv-server" <<'FAKE'
#!/usr/bin/env bash
if [[ "$1" == run ]]; then
    trap 'exit 0' TERM
    while :; do sleep 0.05; done
fi
FAKE
cat >"$tmp/cold-bin/emberkv-bench" <<'FAKE'
#!/usr/bin/env bash
case "$1" in
    fill) echo filled=10 ;;
    stats)
        n=0
        if [[ -f "$COLD_TEST_MEASURED" ]]; then n=10; fi
        printf 'get_durable=%s\nhit_ram_durable=0\nhit_ssd_durable=%s\nssd_reads_get=%s\n' "$n" "$n" "$n"
        printf 'miss_durable=0\nread_retries=0\nerr_corrupt=0\nerr_read=0\n'
        ;;
    mix)
        if [[ "${*: -2:1}" == --out ]]; then
            printf '[result]\nelapsed_s=%s\n' "$FAKE_ELAPSED" >"${*: -1}"
            touch "$COLD_TEST_MEASURED"
        fi
        ;;
    *) exit 99 ;;
esac
FAKE
chmod +x "$tmp/cold-bin/"*
(
    export BENCH_BIN_DIR="$tmp/cold-bin" COLD_DIR="$tmp/cold" COLD_SECONDS=1 COLD_KEYS=10
    export COLD_TEST_MEASURED="$tmp/cold-measured"
    rc=0
    FAKE_ELAPSED=0.01 "$root/scripts/bench.sh" cold >"$tmp/cold-short" 2>&1 || rc=$?
    [[ "$rc" == 1 ]]
    grep -q 'invalid measurement window' "$tmp/cold-short"
    rm -f -- "$COLD_TEST_MEASURED"
    FAKE_ELAPSED=1.00 "$root/scripts/bench.sh" cold >"$tmp/cold-complete"
    grep -q '^cold: ram_hit=0.0000 reads_per_cold_get=1.0000' "$tmp/cold-complete"
)
echo "Measurement resume tests passed"

#!/usr/bin/env bash
# Simulation gate (docs/sim.md section 7).
#
#   scripts/sim.sh quick   before every commit: emberkv-sim --seeds 0..200 --jobs $(nproc)
#                          on the default scenario, then emberkv-sim --regressions
#   scripts/sim.sh full    when closing a stage: every "- sim-full: <seeds> <scenario>" line
#                          of the open stage spec, in file order, as
#                          emberkv-sim --seeds 0..<seeds> --scenario <scenario> --jobs $(nproc),
#                          then emberkv-sim --regressions; the whole output also goes to
#                          target/sim-full.log
#
# SIM_FULL_SEEDS and SIM_SCENARIO (both or neither) replace the sim-full lines of `full`
# with one pair; setting only one of them exits with 2.
# Stops at the first failing emberkv-sim run and exits non-zero.
# Last line on success: "SIM OK <total seeds run>", the sum of the PASS lines.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

usage() {
    echo "usage: $0 quick|full" >&2
    echo "       SIM_FULL_SEEDS=<n> SIM_SCENARIO=<name> $0 full" >&2
    exit 2
}

[ "$#" -eq 1 ] || usage
MODE="$1"
case "$MODE" in quick | full) ;; *) usage ;; esac

SEEDS_OVERRIDE="${SIM_FULL_SEEDS:-}"
SCENARIO_OVERRIDE="${SIM_SCENARIO:-}"
if [ "$MODE" = full ]; then
    if [[ -n "$SEEDS_OVERRIDE" && -z "$SCENARIO_OVERRIDE" ]] ||
        [[ -z "$SEEDS_OVERRIDE" && -n "$SCENARIO_OVERRIDE" ]]; then
        echo "$0: set both SIM_FULL_SEEDS and SIM_SCENARIO, or neither" >&2
        exit 2
    fi
    if [ -n "$SEEDS_OVERRIDE" ] && ! [[ "$SEEDS_OVERRIDE" =~ ^[0-9]+$ ]]; then
        echo "$0: SIM_FULL_SEEDS must be a number, got '$SEEDS_OVERRIDE'" >&2
        exit 2
    fi
fi

JOBS="$(nproc)"
TOTAL=0

# run_sim <args...>: run emberkv-sim with its output streamed, stop the script on failure,
# add the count of its final PASS line to TOTAL.
run_sim() {
    local out status last pass
    mkdir -p target
    out="$(mktemp target/sim-run.XXXXXX)"
    set +e
    cargo run --quiet --release -p emberkv-sim -- "$@" < /dev/null 2>&1 | tee "$out"
    status="${PIPESTATUS[0]}"
    set -e
    last="$(tail -n 1 "$out")"
    rm -f "$out"
    if [ "$status" -ne 0 ]; then
        echo "SIM FAILED: emberkv-sim $* exited with $status" >&2
        exit 1
    fi
    pass="$(printf '%s\n' "$last" | sed -n 's/^PASS \([0-9][0-9]*\)$/\1/p')"
    if [ -z "$pass" ]; then
        echo "SIM FAILED: emberkv-sim $* did not end with a PASS line" >&2
        exit 1
    fi
    TOTAL=$((TOTAL + pass))
}

run_quick() {
    run_sim --seeds 0..200 --jobs "$JOBS"
    run_sim --regressions
    echo "SIM OK $TOTAL"
}

# Prints "<seeds> <scenario>" for every sim-full line of the open stage spec, or the override.
full_pairs() {
    if [ -n "$SEEDS_OVERRIDE" ]; then
        echo "$SEEDS_OVERRIDE $SCENARIO_OVERRIDE"
        return
    fi
    local stage spec
    stage="$(sed -n 's/^| Chặng đang mở | \([0-9][0-9]*\) |$/\1/p' docs/STATE.md)"
    if [ -z "$stage" ]; then
        echo "$0: no open stage in docs/STATE.md" >&2
        exit 2
    fi
    spec="docs/stages/stage-$stage.md"
    if [ ! -f "$spec" ]; then
        echo "$0: $spec not found" >&2
        exit 2
    fi
    { grep -E '^- sim-full: [0-9]+ [a-z0-9-]+$' "$spec" || true; } | sed 's/^- sim-full: //'
}

run_full() {
    local pairs seeds scenario
    pairs="$(full_pairs)"
    while read -r seeds scenario; do
        [ -n "$seeds" ] || continue
        run_sim --seeds "0..$seeds" --scenario "$scenario" --jobs "$JOBS"
    done <<< "$pairs"
    run_sim --regressions
    echo "SIM OK $TOTAL"
}

if [ "$MODE" = quick ]; then
    run_quick
else
    mkdir -p target
    LOG="target/sim-full.log"
    set +e
    run_full 2>&1 | tee "$LOG"
    status="${PIPESTATUS[0]}"
    set -e
    exit "$status"
fi

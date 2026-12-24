#!/usr/bin/env bash
# Simulation gate (docs/sim.md section 7).
#
#   scripts/sim.sh quick   before every commit
#   scripts/sim.sh full    when closing a stage; full output also goes to target/sim-full.log
#
# Stage 0 has no simulator yet: both modes only run `emberkv-sim --regressions`.
# The rest of this script is written by T-1.10.
# Last line on success: "SIM OK <total seeds run>", the sum of the PASS lines.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

usage() {
    echo "usage: $0 quick|full" >&2
    exit 2
}

[ "$#" -eq 1 ] || usage
MODE="$1"
case "$MODE" in quick | full) ;; *) usage ;; esac

TOTAL=0

# run_sim <args...>: run emberkv-sim, stop the script on failure, add its PASS count to TOTAL.
run_sim() {
    local out status pass
    set +e
    out="$(cargo run --quiet --release -p emberkv-sim -- "$@" 2>&1)"
    status=$?
    set -e
    printf '%s\n' "$out"
    if [ "$status" -ne 0 ]; then
        echo "SIM FAILED: emberkv-sim $* exited with $status" >&2
        exit 1
    fi
    pass="$(printf '%s\n' "$out" | sed -n 's/^PASS \([0-9][0-9]*\)$/\1/p' | tail -n 1)"
    if [ -z "$pass" ]; then
        echo "SIM FAILED: emberkv-sim $* printed no PASS line" >&2
        exit 1
    fi
    TOTAL=$((TOTAL + pass))
}

run_all() {
    run_sim --regressions
    echo "SIM OK $TOTAL"
}

if [ "$MODE" = full ]; then
    mkdir -p target
    LOG="target/sim-full.log"
    : > "$LOG"
    exec > >(tee -a "$LOG") 2>&1
fi

run_all

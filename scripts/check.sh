#!/usr/bin/env bash
# Fast gate, run before every commit (process/PROCESS.md section 3).
# Stops at the first failing step; last line "CHECK OK" on success.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

step() {
    echo "==> $*"
    "$@"
}

# A planted bug whose patch no longer applies tests nothing (docs/sim.md section 10);
# scripts/mutants.sh would say so only at the end of the stage.
patches_apply() {
    local patch bad=0
    for patch in crates/emberkv-sim/mutants/*.patch; do
        git apply --check "$patch" || { echo "does not apply: $patch" >&2; bad=1; }
    done
    return "$bad"
}

step cargo fmt --all -- --check
step cargo clippy --workspace --all-targets -- -D warnings
step cargo test --workspace
step scripts/lint-core.sh
step patches_apply

echo "CHECK OK"

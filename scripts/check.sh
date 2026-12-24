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

step cargo fmt --all -- --check
step cargo clippy --workspace --all-targets -- -D warnings
step cargo test --workspace
step scripts/lint-core.sh

echo "CHECK OK"

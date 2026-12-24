#!/usr/bin/env bash
# Measurement gate (process/PROCESS.md section 3): scripts/bench.sh <name>
# Each hypothesis measurement adds a name here. The script only prints the numbers
# it measured; comparing them with thresholds belongs in the stage close report.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "chưa có phép đo nào"
exit 2

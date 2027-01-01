#!/usr/bin/env bash
# Offline Stage 9 report tests with generated benchmark outputs.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REPORT="$ROOT/scripts/report.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
RAW="$TMP/raw"
OUT="$TMP/report.md"

python3 - "$RAW" <<'PY'
import json
import sys
from pathlib import Path

raw = Path(sys.argv[1])

def write(name, data):
    path = raw / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(data if isinstance(data, str) else json.dumps(data), encoding="ascii")

env = {
    "schema_version": 1, "timestamp_utc": "2027-01-01T00:00:00Z",
    "cpu": {"model": "Fixture CPU", "logical_cores": 32, "physical_cores": 16,
            "frequency_governor": "performance"},
    "ram": {"total_bytes": 8192}, "kernel": {"release": "fixture", "machine": "x86_64"},
    "target": {"device": "nvme0n1", "ssd_model": "Fixture SSD", "ssd_firmware": "test",
               "filesystem": "ext4", "mount_options": "rw"},
    "virtualization": {"is_vm": False, "is_wsl": False},
    "git": {"commit": "a" * 40, "dirty": False},
    "systems": {"rocksdb": "1.2.3"}, "reasons": {},
}
write("env.json", env)
write("commands.txt", "fixture campaign commands\n")
write("h7/selection.txt", "batched\n")
write("h6/env.json", {**env, "systems": {}})
write("h6/h6-summary.json", {
    "schema_version": 1, "runs": 3, "validity": "bare_metal_ready", "diagnostic_reasons": [],
    "plp": "yes", "o_direct": True, "h6_ratio": 2,
})
trace = """h2: trace_file=fixture.csv k=60 trace_seconds=86400 ram_gb=1
run=ttl_classes_on
replayed_s=86400 behind_s=0
H2=0.6000
H3=70.00
ssd_bytes_c=600 client_bytes_cache=1000
cseg_freed_expired=70 cseg_freed_evicted=30
err_corrupt=0 err_read=0 ram_drop_no_space=0 err_full=0
run=ttl_classes_off
H2=0.7000
H3=60.00
"""
for i in range(1, 4):
    logs = {
        "h1": ("h1: keys=1000 key_size=16 value_size=16 ram_gb=4 port=4000\n"
               "index_used_slots=1000\nindex_bytes=13000\nH1=13.0000 bytes per key\n"),
        "h2-h3": trace,
        "h4": ("h4: fill_pct=75 seed=123 free_bytes=1000 platform=Linux\n"
               "zipf099_ssd_bytes_d0=600 ssd_bytes_d1=400 ssd_bytes_d2=400 ssd_bytes_ckpt=600 "
               "client_bytes_durable=1000 full_ssd=0 err_corrupt=0 err_read=0 clean_segs=2\n"
               "H4=2.0000\n"),
        "h7": ("h7: physical_cores=16 logical_cpus=32 keys=100000 platform=Linux\n"
               "H7_8SHARDS_BATCHED_UNIFORM_OPS_PER_S=100\n"
               "H7_8SHARDS_BATCHED_ZIPF_OPS_PER_S=80\n"
               "H7_BATCHED_RATIO=0.8000 limit=server\nH7_NOTE=physical_cores=16\n"),
    }
    for folder, log in logs.items():
        write(f"{folder}/run-{i}.log", log)
        write(f"{folder}/run-{i}-env.json", env)
    write(f"h6/run-{i}-env.json", env)
    write(f"h6/fsync-floor-run-{i}.txt",
          "[params]\ncommand=fsync-floor\nmode=both\niters=100000\nblock_size=4096\n"
          "[result]\niters=100000\nblock_size=4096\no_direct=true\n"
          "fallocate_p99_us=20.0\noverwrite_p99_us=10.0\n")
    for kind, conns, mode, latency in (
            ("c1", 1, "closed", 35), ("c64", 64, "closed", 45), ("half", 64, "open", 40)):
        rate = "rate=50\n" if mode == "open" else ""
        write(f"h6/put-{kind}-run-{i}.txt",
              f"[params]\ncommand=mix\ndurable_pct=100\nget_pct=0\nconns={conns}\n"
              f"mode={mode}\n{rate}[result]\nops_per_s=100\np99_us={latency}.0\n")
write("h8/run-1-env.json", env)
write("h8/run-1.log", "h8: gb=80 keys=74626865 rounds=10 seed=42 platform=Linux\n"
      + "".join(f"round={i} recovery_s=10.000 recover_replayed=50 load_ssd_bytes_d0=100\n"
                for i in range(1, 11))
      + "H8_MEDIAN_S=10.000\nH8_MAX_S=10.000\n"
      + "ssd_bytes_ckpt=100 ssd_bytes_d0=1000 ckpt_count=1\n")

for workload, speed in zip("ABC", (200, 300, 450)):
    for system, rate in (("emberkv", speed), ("rocksdb", 100)):
        name = f"{system}-h5-ycsb-{workload.lower()}"

        def stats(value):
            return {"runs": [value] * 3, "median": value, "min": value, "max": value, "range": 0}

        write(f"{name}/summary.json", {
            "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
            "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 1024, "runs_requested": 3,
            "stable_window_count": 3, "warmup_windows": [3, 3, 3],
            "ops_per_s": stats(rate), "bytes_written": stats(512),
        })
        write(f"{name}/config.json", {
            "workload": workload, "zipf": "0.99", "data_bytes": 10200, "record_bytes": 100,
            "durability": "fsync-before-ack", "transport": "embedded",
        })
        for i in range(1, 4):
            write(f"{name}/run-{i}-env.json", env)
            write(f"{name}/run-{i}-metrics", f"3 {rate} 512\n")
            if name == "emberkv-h5-ycsb-c":
                write(f"{name}/run-{i}-measure.log", f"ops_per_s={rate}\n")
                write(f"{name}/emberkv-report-run-{i}.txt", "[params]\ncommand=ycsb\n[result]\n"
                      f"ops_per_s={rate}\np99_us=12.0\nhit_rate_cache=na\n"
                      "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n")
            else:
                write(f"{name}/run-{i}-measure.log", f"ops_per_s={rate}\np99_us=12\n")
PY

build() {
    "$REPORT" build "$RAW" >"$OUT"
}

contains() {
    local name="$1" needle="$2"
    if ! grep -Fq -- "$needle" "$OUT"; then
        echo "FAIL: $name (expected '$needle')" >&2
        exit 1
    fi
    echo "PASS: $name"
}

reject() {
    local name="$1" file="$2" needle="$3" message
    if message="$("$REPORT" check "$file" "$RAW" 2>&1)"; then
        echo "FAIL: $name (unexpected success)" >&2
        exit 1
    fi
    if [[ "$message" != *"$needle"* ]]; then
        echo "FAIL: $name ($message)" >&2
        exit 1
    fi
    echo "PASS: $name"
}

build
for h in H{1..8}; do
    row="$(grep "^| $h |" "$OUT")"
    if [[ "$row" != *'| MET |'* ]]; then
        echo "FAIL: $h at its exact threshold ($row)" >&2
        exit 1
    fi
    echo "PASS: $h at its exact threshold"
done
contains "H5 per-workload ratio" "| C | 3 | 4.5 | 4.5 .. 4.5 |"
contains "H5 comparison values" "| emberkv-h5-ycsb-c | 3 | 450 (450 .. 450) | 12 (12 .. 12) | 512"
contains "H5 structured benchmark source" '`emberkv-h5-ycsb-c/emberkv-report-run-3.txt`'
contains "machine values" '| cpu.physical_cores | 16 | `env.json` |'
contains "H6 floor uses both modes" "| Overwrite fsync p99 | 10 (10 .. 10) |"
"$REPORT" check "$OUT" "$RAW"

sed '/^| H1 |/s/| 13 |/| 14 |/' "$OUT" >"$TMP/edited.md"
reject "edited number" "$TMP/edited.md" "Hypotheses tables differ"
sed '/^| H1 |/s/| MET |/| MISSED |/' "$OUT" >"$TMP/verdict.md"
reject "changed verdict" "$TMP/verdict.md" "Hypotheses tables differ"
sed '/^| cpu.physical_cores |/s/16/32/' "$OUT" >"$TMP/machine.md"
reject "edited machine number" "$TMP/machine.md" "Machine configuration tables differ"
sed '/^| emberkv-h5-ycsb-a |/s/512/1536/g' "$OUT" >"$TMP/comparison.md"
reject "edited comparison number" "$TMP/comparison.md" "Where this store loses tables differ"
sed '/^## Causes$/,/^## Where this store loses$/{ /^## Where this store loses$/!d; }' "$OUT" >"$TMP/part.md"
reject "missing part" "$TMP/part.md" "missing part Causes"
reject "unfinished template" "$ROOT/docs/reports/final-template.md" "contains PENDING"
cp "$OUT" "$TMP/reference.md"
printf '\nSee [the run log](raw/h1/does-not-exist.log).\n' >>"$TMP/reference.md"
reject "missing raw link in prose" "$TMP/reference.md" "missing raw file h1/does-not-exist.log"
cp "$OUT" "$TMP/reference.md"
printf '\nSee `h1/does-not-exist.log`.\n' >>"$TMP/reference.md"
reject "missing campaign-relative citation" "$TMP/reference.md" "missing raw file h1/does-not-exist.log"

cp "$OUT" "$TMP/complete.md"
cp "$RAW/env.json" "$TMP/env.json"
sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": null, "mount_options": null/' "$RAW/env.json"
build
contains "campaign snapshot can precede mounting the drive" "| H5 | >= 3 times | 3 | 3 .. 3 | 3 | 3 | MET |"
cp "$TMP/env.json" "$RAW/env.json"

cp -R "$RAW/h6" "$TMP/h6"
sed -i 's/fallocate_p99_us=20.0/fallocate_p99_us=20.1/' "$RAW/h6"/fsync-floor-run-*.txt
sed -i 's/p99_us=40.0/p99_us=100000.1/' "$RAW/h6"/put-half-run-*.txt
sed -i 's/"h6_ratio": 2/"h6_ratio": 4975.124/' "$RAW/h6/h6-summary.json"
build
contains "H6 uses raw medians with a rounded producer summary" "| 3 | 4975.129353233831 | MISSED |"
cp "$TMP/h6"/* "$RAW/h6/"

cp -R "$RAW/h1" "$TMP/h1"
sed -i 's/index_bytes=13000/index_bytes=12999/; s/H1=13.0000/H1=12.9990/' "$RAW/h1/run-1.log"
cp "$RAW/h1/run-1.log" "$RAW/h1/run-2.log"
build
contains "just below maximum" "| H1 | <= 13 bytes | 12.999 | 12.999 .. 13 | 3 | 12.999 | MET |"
sed -i 's/index_bytes=12999/index_bytes=13001/; s/H1=12.9990/H1=13.0010/' "$RAW/h1"/run-{1,2}.log
build
contains "just above maximum" "| H1 | <= 13 bytes | 13.001 | 13 .. 13.001 | 3 | 13.001 | MISSED |"

cp -R "$RAW/h2-h3" "$TMP/trace"
sed -i 's/cseg_freed_expired=70 cseg_freed_evicted=30/cseg_freed_expired=6999 cseg_freed_evicted=3001/;
    s/H3=70.00/H3=69.99/' "$RAW/h2-h3"/run-{1,2}.log
build
contains "just below minimum" "| H3 | >= 70% | 69.99 | 69.99 .. 70 | 3 | 69.99 | MISSED |"
sed -i 's/cseg_freed_expired=6999 cseg_freed_evicted=3001/cseg_freed_expired=7001 cseg_freed_evicted=2999/;
    s/H3=69.99/H3=70.01/' "$RAW/h2-h3"/run-{1,2}.log
build
contains "just above minimum" "| H3 | >= 70% | 70.01 | 70 .. 70.01 | 3 | 70.01 | MET |"
cp "$TMP/trace"/run-*.log "$RAW/h2-h3/"
cp "$TMP/h1"/run-*.log "$RAW/h1/"

mv "$RAW/h1/run-3.log" "$TMP/missing.log"
reject "missing named raw file" "$TMP/complete.md" "Hypotheses tables differ"
build
contains "too few runs" "| H1 | <= 13 bytes | Unavailable | Unavailable | 2 | Unavailable | INCONCLUSIVE | requires at least 3 runs"
mv "$TMP/missing.log" "$RAW/h1/run-3.log"

sed -i 's/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/' "$RAW/h1/run-3-env.json"
build
contains "mixed commits" "stale or mixed commits"
sed -i 's/2027-01-01/2026-12-31/' "$RAW/env.json"
cp "$RAW/env.json" "$RAW/h1/run-3-env.json"
sed -i 's/2026-12-31/2027-01-01/' "$RAW/env.json"
build
contains "stale capture from the same commit" "stale run predates the campaign"
cp "$RAW/env.json" "$RAW/h1/run-3-env.json"
printf '{"broken":' >"$RAW/h1/run-3-env.json"
sed -i 's/index_bytes=13000/index_bytes=broken/' "$RAW/h1/run-2.log"
build
contains "damaged counter" "index_bytes (invalid number)"
contains "damaged JSON" "Expecting value"
contains "a damaged run invalidates its set" "| H1 | <= 13 bytes | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"
sed -i 's/H2=0.6000/H2=INCONCLUSIVE reason=replay_fell_behind/' "$RAW/h2-h3/run-1.log"
sed -i 's/bare_metal_ready/diagnostic_only/' "$RAW/h6/h6-summary.json"
sed -i 's/limit=server/limit=INCONCLUSIVE/' "$RAW/h7/run-1.log"
sed -i 's/"median": 200/"median": 199/' "$RAW/emberkv-h5-ycsb-a/summary.json"
build
contains "preserve bench.sh marker" "producer marked H2=INCONCLUSIVE reason=replay_fell_behind"
contains "preserve H6 diagnostic outcome" "producer marked H6 diagnostic_only"
contains "preserve H7 limit" "H7 batched run was not server-limited"
contains "damaged comparison summary" "ops_per_s summary median disagrees"
"$REPORT" check "$OUT" "$RAW"
mv "$RAW/h7/selection.txt" "$TMP/selection.txt"
build
contains "undecided H7 is inconclusive" "H7 ratio selection awaits human approval"
echo "REPORT SCRIPT TESTS OK"

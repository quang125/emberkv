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
        "h4": ("h4: fill_pct=75 overwrite_mult=3 seed=123 free_bytes=1000 platform=Linux\n"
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
    for kind, conns, mode, latency, ops_per_s in (
            ("c1", 1, "closed", 35, 100),
            ("c64", 64, "closed", 45, 100),
            ("half", 64, "open", 40, 50)):
        rate = "rate=50\n" if mode == "open" else ""
        write(f"h6/put-{kind}-run-{i}.txt",
              f"[params]\ncommand=mix\ntransport=tcp\nkeys=100000\nkey_size=16\nvalue_size=128\n"
              f"durable_pct=100\nget_pct=0\nconns={conns}\nthreads={conns}\n"
              f"mode={mode}\n{rate}[result]\nops={ops_per_s * 20}\nelapsed_s=20.000000\n"
              f"ops_per_s={ops_per_s}\np99_us={latency}.0\n"
              "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n")
write("h8/run-1-env.json", env)
write("h8/run-1.log", "h8: gb=80 keys=74626865 rounds=10 seed=42 platform=Linux\n"
      + "".join(f"round={i} recovery_s=10.000 recover_replayed=50 load_ssd_bytes_d0=100\n"
                for i in range(1, 11))
      + "H8_MEDIAN_S=10.000\nH8_MAX_S=10.000\n"
      + "ssd_bytes_ckpt=100 ssd_bytes_d0=1000 ckpt_count=1\n")

get_pcts = {"A": 50, "B": 95, "C": 100}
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
            if system == "emberkv":
                if name == "emberkv-h5-ycsb-c":
                    write(f"{name}/run-{i}-measure.log", f"ops_per_s={rate}\n")
                else:
                    write(f"{name}/run-{i}-measure.log", f"ops_per_s={rate}\np99_us=12\n")
                write(f"{name}/emberkv-report-run-{i}.txt",
                      f"[params]\ncommand=ycsb\nworkload={workload}\ntransport=embedded\n"
                      "shards=1\n"
                      f"keys=102\nkey_size=16\nvalue_size=84\nget_pct={get_pcts[workload]}\n"
                      "durable_pct=100\nttl=none\nwarmup_seconds=5\nallow_misses=false\n"
                      "seconds=60\nmode=closed\nzipf=0.99\n"
                      f"[result]\nops={rate * 60}\nrequests={rate * 60}\nelapsed_s=60.000000\n"
                      f"ops_per_s={rate}\np99_us=12.0\nhit_rate_cache=na\n"
                      f"hit_durable={rate * 30}\nmiss_durable=0\n"
                      "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n"
                      f"[warmup]\nwindows=3\nelapsed_s=15.000000\nstable_spread_pct=0.00\n"
                      f"window_1_ops_per_s={rate}.0\nwindow_2_ops_per_s={rate}.0\n"
                      f"window_3_ops_per_s={rate}.0\n")
            else:
                write(f"{name}/run-{i}-measure.log",
                      f"ops={rate * 60}\nelapsed_s=60.000000\nops_per_s={rate}\np99_us=12\n")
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

# --- Review tools Part B regressions (B1..B7) ---
# Start from a fresh clean raw tree for each finding so tests are independent.
cp -R "$RAW" "$TMP/raw_damaged"
rm -rf "$RAW"
python3 - "$RAW" <<'PY'
import json, sys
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
        "h4": ("h4: fill_pct=75 overwrite_mult=3 seed=123 free_bytes=1000 platform=Linux\n"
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
    for kind, conns, mode, latency, ops_per_s in (
            ("c1", 1, "closed", 35, 100),
            ("c64", 64, "closed", 45, 100),
            ("half", 64, "open", 40, 50)):
        rate = "rate=50\n" if mode == "open" else ""
        write(f"h6/put-{kind}-run-{i}.txt",
              f"[params]\ncommand=mix\ntransport=tcp\nkeys=100000\nkey_size=16\nvalue_size=128\n"
              f"durable_pct=100\nget_pct=0\nconns={conns}\nthreads={conns}\n"
              f"mode={mode}\n{rate}[result]\nops={ops_per_s * 20}\nelapsed_s=20.000000\n"
              f"ops_per_s={ops_per_s}\np99_us={latency}.0\n"
              "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n")
write("h8/run-1-env.json", env)
write("h8/run-1.log", "h8: gb=80 keys=74626865 rounds=10 seed=42 platform=Linux\n"
      + "".join(f"round={i} recovery_s=10.000 recover_replayed=50 load_ssd_bytes_d0=100\n"
                for i in range(1, 11))
      + "H8_MEDIAN_S=10.000\nH8_MAX_S=10.000\n"
      + "ssd_bytes_ckpt=100 ssd_bytes_d0=1000 ckpt_count=1\n")

get_pcts = {"A": 50, "B": 95, "C": 100}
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
            if system == "emberkv":
                write(f"{name}/run-{i}-measure.log", f"ops_per_s={rate}\np99_us=12\n")
                write(f"{name}/emberkv-report-run-{i}.txt",
                      f"[params]\ncommand=ycsb\nworkload={workload}\ntransport=embedded\n"
                      "shards=1\n"
                      f"keys=102\nkey_size=16\nvalue_size=84\nget_pct={get_pcts[workload]}\n"
                      "durable_pct=100\nttl=none\nwarmup_seconds=5\nallow_misses=false\n"
                      "seconds=60\nmode=closed\nzipf=0.99\n"
                      f"[result]\nops={rate * 60}\nrequests={rate * 60}\nelapsed_s=60.000000\n"
                      f"ops_per_s={rate}\np99_us=12.0\nhit_rate_cache=na\n"
                      f"hit_durable={rate * 30}\nmiss_durable=0\n"
                      "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n"
                      f"[warmup]\nwindows=3\nelapsed_s=15.000000\nstable_spread_pct=0.00\n"
                      f"window_1_ops_per_s={rate}.0\nwindow_2_ops_per_s={rate}.0\n"
                      f"window_3_ops_per_s={rate}.0\n")
            else:
                write(f"{name}/run-{i}-measure.log",
                      f"ops={rate * 60}\nelapsed_s=60.000000\nops_per_s={rate}\np99_us=12\n")
PY
cp -R "$RAW" "$TMP/clean_raw"

reset_raw() {
    rm -rf "$RAW"
    cp -R "$TMP/clean_raw" "$RAW"
}

# B1: H5 ratio of medians median(emberkv)/median(rocksdb), invariant to run order
set_h5_runs() {
    python3 - "$RAW" "$@" <<'PY'
import json, sys
from pathlib import Path
from statistics import median

raw = Path(sys.argv[1])
workloads = sys.argv[2]
ember_vals = [int(x) for x in sys.argv[3].split(",")]
rocks_vals = [int(x) for x in sys.argv[4].split(",")]
get_pcts = {"A": 50, "B": 95, "C": 100}

for w in workloads:
    for system, vals in (("emberkv", ember_vals), ("rocksdb", rocks_vals)):
        name = f"{system}-h5-ycsb-{w.lower()}"
        s = json.loads((raw / name / "summary.json").read_text())
        s["ops_per_s"] = {
            "runs": vals, "median": median(vals),
            "min": min(vals), "max": max(vals), "range": max(vals) - min(vals),
        }
        (raw / name / "summary.json").write_text(json.dumps(s))
        for i, v in enumerate(vals, 1):
            (raw / name / f"run-{i}-metrics").write_text(f"3 {v} 512\n")
            if system == "emberkv":
                (raw / name / f"run-{i}-measure.log").write_text(f"ops_per_s={v}\np99_us=12\n")
                (raw / name / f"emberkv-report-run-{i}.txt").write_text(
                    f"[params]\ncommand=ycsb\nworkload={w}\ntransport=embedded\n"
                    f"keys=102\nkey_size=16\nvalue_size=84\nget_pct={get_pcts[w]}\n"
                    "durable_pct=100\nttl=none\nwarmup_seconds=5\nallow_misses=false\n"
                    "seconds=60\nmode=closed\nzipf=0.99\n"
                    f"[result]\nops={v * 60}\nrequests={v * 60}\nelapsed_s=60.000000\n"
                    f"ops_per_s={v}\np99_us=12.0\nhit_rate_cache=na\n"
                    f"hit_durable={v * 30}\nmiss_durable=0\n"
                    "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n"
                    f"[warmup]\nwindows=3\nelapsed_s=15.000000\nstable_spread_pct=0.00\n"
                    f"window_1_ops_per_s={v}.0\nwindow_2_ops_per_s={v}.0\n"
                    f"window_3_ops_per_s={v}.0\n")
            else:
                (raw / name / f"run-{i}-measure.log").write_text(
                    f"ops={v * 60}\nelapsed_s=60.000000\nops_per_s={v}\np99_us=12\n")
PY
}

reset_raw
set_h5_runs ABC 250,290,350 100,90,110
build
contains "B1: h5_ratio_of_medians_order_invariant misses at 2.9" "| H5 | >= 3 times | 2.9 |"
contains "B1: h5_ratio_of_medians_order_invariant verdict MISSED" "| 2.9 | MISSED |"
cp "$OUT" "$TMP/h5_order1.md"
set_h5_runs ABC 250,290,350 110,100,90
build
if [[ "$(grep '^| H5 |' "$TMP/h5_order1.md")" == "$(grep '^| H5 |' "$OUT")" ]] &&
   [[ "$(grep '^| A |' "$TMP/h5_order1.md")" == "$(grep '^| A |' "$OUT")" ]]; then
    echo "PASS: B1: h5_ratio_of_medians_order_invariant across permutations"
else
    echo "FAIL: B1: h5_ratio_of_medians_order_invariant changed under permutation" >&2
    exit 1
fi

reset_raw
set_h5_runs A 90,95,115 100,90,110
build
contains "B1: h5_rocksdb_win_by_medians reported in losses" "RocksDB was faster on workload A."

# B2: required emberkv-report-run-N.txt, [params] validation, no extra run files, record_bytes bound
reset_raw
rm -f "$RAW/emberkv-h5-ycsb-c/emberkv-report-run-3.txt"
build
contains "B2: h5_missing_emberkv_report rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
cp "$RAW/emberkv-h5-ycsb-c/emberkv-report-run-3.txt" "$RAW/emberkv-h5-ycsb-c/emberkv-report-run-4.txt"
build
contains "B2: h5_extra_emberkv_report rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/durable_pct=100/durable_pct=0/; s/zipf=0.99/zipf=0/; s/transport=embedded/transport=tcp/; s/workload=A/workload=C/' \
    "$RAW/emberkv-h5-ycsb-a/emberkv-report-run-1.txt" "$RAW/emberkv-h5-ycsb-a/emberkv-report-run-2.txt"
build
contains "B2: h5_params_mismatch_config rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
for w in "abc":
    for sysname in ("emberkv", "rocksdb"):
        p = raw / f"{sysname}-h5-ycsb-{w}" / "config.json"
        c = json.loads(p.read_text())
        c["data_bytes"] = 5121
        c["record_bytes"] = 5121
        p.write_text(json.dumps(c))
        if sysname == "emberkv":
            for i in range(1, 4):
                rp = raw / f"{sysname}-h5-ycsb-{w}" / f"emberkv-report-run-{i}.txt"
                txt = rp.read_text().replace("keys=102", "keys=1").replace("value_size=84", "value_size=5105")
                rp.write_text(txt)
PY
build
contains "B2: h5_5x_ram_via_large_record_bytes rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
for w in "abc":
    for sysname in ("emberkv", "rocksdb"):
        p = raw / f"{sysname}-h5-ycsb-{w}" / "config.json"
        c = json.loads(p.read_text())
        c["record_bytes"] = 9000
        p.write_text(json.dumps(c))
PY
build
contains "B2: h5_record_bytes_above_8447 rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
printf 'stray\n' >"$RAW/emberkv-h5-ycsb-a/run-4-load.log"
build
contains "B2: extra_run_file_rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

# B3: non-null filesystem & mount_options on every run, equal within a comparison
reset_raw
sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": null, "mount_options": null/' "$RAW/env.json"
sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": null, "mount_options": null/' "$RAW/emberkv-h5-ycsb-a/run-1-env.json"
build
contains "B3: run_null_mount_rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": null, "mount_options": null/' "$RAW/env.json"
for w in a b c; do
    for i in 1 2 3; do
        sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": "tmpfs", "mount_options": "rw"/' "$RAW/emberkv-h5-ycsb-$w/run-$i-env.json"
        sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": "ext4", "mount_options": "rw,noatime"/' "$RAW/rocksdb-h5-ycsb-$w/run-$i-env.json"
    done
done
build
contains "B3: h5_mismatched_mount_with_null_campaign_env rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": null, "mount_options": null/' "$RAW/env.json"
sed -i 's/"mount_options": "rw"/"mount_options": "rw,nobarrier"/' "$RAW/h1/run-2-env.json"
build
contains "B3: legacy_mismatched_mount_across_runs rejected" "| H1 | <= 13 bytes | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

# B4: H4 overwrite_mult >= 3, H2/H3 trace_seconds >= 86400
reset_raw
sed -i 's/overwrite_mult=3/overwrite_mult=0.1/' "$RAW/h4"/run-*.log
build
contains "B4: h4_overwrite_mult_below_3 rejected" "| H4 | <= 2 | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/trace_seconds=86400/trace_seconds=3600/; s/replayed_s=86400/replayed_s=3600/' "$RAW/h2-h3"/run-*.log
build
contains "B4: h2_trace_below_24h rejected" "| H2 | <= 0.6 | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"
contains "B4: h3_trace_below_24h rejected" "| H3 | >= 70% | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

# B5: H6 cross-level param parity, latency_over_100s, required error counters, ops_per_s validation
reset_raw
sed -i 's/value_size=128/value_size=8192/' "$RAW/h6"/put-c64-run-*.txt
build
contains "B5: h6_cross_level_param_mismatch rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/latency_over_100s=0/latency_over_100s=50/' "$RAW/h6/put-half-run-1.txt"
build
contains "B5: h6_latency_over_100s_nonzero rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i '/^err_full=/d' "$RAW/h6/put-half-run-1.txt"
build
contains "B5: h6_missing_error_counters rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/ops_per_s=100/ops_per_s=broken/' "$RAW/h6/put-c1-run-1.txt"
build
contains "B5: h6_invalid_c1_ops_per_s rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/ops_per_s=50/ops_per_s=broken/' "$RAW/h6/put-half-run-1.txt"
build
contains "B5: h6_invalid_half_ops_per_s rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

# B6: tokens() rejects space-damaged numbers
reset_raw
sed -i 's/round=1 recovery_s=10.000/round=1 recovery_s=9 500/' "$RAW/h8/run-1.log"
build
contains "B6: space_damaged_number_rejected" "| H8 | <= 10 seconds | Unavailable | Unavailable | 10 | Unavailable | INCONCLUSIVE |"

# B7: conflicting h2/ and h2-h3/, missing/extra trace stats, zero non-H5 ops_per_s, boolean schema_version
reset_raw
mkdir -p "$RAW/h2"
cp "$RAW/h2-h3"/run-* "$RAW/h2/"
build
contains "B7: conflicting_h2_and_h2_h3_dirs rejected" "conflicting directories"

reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
def write(rel, data):
    p = raw / name / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(data if isinstance(data, str) else json.dumps(data))
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
write("summary.json", {
    "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
    "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 1024, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(100), "bytes_written": stats(512),
})
for i in range(1, 4):
    write(f"run-{i}-env.json", env)
    write(f"run-{i}-metrics", "3 100 512\n")
    write(f"run-{i}-measure.log", "ops_per_s=100\np99_us=10\nram_peak_bytes=512\n")
    write(f"stats-before-run-{i}.txt", "get_cache=0\nhit_ram_cache=0\nhit_ssd_cache=0\nmiss_cache=0\n")
    write(f"stats-after-run-{i}.txt", "get_cache=10\nhit_ram_cache=8\nhit_ssd_cache=1\nmiss_cache=1\n")
PY
rm -f "$RAW/emberkv-trace/stats-before-run-3.txt"
build
contains "B7: trace_missing_stats_before rejected" "| emberkv-trace | 3 | Unavailable |"

reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
def write(rel, data):
    p = raw / name / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(data if isinstance(data, str) else json.dumps(data))
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
write("summary.json", {
    "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
    "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 1024, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(0), "bytes_written": stats(512),
})
for i in range(1, 4):
    write(f"run-{i}-env.json", env)
    write(f"run-{i}-metrics", "3 0 512\n")
    write(f"run-{i}-measure.log", "ops_per_s=0\np99_us=10\nram_peak_bytes=512\n")
PY
build
contains "B7: non_h5_zero_ops_rejected" "| emberkv-trace | 3 | Unavailable |"

reset_raw
sed -i 's/"schema_version": 1/"schema_version": true/' "$RAW/h6/h6-summary.json"
sed -i 's/"schema_version": 1/"schema_version": true/' "$RAW/emberkv-h5-ycsb-a/summary.json"
build
contains "B7: boolean_schema_version_h6 rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"
contains "B7: boolean_schema_version_comparison rejected" "| emberkv-h5-ycsb-a | 0 | Unavailable |"

# B1 + B3 on a non-H5 comparison pair (emberkv-ram-uniform-get vs valkey-ram-uniform-get)
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
from statistics import median
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
def make_cfg(name, ops_list, mount_opts, has_report):
    def stats(vals):
        return {"runs": vals, "median": median(vals), "min": min(vals), "max": max(vals), "range": max(vals) - min(vals)}
    d = raw / name
    d.mkdir(parents=True, exist_ok=True)
    (d / "summary.json").write_text(json.dumps({
        "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
        "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 1024, "runs_requested": 3,
        "stable_window_count": 3, "warmup_windows": [3, 3, 3],
        "ops_per_s": stats(ops_list), "bytes_written": stats([512, 512, 512]),
    }))
    run_env = json.loads(json.dumps(env))
    run_env["target"]["mount_options"] = mount_opts
    for i, ops in enumerate(ops_list, 1):
        (d / f"run-{i}-env.json").write_text(json.dumps(run_env))
        (d / f"run-{i}-metrics").write_text(f"3 {ops} 512\n")
        if has_report:
            (d / f"run-{i}-measure.log").write_text(f"ops_per_s={ops}\np99_us=10\nram_peak_bytes=512\n")
            (d / f"emberkv-report-run-{i}.txt").write_text(
                f"[params]\ncommand=mix\ntransport=tcp\nkeys=100\nkey_size=16\nvalue_size=16\n"
                f"[result]\nops={ops * 60}\nrequests={ops * 60}\nelapsed_s=60.000000\n"
                f"ops_per_s={ops}\np99_us=10.0\nhit_rate_cache=1.0000\n"
                "hit_durable=0\nmiss_durable=0\n"
                "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n")
        else:
            (d / f"run-{i}-measure.log").write_text(
                f"ops={ops * 60}\nelapsed_s=60.000000\nops_per_s={ops}\np99_us=10\nram_peak_bytes=512\n")
make_cfg("emberkv-ram-uniform-get", [90, 95, 115], "rw", True)
make_cfg("valkey-ram-uniform-get", [100, 90, 110], "rw", False)
PY
build
contains "B1: non_h5_comparison_pair_ratio_of_medians" "valkey-ram-uniform-get was faster than emberkv-ram-uniform-get. The emberkv-ram-uniform-get-to-valkey-ram-uniform-get ratio of medians was 0.95."
sed -i 's/"filesystem": "ext4", "mount_options": "rw"/"filesystem": null, "mount_options": null/' "$RAW/env.json"
sed -i 's/"mount_options": "rw"/"mount_options": "rw,noatime"/' "$RAW/valkey-ram-uniform-get"/run-*-env.json
build
contains "B3: non_h5_comparison_pair_mismatched_mount" "filesystem or mount options differ between emberkv-ram-uniform-get and valkey-ram-uniform-get"

# B7: extra stats-before-run-4.txt rejected
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
def write(rel, data):
    p = raw / name / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(data if isinstance(data, str) else json.dumps(data))
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
write("summary.json", {
    "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
    "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 1024, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(100), "bytes_written": stats(512),
})
for i in range(1, 4):
    write(f"run-{i}-env.json", env)
    write(f"run-{i}-metrics", "3 100 512\n")
    write(f"run-{i}-measure.log", "ops_per_s=100\np99_us=10\nram_peak_bytes=512\n")
    write(f"stats-before-run-{i}.txt", "get_cache=0\nhit_ram_cache=0\nhit_ssd_cache=0\nmiss_cache=0\n")
    write(f"stats-after-run-{i}.txt", "get_cache=10\nhit_ram_cache=8\nhit_ssd_cache=1\nmiss_cache=1\n")
write("stats-before-run-4.txt", "get_cache=0\nhit_ram_cache=0\nhit_ssd_cache=0\nmiss_cache=0\n")
PY
build
contains "B7: trace_extra_stats_before rejected" "| emberkv-trace | 3 | Unavailable |"

# The runbooks write run-N-emberkv-report.txt: read like the campaign name, and no less strictly.
runbook_names() {
    local f i
    for f in "$RAW"/emberkv-h5-ycsb-*/emberkv-report-run-*.txt; do
        i="${f##*-run-}"
        mv "$f" "${f%/*}/run-${i%.txt}-emberkv-report.txt"
    done
}
reset_raw
build
h5_clean="$(grep '^| H5 |' "$OUT" | sed 's/`[^`]*`//g')"
runbook_names
build
if [[ "$(grep '^| H5 |' "$OUT" | sed 's/`[^`]*`//g')" == "$h5_clean" ]]; then
    echo "PASS: runbook report names give the same H5 row"
else
    echo "FAIL: runbook report names change the H5 row" >&2
    exit 1
fi
contains "runbook report is listed as a source" '`emberkv-h5-ycsb-c/run-3-emberkv-report.txt`'
rm -f "$RAW/emberkv-h5-ycsb-c/run-3-emberkv-report.txt"
build
contains "missing runbook report rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"
reset_raw
cp "$RAW/emberkv-h5-ycsb-c/emberkv-report-run-3.txt" "$RAW/emberkv-h5-ycsb-c/run-3-emberkv-report.txt"
build
contains "reports under both names rejected" "benchmark reports under both file names"

# --- Review regressions and VM / H7 4-shard support ---

# Blocker 1: H5 rejects one-op run, missing warmup, and durable misses
reset_raw
python3 - "$RAW" <<'PY'
import sys
from pathlib import Path
raw = Path(sys.argv[1])
p = raw / "emberkv-h5-ycsb-a" / "emberkv-report-run-1.txt"
p.write_text(
    "[params]\ncommand=ycsb\nworkload=A\ntransport=embedded\n"
    "keys=102\nkey_size=16\nvalue_size=84\nget_pct=50\n"
    "durable_pct=100\nttl=none\nwarmup_seconds=0\nallow_misses=false\n"
    "mode=closed\nzipf=0.99\n"
    "[result]\nops=1\nrequests=1\nelapsed_s=0.005000\nops_per_s=200\n"
    "p99_us=12.0\nhit_rate_cache=na\nhit_durable=0\nmiss_durable=1\n"
    "err_full=0\nerr_corrupt=0\nlatency_over_100s=0\n"
)
PY
build
contains "Blocker 1: H5 one-op no-warmup all-miss run rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/^warmup_seconds=5$/warmup_seconds=0/' "$RAW/emberkv-h5-ycsb-b"/emberkv-report-run-*.txt
build
contains "Blocker 1: H5 warmup_seconds=0 rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

reset_raw
sed -i 's/^miss_durable=0$/miss_durable=5/' "$RAW/emberkv-h5-ycsb-c/emberkv-report-run-1.txt"
build
contains "Blocker 1: H5 durable misses rejected" "H5 durable reads missed"

# Should Fix 4: H2/H3 accepts decimal behind_s within lag and rejects excessive lag
reset_raw
sed -i 's/behind_s=0/behind_s=0.125/' "$RAW/h2-h3"/run-*.log
build
contains "Should Fix 4: H2 accepts decimal behind_s=0.125" "| H2 | <= 0.6 | 0.6 | 0.6 .. 0.6 | 3 | 0.6 | MET |"
contains "Should Fix 4: H3 accepts decimal behind_s=0.125" "| H3 | >= 70% | 70 | 70 .. 70 | 3 | 70 | MET |"
sed -i 's/behind_s=0.125/behind_s=72.001/' "$RAW/h2-h3"/run-1.log
build
contains "Should Fix 4: H2/H3 rejects decimal behind_s above 5% lag" "replay fell behind the server clock"

# Should Fix 1 (Part B): runbook names run-N-stats-before.txt, run-N-stats-after.txt,
# run-N-memory-peak.txt, and short run-N-trace-summary.txt
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
def write(rel, data):
    p = raw / name / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(data if isinstance(data, str) else json.dumps(data))
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
write("summary.json", {
    "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
    "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 2147483648, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(100), "bytes_written": stats(512),
})
for i in range(1, 4):
    write(f"run-{i}-env.json", env)
    write(f"run-{i}-metrics", "3 100 512\n")
    write(f"run-{i}-measure.log", "ops_per_s=100\n")
    write(f"run-{i}-stats-before.txt", "get_cache=0\nhit_ram_cache=0\nhit_ssd_cache=0\nmiss_cache=0\n")
    write(f"run-{i}-stats-after.txt", "get_cache=10\nhit_ram_cache=8\nhit_ssd_cache=1\nmiss_cache=1\n")
    write(f"run-{i}-memory-peak.txt", "memory_peak_bytes=67108864\nmemory_current_bytes=33554432\n")
    write(f"run-{i}-trace-summary.txt", "total=100\nsent=100\nskipped=0\nskipped_pct=0.00\nerr_full=0\nspeed=60\nreplayed_s=86400\nbehind_s=0.125\n")
PY
build
contains "Should Fix 1: runbook trace stats and memory-peak populate hit ratio and peak RAM" \
    "| emberkv-trace | 3 | 100 (100 .. 100) | Unavailable | 512 (512 .. 512) | 0.9 (0.9 .. 0.9) | 67108864 (67108864 .. 67108864) | 2147483648 |"
sed -i 's/replayed_s=86400/replayed_s=1/' "$RAW/emberkv-trace/run-1-trace-summary.txt"
build
contains "Should Fix 1: short trace summary rejected by report" "trace replay span ended early"

# Should Fix 3: unequal RAM limits across a comparison pair must not declare a winner
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
def make_trace(name, ops, mem_bytes):
    d = raw / name
    d.mkdir(parents=True, exist_ok=True)
    def stats(v):
        return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
    (d / "summary.json").write_text(json.dumps({
        "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
        "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": mem_bytes, "runs_requested": 3,
        "stable_window_count": 3, "warmup_windows": [3, 3, 3],
        "ops_per_s": stats(ops), "bytes_written": stats(512),
    }))
    for i in range(1, 4):
        (d / f"run-{i}-env.json").write_text(json.dumps(env))
        (d / f"run-{i}-metrics").write_text(f"3 {ops} 512\n")
        if name == "emberkv-trace":
            (d / f"run-{i}-measure.log").write_text(f"ops_per_s={ops}\n")
            (d / f"run-{i}-trace-summary.txt").write_text(
                "total=100\nsent=100\nskipped=0\nskipped_pct=0.00\nerr_full=0\nspeed=60\nreplayed_s=86400\nbehind_s=0.125\n")
        else:
            (d / f"run-{i}-measure.log").write_text(
                f"ops={ops * 60}\nelapsed_s=60.000000\nops_per_s={ops}\n")
make_trace("emberkv-trace", 100, 2 * 1024**3)
make_trace("cachelib-trace", 200, 8 * 1024**3)
PY
build
contains "Should Fix 3: unequal RAM limits flagged on comparison pair" "RAM limits differ between emberkv-trace and cachelib-trace"
if grep -Fq "cachelib-trace was faster" "$OUT"; then
    echo "FAIL: Should Fix 3: declared winner across unequal RAM limits" >&2
    exit 1
fi
echo "PASS: Should Fix 3: no winner declared across unequal RAM limits"

# VM campaign support: is_vm=true, H6 validity=vm, VM labels, top non-bare-metal banner
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
for path in raw.rglob("*env.json"):
    d = json.loads(path.read_text())
    d["virtualization"]["is_vm"] = True
    path.write_text(json.dumps(d))
for path in (raw / "h6").glob("fsync-floor-run-*.txt"):
    with path.open("a") as file:
        file.write("fallocate_p50_us=10\nfallocate_p999_us=30\n"
                   "overwrite_p50_us=5\noverwrite_p999_us=15\n")
for path in (raw / "h6").glob("put-*-run-*.txt"):
    with path.open("a") as file:
        file.write("p50_us=25\np999_us=60\n")
PY
"$ROOT/scripts/bench-h6.sh" --summarize "$RAW/h6" --plp yes >"$TMP/h6-vm-summarize.log"
build
contains "VM: top banner states not bare metal" "did not run on bare metal"
contains "VM: H1 carries VM label on numbers and verdict" "| H1 | <= 13 bytes | 13 (VM) | 13 .. 13 (VM) | 3 | 13 (VM) | MET (VM) |"
contains "VM: H6 validity=vm accepted and labelled VM" "| H6 | <= 2 times | 2 (VM) | 2 .. 2 (VM) | 3 | 2 (VM) | MET (VM) |"
contains "VM: H5 ratio labelled VM" "| C | 3 | 4.5 (VM) | 4.5 .. 4.5 (VM) |"
contains "VM: comparison numbers labelled VM" "| emberkv-h5-ycsb-c | 3 | 450 (450 .. 450) (VM) |"
"$REPORT" check "$OUT" "$RAW"
sed 's/did not run on bare metal/ran fine/' "$OUT" >"$TMP/vm-stripped.md"
reject "VM: stripping top non-bare-metal notice rejected by check" "$TMP/vm-stripped.md" "did not run on bare metal"

# H6 validity=vm with empty diagnostic_reasons also accepted on VM, but diagnostic_only rejected
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
h6 = Path(sys.argv[1]) / "h6" / "h6-summary.json"
s = json.loads(h6.read_text())
s["diagnostic_reasons"] = []
h6.write_text(json.dumps(s))
PY
build
contains "VM: H6 validity=vm with empty diagnostic_reasons accepted" "| H6 | <= 2 times | 2 (VM) | 2 .. 2 (VM) | 3 | 2 (VM) | MET (VM) |"
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
h6 = Path(sys.argv[1]) / "h6" / "h6-summary.json"
s = json.loads(h6.read_text())
s["validity"] = "diagnostic_only"
h6.write_text(json.dumps(s))
PY
build
contains "VM: H6 validity=diagnostic_only still rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE (VM) |"
sed -i 's/"diagnostic_only"/"bare_metal_ready"/' "$RAW/h6/h6-summary.json"
build
contains "VM: H6 validity=bare_metal_ready rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE (VM) |"

# H7 with < 16 physical cores stays INCONCLUSIVE and prints 4-shard numbers (on VM and bare metal)
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
for path in raw.rglob("*env.json"):
    d = json.loads(path.read_text())
    d["cpu"]["physical_cores"] = 8
    d["cpu"]["logical_cores"] = 16
    d["virtualization"]["is_vm"] = True
    path.write_text(json.dumps(d))
h6 = raw / "h6" / "h6-summary.json"
s = json.loads(h6.read_text())
s["validity"] = "vm"
s["diagnostic_reasons"] = ["virtual_machine"]
h6.write_text(json.dumps(s))
for i in range(1, 4):
    (raw / "h7" / f"run-{i}.log").write_text(
        "h7: physical_cores=8 logical_cpus=16 keys=100000 platform=Linux\n"
        "H7_8SHARDS_BATCHED_UNIFORM_OPS_PER_S=100\n"
        "H7_8SHARDS_BATCHED_ZIPF_OPS_PER_S=75\n"
        "H7_BATCHED_RATIO=0.7500 limit=generator\n"
        "H7_NOTE=INCONCLUSIVE reason=physical_cores_below_16 physical_cores=8\n"
        "H7_4SHARDS_BATCHED_UNIFORM_OPS_PER_S=500000\n"
        "H7_4SHARDS_BATCHED_ZIPF_OPS_PER_S=450000\n"
        "H7_4SHARDS_BATCHED_RATIO=0.9000 limit=server\n"
        "H7_4SHARDS_DEPTH1_RATIO=0.8200 limit=server\n"
    )
PY
build
contains "H7 <16 cores stays INCONCLUSIVE (VM)" "| H7 | >= 80% | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE (VM) |"
contains "H7 <16 cores prints 4-shard uniform ops/s" "| 4-shard batched uniform (ops/s) | 3 | 500000 (500000 .. 500000) (VM) | server |"
contains "H7 <16 cores prints 4-shard zipf ops/s" "| 4-shard batched Zipf 0.99 (ops/s) | 3 | 450000 (450000 .. 450000) (VM) | server |"
contains "H7 <16 cores prints 4-shard batched ratio" "| 4-shard batched Zipf/uniform ratio (%) | 3 | 90 (90 .. 90) (VM) | server |"
contains "H7 <16 cores prints 4-shard depth-1 ratio" "| 4-shard depth-1 Zipf/uniform ratio (%) | 3 | 82 (82 .. 82) (VM) | server |"
"$REPORT" check "$OUT" "$RAW"

# --- Second review regressions & VM governor / env rejection rules ---

# Finding 5: Valid 4.9984% warm-up spread printed to 1 decimal place (999.9, 1004.3, 1050.9) passes,
# while genuinely unstable tail windows (1000.0, 1000.0, 1060.0) are rejected.
reset_raw
python3 - "$RAW" <<'PY'
import sys
from pathlib import Path
p = Path(sys.argv[1]) / "emberkv-h5-ycsb-a" / "emberkv-report-run-1.txt"
txt = p.read_text()
txt = txt.replace(
    "stable_spread_pct=0.00\nwindow_1_ops_per_s=200.0\nwindow_2_ops_per_s=200.0\nwindow_3_ops_per_s=200.0",
    "stable_spread_pct=5.00\nwindow_1_ops_per_s=999.9\nwindow_2_ops_per_s=1004.3\nwindow_3_ops_per_s=1050.9",
)
p.write_text(txt)
PY
build
contains "Finding 5: valid 4.9984% rounded warm-up spread passes H5" "| H5 | >= 3 times | 3 | 3 .. 3 | 3 | 3 | MET |"
python3 - "$RAW" <<'PY'
import sys
from pathlib import Path
p = Path(sys.argv[1]) / "emberkv-h5-ycsb-a" / "emberkv-report-run-1.txt"
txt = p.read_text()
txt = txt.replace(
    "stable_spread_pct=5.00\nwindow_1_ops_per_s=999.9\nwindow_2_ops_per_s=1004.3\nwindow_3_ops_per_s=1050.9",
    "stable_spread_pct=4.00\nwindow_1_ops_per_s=1000.0\nwindow_2_ops_per_s=1000.0\nwindow_3_ops_per_s=1060.0",
)
p.write_text(txt)
PY
build
contains "Finding 5: truly unstable tail windows rejected even with forged spread" "warm-up tail windows are not stable"

# Finding 6: RocksDB with ops=1 and elapsed_s=0.01 (or missing ops/elapsed_s) is rejected
reset_raw
printf 'ops=1\nelapsed_s=0.01\nops_per_s=100\np99_us=12\n' >"$RAW/rocksdb-h5-ycsb-a/run-1-measure.log"
build
contains "Finding 6: RocksDB ops=1 elapsed_s=0.01 rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"
contains "Finding 6: RocksDB rejection explains too few ops" "completed too few operations"

reset_raw
printf 'ops_per_s=100\np99_us=12\n' >"$RAW/rocksdb-h5-ycsb-b/run-1-measure.log"
build
contains "Finding 6: RocksDB missing ops/elapsed_s rejected" "| H5 | >= 3 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"

# Finding 7: Removing all emberkv-trace summaries is refused, and behind_s=72.001 is rejected (72.000 passes)
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
d = raw / name
d.mkdir(parents=True, exist_ok=True)
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
(d / "summary.json").write_text(json.dumps({
    "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "both",
    "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 2147483648, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(100), "bytes_written": stats(512),
}))
for i in range(1, 4):
    (d / f"run-{i}-env.json").write_text(json.dumps(env))
    (d / f"run-{i}-metrics").write_text("3 100 512\n")
    (d / f"run-{i}-measure.log").write_text("ops_per_s=100\n")
    (d / f"run-{i}-trace-summary.txt").write_text(
        "total=100\nsent=100\nskipped=0\nskipped_pct=0.00\nerr_full=0\nspeed=60\nreplayed_s=86400\nbehind_s=72.000\n")
PY
build
contains "Finding 7: trace summary at exact bench.sh lag limit 72.000 passes" "| emberkv-trace | 3 | 100 (100 .. 100) |"
sed -i 's/behind_s=72.000/behind_s=72.001/' "$RAW/emberkv-trace/run-1-trace-summary.txt"
build
contains "Finding 7: trace summary with behind_s=72.001 rejected" "trace replay fell behind the server clock"
rm -f "$RAW/emberkv-trace"/run-*-trace-summary.txt
build
contains "Finding 7: removing all trace summaries is refused" "missing or mismatched trace-summary files"

# Finding 8 (NOTE) + VM frequency_governor null + VM label independent of env.json completeness + check fails on rejected env
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
for path in raw.rglob("*env.json"):
    d = json.loads(path.read_text())
    d["virtualization"]["is_vm"] = True
    d["cpu"]["frequency_governor"] = None
    d["reasons"]["cpu.frequency_governor"] = "cpufreq scaling_governor missing or unreadable"
    path.write_text(json.dumps(d))
h6 = raw / "h6" / "h6-summary.json"
s = json.loads(h6.read_text())
s["validity"] = "vm"
s["diagnostic_reasons"] = ["virtual_machine"]
h6.write_text(json.dumps(s))
PY
build
contains "Finding 8: VM banner clarifies measured values are labelled VM" "Every verdict and measured value below is labelled VM."
contains "VM: null frequency_governor accepted" "| H1 | <= 13 bytes | 13 (VM) | 13 .. 13 (VM) | 3 | 13 (VM) | MET (VM) |"
contains "VM: null frequency_governor rendered as not visible, VM" '| cpu.frequency_governor | not visible, VM | `env.json` |'
"$REPORT" check "$OUT" "$RAW"
echo "PASS: VM: report check passes with null frequency_governor"

# Incomplete VM env.json (e.g. git.dirty=true): VM label still present, and check MUST exit non-zero
python3 - "$RAW/env.json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d["git"]["dirty"] = True
p.write_text(json.dumps(d))
PY
build
contains "VM: incomplete env.json still keeps VM banner" "# Final measurement report (VM)"
contains "VM: incomplete env.json still labels verdicts VM" "| INCONCLUSIVE (VM) |"
reject "VM: report check exits nonzero when environment was rejected" "$OUT" "campaign environment rejected"

# Bare metal: null frequency_governor stays required AND check exits non-zero
reset_raw
python3 - "$RAW/env.json" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d["cpu"]["frequency_governor"] = None
p.write_text(json.dumps(d))
PY
build
contains "Bare metal: null frequency_governor still rejected" "missing or invalid machine metadata cpu.frequency_governor"
reject "Bare metal: report check exits nonzero when frequency_governor is null" "$OUT" "campaign environment rejected"

# H5 with preparation: "none" on both systems of every pair is accepted with a limitation note;
# mismatched preparation is rejected, and non-H5 comparisons still require drive preparation.
reset_raw
for path in "$RAW"/*-h5-ycsb-*/summary.json; do
    sed -i 's/"preparation": "both"/"preparation": "none"/' "$path"
done
build
contains "H5 preparation=none accepted with limitation next to verdict" \
    "| H5 | >= 3 times | 3 | 3 .. 3 | 3 | 3 | MET | emberkv shards=1; drive not wiped; same mounted file system for both |"
contains "H5 workload row records mounted-fs limitation" \
    "| A | 3 | 2 | 2 .. 2 | 1 | drive not wiped; same mounted file system for both |"
"$REPORT" check "$OUT" "$RAW"
echo "PASS: H5 preparation=none passes report check"

set_h5_runs A 90,95,115 100,90,110
build
contains "H5 preparation=none still reports RocksDB win in losses" "RocksDB was faster on workload A."

reset_raw
sed -i 's/"preparation": "both"/"preparation": "none"/' "$RAW/emberkv-h5-ycsb-a/summary.json"
build
contains "H5 mismatched preparation within workload rejected" "drive preparation differs within H5 workload"

reset_raw
sed -i 's/"preparation": "both"/"preparation": "none"/' \
    "$RAW/emberkv-h5-ycsb-a/summary.json" "$RAW/rocksdb-h5-ycsb-a/summary.json"
build
contains "H5 mismatched preparation across workloads rejected" "drive preparation differs across workloads"

reset_raw
h5_series="$RAW/rocksdb-h5-ycsb-a"
printf 'oom_kill 1\n' >"$h5_series/run-2-memory-events.txt"
build
contains "H5 rejects cgroup kills without a fixed warm-up marker" "H5 successful attempt lacks clean cgroup memory evidence"
rm -- "$h5_series/run-2-memory-events.txt"
printf 'FAILED (OOM kill)\n' >"$h5_series/run-2-status.txt"
build
contains "H5 rejects failed status files without a fixed warm-up marker" "H5 run-2-status.txt records FAILED (OOM kill)"
rm -- "$h5_series/run-2-status.txt"
for extra in '{"run_statuses":["OK","FAILED (OOM kill)","OK"]}' \
             '{"prior_failures":[{"run":2,"attempt":1,"status":"FAILED (OOM kill)"}]}' \
             '{"attempts":4}' '{"attempt_counts":[1,2,1]}'; do
    cp -- "$h5_series/summary.json" "$TMP/h5-summary.json"
    python3 -I - "$h5_series/summary.json" "$extra" <<'PY'
import json
from pathlib import Path
import sys

path = Path(sys.argv[1])
path.write_text(json.dumps(dict(json.loads(path.read_text()), **json.loads(sys.argv[2]))))
PY
    build
    contains "H5 rejects inconsistent legacy summary field $extra" "H5 attempt history disagrees with summary"
    mv -- "$TMP/h5-summary.json" "$h5_series/summary.json"
done
printf 'workload\trun\tsystem\tstatus\nA\t2\trocksdb\tFAILED (OOM kill)\n' >"$RAW/run-order.tsv"
build
contains "H5 rejects a failure in a legacy run-order log" "run-order.tsv records FAILED (OOM kill)"

reset_raw
python3 -I - "$RAW" <<'PY'
import json
from pathlib import Path
from shutil import copyfile
import sys

root = Path(sys.argv[1])
timing = dict(conns=64, seed=7, seconds=60, fixed_warmup_seconds=5, sample_seconds=5)
order = ["workload\trun\tattempt\tsystem\tstatus\n"]

def samples(count):
    return dict(windows=count, min_ops_per_s=0 if count > 1 else 250, max_ops_per_s=250,
                **{f"window_{n}_ops_per_s": 250 if n % 2 else 0 for n in range(1, count + 1)})

for series in root.glob("*-h5-ycsb-*"):
    ember = series.name.startswith("emberkv-")
    config_path = series / "config.json"
    config = json.loads(config_path.read_text())
    config.update(timing, cpu_list="0-3", pipeline=1)
    config_path.write_text(json.dumps(config))
    summary_path = series / "summary.json"
    summary = json.loads(summary_path.read_text())
    del summary["stable_window_count"]
    summary.update(warmup_mode="fixed", preparation="none", cgroup_mode="systemd",
                   warmup_windows=[1] * 3, run_statuses=["OK"] * 3, attempts=3,
                   attempt_counts=[1] * 3, prior_failures=[])
    summary_path.write_text(json.dumps(summary))
    for index in range(1, 4):
        base = series / f"run-{index}"
        attempt = Path(f"{base}-attempt-1")
        attempt.mkdir()
        order.append(f"{series.name[-1].upper()}\t{index}\t1\t{series.name.split('-')[0]}\tOK\n")
        Path(f"{base}-status.txt").write_text("OK\n")
        metrics = Path(f"{base}-metrics")
        _, rate, written = metrics.read_text().split()
        metrics.write_text(f"1 {rate} {written}\n")
        Path(f"{base}-memory-events.txt").write_text("oom_kill 0\n")
        Path(f"{base}-memory-peak.txt").write_text("memory_peak_bytes=1024\n")
        warm = dict(samples(1), elapsed_s=5)
        measure = samples(12)
        if ember:
            report = series / f"emberkv-report-run-{index}.txt"
            text = report.read_text().split("[warmup]")[0]
            text = text.replace("warmup_seconds=5\n", "warmup_seconds=0\n" + "".join(
                f"{key}={value}\n" for key, value in timing.items() if key != "seconds"))
            for label, values in (("warmup", warm), ("measurement_windows", measure)):
                text += f"[{label}]\n" + "".join(f"{key}={value}\n" for key, value in values.items())
            report.unlink()
            Path(f"{base}-emberkv-report.txt").write_text(text)
        else:
            Path(f"{base}-h5-config.json").write_text(json.dumps(dict(config, sync=True)))
            with Path(f"{base}-measure.log").open("a") as log:
                print("miss_durable=0\nerr_full=0\nerr_corrupt=0\nlatency_over_100s=0\nhit_durable=1000", file=log)
                for label, values in (("warmup", warm), ("measure", measure)):
                    for key, value in values.items():
                        print(f"{label}_{key}={value}", file=log)
        for path in series.glob(f"{base.name}-*"):
            if path.is_file():
                copyfile(path, attempt / path.name)
(root / "run-order.tsv").write_text("".join(order))
PY
build
contains "H5 accepts fixed warm-up and oscillating measurement" "| H5 | >= 3 times | 3 | 3 .. 3 | 3 | 3 | MET |"
contains "H5 reports attempts for a clean campaign" "3 attempts (1, 1, 1 per run), 0 earlier failures"
h5_series="$RAW/rocksdb-h5-ycsb-b"
sed -i 's/^measure_max_ops_per_s=250$/measure_max_ops_per_s=200/' \
    "$h5_series/run-2-measure.log" "$h5_series/run-2-attempt-1/run-2-measure.log"
build
contains "H5 rejects inconsistent sample bounds" "H5 throughput sample bounds disagree"
sed -i 's/^measure_max_ops_per_s=200$/measure_max_ops_per_s=250/' \
    "$h5_series/run-2-measure.log" "$h5_series/run-2-attempt-1/run-2-measure.log"
printf 'oom_kill 1\n' >"$h5_series/run-2-attempt-1/run-2-memory-events.txt"
build
contains "H5 rejects cgroup kills hidden in the archive" "H5 successful attempt lacks clean cgroup memory evidence"
printf 'oom_kill 0\n' >"$h5_series/run-2-attempt-1/run-2-memory-events.txt"
printf '\n' >>"$h5_series/run-2-measure.log"
build
contains "H5 rejects a substituted root log" "latest H5 attempt disagrees with archive"
cp -- "$h5_series/run-2-attempt-1/run-2-measure.log" "$h5_series/run-2-measure.log"

cp -- "$RAW/run-order.tsv" "$TMP/h5-run-order.tsv"
sed -i $'s/^B\t2\t1\trocksdb\tOK$/B\t2\t1\trocksdb\tFAILED (OOM kill)/' "$RAW/run-order.tsv"
build
contains "H5 rejects a failure in run-order.tsv" "run-order.tsv records FAILED (OOM kill)"
contains "H5 withholds the workload ratio on a run-order failure" "| B | 3 | Unavailable | Unavailable |"
sed '$d' "$TMP/h5-run-order.tsv" >"$RAW/run-order.tsv"
build
contains "H5 rejects missing run-order entries" "run-order.tsv disagrees with H5 attempt history"
cp -- "$TMP/h5-run-order.tsv" "$RAW/run-order.tsv"
tail -n 1 "$TMP/h5-run-order.tsv" >>"$RAW/run-order.tsv"
build
contains "H5 rejects duplicate run-order entries" "duplicate field"
rm -- "$RAW/run-order.tsv"
build
contains "H5 requires run-order.tsv for fixed mounted campaigns" "missing run-order.tsv"
cp -- "$TMP/h5-run-order.tsv" "$RAW/run-order.tsv"

for system in emberkv rocksdb; do
    h5_series="$RAW/$system-h5-ycsb-b"
    cp -r -- "$h5_series/run-2-attempt-1" "$h5_series/run-2-attempt-2"
    sed -i 's/"attempt_counts": \[1, 1, 1\]/"attempt_counts": [1, 2, 1]/; s/"attempts": 3/"attempts": 4/' \
        "$h5_series/summary.json"
    printf 'B\t2\t2\t%s\tOK\n' "$system" >>"$RAW/run-order.tsv"
done
build
contains "H5 rejects a discarded successful pair" "Repeated H5 attempts"

# --- T-9.10 regressions (F3, F5) ---

# F3: trace summary without speed= is refused (no default to 60); speed=120 with
# behind_s=60.0 exceeds 5% lag and is rejected, whereas speed=60 passes.
reset_raw
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
d = raw / name
d.mkdir(parents=True, exist_ok=True)
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
(d / "summary.json").write_text(json.dumps({
    "schema_version": 1, "name": "emberkv-trace", "status": "ok", "error": None,
    "preparation": "both", "drive": "nvme0n1", "cgroup_mode": "dir",
    "mem_limit_bytes": 2147483648, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(100), "bytes_written": stats(512),
}))
for i in range(1, 4):
    (d / f"run-{i}-env.json").write_text(json.dumps(env))
    (d / f"run-{i}-metrics").write_text("3 100 512\n")
    (d / f"run-{i}-measure.log").write_text("ops_per_s=100\n")
    (d / f"run-{i}-trace-summary.txt").write_text(
        "total=100\nsent=100\nskipped=0\nskipped_pct=0.00\nerr_full=0\nreplayed_s=86400\nbehind_s=60.0\n")
PY
build
contains "F3: trace summary without speed is refused" "trace summary missing speed"
for i in 1 2 3; do
    printf 'speed=120\n' >>"$RAW/emberkv-trace/run-$i-trace-summary.txt"
done
build
contains "F3: speed=120 with behind_s=60.0 exceeds 5% lag and is rejected" "trace replay fell behind the server clock"
for i in 1 2 3; do
    sed -i 's/^speed=120$/speed=60/' "$RAW/emberkv-trace/run-$i-trace-summary.txt"
done
build
contains "F3: speed=60 with behind_s=60.0 passes" "| emberkv-trace | 3 | 100 (100 .. 100) |"

# F5: H6 rejects elapsed_s < 10, ops < 1000, and open-loop rate > 2% off target.
reset_raw
sed -i 's/^ops=1000$/ops=450/; s/^elapsed_s=20.000000$/elapsed_s=9.000000/' "$RAW/h6/put-half-run-1.txt"
build
contains "F5: H6 elapsed_s < 10 rejected" "H6 PUT completed too few operations"
reset_raw
sed -i 's/^ops=2000$/ops=900/; s/^elapsed_s=20.000000$/elapsed_s=9.000000/' "$RAW/h6/put-c1-run-1.txt"
build
contains "F5: H6 c1 ops < 1000 rejected" "| H6 | <= 2 times | Unavailable | Unavailable | 3 | Unavailable | INCONCLUSIVE |"
reset_raw
sed -i 's/^ops=2000$/ops=1000/; s/^elapsed_s=20.000000$/elapsed_s=9.500000/; s/^ops_per_s=100$/ops_per_s=105.26/' "$RAW/h6/put-c1-run-1.txt"
build
contains "F5: H6 elapsed_s=9.5 with ops=1000 rejected" "H6 PUT measured duration too short"
reset_raw
sed -i 's/^ops=1000$/ops=1022/; s/^ops_per_s=50$/ops_per_s=51.1/' "$RAW/h6/put-half-run-1.txt"
build
contains "F5: H6 open-loop achieved rate > 2% off target rejected" "H6 open-loop achieved rate differs from requested rate by more than 2%"
reset_raw
sed -i 's/^ops=1000$/ops=1020/; s/^ops_per_s=50$/ops_per_s=51/' "$RAW/h6/put-half-run-1.txt"
build
contains "F5: H6 open-loop achieved rate at exact 2% boundary passes" "| H6 | <= 2 times | 2 | 2 .. 2 | 3 | 2 | MET |"

reset_raw
reset_raw
python3 - "$RAW" <<'PY'
import json, sys
from pathlib import Path
raw = Path(sys.argv[1])
env = json.loads((raw / "env.json").read_text())
name = "emberkv-trace"
d = raw / name
d.mkdir(parents=True, exist_ok=True)
def stats(v):
    return {"runs": [v]*3, "median": v, "min": v, "max": v, "range": 0}
(d / "summary.json").write_text(json.dumps({
    "schema_version": 1, "name": name, "status": "ok", "error": None, "preparation": "none",
    "drive": "nvme0n1", "cgroup_mode": "dir", "mem_limit_bytes": 2147483648, "runs_requested": 3,
    "stable_window_count": 3, "warmup_windows": [3, 3, 3],
    "ops_per_s": stats(100), "bytes_written": stats(512),
}))
for i in range(1, 4):
    (d / f"run-{i}-env.json").write_text(json.dumps(env))
    (d / f"run-{i}-metrics").write_text("3 100 512\n")
    (d / f"run-{i}-measure.log").write_text("ops_per_s=100\n")
    (d / f"run-{i}-trace-summary.txt").write_text(
        "total=100\nsent=100\nskipped=0\nskipped_pct=0.00\nerr_full=0\nreplayed_s=86400\nbehind_s=0\n")
PY
build
contains "Non-H5 preparation=none still rejected" "producer omitted drive preparation"

reset_raw
sed -i 's/keys=74626865/keys=74626864/' "$RAW/h8/run-1.log"
build
contains "H8 rejects an 80 GB label with a mismatched key count" "recovery key count does not match 80 decimal GB"

reset_raw
printf 'commit=%040d\nserver=%064d\nbench=%064d\n' 0 1 2 >"$RAW/emberkv-build.txt"
build
contains "report rejects a mismatched build receipt" "build receipt commit differs from campaign environment"

reset_raw
python3 - "$RAW" <<'PY_REPORT'
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
timing = dict(conns=64, seconds=60, seed=1, warmup_seconds=5, warmup_max_seconds=1200)
for system in ("emberkv", "rocksdb"):
    d = root / f"{system}-h5-ycsb-a"
    path = d / "config.json"
    cfg = json.loads(path.read_text())
    path.write_text(json.dumps({**cfg, **timing, "cpu_list": "0-7", "pipeline": 1}))
    for i in range(1, 4):
        if system == "emberkv":
            p = d / f"emberkv-report-run-{i}.txt"
            p.write_text(p.read_text().replace("[params]\n", "[params]\nconns=64\nseed=1\nwarmup_max_seconds=1200\n"))
        else:
            (d / f"run-{i}-h5-config.json").write_text(json.dumps({
                **timing, "conns": 32 if i == 2 else 64, "sync": True, "durability": cfg["durability"]
            }))
PY_REPORT
build
contains "H5 rejects a RocksDB repetition with different concurrency" "H5 RocksDB run 2 conns disagrees with campaign"

# A rehearsal campaign is never a result.
reset_raw
printf 'KEYS=1\nrehearsal=1\n' >"$RAW/params.txt"
if "$REPORT" build "$RAW" >"$OUT" 2>&1; then
    echo "FAIL: report accepted a rehearsal" >&2
    exit 1
fi
contains "report refuses a rehearsal=1 campaign" "not a result"

reset_raw
mkdir -p "$RAW/runs/cell/redis/run-1"
printf '[result]\nops_per_s=100\n[rehearsal]\nrehearsal=1\n' >"$RAW/runs/cell/redis/run-1/report.txt"
if "$REPORT" build "$RAW" >"$OUT" 2>&1; then
    echo "FAIL: report accepted a rehearsal report.txt" >&2
    exit 1
fi
contains "report refuses a rehearsal report.txt without params.txt" "not a result"

reset_raw
printf '{"schema_version": 1, "rehearsal": true}\n' >"$RAW/env.json"
if "$REPORT" build "$RAW" >"$OUT" 2>&1; then
    echo "FAIL: report accepted a rehearsal env.json" >&2
    exit 1
fi
contains "report refuses a rehearsal env.json without params.txt" "not a result"

# T-9.17: multi-shard H5 and CPU-time reporting (ops per CPU second) in all tables.
reset_raw
python3 -I - "$RAW" <<'PY_T917'
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
for workload, ember_rate in zip("abc", (200, 300, 450)):
    edir = root / f"emberkv-h5-ycsb-{workload}"
    rdir = root / f"rocksdb-h5-ycsb-{workload}"
    ecfg = json.loads((edir / "config.json").read_text())
    ecfg["shards"] = 8
    (edir / "config.json").write_text(json.dumps(ecfg))
    esum = json.loads((edir / "summary.json").read_text())
    esum["shards"] = 8
    esum["cpu_s"] = {"runs": [12.0, 12.0, 12.0], "median": 12.0, "min": 12.0, "max": 12.0, "range": 0.0}
    e_cpu_rate = ember_rate * 5
    esum["ops_per_cpu_s"] = {"runs": [e_cpu_rate] * 3, "median": e_cpu_rate, "min": e_cpu_rate, "max": e_cpu_rate, "range": 0}
    (edir / "summary.json").write_text(json.dumps(esum))
    rsum = json.loads((rdir / "summary.json").read_text())
    rsum["cpu_s"] = {"runs": [30.0, 30.0, 30.0], "median": 30.0, "min": 30.0, "max": 30.0, "range": 0.0}
    rsum["ops_per_cpu_s"] = {"runs": [200, 200, 200], "median": 200, "min": 200, "max": 200, "range": 0}
    (rdir / "summary.json").write_text(json.dumps(rsum))
    for i in range(1, 4):
        p = edir / f"emberkv-report-run-{i}.txt"
        txt = p.read_text().replace("shards=1\n", "shards=8\n")
        ops = ember_rate * 60
        base, extra = divmod(ops, 8)
        per_shard = "[per_shard]\n" + "".join(
            f"shard_{s}_ops={base + (1 if s < extra else 0)}\nshard_{s}_ops_per_s={(base + (1 if s < extra else 0)) // 60}\n"
            for s in range(8)
        )
        txt = txt.replace(
            "latency_over_100s=0\n",
            f"latency_over_100s=0\ncpu_user_s=8.000000\ncpu_sys_s=4.000000\ncpu_s=12.000000\nops_per_cpu_s={e_cpu_rate}\n",
        ).replace("[warmup]\n", per_shard + "[warmup]\n")
        p.write_text(txt)
        rp = rdir / f"run-{i}-measure.log"
        rp.write_text(rp.read_text() + "cpu_user_s=20.000000\ncpu_sys_s=10.000000\ncpu_s=30.000000\nops_per_cpu_s=200\n")
PY_T917
build
contains "T-9.17: H5 hypothesis row shows shard count" "| H5 | >= 3 times | 3 | 3 .. 3 | 3 | 3 | MET | emberkv shards=8 |"
contains "T-9.17: H5 workload A row shows shard count" "| A | 3 | 2 | 2 .. 2 | 8 | Complete |"
contains "T-9.17: H5 workload C row shows shard count" "| C | 3 | 4.5 | 4.5 .. 4.5 | 8 | Complete |"
contains "T-9.17: comparison row shows emberkv shards and ops/CPU-s" \
    "| emberkv-h5-ycsb-a | 3 | 200 (200 .. 200) | 12 (12 .. 12) | 512 (512 .. 512) | Unavailable | Unavailable | 1024 | 8 | 1000 (1000 .. 1000) |"
contains "T-9.17: comparison row shows RocksDB na shards and ops/CPU-s" \
    "| rocksdb-h5-ycsb-a | 3 | 100 (100 .. 100) | 12 (12 .. 12) | 512 (512 .. 512) | Unavailable | Unavailable | 1024 | na | 200 (200 .. 200) |"
"$REPORT" check "$OUT" "$RAW"

# Mismatched shard count across workloads is rejected.
sed -i 's/shards=8/shards=4/g; s/"shards": 8/"shards": 4/g' \
    "$RAW/emberkv-h5-ycsb-a/config.json" "$RAW/emberkv-h5-ycsb-a/summary.json"
python3 -I - "$RAW/emberkv-h5-ycsb-a" <<'PY_S4'
from pathlib import Path
import sys
d = Path(sys.argv[1])
for i in range(1, 4):
    p = d / f"emberkv-report-run-{i}.txt"
    head, _, tail = p.read_text().partition("[per_shard]\n")
    _, _, rest = tail.partition("[warmup]\n")
    per_shard = "[per_shard]\n" + "".join(
        f"shard_{s}_ops=3000\nshard_{s}_ops_per_s=50\n" for s in range(4)
    )
    p.write_text(head.replace("shards=8\n", "shards=4\n") + per_shard + "[warmup]\n" + rest)
PY_S4
build
contains "T-9.17: mismatched shards across workloads rejected" "emberkv shard count differs across workloads"

# Mismatched shard count between config.json and report is rejected.
reset_raw
sed -i 's/"transport": "embedded"/"transport": "embedded", "shards": 4/' "$RAW/emberkv-h5-ycsb-a/config.json"
build
contains "T-9.17: shard mismatch between config and report rejected" "shard count disagrees across evidence files"

# Invalid CPU time sum is rejected.
reset_raw
printf 'cpu_user_s=10.000000\ncpu_sys_s=5.000000\ncpu_s=20.000000\nops_per_cpu_s=300\n' \
    >>"$RAW/rocksdb-h5-ycsb-a/run-1-measure.log"
build
contains "T-9.17: mismatched cpu_user_s + cpu_sys_s != cpu_s rejected" \
    "cpu_s disagrees with cpu_user_s + cpu_sys_s"

# Missing shards in legacy fixture is surfaced explicitly, never hidden.
reset_raw
sed -i '/^shards=1$/d' "$RAW"/emberkv-h5-ycsb-*/emberkv-report-run-*.txt
build
contains "T-9.17: missing shards shown as unknown in H5 row" "| H5 | >= 3 times | 3 | 3 .. 3 | 3 | 3 | MET | emberkv shards=unknown |"
contains "T-9.17: missing shards shown as Unavailable in workload row" "| A | 3 | 2 | 2 .. 2 | Unavailable | Complete |"

# T-9.18 review fixes on T-9.17 runner/report:
# 1. Partial CPU summary (cpu_s without ops_per_cpu_s) is rejected.
reset_raw
python3 -I - "$RAW/rocksdb-h5-ycsb-a/summary.json" <<'PY_PARTIAL'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d["cpu_s"] = {"runs": [10.0, 10.0, 10.0], "median": 10.0, "min": 10.0, "max": 10.0, "range": 0.0}
p.write_text(json.dumps(d))
PY_PARTIAL
build
contains "T-9.18/T-9.17: partial cpu_s without ops_per_cpu_s rejected" \
    "summary has partial CPU time fields"

# 2. Unexpected shards on a non-emberkv (RocksDB) configuration is rejected.
reset_raw
python3 -I - "$RAW/rocksdb-h5-ycsb-a/summary.json" <<'PY_RSHARD'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
d = json.loads(p.read_text())
d["shards"] = 4
p.write_text(json.dumps(d))
PY_RSHARD
build
contains "T-9.18/T-9.17: unexpected shards on non-emberkv rejected" \
    "unexpected shards field on non-emberkv configuration"

# 3. Invalid shard_0_ops_per_s in [per_shard] is rejected.
reset_raw
python3 -I - "$RAW/emberkv-h5-ycsb-a" <<'PY_BADSHARD'
import json, sys
from pathlib import Path
d = Path(sys.argv[1])
ecfg = json.loads((d / "config.json").read_text())
ecfg["shards"] = 2
(d / "config.json").write_text(json.dumps(ecfg))
esum = json.loads((d / "summary.json").read_text())
esum["shards"] = 2
(d / "summary.json").write_text(json.dumps(esum))
for i in range(1, 4):
    p = d / f"emberkv-report-run-{i}.txt"
    txt = p.read_text().replace("shards=1\n", "shards=2\n")
    bad = "bogus" if i == 1 else "100"
    per_shard = f"[per_shard]\nshard_0_ops=6000\nshard_0_ops_per_s={bad}\nshard_1_ops=6000\nshard_1_ops_per_s=100\n"
    p.write_text(txt.replace("[warmup]\n", per_shard + "[warmup]\n"))
PY_BADSHARD
build
contains "T-9.18/T-9.17: invalid shard_0_ops_per_s rejected" \
    "shard_0_ops_per_s"

# 4. Legacy comparison row without ops_per_cpu_s does not report Missing ops_per_cpu_s.
reset_raw
build
if grep -Fq "Missing ops_per_cpu_s" "$OUT"; then
    echo "FAIL: legacy comparison row should not say Missing ops_per_cpu_s" >&2
    exit 1
fi
echo "PASS: T-9.18/T-9.17: legacy comparison row omits Missing ops_per_cpu_s"

echo "REPORT SCRIPT TESTS OK"

#!/usr/bin/env bash
# Exercise the mounted-filesystem campaign with no device writes, cgroups, or servers.
set -euo pipefail

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)"
runner="$repo/scripts/bench-h5.sh"
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
bin="$tmp/bin"
work="$tmp/work space"
proc="$tmp/proc"
sys="$tmp/sys"
disk="$sys/block/fakessd"
mkdir -p -- "$bin" "$work/.h5.preexisting" "$proc" "$disk/fakessd1" "$disk/device" \
    "$disk/queue" "$sys/dev/block" "$sys/fs/cgroup/test"
ln -s -- "$disk/fakessd1" "$sys/dev/block/253:1"
echo 1 >"$disk/fakessd1/partition"
echo 0 >"$disk/queue/rotational"
echo '0 0 0 0 0 0 0' >"$disk/stat"
echo '0::/test' >"$proc/self-cgroup"
mkdir "$proc/self"
ln -s -- "$proc/self-cgroup" "$proc/self/cgroup"
echo 1024 >"$sys/fs/cgroup/test/memory.peak"
printf 'oom 0\noom_kill 0\n' >"$sys/fs/cgroup/test/memory.events"
echo 'test SSD' >"$disk/device/model"
echo 'test FW' >"$disk/device/rev"
echo preserve >"$work/.h5.preexisting/data"

export PATH="$bin:$PATH" BENCH_PROC_ROOT="$proc" BENCH_SYS_ROOT="$sys"
export H5_TEST_LOG="$tmp/commands" H5_TEST_CAP=1073741824 H5_TEST_NOFILE="$(ulimit -Hn)"
unset LD_PRELOAD

cat >"$bin/findmnt" <<'FAKE'
#!/usr/bin/env bash
case "${*: -1}" in
    MAJ:MIN) echo '253:1' ;;
    SOURCE,FSTYPE,OPTIONS) echo '253:1 ext4 rw,noatime' ;;
    *) exit 2 ;;
esac
FAKE
cat >"$bin/systemd-run" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == --user && $2 == --scope && $3 == --quiet &&
   $4 == -p && $5 == "MemoryMax=$H5_TEST_CAP" &&
   $6 == -p && $7 == MemorySwapMax=0 && $8 == -p && $9 == OOMPolicy=continue && ${10} == -- ]]
[[ $(ulimit -Sn) == "$H5_TEST_NOFILE" ]]
shift 10
printf 'oom 0\noom_kill 0\n' >"$BENCH_SYS_ROOT/fs/cgroup/test/memory.events"
printf 'scope %s\n' "${1##*/}" >>"$H5_TEST_LOG"
exec "$@"
FAKE
cat >"$bin/bench-fake" <<'FAKE'
#!/usr/bin/env python3
import json
import os
from pathlib import Path
import resource
import signal
import sys

binary = Path(sys.argv[0]).name
assert os.environ.get("LD_PRELOAD") == (os.environ["H5_TEST_ALLOCATOR"] if binary == "rocks-driver" else None)
soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
assert soft == hard and (soft >= 65536 or soft == resource.RLIM_INFINITY)
command, *args = sys.argv[1:]
if command == "--version":
    print("v11.14.0")
    sys.exit()
flags = {}
i = 0
while i < len(args):
    option = args[i]
    if option in {"--embedded", "--no-prefill"}:
        flags[option] = True
        i += 1
    else:
        flags[option] = args[i + 1]
        i += 2
db = Path(flags["--dir"])
with open(os.environ["H5_TEST_LOG"], "a") as log:
    log.write(json.dumps([binary, command, flags]) + "\n")
if binary == "ember-format":
    assert command == "format" and flags["--shards"] == "1"
    db.mkdir()
    sys.exit()
if command == "load":
    db.mkdir()
    (db / "loaded").touch()
    sys.exit()
if "--ops" in flags:
    assert db.is_dir() and flags["--zipf"] == "0"
    (db / "loaded").touch()
    sys.exit()
assert (db / "loaded").exists()
profile = flags["--workload"]
if not os.getenv("H5_RETRY") and binary == "rocks-driver" and flags["--run-index"] == "2":
    events = Path(os.environ["BENCH_SYS_ROOT"]) / "fs/cgroup/test/memory.events"
    if profile == "A":
        events.write_text("oom 1\noom_kill 0\n")
        sys.exit(17)
    if profile == "C":
        parent = os.getppid()
        events.write_text("oom 1\noom_kill 1\n")
        os.kill(parent, signal.SIGKILL)
        os.kill(os.getpid(), signal.SIGKILL)
record = {field: int(flags["--" + field.replace("_", "-")]) for field in ("keys", "key_size", "value_size")}
params = dict(workload=profile, transport="embedded", zipf=flags["--zipf"], **record)
for name in ("seconds", "conns", "seed", "fixed_warmup_seconds"):
    params[name] = flags["--" + name.replace("_", "-")]
params["sample_seconds"] = 5
def samples(count):
    # Large swings and empty windows are valid H5 evidence.
    return dict(windows=count, min_ops_per_s=0, max_ops_per_s=200,
                **{f"window_{i}_ops_per_s": 200 if i % 2 else 0 for i in range(1, count + 1)})

warmup = dict(samples(60), elapsed_s=300)
measure = samples(24)
result = dict(ops=12000, elapsed_s=120, ops_per_s=100, p99_us=40, hit_durable=1000,
              miss_durable=0, err_full=0, err_corrupt=0, latency_over_100s=0, measure_device_bytes_written=1024)
if binary == "ember-bench":
    assert "--no-prefill" in flags and flags["--class"] == "durable"
    report = Path(flags["--out"])
    if not os.getenv("H5_RETRY") and profile == "B" and "run-3-" in report.name:
        result.update(ops=1200, elapsed_s=12)
    params.update(command="ycsb", durable_pct=100, dir=str(db), get_pct={"A": 50, "B": 95, "C": 100}[profile])
    with report.open("w") as out:
        for section, fields in (("params", params), ("result", result), ("warmup", warmup), ("measurement_windows", measure)):
            print(f"[{section}]", file=out)
            for key, value in fields.items():
                print(f"{key}={value}", file=out)
else:
    params.update(durability="fsync-before-ack", sync=True)
    out = Path(flags["--out-dir"]) / ("run-" + flags["--run-index"] + "-h5-config.json")
    out.write_text(json.dumps(params))
    result.update({f"warmup_{key}": value for key, value in warmup.items()})
    result.update({f"measure_{key}": value for key, value in measure.items()})
for key, value in result.items():
    print(f"{key}={value}")
FAKE
chmod +x "$bin/findmnt" "$bin/systemd-run" "$bin/bench-fake"
for binary in ember-format ember-bench rocks-driver; do
    ln -s -- "$bin/bench-fake" "$bin/$binary"
done
export H5_TEST_ALLOCATOR="$tmp/allocator.so"
# Use the C library already loaded by Python as a harmless preload fixture.
libc=$(python3 -I -c 'print(next(line.split()[-1] for line in open("/proc/self/maps") if "/libc.so." in line))')
cp -- "$libc" "$H5_TEST_ALLOCATOR"

bash "$repo/scripts/bench-build.sh" fingerprint "$bin/ember-format" "$bin/ember-bench" >"$bin/emberkv-build.txt"

"$runner" --out "$tmp/plan output" --work-dir "$tmp/plan work" >"$tmp/plan"
[[ ! -e "$tmp/plan output" && ! -e "$tmp/plan work" && ! -e $H5_TEST_LOG ]]
[[ $(awk '/^YCSB / { n++ } END { print n }' "$tmp/plan") == 18 ]]
[[ $(grep -c -- '--fixed-warmup-seconds 300' "$tmp/plan") == 18 ]]
[[ $(grep -c -- '--seconds 120' "$tmp/plan") == 18 ]]

rc=0
(ulimit -Sn 1024 && ulimit -Hn 1024 && "$runner" run --out "$tmp/low-fd" --work-dir "$work") \
    >"$tmp/low-fd.log" 2>&1 || rc=$?
[[ $rc == 2 && ! -e "$tmp/low-fd" ]]
grep -q 'hard nofile limit 1024 is below 65536' "$tmp/low-fd.log"

rc=0
(ulimit -Sn 1024 && "$runner" run --out "$tmp/results" --work-dir "$work" --mem-limit 1G --headroom-mib 128 \
    --ember-format "$bin/ember-format" --ember-bench "$bin/ember-bench" \
    --rocksdb-driver "$bin/rocks-driver" --rocksdb-malloc "$H5_TEST_ALLOCATOR") >"$tmp/run" 2>&1 || rc=$?
if [[ $rc != 1 ]]; then
    cat "$tmp/run" >&2
    echo "expected a failed campaign (1), got $rc" >&2
    exit 1
fi
python3 -I - "$tmp" <<'PY'
import csv
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
out = root / "results"
with (out / "run-order.tsv").open() as trace:
    rows = list(csv.DictReader(trace, delimiter="\t"))
assert len(rows) == 18
for pair in range(9):
    first, second = rows[pair * 2:pair * 2 + 2]
    expected = ("emberkv", "rocksdb") if pair % 2 == 0 else ("rocksdb", "emberkv")
    assert (first["system"], second["system"]) == expected
    assert first["workload"] == second["workload"] == "ABC"[pair % 3]
    assert first["run"] == second["run"] == str(pair // 3 + 1)
statuses = [r["status"] for r in rows if r["status"] != "OK"]
assert statuses == ["FAILED (exit 17)", "FAILED (OOM kill)", "FAILED (exit 1)"]
for row in rows:
    directory = out / f'{row["system"]}-h5-ycsb-{row["workload"].lower()}'
    base = directory / f'run-{row["run"]}'
    assert Path(f"{base}-memory-peak.txt").read_text() == "memory_peak_bytes=1024\n"
    events = dict(line.split() for line in Path(f"{base}-memory-events.txt").read_text().splitlines())
    assert int(events["oom_kill"]) == int(row["status"] == "FAILED (OOM kill)")
    if row["status"] == "OK":
        config = json.loads(Path(f"{base}-h5-config.json").read_text())
        assert int(config["fixed_warmup_seconds"]) == 300
        assert config.get("rocksdb_malloc") == (str(root / "allocator.so") if row["system"] == "rocksdb" else None)
commands = (root / "commands").read_text().splitlines()
calls = [json.loads(line) for line in commands if line.startswith("[")]
assert sum(line.startswith("scope ") for line in commands) == 18
measure = [flags for _, cmd, flags in calls if cmd == "run" or "--no-prefill" in flags]
assert len(measure) == 18
for flags in measure:
    assert flags["--keys"] == str(10 * 1073741824 // 1040)
    assert flags["--zipf"] == "0.99" and flags["--conns"] == "64"
    assert flags["--seed"] == str(0x00E4BE125EED)
    assert flags["--fixed-warmup-seconds"] == "300"
    assert flags["--seconds"] == "120"
    assert flags["--drive-stat"] == str(root / "sys/block/fakessd/stat")
rocks_calls = [flags for binary, cmd, flags in calls if binary == "rocks-driver" and cmd in {"load", "run"}]
assert len(rocks_calls) == 18
import os
expected_jobs = max(2, len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 2))
expected_sub = max(1, min(4, expected_jobs // 2))
for flags in rocks_calls:
    assert flags["--max-background-jobs"] == str(expected_jobs)
    assert flags["--max-subcompactions"] == str(expected_sub)
    assert flags["--block-size"] == "4096"
for path in out.glob("*/summary.json"):
    summary = json.loads(path.read_text())
    assert summary["preparation"] == "none"
    assert summary["mem_limit_bytes"] == 1073741824
    assert len(summary["run_statuses"]) == 3
    assert summary["attempts"] == 3 and summary["attempt_counts"] == [1, 1, 1]
    assert summary["prior_failures"] == []
    assert summary["warmup_mode"] == "fixed"
    if path.parent.name in {"rocksdb-h5-ycsb-a", "rocksdb-h5-ycsb-c", "emberkv-h5-ycsb-b"}:
        assert summary["status"] == "failed"
        assert summary["ops_per_s"]["median"] is None
        assert summary["ops_per_s"]["runs"].count(None) == 1
    else:
        assert summary["status"] == "ok"
        assert summary["ops_per_s"]["median"] == 100
        assert summary["bytes_written"]["median"] == 1024
        metrics = json.loads((path.parent / "config.json").read_text())
        assert 0 <= 10 * 1073741824 - metrics["data_bytes"] < 1040
assert [p.name for p in (root / "work space").iterdir()] == [".h5.preexisting"]
assert (root / "work space/.h5.preexisting/data").read_text() == "preserve\n"
PY
# A missing evidence file cannot abort the retry or turn the old attempt into a pass.
rm -- "$tmp/results/emberkv-h5-ycsb-a/run-2-attempt-1/run-2-memory-peak.txt"
# Retry both systems for each failed pair. The six completed pairs are skipped.
[[ -s "$tmp/results/emberkv-h5-ycsb-b/run-3-validate.log" ]]
H5_RETRY=1 "$runner" run --out "$tmp/results" --work-dir "$work" --mem-limit 1G --headroom-mib 128 \
    --ember-format "$bin/ember-format" --ember-bench "$bin/ember-bench" \
    --rocksdb-driver "$bin/rocks-driver" --rocksdb-malloc "$H5_TEST_ALLOCATOR" >"$tmp/retry" 2>&1
[[ $(grep -c 'pair already complete$' "$tmp/retry") == 6 ]]
[[ $(grep -c '^scope ' "$H5_TEST_LOG") == 24 ]]
[[ $(grep -l '"status": "ok"' "$tmp/results"/*/summary.json | wc -l) == 6 ]]
oom_dir="$tmp/results/rocksdb-h5-ycsb-c/run-2-attempt-1"
grep -qx 'FAILED (OOM kill)' "$oom_dir/run-2-status.txt"
grep -qx 'oom_kill 1' "$oom_dir/run-2-memory-events.txt"
grep -qx 'memory_peak_bytes=1024' "$oom_dir/run-2-memory-peak.txt"
python3 -I - "$tmp/results" <<'PYTHON'
import csv
import json
from pathlib import Path
import sys

out = Path(sys.argv[1])
with (out / "run-order.tsv").open() as trace:
    rows = list(csv.DictReader(trace, delimiter="\t"))
assert [r["attempt"] for r in rows] == ["1"] * 18 + ["2"] * 6
assert [(r["workload"], r["run"], r["system"]) for r in rows[18:]] == [
    ("A", "2", "rocksdb"), ("A", "2", "emberkv"),
    ("C", "2", "rocksdb"), ("C", "2", "emberkv"),
    ("B", "3", "rocksdb"), ("B", "3", "emberkv"),
]
artifacts = out / "emberkv-h5-ycsb-b/run-3-attempt-1"
assert "AssertionError" in (artifacts / "run-3-validate.log").read_text()
for suffix in ("format.log", "load.log", "measure.log", "env.json", "emberkv-report.txt", "status.txt"):
    assert (artifacts / f"run-3-{suffix}").is_file()
peer = out / "rocksdb-h5-ycsb-b/run-3-attempt-1"
assert (peer / "run-3-status.txt").read_text() == "OK\n"
assert (peer / "run-3-h5-config.json").is_file()
assert (out / "rocksdb-h5-ycsb-b/run-3-h5-config.json").resolve().parent.name == "run-3-attempt-2"
summary = json.loads((out / "rocksdb-h5-ycsb-c/summary.json").read_text())
assert summary["attempt_counts"] == [1, 2, 1] and summary["attempts"] == 4
assert summary["prior_failures"] == [dict(run=2, attempt=1, status="FAILED (OOM kill)")]
missing = json.loads((out / "emberkv-h5-ycsb-a/summary.json").read_text())
assert missing["prior_failures"] == [dict(run=2, attempt=1, status="FAILED (missing attempt evidence)")]
PYTHON
"$repo/scripts/report.sh" build "$tmp/results" >"$tmp/report.md"
grep -q '4 attempts (1, 2, 1 per run), 1 earlier failure' "$tmp/report.md"
grep -q 'run 2 attempt 1: FAILED (OOM kill)' "$tmp/report.md"
grep -q 'Earlier paired attempts failed' "$tmp/report.md"

# A worker in the root cgroup must exit before waiting for the collector.
printf '0::/\n' >"$proc/self-cgroup"
rc=0
H5_TEST_LOG="$tmp/root-cgroup-commands" timeout 60 "$runner" run \
    --out "$tmp/root-cgroup-results" --work-dir "$work" --mem-limit 1G --headroom-mib 128 \
    --ember-format "$bin/ember-format" --ember-bench "$bin/ember-bench" \
    --rocksdb-driver "$bin/rocks-driver" --rocksdb-malloc "$H5_TEST_ALLOCATOR" \
    >"$tmp/root-cgroup.log" 2>&1 || rc=$?
if [[ $rc != 1 ]]; then
    cat "$tmp/root-cgroup.log" >&2
    echo "expected a failed root-cgroup campaign (1), got $rc" >&2
    exit 1
fi
grep -q 'no non-root cgroup v2 scope' \
    "$tmp/root-cgroup-results/emberkv-h5-ycsb-a/run-1-scope.log"
[[ $(grep -c '^\[' "$tmp/root-cgroup-commands" || true) == 0 ]]
printf '0::/test\n' >"$proc/self-cgroup"

# Block-size sensitivity flag accepts 8192 and 16384 and rejects other sizes.
for bs in 8192 16384; do
    plan_bs="$("$runner" plan --out "$tmp/plan-bs" --work-dir "$tmp/work-bs" --block-size "$bs")"
    [[ $plan_bs == *"--block-size $bs"* ]]
done
if "$runner" plan --out "$tmp/plan-bs" --work-dir "$tmp/work-bs" --block-size 2048 >/dev/null 2>&1; then
    echo "expected invalid --block-size 2048 to fail" >&2
    exit 1
fi
# Overrides use the same fixed duration for both drivers.
plan_wm="$("$runner" plan --warmup-seconds 65 --seconds 125)"
[[ $(grep -c -- '--fixed-warmup-seconds 65' <<<"$plan_wm") == 18 ]]
[[ $(grep -c -- '--seconds 125' <<<"$plan_wm") == 18 ]]
if "$runner" plan --warmup-seconds 0 >/dev/null 2>&1; then
    echo "expected zero warm-up to fail" >&2
    exit 1
fi

# Run the C++ selftest against the vectors in crates/emberkv-bench/tests/h5_vectors.rs.
if command -v g++ >/dev/null 2>&1; then
    g++ -std=c++17 -O2 -Wall -Wextra -Werror -DH5_SELFTEST_ONLY -ffp-contract=off \
        -o "$tmp/h5_selftest" "$repo/bench/rocksdb/h5_driver.cc"
    python3 -I - "$tmp/h5_selftest" "$repo/crates/emberkv-bench/tests/h5_vectors.rs" <<'PY'
from pathlib import Path
import re
import subprocess
import sys

binary = sys.argv[1]
source = Path(sys.argv[2]).read_text(encoding="utf-8")
table = source.split("const VECTORS:", 1)[1]
blocks = re.findall(r"Vector\s*\{(.*?)\n    \},", table, re.S)
assert len(blocks) >= 3, f"expected at least 3 vectors, found {len(blocks)}"


def resolve_int(expr):
    expr = expr.strip()
    if expr == "SEED":
        return str(0x00E4BE125EED)
    if expr == "u64::MAX":
        return str((1 << 64) - 1)
    return expr.replace("_", "")


for index, block in enumerate(blocks, 1):
    def field(name):
        match = re.search(rf"\b{name}:\s*([^,\n]+),", block)
        assert match, f"vector {index}: missing {name}"
        return match[1].strip()

    expected_match = re.search(r'\bexpected:\s*"(.*?)",\s*$', block, re.S)
    assert expected_match, f"vector {index}: missing expected output"
    expected = expected_match[1]

    cmd = [
        binary, "selftest",
        "--seed", resolve_int(field("seed")),
        "--stream", resolve_int(field("stream")),
        "--draws", "8",
        "--keys", resolve_int(field("keys")),
        "--zipf", field("zipf"),
        "--key-id", resolve_int(field("key_id")),
        "--key-size", resolve_int(field("key_size")),
        "--value-size", resolve_int(field("value_size")),
    ]
    window = field("window")
    if window != "None":
        win_match = re.fullmatch(r"Some\(([^)]+)\)", window)
        assert win_match, f"vector {index}: unexpected window {window}"
        cmd.extend(["--window", resolve_int(win_match[1])])

    actual = subprocess.check_output(cmd, text=True)
    assert actual == expected, f"vector {index} mismatch:\n--- actual ---\n{actual}--- expected ---\n{expected}"
print(f"C++ selftest matched {len(blocks)} vectors from h5_vectors.rs")
PY
else
    echo "SKIP: g++ not found; skipping C++ h5_driver selftest against h5_vectors.rs"
fi

echo "bench-h5 tests passed"

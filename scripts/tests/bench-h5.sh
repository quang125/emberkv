#!/usr/bin/env bash
# Exercise the mounted-filesystem campaign with no device writes, cgroups, or servers.
set -euo pipefail

runner="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)/bench-h5.sh"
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
echo 'test SSD' >"$disk/device/model"
echo 'test FW' >"$disk/device/rev"
echo preserve >"$work/.h5.preexisting/data"

export PATH="$bin:$PATH" BENCH_PROC_ROOT="$proc" BENCH_SYS_ROOT="$sys"
export H5_TEST_LOG="$tmp/commands" H5_TEST_CAP=1073741824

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
   $6 == -p && $7 == MemorySwapMax=0 && $8 == -- ]]
shift 8
printf 'scope %s\n' "${1##*/}" >>"$H5_TEST_LOG"
exec "$@"
FAKE
cat >"$bin/bench-fake" <<'FAKE'
#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

binary = Path(sys.argv[0]).name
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
if binary == "rocks-driver" and profile == "A" and flags["--run-index"] == "2":
    sys.exit(17)
record = {field: int(flags["--" + field.replace("_", "-")]) for field in ("keys", "key_size", "value_size")}
params = dict(workload=profile, transport="embedded", zipf=flags["--zipf"], **record)
result = dict(ops=1200, elapsed_s=12, ops_per_s=100, p99_us=40, hit_durable=1000,
              miss_durable=0, err_full=0, err_corrupt=0, measure_device_bytes_written=1024)
if binary == "ember-bench":
    assert "--no-prefill" in flags and flags["--class"] == "durable"
    report = Path(flags["--out"])
    if profile == "B" and "run-3-" in report.name:
        result["miss_durable"] = 1
    params.update(command="ycsb", durable_pct=100, dir=str(db))
    with report.open("w") as out:
        for section, fields in (("params", params), ("result", result), ("warmup", dict(windows=3))):
            print(f"[{section}]", file=out)
            for key, value in fields.items():
                print(f"{key}={value}", file=out)
else:
    params.update(durability="fsync-before-ack")
    out = Path(flags["--out-dir"]) / ("run-" + flags["--run-index"] + "-h5-config.json")
    out.write_text(json.dumps(params))
    result["warmup_windows"] = 3
for key, value in result.items():
    print(f"{key}={value}")
FAKE
chmod +x "$bin/findmnt" "$bin/systemd-run" "$bin/bench-fake"
for binary in ember-format ember-bench rocks-driver; do
    ln -s -- "$bin/bench-fake" "$bin/$binary"
done

"$runner" --out "$tmp/plan output" --work-dir "$tmp/plan work" >"$tmp/plan"
[[ ! -e "$tmp/plan output" && ! -e "$tmp/plan work" && ! -e $H5_TEST_LOG ]]
[[ $(awk '/^YCSB / { n++ } END { print n }' "$tmp/plan") == 18 ]]

rc=0
"$runner" run --out "$tmp/results" --work-dir "$work" --mem-limit 1G --headroom-mib 128 \
    --ember-format "$bin/ember-format" --ember-bench "$bin/ember-bench" \
    --rocksdb-driver "$bin/rocks-driver" >"$tmp/run" 2>&1 || rc=$?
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
assert statuses == ["FAILED (exit 17)", "FAILED (exit 1)"]
commands = (root / "commands").read_text().splitlines()
calls = [json.loads(line) for line in commands if line.startswith("[")]
assert sum(line.startswith("scope ") for line in commands) == 18
measure = [flags for _, cmd, flags in calls if cmd == "run" or "--no-prefill" in flags]
assert len(measure) == 18
for flags in measure:
    assert flags["--keys"] == str(10 * 1073741824 // 1040)
    assert flags["--zipf"] == "0.99" and flags["--conns"] == "64"
    assert flags["--seed"] == str(0x00E4BE125EED)
    assert flags["--drive-stat"] == str(root / "sys/block/fakessd/stat")
for path in out.glob("*/summary.json"):
    summary = json.loads(path.read_text())
    assert summary["preparation"] == "none"
    assert summary["mem_limit_bytes"] == 1073741824
    assert len(summary["run_statuses"]) == 3
    if path.parent.name in {"rocksdb-h5-ycsb-a", "emberkv-h5-ycsb-b"}:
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
echo "bench-h5 tests passed"

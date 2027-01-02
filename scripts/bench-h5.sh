#!/usr/bin/env bash
# Mounted-filesystem H5 campaign. Build the binaries separately.
set -euo pipefail
export LC_ALL=C
unset LD_PRELOAD
invocation=("$0" "$@")

scripts=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo=$(dirname -- "$scripts")
sys_root=${BENCH_SYS_ROOT:-/sys}
ember_format="$repo/target/release/emberkv-server"
ember_bench="$repo/target/release/emberkv-bench"
rocks="${BENCH_ROOT:-$HOME/.local/share/emberkv-bench}/h5/h5_driver"
out=
work_dir=
mem_limit=8G
headroom_mib=512
shards=1
key_size=16
value_size=1024
conns=64
seconds=120
warmup_seconds=300
rocksdb_malloc=
seed=982441418477
write_buffer_size=67108864
max_write_buffer_number=4
max_background_jobs=
max_subcompactions=
block_size=4096
cache_size=
bloom_bits=10
pipelined=1

usage() {
    cat <<'HELP'
Usage: scripts/bench-h5.sh [plan|run] --out DIR --work-dir DIR [options]
  plan (default) prints shell-quoted commands. run needs an existing SSD directory.
  --mem-limit 8G                 Shared cgroup MemoryMax (bytes or K, M, G, T)
  --headroom-mib 512             Reserve per engine outside configured RAM
  --shards 1                     Number of emberkv shards (1..=1000)
  --key-size 16 --value-size 1024
  --conns 64 --seconds 120 --seed 982441418477
  --warmup-seconds 300           Fixed warm-up duration
  --ember-format PATH --ember-bench PATH --rocksdb-driver PATH
  --rocksdb-malloc PATH          Shared allocator library preloaded for RocksDB
  --write-buffer-size 67108864 --max-write-buffer-number 4
  --max-background-jobs <available cores> --max-subcompactions <min(4, jobs/2)>
  --block-size 4096|8192|16384 --bloom-bits 10 --enable-pipelined-write 1
  --cache-size <RAM budget minus memtables>
HELP
}

die() {
    printf 'bench-h5: %s\n' "$*" >&2
    exit 2
}

mode=plan
case ${1:-} in
    plan|run) mode=$1; shift ;;
esac
while (($#)); do
    [[ $1 != --help && $1 != -h ]] || { usage; exit 0; }
    (($# >= 2)) && [[ -n $2 ]] || die "$1 requires a value"
    case $1 in
        --out) out=$2 ;;
        --work-dir) work_dir=$2 ;;
        --mem-limit) mem_limit=$2 ;;
        --headroom-mib) headroom_mib=$2 ;;
        --shards) shards=$2 ;;
        --key-size) key_size=$2 ;;
        --value-size) value_size=$2 ;;
        --conns) conns=$2 ;;
        --seconds) seconds=$2 ;;
        --seed) seed=$2 ;;
        --warmup-seconds) warmup_seconds=$2 ;;
        --ember-format) ember_format=$2 ;;
        --ember-bench) ember_bench=$2 ;;
        --rocksdb-driver) rocks=$2 ;;
        --rocksdb-malloc) rocksdb_malloc=$2 ;;
        --write-buffer-size) write_buffer_size=$2 ;;
        --max-write-buffer-number) max_write_buffer_number=$2 ;;
        --max-background-jobs) max_background_jobs=$2 ;;
        --max-subcompactions) max_subcompactions=$2 ;;
        --block-size) block_size=$2 ;;
        --cache-size) cache_size=$2 ;;
        --bloom-bits) bloom_bits=$2 ;;
        --enable-pipelined-write) pipelined=$2 ;;
        *) die "unknown option $1" ;;
    esac
    shift 2
done

# Compute dataset size exactly, even when the shared limit is not a whole GiB.
sizing=$(python3 -I - "$mem_limit" "$headroom_mib" "$shards" "$key_size" "$value_size" "$conns" "$seed" \
    "$seconds" "$warmup_seconds" "$write_buffer_size" \
    "$max_write_buffer_number" "$max_background_jobs" "$max_subcompactions" "$block_size" \
    "$cache_size" "$bloom_bits" "$pipelined" <<'PY'
from decimal import Decimal
import math
import os
import re
import sys

mib = 1 << 20
gib = 1 << 30
(mem, head, shards_text, key, value, conns, seed, seconds, warm, wb, wb_num,
 jobs, subcomp, block_size, cache, bloom, pipe) = sys.argv[1:]


def integer(text, low, high):
    if not re.fullmatch(r"[0-9]+", text) or not low <= int(text) <= high:
        raise ValueError(f"expected an integer in {low}..{high}, got {text!r}")
    return int(text)


def real(text, low, high):
    if not re.fullmatch(r"[0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?", text):
        raise ValueError(f"expected a decimal number, got {text!r}")
    value = float(text)
    if not math.isfinite(value) or not low <= value <= high:
        raise ValueError(f"expected a number in {low}..{high}, got {text!r}")
    return value


try:
    limit = re.fullmatch(r"([1-9][0-9]*)([KMGT]?)", mem.upper())
    if not limit:
        raise ValueError("invalid --mem-limit")
    mem_bytes = int(limit[1]) * 1024 ** (" KMGT".index(limit[2] or " "))
    if mem_bytes > (2**64 - 1) // 10:
        raise ValueError("--mem-limit is too large")
    shards = integer(shards_text, 1, 1000)
    record = integer(key, 1, 255) + integer(value, 0, 8192)
    keys = 10 * mem_bytes // record
    if len(str(keys - 1)) > int(key):
        raise ValueError("--key-size cannot hold all key IDs")
    headroom = integer(head, 1, mem_bytes // mib) * mib
    budget = mem_bytes - headroom
    max_keys_per_shard = (keys + shards - 1) // shards
    ember_images = budget - 13 * max_keys_per_shard * shards
    if ember_images // mib // shards < 32:
        raise ValueError(
            f"RAM limit leaves fewer than 32 emberkv record-image segments per shard ({shards} shards)"
        )
    # Round up to a whole GiB total so the store stays below 75% live data
    # including headers, then split evenly across shards in 1 MiB segments.
    total_gb = (4 * keys * (record + 64) + 3 * gib - 1) // (3 * gib)
    total_segs = total_gb * 1024
    per_shard_segs = (total_segs + shards - 1) // shards
    nbuckets = (max_keys_per_shard + 6) // 7
    if per_shard_segs < 32:
        raise ValueError(
            f"store size leaves fewer than 32 SSD segments per shard ({shards} shards)"
        )
    if nbuckets > per_shard_segs * 16256:
        raise ValueError(
            f"per-shard index ({nbuckets} buckets) exceeds {per_shard_segs} SSD segments"
        )
    if per_shard_segs % 1024 == 0:
        shard_gb = str(per_shard_segs // 1024)
    else:
        shard_gb = format(Decimal(per_shard_segs) / Decimal(1024), "f").rstrip("0").rstrip(".")
    required_free_bytes = shards * (per_shard_segs + 1) * mib + gib
    required_free_gib = (required_free_bytes + gib - 1) // gib
    available = budget - integer(wb, 1, mem_bytes) * integer(wb_num, 2, 2**31 - 1)
    if available <= 0:
        raise ValueError("RAM budget leaves no RocksDB block cache")
    cache = integer(cache, 1, available) if cache else available
    avail_cores = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 2)
    jobs = integer(jobs, 2, 2**31 - 1) if jobs else max(2, avail_cores)
    subcomp = integer(subcomp, 1, jobs) if subcomp else max(1, min(4, jobs // 2))
    block_size = integer(block_size, 4096, 16384)
    if block_size not in (4096, 8192, 16384):
        raise ValueError("--block-size must be 4096, 8192 or 16384")
    integer(conns, 1, 4096)
    integer(seed, 0, 2**64 - 1)
    integer(pipe, 0, 1)
    real(seconds, 10, 86400)
    real(bloom, 0, 100)
    real(warm, 1e-6, 86400)
    print(mem_bytes, keys, shards, max_keys_per_shard, ember_images / gib, shard_gb,
          required_free_bytes, required_free_gib, budget, cache, jobs, subcomp, block_size)
except ValueError as error:
    sys.exit(f"bench-h5: {error}")
PY
) || exit 2
read -r mem_bytes keys shards max_keys_per_shard ember_ram_gb shard_gb required_free_bytes required_free_gib \
    rocks_budget cache_size max_background_jobs max_subcompactions block_size <<<"$sizing"

cpu_list="$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)"
[[ -n $cpu_list ]] || die "cannot determine CPU affinity"
cap=(systemd-run --user --scope --quiet -p "MemoryMax=$mem_bytes" -p MemorySwapMax=0 -p OOMPolicy=continue --
    taskset -c "$cpu_list")
rocks_preload=()
if [[ -n $rocksdb_malloc ]]; then
    if [[ $mode == run ]]; then
        rocksdb_malloc=$(realpath -e -- "$rocksdb_malloc") || die "cannot resolve --rocksdb-malloc"
        [[ -f $rocksdb_malloc && -r $rocksdb_malloc ]] || die "cannot read --rocksdb-malloc"
    fi
    [[ $rocksdb_malloc != *[[:space:]:]* ]] || die "--rocksdb-malloc cannot contain spaces or colons"
    rocks_preload=(env "LD_PRELOAD=$rocksdb_malloc")
fi
record_args=(--keys "$keys" --key-size "$key_size" --value-size "$value_size")
rocks_args=(--ram-budget "$rocks_budget" --cache-size "$cache_size"
    --write-buffer-size "$write_buffer_size" --max-write-buffer-number "$max_write_buffer_number"
    --max-background-jobs "$max_background_jobs" --max-subcompactions "$max_subcompactions"
    --block-size "$block_size" --bloom-bits "$bloom_bits"
    --enable-pipelined-write "$pipelined")
drive_stat='<SSD stat>'
scratch=
scratch_identity=
drive=

command_line() {
    printf ' %q' "$@"
    printf '\n'
}

# Fill command arrays for a single system/run. emberkv-server is used only
# for its format subcommand. Its embedded prefill needs one throwaway read.
commands() {
    local system=$1 profile=$2 index=$3 db=$4 dir=$5
    local common=(--workload "$profile" "${record_args[@]}" --zipf 0.99 --seed "$seed"
        --conns "$conns" --seconds "$seconds" --fixed-warmup-seconds "$warmup_seconds"
        --drive-stat "$drive_stat")
    format=()
    if [[ $system == emberkv ]]; then
        format=("$ember_format" format --dir "$db" --shards "$shards" --shard-gb "$shard_gb" --max-keys "$max_keys_per_shard")
        load=("$ember_bench" ycsb --embedded --dir "$db" --shards "$shards" --ram-gb "$ember_ram_gb"
            "${record_args[@]}" --class durable --workload C --zipf 0 --conns 1 --ops 1 --seed "$seed")
        measure=("$ember_bench" ycsb --embedded --dir "$db" --shards "$shards" --ram-gb "$ember_ram_gb"
            --no-prefill --class durable --out "$dir/run-$index-emberkv-report.txt" "${common[@]}")
    else
        load=("${rocks_preload[@]}" "$rocks" load --dir "$db" "${record_args[@]}" "${rocks_args[@]}")
        measure=("${rocks_preload[@]}" "$rocks" run --dir "$db" "${common[@]}" "${rocks_args[@]}"
            --out-dir "$dir" --run-index "$index")
    fi
}

validate_run() {
    # Normalize emberkv's native result and RocksDB's driver output to the
    # bench-run metrics/config format. Fail the attempt on a missing result.
    python3 -I - "$@" <<'PY'
import configparser
from decimal import Decimal
import json
import math
from pathlib import Path
import sys

(directory, system, profile, index, keys, key_size, value_size, seconds, conns, seed,
 warm, cpus, nofile, rocks_malloc, shards_text) = sys.argv[1:]
directory = Path(directory)
base = directory / f"run-{index}"
log = Path(f"{base}-measure.log")
keys, key_size, value_size, shards = map(int, (keys, key_size, value_size, shards_text))
config = dict(workload=profile, transport="embedded", durability="fsync-before-ack",
              zipf="0.99", record_bytes=key_size + value_size, data_bytes=keys * (key_size + value_size),
              seconds=format(Decimal(seconds), "f"), conns=conns, seed=seed,
              fixed_warmup_seconds=format(Decimal(warm), "f"), sample_seconds=5,
              cpu_list=cpus, nofile=nofile, pipeline=1)

if system == "emberkv":
    report = configparser.ConfigParser(interpolation=None)
    with Path(f"{base}-emberkv-report.txt").open() as source:
        report.read_file(source)
    params = report["params"]
    assert params["command"] == "ycsb" and params["durable_pct"] == "100" and params["dir"]
    assert int(params["shards"]) == shards, f"expected {shards} shards, got {params['shards']}"
    result = report["result"]
    warm_samples = report["warmup"]
    measure_samples = report["measurement_windows"]
    warm_elapsed = float(report["warmup"]["elapsed_s"])
    per_shard = report["per_shard"]
    assert len(per_shard) == 2 * shards, "unexpected [per_shard] entry count"
    shard_ops = [int(per_shard[f"shard_{s}_ops"]) for s in range(shards)]
    assert all(count >= 0 for count in shard_ops) and sum(shard_ops) == int(result["ops"]), \
        "sum of per-shard ops disagrees with total ops"
    shard_rates = [Decimal(per_shard[f"shard_{s}_ops_per_s"]) for s in range(shards)]
    assert all(r.is_finite() and r >= 0 for r in shard_rates), "invalid per-shard ops_per_s"
    config["shards"] = shards
else:
    with Path(f"{base}-h5-config.json").open() as source:
        params = json.load(source)
    assert params["durability"] == config["durability"] and params["sync"] is True
    result = {}
    for line in log.read_text().splitlines():
        key, sep, value = line.partition("=")
        if sep and key and " " not in key:
            assert key not in result, f"duplicate driver metric {key}"
            result[key] = value
    warm_samples = {k.removeprefix("warmup_"): v for k, v in result.items() if k.startswith("warmup_")}
    measure_samples = {k.removeprefix("measure_"): v for k, v in result.items() if k.startswith("measure_")}
    warm_elapsed = float(result["warmup_elapsed_s"])
    config["rocksdb_malloc"] = rocks_malloc or None

assert params["workload"] == profile and params["transport"] == "embedded"
assert Decimal(str(params["zipf"])) == Decimal("0.99")
assert (int(params["keys"]), int(params["key_size"]), int(params["value_size"])) == (keys, key_size, value_size)
for name in ("conns", "seed"):
    assert Decimal(str(params[name])) == Decimal(config[name]), f"unexpected {name}"
for name in ("seconds", "fixed_warmup_seconds", "sample_seconds"):
    # The RocksDB driver's JSON prints floating-point settings to six significant digits.
    assert math.isclose(float(params[name]), float(config[name]), rel_tol=5e-6), f"unexpected {name}"
assert int(params.get("pipeline", 1)) == 1
assert int(result["miss_durable"]) == int(result["err_full"]) == int(result["err_corrupt"]) == 0
assert int(result["latency_over_100s"]) == 0
assert int(result["hit_durable"]) > 0
ops = int(result["ops"])
rate = int(result["ops_per_s"])
elapsed, p99 = map(Decimal, (result["elapsed_s"], result["p99_us"]))
requested = Decimal(seconds)
assert ops >= 1000 and rate > 0 and elapsed.is_finite() and elapsed >= max(10, requested * Decimal("0.9"))
assert elapsed <= requested * Decimal("1.1"), "measurement exceeded its requested window"
computed = ops / elapsed
assert abs(rate - computed) <= Decimal("0.5") + computed / 1000
if system == "emberkv":
    for s_ops, s_rate in zip(shard_ops, shard_rates):
        s_computed = Decimal(s_ops) / elapsed
        assert abs(s_rate - s_computed) <= Decimal("0.5") + s_computed / 1000, \
            "per-shard ops_per_s disagrees with shard ops and elapsed_s"
assert p99.is_finite() and p99 > 0
assert math.isfinite(warm_elapsed) and warm_elapsed + 1e-6 >= float(warm), "fixed warm-up ended early"
cpu_user, cpu_sys, cpu_total = map(Decimal, (result["cpu_user_s"], result["cpu_sys_s"], result["cpu_s"]))
assert cpu_user.is_finite() and cpu_sys.is_finite() and cpu_total.is_finite()
assert cpu_user >= 0 and cpu_sys >= 0 and cpu_total > 0, "measured CPU time must be positive"
assert cpu_user + cpu_sys == cpu_total, "cpu_s disagrees with cpu_user_s + cpu_sys_s"
ops_per_cpu = Decimal(result["ops_per_cpu_s"])
computed_cpu_rate = ops / cpu_total
assert ops_per_cpu.is_finite() and ops_per_cpu > 0
assert abs(ops_per_cpu - computed_cpu_rate) <= Decimal("0.5") + computed_cpu_rate / 1000

def validate_samples(fields, duration):
    count = math.ceil(Decimal(duration) / config["sample_seconds"])
    assert int(fields["windows"]) == count, "throughput sample count disagrees with duration"
    rates = [Decimal(fields[f"window_{i}_ops_per_s"]) for i in range(1, count + 1)]
    assert all(rate.is_finite() and rate >= 0 for rate in rates), "invalid throughput sample"
    assert Decimal(fields["min_ops_per_s"]) == min(rates), "throughput sample minimum disagrees"
    assert Decimal(fields["max_ops_per_s"]) == max(rates), "throughput sample maximum disagrees"
    return count

windows = validate_samples(warm_samples, warm)
validate_samples(measure_samples, seconds)
written = int(result["measure_device_bytes_written"])
assert written >= 0 and written % 512 == 0

if system == "emberkv":
    Path(f"{base}-h5-config.json").write_text(json.dumps(
        {**config, "keys": keys, "key_size": key_size, "value_size": value_size}, indent=2) + "\n")
else:
    params.update(nofile=nofile, rocksdb_malloc=config["rocksdb_malloc"])
    Path(f"{base}-h5-config.json").write_text(json.dumps(params, indent=2) + "\n")
(directory / "config.json").write_text(json.dumps(config, indent=2) + "\n")
Path(f"{base}-metrics").write_text(f"{windows} {rate} {written}\n")
PY
}

cleanup() {
    if [[ -n $scratch ]]; then
        if [[ -L $scratch || $(stat -c '%d:%i' -- "$scratch") != "$scratch_identity" ]]; then
            printf 'bench-h5: scratch directory changed: %s\n' "$scratch" >&2
            return 1
        fi
        rm -rf --one-file-system -- "$scratch"
    fi
}

# The outer scope shell stays alive until the collector acknowledges the
# final snapshot. The workload shell can be killed without losing the cgroup.
steps='
    base=$1 formats=$2 loads=$3
    shift 3
    if ((formats)); then
        "${@:1:formats}" >"$base-format.log" 2>&1 || exit "$?"
        shift "$formats"
    fi
    "${@:1:loads}" >"$base-load.log" 2>&1 || exit "$?"
    shift "$loads"
    "$@" >"$base-measure.log" 2>&1
'
worker='
    control=$1 steps=$2
    shift 2
    while IFS=: read -r hierarchy controllers path; do
        if [[ $hierarchy == 0 && -z $controllers && $path == /* && $path != / ]]; then
            printf "%s\n" "$path" >"$control/cgroup.tmp" &&
                mv -- "$control/cgroup.tmp" "$control/cgroup" || exit 1
            break
        fi
    done <"${BENCH_PROC_ROOT:-/proc}/self/cgroup"
    if [[ ! -s $control/cgroup ]]; then
        echo "H5 worker: no non-root cgroup v2 scope" >&2
        exit 1
    fi
    read -r start && [[ $start == start ]] || exit 1
    rc=0
    bash -c "$steps" h5 "$@" || rc=$?
    : >"$control/finished"
    read -r collected && [[ $collected == collected ]] || exit 1
    exit "$rc"
'

collect_scope() {
    # Run outside MemoryMax. While the scope is active, retain any observed
    # kill even if the scope shell is also killed and its cgroup disappears.
    python3 -I - "$1" "$2" "$sys_root/fs/cgroup" "${@:3}" <<'PYTHON'
from pathlib import Path
import subprocess
import sys
import time

control, base, root = map(Path, sys.argv[1:4])
root = root.resolve()
process = subprocess.Popen(sys.argv[4:], stdin=subprocess.PIPE, text=True)
startup_deadline = time.monotonic() + 30
cgroup = None
started = False
observed_kill = None

def send(word):
    try:
        process.stdin.write(word + "\n")
        process.stdin.flush()
    except BrokenPipeError:
        pass

def capture():
    events = (cgroup / "memory.events").read_text()
    counts = {key: int(value) for key, value in (line.split() for line in events.splitlines())}
    if "oom_kill" not in counts or any(value < 0 for value in counts.values()):
        raise ValueError("invalid memory.events")
    return events, counts["oom_kill"] > 0 or counts.get("oom_group_kill", 0) > 0

def write_events(events):
    Path(f"{base}-memory-events.txt").write_text(events)

try:
    while process.poll() is None:
        if not started and time.monotonic() >= startup_deadline:
            raise ValueError("timed out waiting for the H5 scope to start")
        if cgroup is None:
            path = control / "cgroup"
            if path.is_file():
                relative = path.read_text().removeprefix("/").strip()
                cgroup = (root / relative).resolve()
                if cgroup == root or not cgroup.is_relative_to(root):
                    raise ValueError("expected a non-root scope in the cgroup hierarchy")
        if cgroup is not None:
            try:
                finished = (control / "finished").exists()
                events, killed = capture()
                if killed:
                    observed_kill = events
                if not started or finished:
                    peak = int((cgroup / "memory.peak").read_text())
                    if peak < 0:
                        raise ValueError("invalid memory.peak")
                    if started:
                        Path(f"{base}-memory-peak.txt").write_text(f"memory_peak_bytes={peak}\n")
                        write_events(observed_kill or events)
                        send("collected")
                        break
                    started = True
                    send("start")
            except FileNotFoundError:
                if not started:
                    raise
        time.sleep(0.1)
except (OSError, ValueError) as error:
    print(f"H5 memory collector: {error}", file=sys.stderr)
    if not started:
        process.kill()
finally:
    try:
        process.stdin.close()
    except BrokenPipeError:
        pass

# A final read may still succeed when another scope member outlives the shell.
if cgroup is not None and not Path(f"{base}-memory-events.txt").is_file():
    try:
        events, killed = capture()
        if killed:
            observed_kill = events
    except (OSError, ValueError):
        pass
    if observed_kill is not None:
        write_events(observed_kill)

rc = process.wait()
sys.exit(rc if rc >= 0 else 128 - rc)
PYTHON
}

attempt() {
    local system=$1 profile=$2 index=$3 dir=$4
    local base="$dir/run-$index"
    local scope_rc=0
    failure=
    scratch=$(mktemp -d -- "$work_dir/.h5.XXXXXXXX") || return
    scratch_identity=$(stat -c '%d:%i' -- "$scratch") || return
    commands "$system" "$profile" "$index" "$scratch/db" "$dir"
    "$scripts/bench-env.sh" --path "$scratch" --out "$base-env.json" \
        "rocksdb=$rocks_version_cmd" || return
    collect_scope "$scratch" "$base" "${cap[@]}" bash -c "$worker" h5 "$scratch" "$steps" "$base" \
        "${#format[@]}" "${#load[@]}" "${format[@]}" "${load[@]}" "${measure[@]}" \
        >"$base-scope.log" 2>&1 || scope_rc=$?
    if [[ -s "$base-memory-events.txt" ]] &&
        awk '$1 ~ /^(oom_kill|oom_group_kill)$/ && $2 > 0 { killed = 1 } END { exit !killed }' \
            "$base-memory-events.txt"; then
        failure='OOM kill'
        return 1
    fi
    if [[ ! -s "$base-memory-peak.txt" || ! -s "$base-memory-events.txt" ]]; then
        failure="exit $scope_rc, final cgroup memory evidence unavailable"
        return 1
    fi
    ((scope_rc == 0)) || return "$scope_rc"
    validate_run "$dir" "$system" "$profile" "$index" "$keys" "$key_size" "$value_size" \
        "$seconds" "$conns" "$seed" "$warmup_seconds" "$cpu_list" "$nofile" "$rocksdb_malloc" "$shards" \
        >"$base-validate.log" 2>&1
}

attempt_status() {
    local dir=$1 index=$2 status=$3
    printf '%s\n' "$status" >"$dir/.status.tmp"
    mv -fT -- "$dir/.status.tmp" "$dir/run-$index-status.txt"
}

complete_attempt() {
    local base="$1/run-$2"
    [[ -s "$base-status.txt" && "$(<"$base-status.txt")" == OK &&
       -s "$base-metrics" && -s "$base-measure.log" && -s "$base-env.json" &&
       -s "$base-h5-config.json" && -s "$base-memory-peak.txt" && -s "$base-memory-events.txt" &&
       -s "$1/config.json" && -f "$base-scope.log" && -f "$base-load.log" &&
       -f "$base-validate.log" ]] &&
        [[ $1 != */emberkv-h5-ycsb-*/* || -s "$base-emberkv-report.txt" ]]
}

publish_attempt() {
    local series=$1 dir=$2 index=$3 path
    for path in "$series/run-$index"-*; do
        # Every numbered file in the series root is a view of the latest attempt.
        if [[ -L $path ]]; then
            rm -- "$path"
        fi
    done
    for path in "$dir/run-$index"-*; do
        [[ -f $path ]] || continue
        ln -s -- "${dir##*/}/${path##*/}" "$series/${path##*/}"
    done
    if complete_attempt "$dir" "$index"; then
        ln -sfT -- "${dir##*/}/config.json" "$series/config.json"
    fi
}

summary() {
    python3 -I - "$out" "$mem_bytes" "$drive" "$nofile" "$rocksdb_malloc" "$shards" <<'PY'
import configparser
from decimal import Decimal
import json
from pathlib import Path
from statistics import median
import sys

root, cap, drive, nofile, rocks_malloc, shards = sys.argv[1:]
shards = int(shards)
failed = False

def read_cpu_metrics(directory, index):
    if directory.name.startswith("emberkv-"):
        report = configparser.ConfigParser(interpolation=None)
        with (directory / f"run-{index}-emberkv-report.txt").open() as source:
            report.read_file(source)
        fields = report["result"]
    else:
        fields = {}
        for line in (directory / f"run-{index}-measure.log").read_text().splitlines():
            key, sep, value = line.partition("=")
            if sep and key and " " not in key:
                fields[key] = value
    return Decimal(fields["cpu_s"]), int(fields["ops_per_cpu_s"])

for directory in sorted(Path(root).glob("*-h5-ycsb-[abc]")):
    histories = []
    for i in range(1, 4):
        base = f"run-{i}"
        attempts = sorted(directory.glob(f"{base}-attempt-*"),
                          key=lambda path: int(path.name.rsplit("-", 1)[1]))
        histories.append([(path / f"{base}-status.txt").read_text().strip() for path in attempts])
    statuses = [history[-1] for history in histories]
    prior_failures = [dict(run=i, attempt=n, status=status)
                      for i, history in enumerate(histories, 1)
                      for n, status in enumerate(history[:-1], 1) if status != "OK"]
    ok = all(status == "OK" for status in statuses)
    failed |= not ok
    samples = [tuple(map(int, (directory / f"run-{i}-metrics").read_text().split()))
               if status == "OK" else (None, None, None)
               for i, status in enumerate(statuses, 1)]
    windows, rates, writes = zip(*samples)
    cpu_samples = [read_cpu_metrics(directory, i) if status == "OK" else (None, None)
                   for i, status in enumerate(statuses, 1)]
    cpu_secs, ops_per_cpu = zip(*cpu_samples)

    def stats(values):
        return dict(runs=values, median=median(values) if ok else None,
                    min=min(values) if ok else None, max=max(values) if ok else None,
                    range=max(values) - min(values) if ok else None)

    def decimal_stats(values):
        if not ok:
            return dict(runs=[None if v is None else float(v) for v in values],
                        median=None, min=None, max=None, range=None)
        ordered = sorted(values)
        mid = ordered[len(ordered) // 2] if len(ordered) % 2 == 1 else (
            ordered[len(ordered) // 2 - 1] + ordered[len(ordered) // 2]) / Decimal(2)
        return dict(runs=[float(v) for v in values], median=float(mid),
                    min=float(ordered[0]), max=float(ordered[-1]),
                    range=float(ordered[-1] - ordered[0]))

    error = None if ok else "; ".join(f"run {i}: {status}" for i, status in enumerate(statuses, 1)
                                     if status != "OK")
    content = dict(schema_version=1, name=directory.name, status="ok" if ok else "failed",
                   error=error, runs_requested=3, run_statuses=statuses, drive=drive,
                   attempts=sum(map(len, histories)), attempt_counts=list(map(len, histories)),
                   prior_failures=prior_failures,
                   preparation="none", cgroup_mode="systemd", mem_limit_bytes=int(cap),
                   nofile=nofile, warmup_mode="fixed", warmup_windows=windows,
                   ops_per_s=stats(rates), bytes_written=stats(writes),
                   cpu_s=decimal_stats(cpu_secs), ops_per_cpu_s=stats(ops_per_cpu))
    if directory.name.startswith("emberkv-"):
        content["shards"] = shards
    if directory.name.startswith("rocksdb-"):
        content["rocksdb_malloc"] = rocks_malloc or None
    tmp = directory / ".summary.json.tmp"
    tmp.write_text(json.dumps(content, indent=2) + "\n")
    tmp.replace(directory / "summary.json")
sys.exit(1 if failed else 0)
PY
}

if [[ $mode == run ]]; then
    [[ -n $out && -n $work_dir ]] || die "run requires --out and --work-dir"
    nofile=$(ulimit -Hn) || die "cannot read the hard nofile limit"
    [[ $nofile == unlimited ]] || ((nofile >= 65536)) || die "hard nofile limit $nofile is below 65536"
    ulimit -Sn "$nofile" || die "cannot raise the soft nofile limit to $nofile"
    [[ -d $work_dir ]] || die "--work-dir must already exist"
    work_dir=$(realpath -e -- "$work_dir")
    out=$(realpath -m -- "$out")
    for binary in "$ember_format" "$ember_bench" "$rocks"; do
        [[ -f $binary && -x $binary ]] || die "missing executable $binary"
    done
    ember_build="$(bash "$scripts/bench-build.sh" verify "$ember_format" "$ember_bench")" || exit 1
    command -v systemd-run >/dev/null || die "systemd-run is required"
    maj_min=$(findmnt -rn -T "$work_dir" -o MAJ:MIN) || die "cannot identify the work filesystem"
    [[ $maj_min =~ ^[0-9]+:[0-9]+$ ]] || die "expected one mounted block filesystem"
    device=$(realpath -e -- "$sys_root/dev/block/$maj_min") || die "work filesystem has no block device"
    disk=$device
    [[ ! -f $device/partition ]] || disk=$(dirname -- "$device")
    [[ -r $disk/queue/rotational && $(<"$disk/queue/rotational") == 0 ]] ||
        die "work filesystem is not on an SSD with an accessible device counter"
    drive=${device##*/}
    drive_stat="$disk/stat"
    [[ -r $drive_stat ]] || die "cannot read $drive_stat"
    free="$(df -PB1 -- "$work_dir" | awk 'NR == 2 { print $4 }')"
    [[ $free =~ ^[0-9]+$ ]] && ((free >= required_free_bytes)) ||
        die "work filesystem needs at least $required_free_gib GiB free"
    rocks_hash="$(sha256sum <"$rocks")"
    malloc_hash=
    if [[ -n $rocksdb_malloc ]]; then
        malloc_hash="$(sha256sum <"$rocksdb_malloc")"
    fi
    printf -v rocks_version_cmd '%q ' "${rocks_preload[@]}" "$rocks" --version

    mkdir -p -- "$out"
    exec {lock}>"$out/.h5.lock"
    flock -n "$lock" || die "another H5 campaign is using $out"
    identity_args=(fixed-paired-attempts "${invocation[@]}" "$work_dir" "$drive_stat" "$cpu_list" "$rocks_hash"
        "$ember_build" "$mem_bytes" "$keys" "$max_background_jobs" "$max_subcompactions" "$(hostname)"
        "$nofile" "$warmup_seconds" "$seconds" "$rocksdb_malloc" "$malloc_hash")
    if ((shards != 1)); then
        identity_args+=("shards=$shards")
    fi
    identity="$(command_line "${identity_args[@]}")"
    if [[ -f "$out/.h5-identity" ]]; then
        [[ "$(<"$out/.h5-identity")" == "$identity" ]] || die "H5 campaign inputs changed; use a new --out"
    else
        existing="$(find "$out" -mindepth 1 -maxdepth 1 ! -name .h5.lock -print -quit)"
        [[ -z "$existing" ]] || die "existing results have no H5 campaign identity: $out"
        printf '%s\n' "$identity" >"$out/.h5-identity.tmp"
        mv -fT -- "$out/.h5-identity.tmp" "$out/.h5-identity"
    fi
    [[ -s "$out/env.json" ]] || "$scripts/bench-env.sh" --path "$work_dir" --out "$out/env.json" "rocksdb=$rocks_version_cmd"
    printf '%s\nrocksdb=%s\n' "$ember_build" "${rocks_hash%% *}" >"$out/emberkv-build.txt"
    command_line "${invocation[@]}" >"$out/commands.txt"
    for system in emberkv rocksdb; do
        for profile in a b c; do
            dir="$out/$system-h5-ycsb-$profile"
            mkdir -p -- "$dir"
        done
    done
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    [[ -s "$out/run-order.tsv" ]] || printf 'workload\trun\tattempt\tsystem\tstatus\n' >"$out/run-order.tsv"
else
    out=${out:-./bench-results/h5}
    work_dir=${work_dir:-/mnt/bench-ssd}
    printf 'H5 plan: %s keys, %s bytes RAM per system, %s emberkv shard(s), 3 paired runs per workload.\n' \
        "$keys" "$mem_bytes" "$shards"
fi

pair=0
for index in 1 2 3; do
    for profile in A B C; do
        systems=(emberkv rocksdb)
        if ((pair % 2)); then
            systems=(rocksdb emberkv)
        fi
        pair=$((pair + 1))
        series=("$out/emberkv-h5-ycsb-${profile,,}" "$out/rocksdb-h5-ycsb-${profile,,}")
        if [[ $mode == run ]]; then
            number=1
            while [[ -d "${series[0]}/run-$index-attempt-$number" ||
                     -d "${series[1]}/run-$index-attempt-$number" ]]; do
                for path in "${series[@]}"; do
                    dir="$path/run-$index-attempt-$number"
                    mkdir -p -- "$dir"
                    [[ -s "$dir/run-$index-status.txt" ]] || attempt_status "$dir" "$index" 'FAILED (not started)'
                done
                number=$((number + 1))
            done
            previous=$((number - 1))
            if ((previous > 0)) &&
                complete_attempt "${series[0]}/run-$index-attempt-$previous" "$index" &&
                complete_attempt "${series[1]}/run-$index-attempt-$previous" "$index"; then
                for path in "${series[@]}"; do
                    publish_attempt "$path" "$path/run-$index-attempt-$previous" "$index"
                done
                echo "YCSB $profile run $index pair already complete"
                continue
            fi
            if ((previous > 0)); then
                for path in "${series[@]}"; do
                    dir="$path/run-$index-attempt-$previous"
                    if [[ "$(<"$dir/run-$index-status.txt")" == OK ]] &&
                        ! complete_attempt "$dir" "$index"; then
                        printf 'OK\n' >"$dir/run-$index-original-status.txt"
                        attempt_status "$dir" "$index" 'FAILED (missing attempt evidence)'
                    fi
                done
            fi
            # Allocate the same attempt number for both systems before starting either.
            for path in "${series[@]}"; do
                dir="$path/run-$index-attempt-$number"
                mkdir -- "$dir"
                attempt_status "$dir" "$index" 'FAILED (not started)'
            done
        fi
        for system in "${systems[@]}"; do
            path="$out/$system-h5-ycsb-${profile,,}"
            echo "YCSB $profile run $index $system"
            if [[ $mode == plan ]]; then
                dir="$path/run-$index-attempt-1"
                commands "$system" "$profile" "$index" "$work_dir/.h5.<new>/db" "$dir"
                command_line "${cap[@]}" bash -c "$steps" h5 "$dir/run-$index" \
                    "${#format[@]}" "${#load[@]}" "${format[@]}" "${load[@]}" "${measure[@]}"
                continue
            fi
            dir="$path/run-$index-attempt-$number"
            status=OK
            attempt_status "$dir" "$index" 'FAILED (incomplete)'
            if attempt "$system" "$profile" "$index" "$dir"; then
                cleanup || status='FAILED (cleanup)'
            else
                status="FAILED (${failure:-exit $?})"
                cleanup || status="$status (cleanup failed)"
            fi
            scratch=
            attempt_status "$dir" "$index" "$status"
            printf '%s\t%s\t%s\t%s\t%s\n' "$profile" "$index" "$number" "$system" "$status" >>"$out/run-order.tsv"
            printf '%s\n' "$status"
        done
        if [[ $mode == run ]]; then
            for path in "${series[@]}"; do
                publish_attempt "$path" "$path/run-$index-attempt-$number" "$index"
            done
        fi
    done
done

if [[ $mode == run ]]; then
    summary
fi

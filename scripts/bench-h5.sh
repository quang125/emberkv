#!/usr/bin/env bash
# Mounted-filesystem H5 campaign. Build the binaries separately.
set -euo pipefail
export LC_ALL=C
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
key_size=16
value_size=1024
conns=64
seconds=30
warmup_seconds=5
warmup_min_seconds=60
warmup_max_seconds=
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
  --key-size 16 --value-size 1024
  --conns 64 --seconds 30 --seed 982441418477
  --warmup-seconds 5 --warmup-min-seconds 60 --warmup-max-seconds 1200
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
        --key-size) key_size=$2 ;;
        --value-size) value_size=$2 ;;
        --conns) conns=$2 ;;
        --seconds) seconds=$2 ;;
        --seed) seed=$2 ;;
        --warmup-seconds) warmup_seconds=$2 ;;
        --warmup-min-seconds) warmup_min_seconds=$2 ;;
        --warmup-max-seconds) warmup_max_seconds=$2 ;;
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
sizing=$(python3 -I - "$mem_limit" "$headroom_mib" "$key_size" "$value_size" "$conns" "$seed" \
    "$seconds" "$warmup_seconds" "$warmup_min_seconds" "$warmup_max_seconds" "$write_buffer_size" \
    "$max_write_buffer_number" "$max_background_jobs" "$max_subcompactions" "$block_size" \
    "$cache_size" "$bloom_bits" "$pipelined" <<'PY'
import math
import os
import re
import sys

mib = 1 << 20
gib = 1 << 30
(mem, head, key, value, conns, seed, seconds, warm, warm_min, warm_max, wb, wb_num,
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
    record = integer(key, 1, 255) + integer(value, 0, 8192)
    keys = 10 * mem_bytes // record
    if len(str(keys - 1)) > int(key):
        raise ValueError("--key-size cannot hold all key IDs")
    headroom = integer(head, 1, mem_bytes // mib) * mib
    budget = mem_bytes - headroom
    ember_images = budget - 13 * keys
    if ember_images < 32 * mib:
        raise ValueError("RAM limit leaves fewer than 32 emberkv record-image segments")
    # Round up to a GiB so the store stays below 75% live data including headers.
    shard_gb = (4 * keys * (record + 64) + 3 * gib - 1) // (3 * gib)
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
    warm = real(warm, 1e-6, 86400)
    warm_max = real(warm_max, 3 * warm, 1e6) if warm_max else min(max(1200.0, 3 * warm), 1e6)
    warm_min = real(warm_min, 0, warm_max)
    if math.ceil(warm_min / warm - 1e-9) > math.floor(warm_max / warm + 1e-9):
        raise ValueError("--warmup-min-seconds must fit in whole warm-up windows before --warmup-max-seconds")
    warm_max_out = int(warm_max) if warm_max == int(warm_max) else warm_max
    print(mem_bytes, keys, ember_images / gib, shard_gb, budget, cache, warm_max_out, jobs, subcomp, block_size)
except ValueError as error:
    sys.exit(f"bench-h5: {error}")
PY
) || exit 2
read -r mem_bytes keys ember_ram_gb shard_gb rocks_budget cache_size warmup_max_seconds max_background_jobs max_subcompactions block_size <<<"$sizing"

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
        --conns "$conns" --seconds "$seconds" --warmup-seconds "$warmup_seconds"
        --warmup-min-seconds "$warmup_min_seconds" --warmup-max-seconds "$warmup_max_seconds"
        --drive-stat "$drive_stat")
    format=()
    if [[ $system == emberkv ]]; then
        format=("$ember_format" format --dir "$db" --shards 1 --shard-gb "$shard_gb" --max-keys "$keys")
        load=("$ember_bench" ycsb --embedded --dir "$db" --ram-gb "$ember_ram_gb"
            "${record_args[@]}" --class durable --workload C --zipf 0 --conns 1 --ops 1 --seed "$seed")
        measure=("$ember_bench" ycsb --embedded --dir "$db" --ram-gb "$ember_ram_gb"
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
 warm, warm_min, warm_max, cpus, nofile, rocks_malloc) = sys.argv[1:]
directory = Path(directory)
base = directory / f"run-{index}"
log = Path(f"{base}-measure.log")
keys, key_size, value_size = map(int, (keys, key_size, value_size))
config = dict(workload=profile, transport="embedded", durability="fsync-before-ack",
              zipf="0.99", record_bytes=key_size + value_size, data_bytes=keys * (key_size + value_size),
              seconds=format(Decimal(seconds), "f"), conns=conns, seed=seed,
              warmup_seconds=format(Decimal(warm), "f"), warmup_min_seconds=format(Decimal(warm_min), "f"),
              warmup_max_seconds=format(Decimal(warm_max), "f"),
              cpu_list=cpus, nofile=nofile, pipeline=1)

if system == "emberkv":
    report = configparser.ConfigParser(interpolation=None)
    with Path(f"{base}-emberkv-report.txt").open() as source:
        report.read_file(source)
    params = report["params"]
    assert params["command"] == "ycsb" and params["durable_pct"] == "100" and params["dir"]
    result = report["result"]
    windows = int(report["warmup"]["windows"])
    warm_elapsed = float(report["warmup"]["elapsed_s"])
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
    windows = int(result["warmup_windows"])
    warm_elapsed = float(result["warmup_elapsed_s"])
    config["rocksdb_malloc"] = rocks_malloc or None

assert params["workload"] == profile and params["transport"] == "embedded"
assert Decimal(str(params["zipf"])) == Decimal("0.99")
assert (int(params["keys"]), int(params["key_size"]), int(params["value_size"])) == (keys, key_size, value_size)
for name in ("conns", "seed"):
    assert Decimal(str(params[name])) == Decimal(config[name]), f"unexpected {name}"
for name in ("seconds", "warmup_seconds", "warmup_min_seconds", "warmup_max_seconds"):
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
assert p99.is_finite() and p99 > 0 and windows >= max(3, math.ceil(float(warm_min) / float(warm) - 1e-9))
assert math.isfinite(warm_elapsed) and warm_elapsed + 1e-6 >= float(warm_min), "warm-up ended before its minimum"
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

archive_scope() {
    local base=$1 previous=1 archive
    [[ -s "$base-scope.log" || -s "$base-memory-peak.txt" || -s "$base-memory-events.txt" ]] || return 0
    while [[ -d "$base-attempt-$previous" ]]; do
        previous=$((previous + 1))
    done
    archive="$base-attempt-$previous"
    mkdir -- "$archive"
    cp -- "$base-status.txt" "$base-scope.log" "$base-memory-peak.txt" "$base-memory-events.txt" "$archive/"
}

# The load and the measured process share a scope so buffered pages left by
# format/load still count toward the same MemoryMax after the database reopens.
worker='
    base=$1 peak_tool=$2 formats=$3 loads=$4
    shift 4
    finish() {
        local rc=$?
        local evidence_rc=0
        "$peak_tool" mem-peak --out "$base-memory-peak.txt" \
            --events-out "$base-memory-events.txt" || evidence_rc=$?
        exit "$((rc != 0 ? rc : evidence_rc))"
    }
    trap finish EXIT
    trap "exit 130" INT
    trap "exit 143" TERM
    trap "exit 129" HUP
    if ((formats)); then
        "${@:1:formats}" >"$base-format.log" 2>&1 || exit "$?"
        shift "$formats"
    fi
    "${@:1:loads}" >"$base-load.log" 2>&1 || exit "$?"
    shift "$loads"
    "$@" >"$base-measure.log" 2>&1
'

attempt() {
    local system=$1 profile=$2 index=$3 dir=$4
    local base="$dir/run-$index"
    local scope_rc=0
    oom_killed=false
    : >"$base-scope.log" || return
    : >"$base-memory-peak.txt" || return
    : >"$base-memory-events.txt" || return
    scratch=$(mktemp -d -- "$work_dir/.h5.XXXXXXXX") || return
    scratch_identity=$(stat -c '%d:%i' -- "$scratch") || return
    commands "$system" "$profile" "$index" "$scratch/db" "$dir"
    "$scripts/bench-env.sh" --path "$scratch" --out "$base-env.json" \
        "rocksdb=$rocks_version_cmd" || return
    "${cap[@]}" bash -c "$worker" h5 "$base" "$scripts/bench-server.sh" \
        "${#format[@]}" "${#load[@]}" "${format[@]}" "${load[@]}" "${measure[@]}" \
        >"$base-scope.log" 2>&1 || scope_rc=$?
    if awk '$1 ~ /^(oom_kill|oom_group_kill)$/ && $2 > 0 { killed = 1 } END { exit !killed }' \
        "$base-memory-events.txt"; then
        oom_killed=true
        return 1
    fi
    ((scope_rc == 0)) || return "$scope_rc"
    [[ -s "$base-memory-peak.txt" && -s "$base-memory-events.txt" ]] || return 1
    validate_run "$dir" "$system" "$profile" "$index" "$keys" "$key_size" "$value_size" \
        "$seconds" "$conns" "$seed" "$warmup_seconds" "$warmup_min_seconds" "$warmup_max_seconds" \
        "$cpu_list" "$nofile" "$rocksdb_malloc" \
        >"$base-validate.log" 2>&1
}

summary() {
    python3 -I - "$out" "$mem_bytes" "$drive" "$nofile" "$rocksdb_malloc" <<'PY'
import json
from pathlib import Path
from statistics import median
import sys

root, cap, drive, nofile, rocks_malloc = sys.argv[1:]
failed = False
for directory in sorted(Path(root).glob("*-h5-ycsb-[abc]")):
    statuses = [(directory / f"run-{i}-status.txt").read_text().strip() for i in range(1, 4)]
    ok = all(status == "OK" for status in statuses)
    failed |= not ok
    samples = [tuple(map(int, (directory / f"run-{i}-metrics").read_text().split()))
               if status == "OK" else (None, None, None)
               for i, status in enumerate(statuses, 1)]
    windows, rates, writes = zip(*samples)

    def stats(values):
        return dict(runs=values, median=median(values) if ok else None,
                    min=min(values) if ok else None, max=max(values) if ok else None,
                    range=max(values) - min(values) if ok else None)

    error = None if ok else "; ".join(f"run {i}: {status}" for i, status in enumerate(statuses, 1)
                                     if status != "OK")
    content = dict(schema_version=1, name=directory.name, status="ok" if ok else "failed",
                   error=error, runs_requested=3, run_statuses=statuses, drive=drive,
                   preparation="none", cgroup_mode="systemd", mem_limit_bytes=int(cap),
                   nofile=nofile,
                   stable_window_count=3, stable_spread_pct=5, warmup_windows=windows,
                   ops_per_s=stats(rates), bytes_written=stats(writes))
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
    [[ $free =~ ^[0-9]+$ ]] && ((free >= (shard_gb + 1) * 1073741824)) ||
        die "work filesystem needs at least $((shard_gb + 1)) GiB free"
    rocks_hash="$(sha256sum <"$rocks")"
    malloc_hash=
    if [[ -n $rocksdb_malloc ]]; then
        malloc_hash="$(sha256sum <"$rocksdb_malloc")"
    fi
    printf -v rocks_version_cmd '%q ' "${rocks_preload[@]}" "$rocks" --version

    mkdir -p -- "$out"
    exec {lock}>"$out/.h5.lock"
    flock -n "$lock" || die "another H5 campaign is using $out"
    identity="$(command_line "${invocation[@]}" "$work_dir" "$drive_stat" "$cpu_list" "$rocks_hash" \
        "$ember_build" "$mem_bytes" "$keys" "$max_background_jobs" "$max_subcompactions" "$(hostname)" \
        "$nofile" "$warmup_min_seconds" "$rocksdb_malloc" "$malloc_hash")"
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
            for index in 1 2 3; do
                [[ -s "$dir/run-$index-status.txt" ]] ||
                    printf 'FAILED (not started)\n' >"$dir/run-$index-status.txt"
            done
        done
    done
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    [[ -s "$out/run-order.tsv" ]] || printf 'workload\trun\tsystem\tstatus\n' >"$out/run-order.tsv"
else
    out=${out:-./bench-results/h5}
    work_dir=${work_dir:-/mnt/bench-ssd}
    printf 'H5 plan: %s keys, %s bytes RAM per system, 3 paired runs per workload.\n' "$keys" "$mem_bytes"
fi

pair=0
for index in 1 2 3; do
    for profile in A B C; do
        systems=(emberkv rocksdb)
        if ((pair % 2)); then
            systems=(rocksdb emberkv)
        fi
        pair=$((pair + 1))
        for system in "${systems[@]}"; do
            dir="$out/$system-h5-ycsb-${profile,,}"
            echo "YCSB $profile run $index $system"
            if [[ $mode == plan ]]; then
                commands "$system" "$profile" "$index" "$work_dir/.h5.<new>/db" "$dir"
                command_line "${cap[@]}" bash -c "$worker" h5 "$dir/run-$index" \
                    "$scripts/bench-server.sh" "${#format[@]}" "${#load[@]}" \
                    "${format[@]}" "${load[@]}" "${measure[@]}"
                continue
            fi
            if [[ "$(<"$dir/run-$index-status.txt")" == OK && -s "$dir/run-$index-metrics" &&
                -s "$dir/run-$index-measure.log" && -s "$dir/run-$index-env.json" &&
                -s "$dir/run-$index-h5-config.json" && -s "$dir/run-$index-memory-peak.txt" &&
                -s "$dir/run-$index-memory-events.txt" ]]; then
                echo "already complete"
                continue
            fi
            status=OK
            archive_scope "$dir/run-$index"
            printf 'FAILED (incomplete)\n' >"$dir/run-$index-status.txt"
            if attempt "$system" "$profile" "$index" "$dir"; then
                cleanup || status='FAILED (cleanup)'
            else
                status="FAILED (exit $?)"
                if [[ $oom_killed == true ]]; then
                    status='FAILED (OOM kill)'
                fi
                cleanup || status="$status (cleanup failed)"
            fi
            scratch=
            printf '%s\n' "$status" >"$dir/run-$index-status.tmp"
            mv -fT -- "$dir/run-$index-status.tmp" "$dir/run-$index-status.txt"
            printf '%s\t%s\t%s\t%s\n' "$profile" "$index" "$system" "$status" >>"$out/run-order.tsv"
            printf '%s\n' "$status"
        done
    done
done

if [[ $mode == run ]]; then
    summary
fi

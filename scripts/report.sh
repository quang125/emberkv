#!/usr/bin/env bash
# Build and verify the Stage 9 report without running measurements.
set -euo pipefail

case "${1:-}:$#" in
    build:2|check:3) ;;
    *)
        echo "usage: scripts/report.sh build <raw-dir> | check <report.md> <raw-dir>" >&2
        exit 2
        ;;
esac
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec python3 -I - "$ROOT/docs/design.md" "$@" <<'PY'
import json
import re
import sys
from dataclasses import dataclass, field
from datetime import datetime
from decimal import Decimal, localcontext
from fractions import Fraction
from math import ceil, prod
from pathlib import Path
from statistics import median


MIN_RUNS = 3
H8_ROUNDS = 10
MAX_RECORD_BYTES = 255 + 8192
MIN_OPS = 1000
MIN_SECONDS = 10
WARMUP_STABLE_WINDOWS = 3
WARMUP_STABLE_SPREAD_PCT = 5
TRACE_MIN_SECONDS = 86400
YCSB_GET_PCT = {"A": 50, "B": 95, "C": 100}
PARTS = ("Hypotheses", "Causes", "Where this store loses",
         "Machine configuration", "How to rerun")
HARDWARE_FIELDS = (
    "cpu.model", "cpu.logical_cores", "cpu.physical_cores",
    "cpu.frequency_governor", "ram.total_bytes", "kernel.release",
    "kernel.machine", "target.device", "target.ssd_model", "target.ssd_firmware",
)
MOUNT_FIELDS = ("target.filesystem", "target.mount_options")
MACHINE_FIELDS = (*HARDWARE_FIELDS, *MOUNT_FIELDS, "virtualization.is_vm", "virtualization.is_wsl",
                  "git.commit", "git.dirty")
MACHINE_NUMBERS = ("cpu.logical_cores", "cpu.physical_cores", "ram.total_bytes")
H5_NAMES = tuple(f"{system}-h5-ycsb-{workload.lower()}"
                 for workload in "ABC" for system in ("emberkv", "rocksdb"))
EMBERKV_REPORT_REQUIRED = (
    "emberkv-h5-ycsb-a", "emberkv-h5-ycsb-b", "emberkv-h5-ycsb-c",
    "emberkv-mixed-d30", "emberkv-tcp-durable-ycsb-a", "emberkv-ram-uniform-get",
)
COMPARISON_PAIRS = (
    ("emberkv-trace", "cachelib-trace"),
    ("emberkv-mixed-d30", "valkey-rocksdb-mixed-d30"),
    ("emberkv-tcp-durable-ycsb-a", "garnet-durable-ycsb-a"),
    ("emberkv-ram-uniform-get", "valkey-ram-uniform-get"),
)
COMPARISONS = (*H5_NAMES, "emberkv-trace", "cachelib-trace", "emberkv-mixed-d30",
               "valkey-rocksdb-mixed-d30", "garnet-durable-ycsb-a",
               "emberkv-tcp-durable-ycsb-a", "valkey-ram-uniform-get",
               "emberkv-ram-uniform-get")


class Invalid(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise Invalid(message)


def unique(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"duplicate field {key}")
        result[key] = value
    return result


def number(value, positive=False):
    if isinstance(value, str):
        require(re.fullmatch(r"[0-9]{1,64}(?:\.[0-9]{1,64})?", value), "invalid number")
        value = Decimal(value)
    require(type(value) in (int, Decimal), "invalid number")
    require(not isinstance(value, Decimal) or (
        value.is_finite() and abs(value.adjusted()) <= 128 and len(value.as_tuple().digits) <= 128
    ), "invalid number")
    require(value >= 0 and (not positive or value > 0), "nonpositive or negative metric")
    return Fraction(value)


def metric(fields, key, positive=False, integer=False):
    try:
        value = number(fields[key], positive)
        require(not integer or value.denominator == 1, "expected an integer")
        return value
    except (KeyError, Invalid) as error:
        raise Invalid(f"{key} ({error})") from error


def ratio(numerator, denominator):
    require(denominator > 0, "zero denominator")
    return numerator / denominator


def tokens(line, prefix="", suffix=""):
    text = line
    if prefix:
        require(text.startswith(prefix), f"expected prefix {prefix.strip()}")
        text = text[len(prefix):]
    if suffix:
        require(text.endswith(suffix), f"expected suffix {suffix.strip()}")
        text = text[:-len(suffix)]
    pairs = []
    for part in text.split():
        match = re.fullmatch(r"([A-Za-z0-9_]+)=([^\s]+)", part)
        require(match is not None, f"unexpected token {part!r}")
        pairs.append((match[1], match[2]))
    return unique(pairs)


def selected_line(lines, prefix):
    matches = [line for line in lines if line.startswith(prefix)]
    require(len(matches) == 1, f"expected one {prefix.strip()} line")
    return matches[0]


def sectioned(lines):
    sections = {}
    section = None
    for line in lines:
        if line.startswith("[") and line.endswith("]"):
            name = line[1:-1]
            require(name not in sections, f"duplicate section {name}")
            section = sections[name] = {}
        else:
            key, sep, value = line.partition("=")
            require(section is not None and sep and key and key not in section,
                    "invalid benchmark result line")
            section[key] = value
    return sections


def lookup(data, dotted):
    for key in dotted.split("."):
        data = data[key]
    return data


def render_number(value, threshold=None):
    if isinstance(value, Fraction) and value.denominator == 1:
        return str(value.numerator)
    with localcontext() as context:
        context.prec = 48
        decimal = (Decimal(value.numerator) / Decimal(value.denominator)
                   if isinstance(value, Fraction) else value)
        rendered = format(decimal, ".16g")
        if threshold is not None and Fraction(Decimal(rendered)) == threshold and value != threshold:
            return str(value)
        return rendered


def spread(values):
    if not values:
        return ("Unavailable", "Unavailable")
    return (render_number(median(values)),
            f"{render_number(min(values))} .. {render_number(max(values))}")


def interval(values):
    middle, bounds = spread(values)
    return f"{middle} ({bounds})" if values else middle


def tag_vm(text, is_vm):
    if not is_vm or text == "Unavailable":
        return text
    return f"{text} (VM)"


def cube_root(value):
    # Preserve exact boundaries for perfect rational cubes.
    with localcontext() as context:
        context.prec = 48
        root = (Decimal(value.numerator) / Decimal(value.denominator)) ** (Decimal(1) / 3)
        candidate = Fraction(root).limit_denominator(10**16)
        if candidate**3 == value:
            return Decimal(candidate.numerator) / Decimal(candidate.denominator)
        return root


def thresholds(path):
    pattern = r"^\| (H[1-8]) \| [^|]+\| ([\u2264\u2265]) ([0-9.]+)\s*(bytes|%|times|seconds)? \|"
    limits = {}
    for key, sign, value, unit in re.findall(pattern, path.read_text(encoding="utf-8"), re.M):
        require(key not in limits, f"duplicate threshold for {key}")
        limits[key] = (sign == "\u2264", number(value), unit)
    require(len(limits) == 8, "expected eight thresholds in docs/design.md")
    return limits


@dataclass
class Evidence:
    root: Path
    files: set = field(default_factory=set)

    def read(self, path):
        require(re.fullmatch(r"[A-Za-z0-9_./-]+", path), "invalid raw file name")
        target = self.root / path
        try:
            require(target.resolve().is_relative_to(self.root), f"{path} escapes the raw directory")
            require(target.is_file(), f"missing {path}")
            self.files.add(path)
            return target.read_text(encoding="utf-8")
        except (OSError, RuntimeError, UnicodeError) as error:
            raise Invalid(f"unreadable {path}") from error

    def lines(self, path):
        return self.read(path).splitlines()

    def json(self, path):
        try:
            data = json.loads(self.read(path), parse_float=Decimal, object_pairs_hook=unique)
            require(isinstance(data, dict), "expected a JSON object")
            return data
        except ValueError as error:
            raise Invalid(f"{path}: {error}") from error

    def paths(self, directory, pattern):
        return [p.relative_to(self.root).as_posix()
                for p in sorted((self.root / directory).glob(pattern))]

    def sources(self):
        return ", ".join(f"`{path}`" for path in sorted(self.files)) or "None"


def detect_is_vm(raw):
    def read_vm_flag(path):
        try:
            data = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique)
        except (OSError, ValueError, Invalid):
            return None
        if isinstance(data, dict) and isinstance(data.get("virtualization"), dict):
            flag = data["virtualization"].get("is_vm")
            if type(flag) is bool:
                return flag
        return None

    flag = read_vm_flag(raw / "env.json")
    if flag is not None:
        return flag
    for candidate in sorted(raw.glob("*/*env.json")):
        if read_vm_flag(candidate) is True:
            return True
    return False


def environment(evidence, path, expected=None, require_mount=False):
    data = evidence.json(path)
    require(type(data["schema_version"]) is int and data["schema_version"] == 1,
            "unsupported bench-env schema")
    commit = lookup(data, "git.commit")
    require(isinstance(commit, str) and re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", commit),
            "missing or invalid commit")
    require(lookup(data, "git.dirty") is False, "dirty or unknown checkout")
    is_vm = lookup(data, "virtualization.is_vm")
    require(type(is_vm) is bool, "virtualization status is unverified")
    require(lookup(data, "virtualization.is_wsl") is False,
            "machine is WSL or WSL status is unverified")
    for key in HARDWARE_FIELDS:
        value = lookup(data, key)
        if key == "cpu.frequency_governor" and is_vm:
            valid = value is None or (isinstance(value, str) and bool(value.strip()))
        elif key in MACHINE_NUMBERS:
            valid = type(value) is int and value > 0
        else:
            valid = isinstance(value, str) and bool(value.strip())
        require(valid, f"missing or invalid machine metadata {key}")
    for key in MOUNT_FIELDS:
        value = lookup(data, key)
        if require_mount:
            require(isinstance(value, str) and bool(value.strip()),
                    f"missing or invalid machine metadata {key}")
        else:
            require(value is None or (isinstance(value, str) and bool(value.strip())),
                    f"invalid machine metadata {key}")
    try:
        timestamp = datetime.strptime(data["timestamp_utc"], "%Y-%m-%dT%H:%M:%SZ")
    except (TypeError, ValueError) as error:
        raise Invalid("invalid bench-env timestamp") from error
    require(isinstance(data["systems"], dict) and all(
        value is None or isinstance(value, str) for value in data["systems"].values()),
        "invalid system versions")
    if expected is not None:
        require(commit == lookup(expected, "git.commit"), "stale or mixed commits")
        require(timestamp >= datetime.strptime(expected["timestamp_utc"], "%Y-%m-%dT%H:%M:%SZ"),
                "stale run predates the campaign")
        for key in HARDWARE_FIELDS:
            require(lookup(data, key) == lookup(expected, key), f"machine differs at {key}")
        require(is_vm is lookup(expected, "virtualization.is_vm"),
                "mixed bare-metal and VM runs")
        for key in MOUNT_FIELDS:
            configured, observed = lookup(expected, key), lookup(data, key)
            require(configured is None or configured == observed, f"machine differs at {key}")
        for name, version in data["systems"].items():
            require(name in expected["systems"] and expected["systems"][name] == version,
                    f"system version differs for {name}")
    return data


def mount_identity(env):
    return tuple(lookup(env, key) for key in MOUNT_FIELDS)


def check_no_extra_run_files(evidence, directory, ids):
    id_set = set(ids)
    target_dir = evidence.root / directory
    if not target_dir.is_dir():
        return
    for entry in sorted(target_dir.iterdir()):
        if not entry.is_file():
            continue
        fname = entry.name
        if fname.startswith("run-") or "-run-" in fname:
            match = re.search(r"(?:^|-)run-([0-9]+)(?:[-.]|$)", fname)
            require(match is not None and int(match[1]) in id_set,
                    f"unexpected or extra run file {directory}/{fname}")


def run_ids(evidence, directory, prefix, suffix):
    paths = evidence.paths(directory, f"{prefix}*{suffix}")
    ids = []
    for path in paths:
        match = re.fullmatch(re.escape(prefix) + r"([1-9][0-9]*)" + re.escape(suffix),
                             Path(path).name)
        require(match, f"invalid run filename {path}")
        ids.append(int(match[1]))
    ids.sort()
    require(ids == list(range(1, len(ids) + 1)), "missing numbered run")
    return ids


def reported_inconclusive(lines, pattern):
    for line in lines:
        if re.search(pattern, line):
            raise Invalid(f"producer marked {line}")


def confirm_rounded(lines, key, value, places, suffix=""):
    reported = metric(tokens(selected_line(lines, key + "="), suffix=suffix), key)
    require(abs(reported - value) <= Fraction(1, 2 * 10**places),
            f"{key} disagrees with its underlying metrics")


def legacy_run(hypothesis, lines, h7_mode):
    reported_inconclusive(lines, rf"^{hypothesis}(?:_NOTE)?=INCONCLUSIVE\b")
    if hypothesis == "H1":
        config = tokens(selected_line(lines, "h1: "), prefix="h1: ")
        used = metric(tokens(selected_line(lines, "index_used_slots=")), "index_used_slots", True, True)
        size = metric(tokens(selected_line(lines, "index_bytes=")), "index_bytes", True, True)
        require(used == metric(config, "keys", True, True), "index was not full")
        confirm_rounded(lines, "H1", size / used, 4, suffix=" bytes per key")
        config.pop("port", None)
        return config, [size / used]
    if hypothesis in ("H2", "H3"):
        config_line = [line for line in lines if line.startswith(("h2: ", "h3: "))]
        require(len(config_line) == 1, "missing trace configuration")
        # Only the TTL-enabled run is the store configuration from the design.
        on = lines.index(selected_line(lines, "run=ttl_classes_on"))
        off = lines.index(selected_line(lines, "run=ttl_classes_off"))
        require(on < off, "invalid TTL run order")
        block = lines[on:off]
        counters = tokens(" ".join(block))
        trace, separator, parameters = config_line[0].partition(" k=")
        require(separator and trace.split(": ", 1)[1].startswith("trace_file="),
                "missing trace settings")
        config = {"trace_file": trace.split("=", 1)[1], **tokens("k=" + parameters)}
        seconds = metric(config, "trace_seconds", True, True)
        require(seconds >= 86400, "H2/H3 trace duration must be at least 24 hours")
        speed = metric(config, "k", True)
        require(100 * metric(counters, "replayed_s", integer=True) >= 95 * seconds,
                "trace ended early")
        require(100 * speed * metric(counters, "behind_s") <= 5 * seconds,
                "replay fell behind the server clock")
        for key in ("err_corrupt", "err_read", "err_full"):
            require(metric(counters, key, integer=True) == 0, f"replay reported {key}")
        if hypothesis == "H2":
            value = ratio(metric(counters, "ssd_bytes_c", integer=True),
                          metric(counters, "client_bytes_cache", integer=True))
        else:
            expired = metric(counters, "cseg_freed_expired", integer=True)
            evicted = metric(counters, "cseg_freed_evicted", integer=True)
            value = 100 * ratio(expired, expired + evicted)
        confirm_rounded(block, hypothesis, value, 4 if hypothesis == "H2" else 2)
        return config, [value]
    if hypothesis == "H4":
        config = tokens(selected_line(lines, "h4: "), prefix="h4: ")
        require(metric(config, "fill_pct") == 75, "SSD fill was not 75%")
        require(metric(config, "overwrite_mult") >= 3, "H4 overwrite_mult must be at least 3")
        counters = tokens(selected_line(lines, "zipf099_ssd_bytes_d0="))
        for key in ("full_ssd", "err_corrupt", "err_read"):
            require(metric(counters, key, integer=True) == 0, f"overwrite reported {key}")
        written = sum(metric(counters, key, integer=True) for key in (
            "zipf099_ssd_bytes_d0", "ssd_bytes_d1", "ssd_bytes_d2", "ssd_bytes_ckpt"))
        config.pop("seed", None)
        config.pop("free_bytes", None)
        value = ratio(written, metric(counters, "client_bytes_durable", integer=True))
        confirm_rounded(lines, "H4", value, 4)
        return config, [value]
    if hypothesis == "H7":
        require(h7_mode in ("BATCHED", "DEPTH1"), "H7 ratio selection awaits human approval")
        config = tokens(selected_line(lines, "h7: "), prefix="h7: ")
        require(metric(config, "physical_cores", True, True) >= 16, "H7 requires 16 physical cores")
        limit = tokens(selected_line(lines, f"H7_{h7_mode}_RATIO="))
        require(limit.get("limit") == "server", f"H7 {h7_mode.lower()} run was not server-limited")
        prefix = f"H7_8SHARDS_{h7_mode}_"
        rates = [metric(tokens(selected_line(lines, prefix + dist + "_OPS_PER_S=")),
                        prefix + dist + "_OPS_PER_S", True) for dist in ("ZIPF", "UNIFORM")]
        value = ratio(*rates)
        confirm_rounded(lines, f"H7_{h7_mode}_RATIO", value, 4)
        return config, [100 * value]
    config = tokens(selected_line(lines, "h8: "), prefix="h8: ")
    require(metric(config, "gb") == 80, "recovery data was not 80 GB")
    require(0 <= 80_000_000_000 - 1072 * metric(config, "keys", True, True) < 1072,
            "recovery key count does not match 80 decimal GB of encoded records")
    require(config["platform"] == "Linux", "recovery requires native Linux")
    rounds = [tokens(line) for line in lines if line.startswith("round=")]
    ids = [metric(run, "round", True, True) for run in rounds]
    require(ids == list(range(1, len(rounds) + 1))
            and len(rounds) == metric(config, "rounds", True, True),
            "missing, duplicate or incomplete recovery rounds")
    require(len(rounds) >= H8_ROUNDS, f"requires at least {H8_ROUNDS} recovery rounds")
    for run in rounds:
        metric(run, "recover_replayed", True, True)
        metric(run, "load_ssd_bytes_d0", True, True)
    values = [metric(run, "recovery_s", True) for run in rounds]
    confirm_rounded(lines, "H8_MEDIAN_S", median(values), 3)
    confirm_rounded(lines, "H8_MAX_S", max(values), 3)
    metric(tokens(selected_line(lines, "ssd_bytes_ckpt=")), "ckpt_count", True, True)
    for key in ("seed", "rounds", "free_bytes", "shard_gb"):
        config.pop(key, None)
    return config, values


@dataclass
class Result:
    evidence: Evidence
    values: list = field(default_factory=list)
    issues: list = field(default_factory=list)
    notes: list = field(default_factory=list)
    decision: object = None
    comparison: object = None
    runs: int = 0

    def issue(self, name, error):
        self.issues.append(f"{name}: {error}")

    def hypothesis_row(self, key, threshold, is_vm=False):
        at_most, limit, unit = threshold
        threshold_text = f"{'<=' if at_most else '>='} {render_number(limit)}"
        if unit:
            threshold_text += unit if unit == "%" else f" {unit}"
        if self.issues:
            mid, bounds, point, verdict = ("Unavailable", "Unavailable", "Unavailable", "INCONCLUSIVE")
        else:
            mid, bounds = spread(self.values)
            if self.comparison is not None and self.comparison != limit**3 and self.decision == limit:
                point = f"cube root of {self.comparison}"
            else:
                point = render_number(self.decision, limit)
            comparable = self.comparison if self.comparison is not None else self.decision
            cutoff = limit ** 3 if self.comparison is not None else limit
            met = comparable <= cutoff if at_most else comparable >= cutoff
            verdict = "MET" if met else "MISSED"
        if is_vm:
            mid = tag_vm(mid, True)
            bounds = tag_vm(bounds, True)
            point = tag_vm(point, True)
            verdict = f"{verdict} (VM)"
        detail = ". ".join(self.issues) if self.issues else ("; ".join(self.notes) or "Complete")
        return (key, threshold_text, mid, bounds, self.runs, point, verdict,
                detail, self.evidence.sources())


def read_legacy(root, expected, hypothesis):
    result = Result(Evidence(root))
    evidence = result.evidence
    directory = hypothesis.lower()
    if hypothesis in ("H2", "H3"):
        has_own = (root / directory).exists()
        has_shared = (root / "h2-h3").exists()
        if has_own and has_shared:
            result.issue(directory, f"conflicting directories {directory}/ and h2-h3/ both exist")
            return result
        if not has_own:
            directory = "h2-h3"
    config = None
    mount = None
    h7_mode = None
    try:
        ids = run_ids(evidence, directory, "run-", ".log")
        if hypothesis == "H7" and (root / directory / "selection.txt").is_file():
            h7_mode = evidence.read(f"{directory}/selection.txt").strip().upper()
        result.runs = 0 if hypothesis == "H8" else len(ids)
        for index in ids:
            base = f"{directory}/run-{index}"
            try:
                lines = evidence.lines(f"{base}.log")
                if hypothesis == "H8":
                    result.runs += sum(line.startswith("round=") for line in lines)
                current, values = legacy_run(hypothesis, lines, h7_mode)
                env = environment(evidence, f"{base}-env.json", expected, require_mount=True)
                current_mount = mount_identity(env)
                if mount is None:
                    mount = current_mount
                require(current_mount == mount, "mount configuration differs across runs")
                if config is None:
                    config = current
                require(current == config, "mixed measurement configurations")
                result.values.extend(values)
            except (Invalid, KeyError, TypeError, IndexError) as error:
                result.issue(base + ".log", error)
        if not ids:
            result.issues.append(f"missing runs in {directory}/")
        elif hypothesis != "H8" and len(ids) < MIN_RUNS:
            result.issues.append(f"requires at least {MIN_RUNS} runs")
        if set(run_ids(evidence, directory, "run-", "-env.json")) - set(ids):
            result.issues.append("run metadata exists without its measurement log")
        check_no_extra_run_files(evidence, directory, ids)
        if result.values:
            result.decision = median(result.values)
    except (Invalid, KeyError, TypeError) as error:
        result.issue(directory, error)
    return result


def read_h7_4shard(root, expected):
    """Collect 4-shard diagnostic numbers when H7 ran on < 16 physical cores."""
    if expected is None:
        return None
    directory = "h7"
    evidence = Evidence(root)
    try:
        ids = run_ids(evidence, directory, "run-", ".log")
        if not ids:
            return None
        if set(run_ids(evidence, directory, "run-", "-env.json")) - set(ids):
            return None
        check_no_extra_run_files(evidence, directory, ids)
        config = None
        mount = None
        uniforms, zipfs, batched_pcts, depth1_pcts = [], [], [], []
        batched_limits, depth1_limits = [], []
        for index in ids:
            base = f"{directory}/run-{index}"
            lines = evidence.lines(f"{base}.log")
            reported_inconclusive(lines, r"^H7=INCONCLUSIVE\b")
            current = tokens(selected_line(lines, "h7: "), prefix="h7: ")
            if metric(current, "physical_cores", True, True) >= 16:
                return None
            env = environment(evidence, f"{base}-env.json", expected, require_mount=True)
            current_mount = mount_identity(env)
            if mount is None:
                mount = current_mount
            require(current_mount == mount, "mount configuration differs across runs")
            if config is None:
                config = current
            require(current == config, "mixed measurement configurations")
            u4 = metric(tokens(selected_line(lines, "H7_4SHARDS_BATCHED_UNIFORM_OPS_PER_S=")),
                        "H7_4SHARDS_BATCHED_UNIFORM_OPS_PER_S", True)
            z4 = metric(tokens(selected_line(lines, "H7_4SHARDS_BATCHED_ZIPF_OPS_PER_S=")),
                        "H7_4SHARDS_BATCHED_ZIPF_OPS_PER_S", True)
            b_toks = tokens(selected_line(lines, "H7_4SHARDS_BATCHED_RATIO="))
            require("limit" in b_toks, "missing 4-shard batched limit")
            r4 = ratio(z4, u4)
            confirm_rounded(lines, "H7_4SHARDS_BATCHED_RATIO", r4, 4)
            d_toks = tokens(selected_line(lines, "H7_4SHARDS_DEPTH1_RATIO="))
            require("limit" in d_toks, "missing 4-shard depth-1 limit")
            dr4 = metric(d_toks, "H7_4SHARDS_DEPTH1_RATIO", True)
            uniforms.append(u4)
            zipfs.append(z4)
            batched_pcts.append(100 * r4)
            depth1_pcts.append(100 * dr4)
            batched_limits.append(b_toks["limit"])
            depth1_limits.append(d_toks["limit"])
        return {
            "runs": len(ids),
            "uniform": uniforms,
            "zipf": zipfs,
            "batched_pct": batched_pcts,
            "depth1_pct": depth1_pcts,
            "batched_limit": ", ".join(dict.fromkeys(batched_limits)),
            "depth1_limit": ", ".join(dict.fromkeys(depth1_limits)),
            "sources": evidence.sources(),
        }
    except (Invalid, KeyError, TypeError, IndexError, ArithmeticError):
        return None


def read_h6(root, expected, is_vm=False):
    result = Result(Evidence(root))
    evidence = result.evidence
    plp = None
    metrics = {name: [] for name in (
        "Fallocate fsync p99", "Overwrite fsync p99", "Durable PUT 1 connection p99",
        "Durable PUT 64 connections p99", "Durable PUT half-load p99")}
    try:
        directory = "h6"
        if (root / directory / "campaign.log").exists():
            reported_inconclusive(evidence.lines(f"{directory}/campaign.log"), r"^H6=INCONCLUSIVE\b")
        info = evidence.json(f"{directory}/h6-summary.json")
        if info.get("plp") in ("yes", "no"):
            plp = info["plp"]
        ids = run_ids(evidence, directory, "fsync-floor-run-", ".txt")
        result.runs = len(ids)
        require(type(info["schema_version"]) is int and info["schema_version"] == 1,
                "unsupported H6 summary schema")
        if is_vm:
            require(info["validity"] == "vm"
                    and info["diagnostic_reasons"] in ([], ["virtual_machine"]),
                    f"producer marked H6 {info['validity']}: {info['diagnostic_reasons']}")
        else:
            require(info["validity"] == "bare_metal_ready" and info["diagnostic_reasons"] == [],
                    f"producer marked H6 {info['validity']}: {info['diagnostic_reasons']}")
        require(metric(info, "runs", True, True) == len(ids), "H6 summary run count differs")
        require(len(ids) >= MIN_RUNS, f"requires at least {MIN_RUNS} runs")
        for prefix, suffix in (("put-c1-run-", ".txt"), ("put-c64-run-", ".txt"),
                               ("put-half-run-", ".txt"), ("run-", "-env.json")):
            require(ids == run_ids(evidence, directory, prefix, suffix),
                    f"H6 run indices differ for {prefix}*{suffix}")
        if evidence.paths(directory, "server-run-*.log"):
            require(ids == run_ids(evidence, directory, "server-run-", ".log"),
                    "H6 server logs do not match runs")
        check_no_extra_run_files(evidence, directory, ids)
        require(plp, "drive power loss protection is unknown")
        h6_env = environment(evidence, f"{directory}/env.json", expected, require_mount=True)
        mount = mount_identity(h6_env)
        configs = {}
        for index in ids:
            run_env = environment(evidence, f"{directory}/run-{index}-env.json",
                                  expected, require_mount=True)
            require(mount_identity(run_env) == mount, "mount configuration differs across runs")
            paths = [f"{directory}/{name}-run-{index}.txt"
                     for name in ("fsync-floor", "put-c1", "put-c64", "put-half")]
            runs = []
            for path in paths:
                lines = evidence.lines(path)
                reported_inconclusive(lines, r"=INCONCLUSIVE\b")
                runs.append(sectioned(lines))
            floor, c1, c64, half = runs
            p, f = floor["params"], floor["result"]
            require(p["command"] == "fsync-floor" and p["mode"] == "both"
                    and metric(p, "iters", True, True) == metric(f, "iters", True, True) == 100000
                    and metric(p, "block_size", True, True) == metric(f, "block_size", True, True) == 4096
                    and f["o_direct"] == "true" and info["o_direct"] is True,
                    "H6 floor requires both modes and standard direct I/O")
            for run, conns, mode in ((c1, 1, "closed"), (c64, 64, "closed"), (half, 64, "open")):
                p, r = run["params"], run["result"]
                require(p["command"] == "mix" and metric(p, "conns", True, True) == conns
                        and p["mode"] == mode and metric(p, "durable_pct", integer=True) == 100
                        and metric(p, "get_pct", integer=True) == 0,
                        "invalid H6 durable PUT configuration")
                if "threads" in p:
                    require(metric(p, "threads", True, True) == conns,
                            "H6 PUT threads disagrees with conns")
                for req_key in ("keys", "key_size", "value_size", "transport"):
                    require(req_key in p, f"missing H6 PUT parameter {req_key}")
                done_ops = metric(r, "ops", True, True)
                elapsed_s = metric(r, "elapsed_s", True)
                ops_per_s = metric(r, "ops_per_s", True)
                validate_completed_work(done_ops, elapsed_s, ops_per_s, "H6 PUT")
                for key in ("err_full", "err_corrupt", "latency_over_100s"):
                    require(metric(r, key, integer=True) == 0, f"H6 PUT saw {key}")
                config = {key: value for key, value in p.items()
                          if key not in ("port", "dir", "rate", "seed", "conns", "threads", "mode")}
                require(config == configs.setdefault("shared", config),
                        "mixed H6 configurations")
            rate = metric(half["params"], "rate", True)
            saturation = metric(c64["result"], "ops_per_s", True)
            require(abs(rate - max(1, saturation / 2)) <= Fraction(1, 200),
                    "open-loop rate is not half of saturation")
            half_ops_per_s = metric(half["result"], "ops_per_s", True)
            require(abs(half_ops_per_s - rate) * 100 <= 2 * rate,
                    "H6 open-loop achieved rate differs from requested rate by more than 2%")
            values = [metric(f, "fallocate_p99_us", True), metric(f, "overwrite_p99_us", True)]
            values += [metric(run["result"], "p99_us", True) for run in (c1, c64, half)]
            for series, value in zip(metrics.values(), values):
                series.append(value)
            result.values.append(values[-1] / values[0])
        put_p99 = median(metrics["Durable PUT half-load p99"])
        floor_p99 = median(metrics["Fallocate fsync p99"])
        result.decision = put_p99 / floor_p99
        # bench-h6.sh prints the two medians with %.6g before dividing them.
        producer_ratio = float(format(float(put_p99), ".6g")) / float(format(float(floor_p99), ".6g"))
        require(metric(info, "h6_ratio") == Fraction(Decimal(f"{producer_ratio:.3f}")),
                "H6 summary ratio differs from per-run results")
        return result, metrics, plp
    except (Invalid, KeyError, TypeError, ArithmeticError) as error:
        result.issue("h6", error)
        return result, {}, plp


@dataclass
class Comparison:
    result: Result
    metrics: dict = field(default_factory=lambda: {label: [] for label in (
        "ops_per_s", "p99_us", "bytes_written", "hit_rate_cache", "ram_peak_bytes", "ops_per_cpu_s")})
    memory: Fraction = None
    shards: int = None
    config: dict = None
    report_params: dict = None
    reports: list = field(default_factory=list)
    mount: tuple = None
    preparation: str = None
    fixed_timing: tuple = None
    fixed_mounted: bool = False
    attempt_statuses: dict = field(default_factory=dict)
    attempt_counts: list = field(default_factory=list)
    prior_failures: list = field(default_factory=list)

    def row(self, name, is_vm=False):
        result = self.result
        core_keys = ("ops_per_s", "p99_us", "bytes_written", "hit_rate_cache", "ram_peak_bytes")
        missing = [key for key in core_keys if not self.metrics[key]]
        detail = ". ".join(result.issues + result.notes) or (
            "Missing " + ", ".join(missing) if missing else "Complete")
        if result.issues:
            shards_cell = "Unavailable"
        elif name.startswith("emberkv-"):
            shards_cell = str(self.shards) if self.shards is not None else "Unavailable"
        else:
            shards_cell = "na"
        return (name, result.runs,
                *(tag_vm(interval(self.metrics[key]), is_vm) if not result.issues else "Unavailable"
                  for key in core_keys),
                tag_vm(render_number(self.memory), is_vm) if not result.issues else "Unavailable",
                shards_cell,
                tag_vm(interval(self.metrics["ops_per_cpu_s"]), is_vm) if not result.issues else "Unavailable",
                detail, result.evidence.sources())


def compare_summary(summary, field, values, exact=False):
    raw = [number(value) for value in summary[field]["runs"]]
    require(raw == values, f"{field} summary disagrees with run metrics")
    checks = {"median": median(values), "min": min(values), "max": max(values),
              "range": max(values) - min(values)}
    for name, value in checks.items():
        recorded = number(summary[field][name])
        # The throughput summary is computed in awk using binary floating point.
        tolerance = 0 if exact else max(values) / 10**14
        require(abs(recorded - value) <= tolerance, f"{field} summary {name} disagrees")


def kv_file(evidence, path, label="file"):
    pairs = []
    for line in evidence.lines(path):
        key, sep, value = line.partition("=")
        require(key and sep and value, f"invalid {label} line")
        pairs.append((key, value))
    return unique(pairs)


def trace_stats_names(evidence, directory):
    """Return (present, before_prefix, before_suffix, after_prefix, after_suffix)."""
    runbook = bool(evidence.paths(directory, "run-*-stats-before.txt")
                   or evidence.paths(directory, "run-*-stats-after.txt"))
    campaign = bool(evidence.paths(directory, "stats-before-run-*.txt")
                    or evidence.paths(directory, "stats-after-run-*.txt"))
    require(not (runbook and campaign), "trace stats snapshots under both file names")
    if runbook:
        return True, "run-", "-stats-before.txt", "run-", "-stats-after.txt"
    if campaign:
        return True, "stats-before-run-", ".txt", "stats-after-run-", ".txt"
    return False, "", "", "", ""


def trace_hit_rate(evidence, before, after):
    if not any((evidence.root / path).exists() for path in (before, after)):
        return None
    start = kv_file(evidence, before, "STATS")
    end = kv_file(evidence, after, "STATS")
    get, ram, ssd, miss = [
        metric(end, key, integer=True) - metric(start, key, integer=True)
        for key in ("get_cache", "hit_ram_cache", "hit_ssd_cache", "miss_cache")]
    require(min(ram, ssd, miss) >= 0 and get == ram + ssd + miss, "invalid cache GET counter deltas")
    return ratio(ram + ssd, get)


def memory_peak_bytes(evidence, path):
    fields = kv_file(evidence, path, "memory-peak")
    peak = metric(fields, "memory_peak_bytes", True, True)
    if "memory_current_bytes" in fields:
        metric(fields, "memory_current_bytes", integer=True)
    return peak


def validate_trace_summary(evidence, path):
    fields = kv_file(evidence, path, "trace-summary")
    metric(fields, "sent", True, True)
    require(metric(fields, "err_full", integer=True) == 0, "trace summary reported err_full")
    replayed = metric(fields, "replayed_s", integer=True)
    require(100 * (replayed + 1) >= 95 * TRACE_MIN_SECONDS,
            "trace replay span ended early")
    require("speed" in fields, "trace summary missing speed")
    speed = metric(fields, "speed", True)
    behind = metric(fields, "behind_s")
    span = max(replayed, Fraction(TRACE_MIN_SECONDS))
    require(100 * speed * behind <= 5 * span,
            "trace replay fell behind the server clock")


def bench_report_name(evidence, name):
    """(prefix, suffix) of the emberkv report files: the campaign name or the runbook name."""
    runbook = bool(evidence.paths(name, "run-*-emberkv-report.txt"))
    require(not (runbook and evidence.paths(name, "emberkv-report-run-*.txt")),
            "benchmark reports under both file names")
    return ("run-", "-emberkv-report.txt") if runbook else ("emberkv-report-run-", ".txt")


def validate_completed_work(ops_count, elapsed_s, ops_per_s, label):
    require(ops_count >= MIN_OPS, f"{label} completed too few operations")
    require(elapsed_s >= MIN_SECONDS, f"{label} measured duration too short")
    computed = ratio(ops_count, elapsed_s)
    require(abs(ops_per_s - computed) <= Fraction(1, 2) + computed * Fraction(1, 1000),
            f"{label} ops_per_s disagrees with ops and elapsed_s")


CPU_KEYS = ("cpu_user_s", "cpu_sys_s", "cpu_s", "ops_per_cpu_s")


def validate_cpu_metrics(fields, done_ops, label):
    present = [key for key in CPU_KEYS if key in fields]
    if not present:
        return None, None
    require(len(present) == len(CPU_KEYS), f"{label} has partial CPU time fields")
    cpu_user = metric(fields, "cpu_user_s")
    cpu_sys = metric(fields, "cpu_sys_s")
    cpu_total = metric(fields, "cpu_s")
    require(cpu_user + cpu_sys == cpu_total, f"{label} cpu_s disagrees with cpu_user_s + cpu_sys_s")
    if fields["ops_per_cpu_s"] == "na":
        require(cpu_total == 0, f"{label} ops_per_cpu_s is na with positive cpu_s")
        return cpu_total, None
    require(cpu_total > 0, f"{label} cpu_s must be positive")
    ops_per_cpu = metric(fields, "ops_per_cpu_s", True)
    computed = ratio(done_ops, cpu_total)
    require(abs(ops_per_cpu - computed) <= Fraction(1, 2) + computed * Fraction(1, 1000),
            f"{label} ops_per_cpu_s disagrees with ops and cpu_s")
    return cpu_total, ops_per_cpu


def validate_warmup_section(warmup):
    count = int(metric(warmup, "windows", True, True).numerator)
    require(count >= WARMUP_STABLE_WINDOWS, "benchmark report warm-up has too few windows")
    metric(warmup, "elapsed_s", True)
    spread_pct = metric(warmup, "stable_spread_pct")
    require(spread_pct <= WARMUP_STABLE_SPREAD_PCT, "benchmark report warm-up spread exceeds 5%")
    window_rates = [metric(warmup, f"window_{i}_ops_per_s", True) for i in range(1, count + 1)]
    tail = window_rates[-WARMUP_STABLE_WINDOWS:]
    mean_rate = sum(tail) / WARMUP_STABLE_WINDOWS
    # emberkv-bench prints window rates to 1 decimal place (half-ULP 0.05) and
    # stable_spread_pct to 2 decimal places (half-ULP 0.005).
    eps = Fraction(1, 20)
    sp_eps = Fraction(1, 200)
    lo_diff = max(Fraction(0), max(tail) - min(tail) - 2 * eps)
    lo_spread = 100 * lo_diff / (mean_rate + eps)
    require(lo_spread <= WARMUP_STABLE_SPREAD_PCT,
            "benchmark report warm-up tail windows are not stable")
    require(spread_pct + sp_eps >= lo_spread,
            "benchmark report warm-up stable_spread_pct disagrees with tail windows")
    if mean_rate > eps:
        hi_spread = 100 * (max(tail) - min(tail) + 2 * eps) / (mean_rate - eps)
        require(spread_pct <= hi_spread + sp_eps,
                "benchmark report warm-up stable_spread_pct disagrees with tail windows")


def merge_bench_report(evidence, name, index, normalized, ops, required=False):
    prefix, suffix = bench_report_name(evidence, name)
    path = f"{name}/{prefix}{index}{suffix}"
    if not required and not (evidence.root / path).exists():
        return None
    lines = evidence.lines(path)
    reported_inconclusive(lines, r"=INCONCLUSIVE\b")
    sections = sectioned(lines)
    fields = sections["result"]
    require(metric(fields, "ops_per_s", True) == ops, "benchmark report disagrees with throughput")
    done_ops = metric(fields, "ops", True, True)
    done_reqs = metric(fields, "requests", True, True)
    require(done_reqs >= done_ops, "benchmark report requests below ops")
    elapsed_s = metric(fields, "elapsed_s", True)
    validate_completed_work(done_ops, elapsed_s, ops, "benchmark report")
    if "ops" in normalized:
        require(metric(normalized, "ops", True, True) == done_ops,
                "measure log disagrees with benchmark report ops")
    if "elapsed_s" in normalized:
        require(metric(normalized, "elapsed_s", True) == elapsed_s,
                "measure log disagrees with benchmark report elapsed_s")
    for key in ("err_full", "err_corrupt", "latency_over_100s"):
        require(metric(fields, key, integer=True) == 0, f"benchmark report saw {key}")
    for key in ("hit_durable", "miss_durable"):
        metric(fields, key, integer=True)
    if "warmup" in sections and "fixed_warmup_seconds" not in sections["params"]:
        validate_warmup_section(sections["warmup"])
    for key in ("p99_us", "hit_rate_cache"):
        value = fields[key]
        if key in normalized:
            require(normalized[key] == value == "na" or number(normalized[key]) == number(value),
                    f"measure log disagrees with benchmark report {key}")
        normalized[key] = value
    if any(key in fields for key in CPU_KEYS):
        validate_cpu_metrics(fields, done_ops, "benchmark report")
        for key in CPU_KEYS:
            value = fields[key]
            if key in normalized:
                require(normalized[key] == value == "na" or number(normalized[key]) == number(value),
                        f"measure log disagrees with benchmark report {key}")
            normalized[key] = value
    elif any(key in normalized for key in CPU_KEYS):
        raise Invalid("measure log has CPU time fields absent from benchmark report")
    if "per_shard" in sections and "shards" in sections["params"]:
        nshards = int(metric(sections["params"], "shards", True, True))
        per_shard = sections["per_shard"]
        require(len(per_shard) == 2 * nshards, "benchmark report per_shard count disagrees with shards")
        shard_total = 0
        for s in range(nshards):
            s_ops = metric(per_shard, f"shard_{s}_ops", integer=True)
            s_rate = metric(per_shard, f"shard_{s}_ops_per_s")
            s_computed = ratio(s_ops, elapsed_s)
            require(abs(s_rate - s_computed) <= Fraction(1, 2) + s_computed * Fraction(1, 1000),
                    "benchmark report per_shard ops_per_s disagrees with shard ops and elapsed_s")
            shard_total += int(s_ops)
        require(shard_total == done_ops, "benchmark report per_shard ops sum disagrees with total ops")
    return sections


def read_h5_memory_events(evidence, path, status):
    lines = [line.split() for line in evidence.lines(path)]
    require(all(len(fields) == 2 for fields in lines), "invalid H5 memory.events")
    events = unique(lines)
    kills = metric(events, "oom_kill", integer=True)
    group_kills = metric({"oom_group_kill": 0, **events}, "oom_group_kill", integer=True)
    require(status != "OK" or kills + group_kills == 0,
            f"H5 successful attempt lacks clean cgroup memory evidence ({path})")


def read_h5_attempts(comparison, name, summary):
    evidence = comparison.result.evidence
    archives = set(evidence.paths(name, "run-*-attempt-*"))
    require(archives or not comparison.fixed_mounted, "fixed mounted H5 needs attempt history")
    requested = int(metric(summary, "runs_requested", True, True))
    if archives:
        require(len(archives) >= requested, "missing H5 attempt")
        ids = range(1, requested + 1)
    else:
        ids = run_ids(evidence, name, "run-", "-metrics")
        require(len(ids) == requested, "run count disagrees with summary")
    by_run = {index: {} for index in ids}
    for path in sorted(archives):
        match = re.fullmatch(r"run-([1-9][0-9]*)-attempt-([1-9][0-9]*)", Path(path).name)
        require(match, "invalid H5 attempt filename")
        index, attempt = map(int, match.groups())
        require(index in by_run, "extra H5 attempt")
        status = evidence.read(f"{path}/run-{index}-status.txt").strip()
        require(status == "OK" or re.fullmatch(r"FAILED \([^\n]+\)(?: \(cleanup failed\))?", status),
                "invalid H5 attempt status")
        by_run[index][attempt] = status
    for suffix in ("status", "memory-events"):
        for path in evidence.paths(name, f"run-*-{suffix}.txt"):
            match = re.fullmatch(rf"run-([1-9][0-9]*)-{suffix}\.txt", Path(path).name)
            require(match and int(match[1]) in ids, f"extra or invalid H5 evidence {path}")
    current = []
    for index, attempts in by_run.items():
        if not archives:
            attempts[1] = "OK"
        count = len(attempts)
        require(count > 0 and sorted(attempts) == list(range(1, count + 1)), "missing H5 attempt")
        current.append(attempts[count])
        comparison.attempt_statuses.update({(index, n): status for n, status in attempts.items()})
        if archives:
            comparison.attempt_counts.append(count)
        comparison.prior_failures.extend(
            dict(run=index, attempt=n, status=attempts[n])
            for n in range(1, count) if attempts[n] != "OK")
    if archives:
        failure_count = len(comparison.prior_failures)
        comparison.result.notes.append(
            f"{sum(comparison.attempt_counts)} attempts ({', '.join(map(str, comparison.attempt_counts))} per run)"
            f", {failure_count} earlier failure{'s' if failure_count != 1 else ''}")
        for failure in comparison.prior_failures:
            comparison.result.notes.append(
                f"run {failure['run']} attempt {failure['attempt']}: {failure['status']}")
    counts = comparison.attempt_counts or [1] * len(ids)
    expected = dict(attempt_counts=counts, attempts=sum(counts),
                    prior_failures=comparison.prior_failures, run_statuses=current)
    for key, value in expected.items():
        if comparison.fixed_mounted or key in summary:
            require(summary[key] == value, "H5 attempt history disagrees with summary")
    if archives:
        require((summary["status"] == "ok") == all(status == "OK" for status in current),
                "H5 attempt history disagrees with summary")
    for index, attempts in by_run.items():
        base = f"run-{index}"
        if archives:
            for n, status in sorted(attempts.items()):
                archive = f"{name}/{base}-attempt-{n}"
                filename = f"{base}-memory-events.txt"
                if (comparison.fixed_mounted and status == "OK") or evidence.paths(archive, filename):
                    read_h5_memory_events(evidence, f"{archive}/{filename}", status)
            archive = f"{name}/{base}-attempt-{len(attempts)}"
            root_files = {Path(path).name for path in evidence.paths(name, f"{base}-*")
                          if path not in archives}
            attempt_files = {Path(path).name for path in evidence.paths(archive, f"{base}-*")}
            require(root_files == attempt_files, "latest H5 attempt files disagree with archive")
            for filename in sorted(root_files):
                require(evidence.read(f"{name}/{filename}") == evidence.read(f"{archive}/{filename}"),
                        f"latest H5 attempt disagrees with archive ({filename})")
        elif evidence.paths(name, f"{base}-status.txt"):
            path = f"{name}/{base}-status.txt"
            status = evidence.read(path).strip()
            require(status == "OK", f"H5 {base}-status.txt records {status}")
        if not archives and evidence.paths(name, f"{base}-memory-events.txt"):
            read_h5_memory_events(evidence, f"{name}/{base}-memory-events.txt", "OK")


def read_h5_run_order(evidence, comparisons):
    path = "run-order.tsv"
    fixed_mounted = any(comparisons[name].fixed_mounted for name in H5_NAMES)
    if not fixed_mounted and not evidence.paths(".", path):
        return
    header, *lines = evidence.lines(path) or [""]
    legacy = header == "workload\trun\tsystem\tstatus" and not fixed_mounted
    require(legacy or header == "workload\trun\tattempt\tsystem\tstatus", "invalid run-order.tsv header")
    expected = {}
    for name in H5_NAMES:
        for (index, attempt), status in comparisons[name].attempt_statuses.items():
            expected[name[-1].upper(), str(index), str(attempt), name.split("-", 1)[0]] = status
    rows = []
    for line in lines:
        fields = line.split("\t")
        require(len(fields) == (4 if legacy else 5), "invalid run-order.tsv row")
        if legacy:
            fields.insert(2, "1")
        *key, status = fields
        require(status == "OK", f"run-order.tsv records {status}")
        rows.append((tuple(key), status))
    require(unique(rows) == expected, "run-order.tsv disagrees with H5 attempt history")


FIXED_H5_TIMING = ("conns", "seconds", "seed", "fixed_warmup_seconds", "sample_seconds")


def same_fixed_timing(left, right):
    if left is None or right is None:
        return left is right
    return all(abs(a - b) <= (b / 200000 if key in ("seconds", "fixed_warmup_seconds") else 0)
               for key, a, b in zip(FIXED_H5_TIMING, left, right))


def validate_fixed_h5(params, result, warm, measure):
    timing = tuple(metric(params, key, positive=key != "seed") for key in FIXED_H5_TIMING)
    _, seconds, _, warm_seconds, sample_seconds = timing
    require(MIN_SECONDS <= seconds <= 86400 and 0 < warm_seconds <= 86400 and sample_seconds == 5,
            "invalid fixed H5 phase durations")
    require(metric(warm, "elapsed_s", True) + Fraction(1, 10**6) >= warm_seconds,
            "H5 fixed warm-up ended early")
    for samples, duration in ((warm, warm_seconds), (measure, seconds)):
        count = ceil(duration / sample_seconds)
        require(metric(samples, "windows", True, True) == count, "H5 throughput sample count disagrees")
        rates = [metric(samples, f"window_{i}_ops_per_s") for i in range(1, count + 1)]
        require(metric(samples, "min_ops_per_s") == min(rates)
                and metric(samples, "max_ops_per_s") == max(rates),
                "H5 throughput sample bounds disagree")
    elapsed = metric(result, "elapsed_s", True)
    require(Fraction(9, 10) * seconds <= elapsed <= Fraction(11, 10) * seconds,
            "H5 measurement duration disagrees with requested window")
    for key in ("miss_durable", "err_full", "err_corrupt", "latency_over_100s"):
        require(metric(result, key, integer=True) == 0, f"H5 fixed run reported {key}")
    metric(result, "hit_durable", positive=True, integer=True)
    return timing


def read_comparison(root, expected, name):
    result = Result(Evidence(root))
    comparison = Comparison(result)
    evidence = result.evidence
    try:
        summary = evidence.json(f"{name}/summary.json")
        require(type(summary["schema_version"]) is int and summary["schema_version"] == 1
                and summary["name"] == name,
                "unsupported summary schema or name differs from directory")
        if name in H5_NAMES:
            comparison.fixed_mounted = summary.get("warmup_mode") == "fixed"
            read_h5_attempts(comparison, name, summary)
        fixed_mounted = comparison.fixed_mounted
        require(summary["status"] == "ok", f"producer status {summary['status']}: {summary['error']}")
        prep = summary["preparation"]
        allowed_preps = ("blkdiscard", "mkfs", "both", "none") if name in H5_NAMES else ("blkdiscard", "mkfs", "both")
        require(prep in allowed_preps, "producer omitted drive preparation")
        comparison.preparation = prep
        require(summary["cgroup_mode"] in ("dir", "systemd"), "unknown cgroup mode")
        comparison.memory = metric(summary, "mem_limit_bytes", True, True)
        expected_runs = metric(summary, "runs_requested", True, True)
        ids = run_ids(evidence, name, "run-", "-metrics")
        result.runs = len(ids)
        require(len(ids) == expected_runs, "run count disagrees with summary")
        require(len(ids) >= MIN_RUNS, f"requires at least {MIN_RUNS} runs")
        require(ids == run_ids(evidence, name, "run-", "-measure.log"), "measure logs do not match runs")
        require(ids == run_ids(evidence, name, "run-", "-env.json"), "environment snapshots do not match runs")
        require(not evidence.paths(name, "run-*-counter-error"), "run recorded a drive counter error")
        prefix, suffix = bench_report_name(evidence, name)
        if comparison.attempt_counts and name.startswith("emberkv-h5-ycsb-"):
            require(prefix == "run-", "H5 benchmark report is missing from archived attempt files")
        require_report = (name in EMBERKV_REPORT_REQUIRED
                          or bool(evidence.paths(name, f"{prefix}*{suffix}")))
        if require_report:
            require(ids == run_ids(evidence, name, prefix, suffix),
                    "benchmark reports do not match runs")
        has_trace_stats, sb_pre, sb_suf, sa_pre, sa_suf = trace_stats_names(evidence, name)
        if has_trace_stats:
            require(ids == run_ids(evidence, name, sb_pre, sb_suf),
                    "stats-before snapshots do not match runs")
            require(ids == run_ids(evidence, name, sa_pre, sa_suf),
                    "stats-after snapshots do not match runs")
        has_mem_peak = bool(evidence.paths(name, "run-*-memory-peak.txt"))
        require(has_mem_peak or not fixed_mounted, "H5 successful attempt lacks cgroup memory peak")
        if has_mem_peak:
            require(ids == run_ids(evidence, name, "run-", "-memory-peak.txt"),
                    "memory-peak files do not match runs")
        require_trace_summary = name == "emberkv-trace"
        if require_trace_summary:
            require(ids == run_ids(evidence, name, "run-", "-trace-summary.txt"),
                    "missing or mismatched trace-summary files")
        check_no_extra_run_files(evidence, name, ids)
        warmups = []
        cpu_secs = []
        report_cfg = None
        for index in ids:
            base = f"{name}/run-{index}"
            env = environment(evidence, f"{base}-env.json", expected, require_mount=True)
            current_mount = mount_identity(env)
            if comparison.mount is None:
                comparison.mount = current_mount
            require(current_mount == comparison.mount, "mount configuration differs across runs")
            device = lookup(env, "target.device")
            partition = r"p[0-9]+" if device[-1].isdigit() else r"[0-9]+"
            require(re.fullmatch(rf"{re.escape(device)}(?:{partition})?", summary["drive"]),
                    "bench-run device differs from the run environment")
            if name.startswith("rocksdb-h5-ycsb-"):
                require(env["systems"].get("rocksdb"), "missing RocksDB version in run environment")
            fields = evidence.read(f"{base}-metrics").split()
            require(len(fields) == 3, "expected window count, ops/s and device bytes")
            warm = number(fields[0], True)
            ops = number(fields[1], True)
            device_bytes = number(fields[2])
            require((fixed_mounted or (metric(summary, "stable_window_count", True, True) == 3 and warm >= 3))
                    and warm.denominator == 1 and device_bytes.denominator == 1 and device_bytes % 512 == 0,
                    "invalid warm-up or device counters")
            warmups.append(warm)
            lines = evidence.lines(f"{base}-measure.log")
            require(any(line.strip() for line in lines), "empty measure log")
            reported_inconclusive(lines, r"(?:^|=|\s)INCONCLUSIVE\b")
            normalized = unique((key, value.strip()) for key, _, value in
                                (line.partition("=") for line in lines)
                                if key in ("ops", "elapsed_s", "ops_per_s", "p99_us",
                                           "hit_rate_cache", "ram_peak_bytes", *CPU_KEYS))
            bare_ops = [line.strip() for line in lines
                        if re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", line.strip())]
            log_ops = normalized.get("ops_per_s", bare_ops[-1] if bare_ops else "")
            require(number(log_ops, True) == ops, "measure log disagrees with throughput")
            report_sections = merge_bench_report(evidence, name, index, normalized, ops,
                                                 required=require_report)
            if report_sections is not None:
                params = report_sections["params"]
                comparable = {key: value for key, value in params.items()
                              if key not in ("port", "dir", "seed")}
                if report_cfg is None:
                    report_cfg = comparable
                    comparison.report_params = params
                require(comparable == report_cfg, "mixed benchmark report parameters across runs")
                comparison.reports.append(report_sections)
            if name in H5_NAMES:
                params = report_sections["params"] if report_sections is not None else {}
                config_path = f"{base}-h5-config.json"
                if name.startswith("rocksdb-") and (root / config_path).is_file():
                    params = evidence.json(config_path)
                timing = None
                if "fixed_warmup_seconds" in params:
                    if report_sections is None:
                        fields = unique((key, value) for key, sep, value in
                                        (line.partition("=") for line in lines) if sep and " " not in key)
                        warm_samples = {k.removeprefix("warmup_"): v for k, v in fields.items() if k.startswith("warmup_")}
                        measure_samples = {k.removeprefix("measure_"): v for k, v in fields.items() if k.startswith("measure_")}
                        require(params["sync"] is True and params["durability"] == "fsync-before-ack",
                                "H5 RocksDB did not sync before acknowledging writes")
                    else:
                        fields = report_sections["result"]
                        warm_samples = report_sections["warmup"]
                        measure_samples = report_sections["measurement_windows"]
                    timing = validate_fixed_h5(params, fields, warm_samples, measure_samples)
                    if fixed_mounted:
                        require(metric(warm_samples, "windows") == warm, "H5 warm-up count disagrees with metrics")
                require(not fixed_mounted or timing is not None, "missing fixed H5 timing evidence")
                if index == ids[0]:
                    comparison.fixed_timing = timing
                require(comparison.fixed_timing == timing, "H5 timing differs across runs")
            if require_trace_summary:
                validate_trace_summary(evidence, f"{base}-trace-summary.txt")
                if report_sections is None and ("ops" in normalized or "elapsed_s" in normalized):
                    done_ops = metric(normalized, "ops", True, True)
                    validate_completed_work(
                        done_ops,
                        metric(normalized, "elapsed_s", True),
                        ops, "measure log")
                    cpu_total, _ = validate_cpu_metrics(normalized, done_ops, "measure log")
                    if cpu_total is not None:
                        cpu_secs.append(cpu_total)
                elif "cpu_s" in normalized:
                    cpu_secs.append(metric(normalized, "cpu_s"))
            elif report_sections is None:
                done_ops = metric(normalized, "ops", True, True)
                validate_completed_work(
                    done_ops,
                    metric(normalized, "elapsed_s", True),
                    ops, "measure log")
                cpu_total, _ = validate_cpu_metrics(normalized, done_ops, "measure log")
                if cpu_total is not None:
                    cpu_secs.append(cpu_total)
            elif "cpu_s" in normalized:
                cpu_secs.append(metric(normalized, "cpu_s"))
            if has_mem_peak:
                peak = memory_peak_bytes(evidence, f"{base}-memory-peak.txt")
                if "ram_peak_bytes" in normalized and normalized["ram_peak_bytes"] != "na":
                    require(metric(normalized, "ram_peak_bytes", integer=True) == peak,
                            "measure log disagrees with memory-peak file")
                else:
                    normalized["ram_peak_bytes"] = str(peak.numerator)
            comparison.metrics["ops_per_s"].append(ops)
            comparison.metrics["bytes_written"].append(device_bytes)
            for key in ("p99_us", "hit_rate_cache", "ram_peak_bytes", "ops_per_cpu_s"):
                if key in normalized and normalized[key] != "na":
                    comparison.metrics[key].append(metric(normalized, key, integer=key == "ram_peak_bytes"))
            if name == "emberkv-trace" and has_trace_stats:
                hit = trace_hit_rate(evidence, f"{name}/{sb_pre}{index}{sb_suf}",
                                     f"{name}/{sa_pre}{index}{sa_suf}")
                if hit is not None:
                    if "hit_rate_cache" in normalized and normalized["hit_rate_cache"] != "na":
                        require(abs(hit - comparison.metrics["hit_rate_cache"][-1]) <= Fraction(1, 20000),
                                "hit rate disagrees with GET counters")
                        comparison.metrics["hit_rate_cache"][-1] = hit
                    else:
                        comparison.metrics["hit_rate_cache"].append(hit)
        require([number(value) for value in summary["warmup_windows"]] == warmups, "warm-up counts disagree")
        for key in ("ops_per_s", "bytes_written"):
            compare_summary(summary, key, comparison.metrics[key], exact=key == "bytes_written")
        require(("cpu_s" in summary) == ("ops_per_cpu_s" in summary),
                "summary has partial CPU time fields")
        if "cpu_s" in summary:
            require(len(cpu_secs) == result.runs, "summary cpu_s disagrees with run logs")
            compare_summary(summary, "cpu_s", cpu_secs)
            require(len(comparison.metrics["ops_per_cpu_s"]) == result.runs,
                    "summary ops_per_cpu_s disagrees with run logs")
            compare_summary(summary, "ops_per_cpu_s", comparison.metrics["ops_per_cpu_s"])
        require(all(value <= 1 for value in comparison.metrics["hit_rate_cache"]), "invalid hit rate")
        for key, values in comparison.metrics.items():
            if len(values) != result.runs:
                comparison.metrics[key] = []
        if name in H5_NAMES and (root / name / "config.json").exists():
            # The runner's summary does not record the workload or durability.
            comparison.config = evidence.json(f"{name}/config.json")
        if name.startswith("emberkv-"):
            shard_sources = []
            if comparison.report_params is not None and "shards" in comparison.report_params:
                shard_sources.append(int(metric(comparison.report_params, "shards", True, True)))
            if comparison.config is not None and "shards" in comparison.config:
                shard_sources.append(int(metric(comparison.config, "shards", True, True)))
            if "shards" in summary:
                shard_sources.append(int(metric(summary, "shards", True, True)))
            if name.startswith("emberkv-h5-ycsb-"):
                run_cfg_shards = []
                run_cfg_files = 0
                for index in ids:
                    cfg_path = f"{name}/run-{index}-h5-config.json"
                    if (root / cfg_path).is_file():
                        run_cfg_files += 1
                        run_cfg = evidence.json(cfg_path)
                        if "shards" in run_cfg:
                            run_cfg_shards.append(int(metric(run_cfg, "shards", True, True)))
                require(not run_cfg_shards or len(run_cfg_shards) == run_cfg_files,
                        "shard count missing from some H5 run configs")
                if fixed_mounted and "shards" in summary:
                    require(comparison.config is not None and "shards" in comparison.config,
                            "H5 config.json missing shards")
                    require(len(run_cfg_shards) == result.runs,
                            "H5 run configs missing shards")
                shard_sources.extend(run_cfg_shards)
            if shard_sources:
                require(all(1 <= count <= 1000 for count in shard_sources), "invalid shard count")
                require(len(set(shard_sources)) == 1, "shard count disagrees across evidence files")
                comparison.shards = shard_sources[0]
        else:
            require("shards" not in summary and (comparison.config is None or "shards" not in comparison.config),
                    "unexpected shards field on non-emberkv configuration")
    except (Invalid, KeyError, TypeError, ArithmeticError) as error:
        result.issue(name, error)
    return comparison


def read_h5(root, comparisons, is_vm=False):
    result = Result(Evidence(root))
    order_issue = None
    try:
        read_h5_run_order(result.evidence, comparisons)
    except Invalid as error:
        order_issue = str(error)
    rows = []
    workload_ratios = {}
    ratios = []
    run_counts = set()
    campaign_sizes = set()
    campaign_mounts = set()
    campaign_preps = set()
    campaign_shards = set()
    campaign_timing = []
    for workload in "ABC":
        ember, rocks = (comparisons[f"{system}-h5-ycsb-{workload.lower()}"]
                        for system in ("emberkv", "rocksdb"))
        sources = Evidence(root, ember.result.evidence.files | rocks.result.evidence.files
                           | (result.evidence.files & {"run-order.tsv"}))
        result.evidence.files.update(sources.files)
        count = min(ember.result.runs, rocks.result.runs)
        w_ratio = w_min = w_max = None
        reasons = ember.result.issues + rocks.result.issues
        if order_issue:
            reasons.append(order_issue)
        attempt_notes = [f"{system} {note}" for system, run in (("emberkv", ember), ("RocksDB", rocks))
                         for note in run.result.notes]
        if ember.prior_failures or rocks.prior_failures:
            reasons.append("Earlier paired attempts failed")
        if any(count != 1 for count in ember.attempt_counts + rocks.attempt_counts):
            reasons.append("Repeated H5 attempts")
        if ember.attempt_counts != rocks.attempt_counts:
            reasons.append("Unpaired H5 attempt counts")
        if not reasons:
            try:
                require(ember.result.runs == rocks.result.runs, "unpaired run counts")
                require(same_fixed_timing(ember.fixed_timing, rocks.fixed_timing),
                        "H5 phase settings differ between engines")
                if not campaign_timing:
                    campaign_timing.append(ember.fixed_timing)
                else:
                    require(same_fixed_timing(ember.fixed_timing, campaign_timing[0]),
                            "H5 phase settings differ across workloads")
                require(ember.memory == rocks.memory, "RAM limits differ")
                require(ember.preparation == rocks.preparation,
                        "drive preparation differs within H5 workload")
                campaign_preps.add(ember.preparation)
                require(ember.mount is not None and ember.mount == rocks.mount,
                        "filesystem or mount options differ within H5 workload")
                campaign_mounts.add(ember.mount)
                dataset_sizes = set()
                for run in (ember, rocks):
                    require(run.config is not None, "missing H5 config.json workload evidence")
                    live = metric(run.config, "data_bytes", True, True)
                    target = 10 * run.memory
                    # The runbook rounds the key count down to whole records.
                    if "record_bytes" in run.config or live != target:
                        record = metric(run.config, "record_bytes", True, True)
                        require(record <= MAX_RECORD_BYTES,
                                "H5 record_bytes exceeds maximum record size")
                    if live != target:
                        require(live % record == 0 and 0 < target - live < record
                                and 100 * live >= 99 * target,
                                "H5 dataset size is not 10 times the RAM limit")
                    dataset_sizes.add(live)
                    require(run.config["workload"] == workload
                            and number(run.config["zipf"]) == Fraction(99, 100)
                            and run.config["durability"] == "fsync-before-ack"
                            and run.config["transport"] == "embedded",
                            "H5 workload, durability or transport does not match the spec")
                    require(run.metrics["p99_us"] and min(run.metrics["p99_us"]) > 0,
                            "H5 requires per-run p99")
                require(len(dataset_sizes) == 1, "H5 dataset sizes differ")
                live_size = dataset_sizes.pop()
                require(ember.report_params is not None and len(ember.reports) == ember.result.runs,
                        "missing H5 emberkv benchmark report parameters")
                p = ember.report_params
                require(p.get("command") == "ycsb"
                        and p.get("workload") == workload
                        and p.get("transport") == "embedded"
                        and metric(p, "durable_pct", integer=True) == 100
                        and metric(p, "get_pct", integer=True) == YCSB_GET_PCT[workload]
                        and metric(p, "zipf") == Fraction(99, 100)
                        and p.get("mode", "closed") == "closed"
                        and p.get("ttl", "none") in ("none", "0")
                        and p.get("allow_misses", "false") == "false",
                        "H5 emberkv benchmark report params disagree with config.json or spec")
                warmup_s = metric(p, "warmup_seconds", True) if ember.fixed_timing is None else None
                req_seconds = metric(p, "seconds", True) if "seconds" in p else None
                if req_seconds is not None:
                    require(req_seconds >= MIN_SECONDS, "H5 requested duration too short")
                keys = metric(p, "keys", True, True)
                key_size = metric(p, "key_size", True, True)
                value_size = metric(p, "value_size", integer=True)
                require(key_size <= 255 and value_size <= 8192,
                        "H5 emberkv benchmark report key or value size out of bounds")
                rec_size = key_size + value_size
                require(keys * rec_size == live_size,
                        "H5 emberkv benchmark report dataset size disagrees with config.json")
                if "record_bytes" in ember.config:
                    require(metric(ember.config, "record_bytes", True, True) == rec_size,
                            "H5 config.json record_bytes disagrees with benchmark report")
                if "cpu_list" in ember.config or "cpu_list" in rocks.config:
                    require(ember.config["cpu_list"] and ember.config["cpu_list"] == rocks.config["cpu_list"],
                            "H5 CPU affinities differ")
                    timing = FIXED_H5_TIMING if ember.fixed_timing is not None else (
                        "conns", "seconds", "seed", "warmup_seconds", "warmup_max_seconds")
                    for key in timing:
                        requested = metric(ember.config, key)
                        tolerance = requested / 200000 if key in ("seconds", "fixed_warmup_seconds") else 0
                        require(requested == metric(rocks.config, key)
                                and abs(requested - metric(p, key)) <= tolerance,
                                f"H5 {key} differs between engines")
                    require(metric(ember.config, "pipeline") == metric(rocks.config, "pipeline") == 1,
                            "H5 pipeline depth must be 1")
                    for index in range(1, count + 1):
                        config = sources.json(f"rocksdb-h5-ycsb-{workload.lower()}/run-{index}-h5-config.json")
                        require(config["sync"] is True and config["durability"] == "fsync-before-ack",
                                "H5 RocksDB did not sync before acknowledging writes")
                        for key in timing:
                            actual, requested = metric(config, key), metric(rocks.config, key)
                            tolerance = requested / 200000 if key in (
                                "seconds", "warmup_seconds", "warmup_max_seconds", "fixed_warmup_seconds") else 0
                            require(abs(actual - requested) <= tolerance,
                                    f"H5 RocksDB run {index} {key} disagrees with campaign")
                    result.evidence.files.update(sources.files)
                for report in ember.reports:
                    r = report["result"]
                    require(metric(r, "ops", True, True) >= MIN_OPS,
                            "H5 completed too few operations")
                    elapsed_s = metric(r, "elapsed_s", True)
                    require(elapsed_s >= MIN_SECONDS, "H5 measured duration too short")
                    if req_seconds is not None:
                        require(elapsed_s >= Fraction(9, 10) * req_seconds,
                                "H5 run ended early")
                    require(metric(r, "miss_durable", integer=True) == 0,
                            "H5 durable reads missed")
                    require(metric(r, "hit_durable", True, True) > 0,
                            "H5 recorded no durable read hits")
                    require("warmup" in report, "H5 embedded run missing in-process warm-up evidence")
                    if warmup_s is not None:
                        require(metric(report["warmup"], "elapsed_s", True)
                                >= Fraction(9, 10) * WARMUP_STABLE_WINDOWS * warmup_s,
                                "H5 warm-up duration too short")
                ember_ops = ember.metrics["ops_per_s"]
                rocks_ops = rocks.metrics["ops_per_s"]
                require(min(ember_ops) > 0 and min(rocks_ops) > 0, "H5 throughput must be positive")
                w_ratio = ratio(median(ember_ops), median(rocks_ops))
                w_min = ratio(min(ember_ops), max(rocks_ops))
                w_max = ratio(max(ember_ops), min(rocks_ops))
                campaign_sizes.add((ember.memory, live_size))
                campaign_shards.add(ember.shards)
                run_counts.add(count)
                ratios.append((w_ratio, w_min, w_max))
                workload_ratios[workload] = w_ratio
            except (Invalid, KeyError, TypeError) as error:
                reasons = [str(error)]
        if reasons:
            result.issue(f"Workload {workload}", ". ".join(reasons + attempt_notes))
            ratio_cell, range_cell = "Unavailable", "Unavailable"
        else:
            ratio_cell = tag_vm(render_number(w_ratio), is_vm)
            range_cell = tag_vm(f"{render_number(w_min)} .. {render_number(w_max)}", is_vm)
        shards_cell = str(ember.shards) if ember.shards is not None else "Unavailable"
        note = ("drive not wiped; same mounted file system for both"
                if not reasons and ember.preparation == "none" else "Complete")
        rows.append((workload, count, ratio_cell, range_cell, shards_cell,
                     ". ".join((reasons or [note]) + attempt_notes), sources.sources()))
    result.runs = min(row[1] for row in rows)
    if not result.issues:
        if len(campaign_sizes) != 1:
            result.issues.append("RAM limit or dataset size differs across workloads")
        elif len(campaign_mounts) != 1:
            result.issues.append("filesystem or mount options differ across workloads")
        elif len(campaign_preps) != 1:
            result.issues.append("drive preparation differs across workloads")
        elif len(campaign_shards) != 1:
            result.issues.append("emberkv shard count differs across workloads")
        elif len(run_counts) != 1:
            result.issues.append("run counts differ across workloads")
        else:
            ember_shards = campaign_shards.pop()
            result.notes.append(
                f"emberkv shards={ember_shards}" if ember_shards is not None else "emberkv shards=unknown"
            )
            if campaign_preps == {"none"}:
                result.notes.append("drive not wiped; same mounted file system for both")
            result.comparison = prod(item[0] for item in ratios)
            result.decision = cube_root(result.comparison)
            lo = cube_root(prod(item[1] for item in ratios))
            hi = cube_root(prod(item[2] for item in ratios))
            result.values = [lo, result.decision, hi]
    return result, rows, workload_ratios


def ascii_cell(value):
    return str(value).encode("ascii", "backslashreplace").decode("ascii").replace(
        "\\", "&#92;").replace("|", "&#124;").replace("\n", " ").replace("\r", " ")


def table(headers, rows):
    def line(cells):
        return "| " + " | ".join(ascii_cell(value) for value in cells) + " |"
    return "\n".join([line(headers), line(["---"] * len(headers)), *(line(row) for row in rows)])


def machine_table(evidence, h6, plp):
    try:
        data = evidence.json("env.json")
        require(type(data["schema_version"]) is int and data["schema_version"] == 1,
                "unsupported bench-env schema")
        is_vm = (isinstance(data.get("virtualization"), dict)
                 and data["virtualization"].get("is_vm") is True)
        rows = []
        for key in ("timestamp_utc", *MACHINE_FIELDS):
            value = lookup(data, key)
            require(value is None or type(value) in (bool, int, str), f"invalid {key}")
            reasons = data["reasons"]
            if value is None and key == "cpu.frequency_governor" and is_vm:
                rendered = "not visible, VM"
            else:
                rendered = value if value is not None else reasons.get(key, "Unavailable")
            rows.append((key, rendered, evidence.sources()))
        for name, version in sorted(data["systems"].items()):
            require(version is None or isinstance(version, str), "invalid system version")
            rows.append((f"systems.{name}", version or reasons.get(f"systems.{name}", "Unavailable"),
                         evidence.sources()))
    except (Invalid, KeyError, TypeError, AttributeError) as error:
        rows = [("bench-env", error, evidence.sources())]
    plp_source = "`h6/h6-summary.json`" if "h6/h6-summary.json" in h6.files else "None"
    rows.append(("SSD power loss protection", plp or "Unavailable", plp_source))
    return table(("Field", "Value", "Raw files"), rows)


def build(raw, limits):
    machine = Evidence(raw)
    expected, env_issue = None, None
    try:
        expected = environment(machine, "env.json")
        if (raw / "emberkv-build.txt").exists():
            receipt = dict(line.split("=", 1) for line in machine.lines("emberkv-build.txt"))
            require(receipt.get("commit") == lookup(expected, "git.commit"),
                    "build receipt commit differs from campaign environment")
            for key in ("server", "bench"):
                require(re.fullmatch(r"[0-9a-f]{64}", receipt.get(key, "")),
                        f"invalid build receipt {key} digest")
    except (Invalid, KeyError, TypeError, ValueError) as error:
        env_issue = str(error)
    is_vm = detect_is_vm(raw)
    names = list(COMPARISONS)
    for path in sorted(raw.glob("*/summary.json")):
        if path.parent.name not in names:
            names.append(path.parent.name)
    comparisons = {name: read_comparison(raw, expected, name) for name in names}
    if env_issue:
        for comparison in comparisons.values():
            comparison.result.issue("campaign environment", env_issue)
    h5, workload_rows, workload_ratios = read_h5(raw, comparisons, is_vm=is_vm)
    for left, right in COMPARISON_PAIRS:
        a, b = comparisons[left], comparisons[right]
        if not a.result.issues and not b.result.issues:
            if a.mount != b.mount:
                msg = f"filesystem or mount options differ between {left} and {right}"
                a.result.issue("comparison", msg)
                b.result.issue("comparison", msg)
            if a.memory != b.memory:
                msg = f"RAM limits differ between {left} and {right}"
                a.result.issue("comparison", msg)
                b.result.issue("comparison", msg)
    h6, latencies, plp = read_h6(raw, expected, is_vm=is_vm)
    results = {f"H{i}": read_legacy(raw, expected, f"H{i}") for i in (1, 2, 3, 4, 7, 8)}
    results.update(H5=h5, H6=h6)
    h7_4shard = read_h7_4shard(raw, expected) if not env_issue else None
    rows, reasons, losses = [], [], []
    h6_sources = h6.evidence.sources()
    vm_suffix = " (VM)" if is_vm else ""
    for key, result in sorted(results.items()):
        if env_issue and key != "H5":
            result.issue("campaign environment", env_issue)
        result.evidence.files.update(machine.files)
        row = result.hypothesis_row(key, limits[key], is_vm=is_vm)
        rows.append(row)
        verdict, detail = row[6:8]
        if verdict.startswith("MISSED"):
            description = f"{key} missed its threshold of {row[1]}{vm_suffix}. The value used for the verdict was {row[5]}."
            reasons.append(description + " The raw files in the hypothesis table provide the underlying counters or timings.")
            losses.append(description)
        elif verdict.startswith("INCONCLUSIVE"):
            reasons.append(f"{key} is {verdict} ({ascii_cell(detail)}).")
    for workload, _, value, _, _shards, _status, _ in workload_rows:
        if workload in workload_ratios and workload_ratios[workload] < 1:
            losses.append(f"RocksDB was faster on workload {workload}{vm_suffix}. "
                          f"The emberkv-to-RocksDB ratio of medians was {value}.")
    for left, right in COMPARISON_PAIRS:
        a, b = comparisons[left], comparisons[right]
        if not a.result.issues and not b.result.issues:
            pair_ratio = ratio(median(a.metrics["ops_per_s"]), median(b.metrics["ops_per_s"]))
            if pair_ratio < 1:
                losses.append(f"{right} was faster than {left}{vm_suffix}. "
                              f"The {left}-to-{right} ratio of medians was {tag_vm(render_number(pair_ratio), is_vm)}.")
    hypothesis_table = table(
        ("ID", "Threshold", "Median", "Range (min .. max)", "Runs",
         "Value for verdict", "Verdict", "Reason", "Raw files"), rows)
    workload_table = table(("YCSB workload", "Runs", "Ratio of medians", "Ratio range (min .. max)",
                            "emberkv shards", "Reason", "Raw files"), workload_rows)
    latency_table = table(("H6 latency (us)", "Median and range (min .. max)", "Raw files"),
                          [(label, tag_vm(interval(values), is_vm), h6_sources)
                           for label, values in latencies.items()]
                          if latencies and not env_issue else [("H6 p99", "Unavailable", h6_sources)])
    hypotheses_items = [
        hypothesis_table,
        "H5 uses the geometric mean of the workload throughput ratios median(emberkv) / median(rocksdb). "
        "Its range comes from the min/max endpoint ratios across independent runs.",
        workload_table,
        "H6 uses the ratio of the median half-load PUT p99 to the median fallocate fsync p99. "
        "Its range and median in the hypothesis table come from the paired run ratios.",
        latency_table,
    ]
    if h7_4shard is not None:
        h7_4shard_table = table(
            ("H7 4-shard metric (< 16 physical cores, diagnostic)", "Runs",
             "Median and range (min .. max)", "Limit", "Raw files"),
            [
                ("4-shard batched uniform (ops/s)", h7_4shard["runs"],
                 tag_vm(interval(h7_4shard["uniform"]), is_vm),
                 h7_4shard["batched_limit"], h7_4shard["sources"]),
                ("4-shard batched Zipf 0.99 (ops/s)", h7_4shard["runs"],
                 tag_vm(interval(h7_4shard["zipf"]), is_vm),
                 h7_4shard["batched_limit"], h7_4shard["sources"]),
                ("4-shard batched Zipf/uniform ratio (%)", h7_4shard["runs"],
                 tag_vm(interval(h7_4shard["batched_pct"]), is_vm),
                 h7_4shard["batched_limit"], h7_4shard["sources"]),
                ("4-shard depth-1 Zipf/uniform ratio (%)", h7_4shard["runs"],
                 tag_vm(interval(h7_4shard["depth1_pct"]), is_vm),
                 h7_4shard["depth1_limit"], h7_4shard["sources"]),
            ],
        )
        hypotheses_items.extend([
            "H7 remains INCONCLUSIVE with fewer than 16 physical cores; the 4-shard diagnostic "
            "numbers from the same runs are reported below.",
            h7_4shard_table,
        ])
    comparison_table = table(
        ("Configuration", "Runs", "Ops/s median (min .. max)", "p99 us median (min .. max)",
         "Device bytes median (min .. max)", "Cache hit ratio median (min .. max)", "Peak RAM bytes median (min .. max)",
         "RAM limit bytes", "Shards", "Ops/CPU-s median (min .. max)", "Reason", "Raw files"),
        [comparison.row(name, is_vm=is_vm) for name, comparison in comparisons.items()])
    commands = Evidence(raw)
    rerun = "Campaign commands are unavailable in the raw directory."
    if (raw / "commands.txt").exists():
        try:
            require(commands.read("commands.txt").strip(), "empty commands.txt")
            rerun = "Campaign commands and parameters are recorded in the raw file `commands.txt`."
        except Invalid as error:
            rerun = f"Rerun evidence is unavailable. {ascii_cell(error)}."
    rerun_table = table(("Record", "Raw files"), [("Campaign commands", commands.sources())])
    sections = {
        "Hypotheses": hypotheses_items,
        "Causes": reasons or [f"Every hypothesis met its threshold{vm_suffix}."],
        "Where this store loses": [
            *(losses or [f"The hypothesis table records no threshold misses{vm_suffix}."]),
            comparison_table,
        ],
        "Machine configuration": [machine_table(machine, h6.evidence, plp)],
        "How to rerun": [
            rerun, rerun_table,
            "See [the campaign runbooks](../bench/README.md) and "
            "[the report template](final-template.md) for capture instructions.",
            "Run `scripts/report.sh build <raw-dir>` to regenerate the tables and "
            "`scripts/report.sh check <report.md> <raw-dir>` to verify them.",
        ],
    }
    header = (
        "# Final measurement report (VM)\n\n"
        "NOTE: This campaign ran on a virtual machine and did not run on bare metal. "
        "Every verdict and measured value below is labelled VM.\n\n"
        if is_vm else "# Final measurement report\n\n"
    )
    return header + "\n\n".join(
        f"## {part}\n\n" + "\n\n".join(sections[part]) for part in PARTS) + "\n", env_issue


def report_parts(text):
    parts = {}
    current = None
    for line in text.splitlines():
        if line.startswith("## "):
            current = line[3:].strip()
            require(current not in parts, f"duplicate part {current}")
            parts[current] = []
        elif current is not None:
            parts[current].append(line.strip())
        else:
            require(not line.lstrip().startswith("|"), "table outside a report part")
    return parts


def check_raw_references(report, raw):
    # Tables are checked against build output. Prose may cite raw paths with
    # a raw/ prefix, or quote the same campaign-relative paths as the tables.
    paths = set(re.findall(r"(?:docs/reports/)?raw/([A-Za-z0-9_./-]+)", report))
    directories = {f"h{i}" for i in range(1, 9)} | {"h2-h3", *COMPARISONS}
    directories.update(path.parent.name for path in raw.glob("*/summary.json"))
    quoted = re.findall(r"`([A-Za-z0-9_./-]+)`", report)
    links = re.findall(r"\]\(([A-Za-z0-9_./-]+)\)", report)
    paths.update(name for name in quoted + links if name.split("/", 1)[0] in directories
                 or name in ("commands.txt", "env.json"))
    for name in sorted({path.rstrip(".") for path in paths}):
        if name in directories or name.endswith("/"):
            continue
        target = raw / name
        require(target.resolve().is_relative_to(raw) and target.is_file(), f"missing raw file {name}")


def check(report, generated, raw):
    if generated.startswith("# Final measurement report (VM)"):
        preamble = report.split("\n## ", 1)[0].lower()
        require("virtual machine" in preamble and "not run on bare metal" in preamble,
                "VM report must state at the top that the campaign did not run on bare metal")
    actual, expected = report_parts(report), report_parts(generated)
    for part in PARTS:
        require(part in actual and any(actual[part]), f"missing part {part}")
        found = [line for line in actual[part] if line.startswith("|")]
        wanted = [line for line in expected[part] if line.startswith("|")]
        require(found == wanted, f"{part} tables differ from raw evidence or thresholds")
    require(not re.search(r"(?m)^\s*:?-+:?\s*\|\s*:?-+", report),
            "use the generated table format for numeric evidence")
    for part in ("Causes", "Where this store loses", "How to rerun"):
        prose = [line for line in actual[part] if line and not line.startswith(("|", "#"))]
        require(prose, f"missing prose in {part}")
    for line in actual["Hypotheses"]:
        match = re.match(r"^\| (H[1-8]) \|.*\| (?:MISSED|INCONCLUSIVE)(?: \(VM\))? \|", line)
        if match:
            require(any(re.match(rf"^(?:\*\*|### )?{match[1]}\b", line)
                        for line in actual["Causes"]), f"missing explanation for {match[1]}")
    for part, lines in actual.items():
        if part not in PARTS:
            require(not any(line.startswith("|") for line in lines), f"unknown table in {part}")
    check_raw_references(report, raw)


def find_rehearsal(raw):
    for p in sorted(raw.rglob("*")):
        if not p.is_file():
            continue
        name = p.name
        if name == "params.txt" or name == "report.txt" or name.endswith("-report.txt"):
            if "rehearsal=1" in p.read_text(errors="replace").splitlines():
                return p
        elif name == "env.json" or name.endswith("-env.json"):
            text = p.read_text(errors="replace")
            try:
                data = json.loads(text)
            except json.JSONDecodeError:
                if re.search(r'"rehearsal"\s*:\s*true\b', text):
                    return p
            else:
                if isinstance(data, dict) and data.get("rehearsal") is True:
                    return p
    return None


def main():
    design, operation, *args = sys.argv[1:]
    raw = Path(args[-1]).resolve()
    rehearsed = find_rehearsal(raw)
    if rehearsed is not None:
        sys.exit(f"report: {rehearsed} is marked rehearsal=1: not a result")
    try:
        if operation == "check":
            report = Path(args[0]).read_text(encoding="utf-8")
            require(not re.search(r"\bPENDING\b", report), "report contains PENDING")
        generated, env_issue = build(raw, thresholds(Path(design)))
        if operation == "build":
            print(generated, end="")
        else:
            require(env_issue is None, f"campaign environment rejected: {env_issue}")
            check(report, generated, raw)
            print("REPORT CHECK OK")
    except (Invalid, OSError, UnicodeError) as error:
        sys.exit(f"report: {error}")


if __name__ == "__main__":
    main()
PY

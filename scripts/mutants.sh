#!/usr/bin/env bash
# Planted-bug gate (docs/sim.md section 10): proves the simulator catches bugs.
#
#   scripts/mutants.sh <T-N.x>   every crates/emberkv-sim/mutants/<T-N.x>-*.patch
#   scripts/mutants.sh all       every patch
#
# A patch file starts with three comment lines,
#   # scenario: <scenario>
#   # seeds: <most seeds>
#   # expect: <INV-a>[, <INV-b>]
# and goes on with the output of `git diff`. For each patch the script
#   1. copies the working directory (what `git ls-files --cached --others
#      --exclude-standard` lists and exists, uncommitted changes included) to
#      ${TMPDIR:-/tmp}/emberkv-mutants/src, wiping it first; the copy gets new
#      modification times (no `cp -p`), so that cargo rebuilds what the patch changed;
#   2. applies the patch there with `git apply`, and insists that it changed at least
#      one file of the copy;
#   3. builds emberkv-sim in release mode into ${TMPDIR:-/tmp}/emberkv-mutants/target,
#      which is kept between patches, so that external crates are built once;
#   4. runs emberkv-sim --seeds 0..<seeds> --scenario <scenario> in the copy, and wants
#      it to exit non-zero with an `inv=` of its FAIL line among the `expect` ones;
#   5. removes the copy.
# The working directory is only read. A patch that does not apply, changes nothing,
# does not build, or is not caught is named on stderr, and the script goes on with the
# next patch and ends with a non-zero exit. Last line when every patch is caught:
# "MUTANTS OK <n>/<n>".
#
# MUTANTS_JOBS sets --jobs of the runs (default: the cores, at most JOBS_MAX).
# MUTANTS_TIMEOUT sets the seconds a run of one patch may take (default
# TIMEOUT_DEFAULT_S). A run that goes past it is stopped and counts as a miss, with
# the name of the patch: a planted bug can make the shard loop for ever.
# Two runs at once, even from two working directories, take turns on a lock file.
set -euo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Most --jobs a run uses when MUTANTS_JOBS does not say.
JOBS_MAX=12
# Seconds a run of one patch may take when MUTANTS_TIMEOUT does not say. A clean
# run of 1000 seeds of cold-read takes about 5 minutes on 12 cores.
TIMEOUT_DEFAULT_S=3000
MUTANTS_DIR="crates/emberkv-sim/mutants"
BASE="${TMPDIR:-/tmp}/emberkv-mutants"
SRC="$BASE/src"
TARGET="$BASE/target"

usage() {
    echo "usage: $0 <T-N.x>|all" >&2
    exit 2
}

[ "$#" -eq 1 ] || usage
WHICH="$1"
if [ "$WHICH" != all ] && ! [[ "$WHICH" =~ ^T-[0-9]+\.[0-9]+$ ]]; then
    usage
fi

if [ -n "${MUTANTS_JOBS:-}" ]; then
    JOBS="$MUTANTS_JOBS"
else
    JOBS="$(nproc)"
    [ "$JOBS" -le "$JOBS_MAX" ] || JOBS="$JOBS_MAX"
fi
if ! [[ "$JOBS" =~ ^[1-9][0-9]*$ ]]; then
    echo "$0: MUTANTS_JOBS must be a positive number, got '$JOBS'" >&2
    exit 2
fi

LIMIT_S="${MUTANTS_TIMEOUT:-$TIMEOUT_DEFAULT_S}"
if ! [[ "$LIMIT_S" =~ ^[1-9][0-9]*$ ]]; then
    echo "$0: MUTANTS_TIMEOUT must be a positive number of seconds, got '$LIMIT_S'" >&2
    exit 2
fi

shopt -s nullglob
if [ "$WHICH" = all ]; then
    PATCHES=("$MUTANTS_DIR"/*.patch)
else
    PATCHES=("$MUTANTS_DIR/$WHICH"-*.patch)
fi
if [ "${#PATCHES[@]}" -eq 0 ]; then
    echo "$0: no patch for '$WHICH' in $MUTANTS_DIR" >&2
    exit 2
fi

mkdir -p "$BASE"
if command -v flock > /dev/null; then
    exec 9> "$BASE/lock"
    flock 9
fi
trap 'rm -rf "$SRC"' EXIT

# copy_tree: the working directory, uncommitted changes included, in $SRC.
copy_tree() {
    local list="$BASE/files.list" path
    rm -rf "$SRC"
    mkdir -p "$SRC"
    git ls-files -z --cached --others --exclude-standard | while IFS= read -r -d '' path; do
        if [ -f "$path" ]; then
            printf '%s\0' "$path"
        fi
    done > "$list"
    xargs -0 -a "$list" cp --parents -t "$SRC"
    rm -f "$list"
}

# apply_patch <patch>: git apply in the copy; fails unless a file of the copy changed.
apply_patch() {
    local patch="$ROOT/$1" path
    if git -C "$SRC" rev-parse --git-dir > /dev/null 2>&1; then
        echo "$0: $SRC is inside a git repository; set TMPDIR outside of it" >&2
        return 1
    fi
    (cd "$SRC" && git apply "$patch") || return 1
    local changed=1
    while IFS=$'\t' read -r _ _ path; do
        [ -n "$path" ] || continue
        if [ ! -e "$ROOT/$path" ] || ! cmp -s "$ROOT/$path" "$SRC/$path"; then
            changed=0
        fi
    done < <(cd "$SRC" && git apply --numstat "$patch")
    return "$changed"
}

CAUGHT=0
TOTAL=0
FAILED=()

# fail <patch> <why>: names the patch and remembers it.
fail() {
    echo "NOT CAUGHT: $1: $2" >&2
    FAILED+=("$1")
}

for patch in "${PATCHES[@]}"; do
    TOTAL=$((TOTAL + 1))
    name="$(basename "$patch")"

    scenario="$(sed -n '1s/^# scenario: \([a-z0-9-][a-z0-9-]*\)$/\1/p' "$patch")"
    seeds="$(sed -n '2s/^# seeds: \([0-9][0-9]*\)$/\1/p' "$patch")"
    expect="$(sed -n '3s/^# expect: \(\(INV-\([0-9][0-9]*\|?\)\|[A-Z][A-Z]*\)\(, \(INV-\([0-9][0-9]*\|?\)\|[A-Z][A-Z]*\)\)*\)$/\1/p' "$patch")"
    if [ -z "$scenario" ] || [ -z "$seeds" ] || [ -z "$expect" ]; then
        fail "$name" "the first three lines are not '# scenario: <name>', '# seeds: <n>' and '# expect: <INV-a>[, <INV-b>]'"
        continue
    fi

    copy_tree
    if ! apply_patch "$patch"; then
        fail "$name" "does not apply, or changes no file"
        continue
    fi
    echo "==> $name: building"
    # A planted bug leaves unused variables behind; their warnings say nothing.
    if ! (cd "$SRC" && CARGO_TARGET_DIR="$TARGET" RUSTFLAGS="--cap-lints allow" \
        cargo build --quiet --release -p emberkv-sim); then
        fail "$name" "the patched code does not build"
        continue
    fi

    echo "==> $name: emberkv-sim --seeds 0..$seeds --scenario $scenario"
    out="$(mktemp "$BASE/run.XXXXXX")"
    status=0
    (cd "$SRC" && timeout -k 10 "$LIMIT_S" "$TARGET/release/emberkv-sim" \
        --seeds "0..$seeds" --scenario "$scenario" --jobs "$JOBS") \
        < /dev/null > "$out" 2>&1 || status=$?
    # 124: stopped by the limit; 137: it had to be killed.
    if [ "$status" -eq 124 ] || [ "$status" -eq 137 ]; then
        tail -n 3 "$out" >&2
        rm -f "$out"
        fail "$name" "the run took more than $LIMIT_S seconds and was stopped (expected one of: $expect)"
        continue
    fi
    failline="$(grep -m1 '^FAIL seed=' "$out" || true)"
    inv="$(sed -n 's/^FAIL seed=[0-9]* scenario=[^ ]* step=[0-9]* inv=\([^ ]*\).*$/\1/p' <<< "$failline")"
    if [ "$status" -ne 1 ] || [ -z "$inv" ]; then
        tail -n 3 "$out" >&2
        rm -f "$out"
        fail "$name" "the run exited with $status and no FAIL line (expected one of: $expect)"
        continue
    fi
    rm -f "$out"

    hit=1
    IFS=', ' read -r -a wanted <<< "$expect"
    for id in "${wanted[@]}"; do
        if [ "$id" = "$inv" ]; then
            hit=0
        fi
    done
    if [ "$hit" -ne 0 ]; then
        echo "$failline" >&2
        fail "$name" "the run failed with $inv, expected one of: $expect"
        continue
    fi
    echo "caught: $name by $inv"
    CAUGHT=$((CAUGHT + 1))
done

if [ "${#FAILED[@]}" -ne 0 ]; then
    echo "MUTANTS FAILED $CAUGHT/$TOTAL: ${FAILED[*]}" >&2
    exit 1
fi
echo "MUTANTS OK $CAUGHT/$TOTAL"

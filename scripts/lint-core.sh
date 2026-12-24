#!/usr/bin/env bash
# Machine check for rule R4 / INV-14: emberkv-core stays a pure state machine.
#
#   scripts/lint-core.sh              scan crates/emberkv-core; last line "LINT OK" on success
#   scripts/lint-core.sh --self-test  prove the scanner catches every forbidden form
#
# Source scan: every file under crates/emberkv-core/src (any extension, symlinks
# followed), with lines starting with // skipped. It fails on
#   - the paths std::fs, std::net, std::thread, std::time::Instant, std::time::SystemTime,
#     also when written with spaces around :: or split over several lines;
#   - fs, net or thread imported through a std::{...} group, and glob imports from std;
#   - the words HashMap, HashSet, Instant, SystemTime and unsafe on their own
#     (so #![forbid(unsafe_code)] passes), and the string rand::;
#   - aliasing std (`use std as x`, `extern crate`), #[path] and include!, which would
#     let code reach the crate without passing this scan.
# Manifest scan: the dependency list comes from `cargo metadata`, so every TOML spelling
# counts. The only dependencies allowed, of any kind and on any target, are the
# workspace crates emberkv-buf and emberkv-hash under their own names.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CORE_DIR="$ROOT/crates/emberkv-core"

# Forbidden on a single non-comment line.
LINE_PATTERNS=(
    '(^|[^A-Za-z0-9_])unsafe([^A-Za-z0-9_]|$)'
    '(^|[^A-Za-z0-9_])HashMap([^A-Za-z0-9_]|$)'
    '(^|[^A-Za-z0-9_])HashSet([^A-Za-z0-9_]|$)'
    '(^|[^A-Za-z0-9_])Instant([^A-Za-z0-9_]|$)'
    '(^|[^A-Za-z0-9_])SystemTime([^A-Za-z0-9_]|$)'
    'rand::'
    '(^|[^A-Za-z0-9_])std[[:space:]]+as([^A-Za-z0-9_]|$)'
    '(^|[^A-Za-z0-9_])extern[[:space:]]+crate([^A-Za-z0-9_]|$)'
    '#[[:space:]]*\[[[:space:]]*path([^A-Za-z0-9_]|$)'
    '(^|[^A-Za-z0-9_])include[[:space:]]*!'
)
# Forbidden in a file with comment lines dropped and all whitespace removed.
FLAT_PATTERNS=(
    'std::fs'
    'std::net'
    'std::thread'
    'std::time::Instant'
    'std::time::SystemTime'
    'std::(\{([^;]*,)?)?(fs|net|thread)(as[A-Za-z_][A-Za-z0-9_]*)?[,};]'
    'std::([A-Za-z_][A-Za-z0-9_]*::)*\*'
)
ALLOWED_DEPS=("emberkv-buf" "emberkv-hash")

# grep that treats exit 1 (no match) as success and anything else as a failure.
grep_matches() {
    local status=0
    grep "$@" || status=$?
    if [ "$status" -gt 1 ]; then
        echo "lint: grep failed ($status): $*" >&2
        exit 2
    fi
}

# scan_sources <dir>: print each offending line; return 1 if any.
scan_sources() {
    local dir="$1" pattern line_re hits="" f flat p
    if [ ! -d "$dir" ]; then
        echo "lint: source directory not found: $dir" >&2
        return 1
    fi
    line_re="$(IFS='|'; echo "${LINE_PATTERNS[*]}")"
    hits="$(grep_matches -RnHaE -e "$line_re" "$dir" | grep_matches -avE '^[^:]+:[0-9]+:[[:space:]]*//')"
    while IFS= read -r -d '' f; do
        flat="$(grep_matches -av '^[[:space:]]*//' "$f" | tr -d '[:space:]')"
        for p in "${FLAT_PATTERNS[@]}"; do
            if printf '%s' "$flat" | grep -qaE -e "$p"; then
                hits="${hits:+$hits$'\n'}$f: forbidden path or import (/$p/)"
            fi
        done
    done < <(find -L "$dir" -type f -print0)
    if [ -n "$hits" ]; then
        printf 'forbidden in emberkv-core:\n%s\n' "$hits" >&2
        return 1
    fi
    return 0
}

# scan_manifest <Cargo.toml>: ask cargo for the dependency list and check it.
scan_manifest() {
    local manifest="$1" meta report
    if [ ! -f "$manifest" ]; then
        echo "lint: manifest not found: $manifest" >&2
        return 1
    fi
    if ! meta="$(cargo metadata --no-deps --offline --format-version 1 --manifest-path "$manifest" 2>&1)"; then
        printf 'lint: cargo metadata failed for %s:\n%s\n' "$manifest" "$meta" >&2
        return 1
    fi
    if ! report="$(printf '%s' "$meta" | python3 -I -c '
import json, os, sys
manifest = os.path.realpath(sys.argv[1])
allowed = set(sys.argv[2:])
pkgs = [p for p in json.load(sys.stdin)["packages"]
        if os.path.realpath(p["manifest_path"]) == manifest]
if len(pkgs) != 1:
    print("package of %s not found in cargo metadata" % manifest)
    sys.exit(1)
bad = []
for d in pkgs[0]["dependencies"]:
    kind = d.get("kind") or "normal"
    where = "%s dependency %r" % (kind, d.get("rename") or d["name"])
    if d.get("target"):
        where += " (target %s)" % d["target"]
    if d["name"] not in allowed:
        bad.append(where + ": package %r is not allowed" % d["name"])
    elif d.get("rename") not in (None, d["name"]):
        bad.append(where + ": renamed dependency")
    elif not d.get("path") or os.path.basename(os.path.normpath(d["path"])) != d["name"]:
        bad.append(where + ": must be the workspace crate of that name")
for line in bad:
    print(line)
sys.exit(1 if bad else 0)
' "$manifest" "${ALLOWED_DEPS[@]}")"; then
        printf 'forbidden dependency of emberkv-core (%s):\n%s\n' "$manifest" "$report" >&2
        return 1
    fi
    return 0
}

self_test() {
    local tmp failed=0 i=0 src
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' RETURN

    expect_fail() { # expect_fail <label> <dir>
        if scan_sources "$2" 2>/dev/null; then
            echo "self-test: scan missed: $1" >&2
            failed=1
        fi
    }
    expect_pass() {
        if ! scan_sources "$2" 2>/dev/null; then
            echo "self-test: scan rejected clean code: $1" >&2
            failed=1
        fi
    }

    # One temp file per forbidden string of the T-0.3 contract, plus the forms found in review.
    local cases=(
        'const X: &str = "std::fs";'
        'const X: &str = "std::net";'
        'const X: &str = "std::thread";'
        'const X: &str = "std::time::Instant";'
        'const X: &str = "std::time::SystemTime";'
        'const X: &str = "HashMap";'
        'const X: &str = "HashSet";'
        'const X: &str = "rand::";'
        'unsafe fn f() {}'
        'use std::time::{Duration, Instant};'
        'use std::time::{SystemTime, UNIX_EPOCH};'
        'use std::{fs, net, thread};'
        $'use std::{\n    fs,\n};'
        $'use std::{\n    collections::BTreeMap,\n    net as n,\n};'
        $'use std::time;\nfn f() { let _ = time::Instant::now(); }'
        'use std::time::*;'
        'use std::*;'
        'use std :: fs;'
        $'use std::\n    thread;'
        'use std as s;'
        'extern crate std as s;'
        '#[path = "io.inc"] mod io;'
        'include!("x.inc");'
    )
    for src in "${cases[@]}"; do
        i=$((i + 1))
        mkdir -p "$tmp/case$i"
        printf 'fn g() {}\n%s\n' "$src" > "$tmp/case$i/lib.rs"
        expect_fail "$src" "$tmp/case$i"
    done

    # Files that are not plain .rs files are scanned too.
    mkdir -p "$tmp/nonrs" "$tmp/outside" "$tmp/symlink" "$tmp/nul"
    printf 'use std::fs;\n' > "$tmp/nonrs/io.inc"
    expect_fail "non-.rs file" "$tmp/nonrs"
    printf 'use std::fs;\n' > "$tmp/outside/io.rs"
    ln -s "$tmp/outside/io.rs" "$tmp/symlink/io.rs"
    expect_fail "symlinked file" "$tmp/symlink"
    printf '// \0\nuse std::fs;\n' > "$tmp/nul/lib.rs"
    expect_fail "file with a NUL byte" "$tmp/nul"
    expect_fail "missing directory" "$tmp/does-not-exist"

    # Clean code, comment lines and #![forbid(unsafe_code)] must pass.
    mkdir -p "$tmp/clean"
    cat > "$tmp/clean/lib.rs" <<'RS'
#![forbid(unsafe_code)]
//! Doc comment mentioning HashMap, std::fs and Instant is fine.
// A plain comment with unsafe, std::thread and use std::{fs}; is fine too.
use std::collections::BTreeMap;
use std::{cmp::Ordering, fmt};
pub fn add(a: u32, b: u32) -> u32 {
    a + b
}
pub fn fsync_count(m: &BTreeMap<u32, u32>) -> usize {
    m.len()
}
pub fn order(a: u32, b: u32) -> Ordering {
    a.cmp(&b)
}
pub fn show(x: &dyn fmt::Debug) -> String {
    format!("{x:?}")
}
RS
    expect_pass "clean file" "$tmp/clean"

    # Manifest check. Each case is a standalone package next to stub copies of the
    # allowed crates, so cargo metadata can read it offline.
    mkdir -p "$tmp/m/emberkv-buf/src" "$tmp/m/emberkv-hash/src" "$tmp/m/other/src"
    local stub
    for stub in emberkv-buf emberkv-hash other; do
        printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$stub" > "$tmp/m/$stub/Cargo.toml"
        : > "$tmp/m/$stub/src/lib.rs"
    done
    manifest_case() { # manifest_case <expect pass|fail> <label> <toml body after [package]>
        local dir="$tmp/m/case-$RANDOM-$RANDOM"
        mkdir -p "$dir/src"
        : > "$dir/src/lib.rs"
        printf '[package]\nname = "emberkv-core"\nversion = "0.1.0"\nedition = "2021"\n\n%s\n' "$3" > "$dir/Cargo.toml"
        if scan_manifest "$dir/Cargo.toml" 2>/dev/null; then
            [ "$1" = pass ] || { echo "self-test: manifest check missed: $2" >&2; failed=1; }
        else
            [ "$1" = fail ] || { echo "self-test: manifest check rejected: $2" >&2; failed=1; }
        fi
    }
    manifest_case pass "allowed deps" $'[dependencies]\nemberkv-buf = { path = "../emberkv-buf" }\nemberkv-hash = { path = "../emberkv-hash" }'
    manifest_case fail "[dependencies]" $'[dependencies]\nother = { path = "../other" }'
    manifest_case fail "[dev-dependencies]" $'[dev-dependencies]\nother = { path = "../other" }'
    manifest_case fail "[build-dependencies]" $'[build-dependencies]\nother = { path = "../other" }'
    manifest_case fail "target table" $'[target.\'cfg(unix)\'.dependencies]\nother = { path = "../other" }'
    manifest_case fail "header with comment" $'[dependencies] # core deps\nother = { path = "../other" }'
    manifest_case fail "literal-string key" $'[dependencies]\n\'other\' = { path = "../other" }'
    manifest_case fail "dotted key under target" $'[target.\'cfg(unix)\']\ndependencies.other = { path = "../other" }'
    manifest_case fail "allowed name, other package" $'[dependencies]\nemberkv-buf = { package = "other", path = "../other" }'
    manifest_case fail "allowed package, renamed" $'[dependencies]\nbuf = { package = "emberkv-buf", path = "../emberkv-buf" }'
    manifest_case fail "registry dependency" $'[dev-dependencies]\nrand = "0.8"'
    if scan_manifest "$tmp/m/missing/Cargo.toml" 2>/dev/null; then
        echo "self-test: missing manifest passed" >&2
        failed=1
    fi

    if [ "$failed" -ne 0 ]; then
        echo "LINT SELF-TEST FAILED" >&2
        return 1
    fi
    echo "LINT SELF-TEST OK"
}

case "${1:-}" in
    --self-test)
        self_test
        ;;
    "")
        status=0
        scan_sources "$CORE_DIR/src" || status=1
        scan_manifest "$CORE_DIR/Cargo.toml" || status=1
        if [ "$status" -ne 0 ]; then
            echo "LINT FAILED" >&2
            exit 1
        fi
        echo "LINT OK"
        ;;
    *)
        echo "usage: $0 [--self-test]" >&2
        exit 2
        ;;
esac

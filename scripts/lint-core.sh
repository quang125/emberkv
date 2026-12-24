#!/usr/bin/env bash
# Machine check for rule R4 / INV-14: emberkv-core stays a pure state machine.
#
#   scripts/lint-core.sh              scan crates/emberkv-core; last line "LINT OK" on success
#   scripts/lint-core.sh --self-test  prove the scanner catches every forbidden string
#
# Fails when a non-comment line of a .rs file under crates/emberkv-core/src contains
# a forbidden string, or when crates/emberkv-core/Cargo.toml depends on anything other
# than emberkv-buf and emberkv-hash (normal, dev, build and target-specific sections).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CORE_DIR="$ROOT/crates/emberkv-core"

# Plain substrings. The word "unsafe" is matched separately so that the
# "unsafe_code" in #![forbid(unsafe_code)] does not count.
FORBIDDEN=(
    "std::fs"
    "std::net"
    "std::thread"
    "std::time::Instant"
    "std::time::SystemTime"
    "HashMap"
    "HashSet"
    "rand::"
)
UNSAFE_RE='(^|[^A-Za-z0-9_])unsafe([^A-Za-z0-9_]|$)'
ALLOWED_DEPS=("emberkv-buf" "emberkv-hash")

# scan_sources <file-or-dir>: print each offending line; return 1 if any.
scan_sources() {
    local target="$1" pattern p hits
    pattern="$UNSAFE_RE"
    for p in "${FORBIDDEN[@]}"; do
        pattern="$pattern|${p//./\\.}"
    done
    hits="$(grep -rnHE --include='*.rs' -e "$pattern" "$target" \
        | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true)"
    if [ -n "$hits" ]; then
        printf 'forbidden in emberkv-core:\n%s\n' "$hits" >&2
        return 1
    fi
    return 0
}

# scan_manifest <Cargo.toml>: every dependency section may name only ALLOWED_DEPS.
scan_manifest() {
    local manifest="$1" deps dep ok bad=0 a
    deps="$(awk '
        /^[[:space:]]*\[/ {
            header = $0
            gsub(/[[:space:]]/, "", header)
            in_deps = 0
            # [dependencies], [dev-dependencies], [build-dependencies],
            # [target.<cfg>.dependencies] and the like.
            if (header ~ /^\[(.*\.)?(dev-|build-)?dependencies\]$/) { in_deps = 1; next }
            # [dependencies.<name>] tables name the dependency in the header.
            if (header ~ /^\[(.*\.)?(dev-|build-)?dependencies\.[^]]+\]$/) {
                name = header
                sub(/^.*dependencies\./, "", name)
                sub(/\]$/, "", name)
                gsub(/"/, "", name)
                print name
            }
            next
        }
        in_deps && /^[[:space:]]*[A-Za-z0-9_"-]/ {
            line = $0
            sub(/[[:space:]]*#.*/, "", line)
            if (line !~ /=/) next
            name = line
            sub(/[[:space:]]*=.*/, "", name)
            sub(/\..*$/, "", name)
            gsub(/["[:space:]]/, "", name)
            if (name != "") print name
        }
    ' "$manifest")"
    for dep in $deps; do
        ok=0
        for a in "${ALLOWED_DEPS[@]}"; do
            [ "$dep" = "$a" ] && ok=1
        done
        if [ "$ok" -eq 0 ]; then
            echo "forbidden dependency of emberkv-core: $dep ($manifest)" >&2
            bad=1
        fi
    done
    return "$bad"
}

self_test() {
    local tmp p failed=0
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' RETURN

    # Every forbidden string, and a lone "unsafe", must make the scan fail.
    local cases=("${FORBIDDEN[@]}" "unsafe")
    local i=0
    for p in "${cases[@]}"; do
        i=$((i + 1))
        mkdir -p "$tmp/case$i"
        printf 'fn f() {}\nconst X: &str = "%s";\n' "$p" > "$tmp/case$i/lib.rs"
        if scan_sources "$tmp/case$i" 2>/dev/null; then
            echo "self-test: scan missed \"$p\"" >&2
            failed=1
        fi
    done

    # Clean code, comment lines and #![forbid(unsafe_code)] must pass.
    mkdir -p "$tmp/clean"
    cat > "$tmp/clean/lib.rs" <<'RS'
#![forbid(unsafe_code)]
//! Doc comment mentioning HashMap and std::fs is fine.
// A plain comment with unsafe and std::thread is fine too.
pub fn add(a: u32, b: u32) -> u32 {
    a + b
}
RS
    if ! scan_sources "$tmp/clean" 2>/dev/null; then
        echo "self-test: clean file was rejected" >&2
        failed=1
    fi

    # Manifest check: allowed deps pass, any other dep in any section fails.
    cat > "$tmp/ok.toml" <<'TOML'
[package]
name = "emberkv-core"

[dependencies]
emberkv-buf = { path = "../emberkv-buf" }
emberkv-hash = { path = "../emberkv-hash" }

[lints]
workspace = true
TOML
    if ! scan_manifest "$tmp/ok.toml" 2>/dev/null; then
        echo "self-test: allowed manifest was rejected" >&2
        failed=1
    fi
    local section
    for section in "[dependencies]" "[dev-dependencies]" "[build-dependencies]" \
        "[target.'cfg(unix)'.dependencies]"; do
        printf '%s\nemberkv-proto = { path = "../emberkv-proto" }\n' "$section" > "$tmp/bad.toml"
        if scan_manifest "$tmp/bad.toml" 2>/dev/null; then
            echo "self-test: manifest check missed a dependency in $section" >&2
            failed=1
        fi
    done
    printf '[dev-dependencies.rand]\nversion = "0.8"\n' > "$tmp/bad.toml"
    if scan_manifest "$tmp/bad.toml" 2>/dev/null; then
        echo "self-test: manifest check missed a [dev-dependencies.<name>] table" >&2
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

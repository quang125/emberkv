#!/usr/bin/env bash
# Bind prebuilt measurement binaries to the checkout that produced them.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"

fingerprint() {
    local commit server_hash bench_hash
    commit="$(git -C "$root" rev-parse --verify HEAD)" || return
    server_hash="$(sha256sum <"$1")" || return
    bench_hash="$(sha256sum <"$2")" || return
    printf 'commit=%s\nserver=%s\nbench=%s\n' \
        "$commit" "${server_hash%% *}" "${bench_hash%% *}"
}

case "${1:-}" in
    build)
        directory="${2:-$root/target}"
        before="$(git -C "$root" rev-parse --verify HEAD)"
        [[ -z "$(git -C "$root" status --porcelain --untracked-files=no)" ]] ||
            { echo "bench-build: build requires a clean checkout" >&2; exit 1; }
        cd "$root"
        cargo build --locked --release --target-dir "$directory" -p emberkv-server -p emberkv-bench
        [[ "$before" == "$(git rev-parse --verify HEAD)" && -z "$(git status --porcelain --untracked-files=no)" ]] ||
            { echo "bench-build: checkout changed during build" >&2; exit 1; }
        receipt="$(mktemp -- "$directory/release/.emberkv-build.XXXXXXXX")"
        trap 'rm -f -- "$receipt"' EXIT
        fingerprint "$directory/release/emberkv-server" "$directory/release/emberkv-bench" >"$receipt"
        mv -fT -- "$receipt" "$directory/release/emberkv-build.txt"
        ;;
    fingerprint|verify)
        [[ $# == 3 && -x "$2" && -x "$3" ]] || exit 2
        current="$(fingerprint "$2" "$3")"
        if [[ "$1" == verify ]]; then
            receipt="$(dirname -- "$2")/emberkv-build.txt"
            if [[ ! -f "$receipt" || "$current" != "$(<"$receipt")" ]]; then
                echo "bench-build: stale or unverified binaries; run scripts/bench-build.sh build on the measurement machine" >&2
                exit 1
            fi
        fi
        printf '%s\n' "$current"
        ;;
    *)
        echo "usage: scripts/bench-build.sh build [target-dir] | verify <server> <bench>" >&2
        exit 2
        ;;
esac

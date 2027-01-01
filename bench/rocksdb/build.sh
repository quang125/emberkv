#!/usr/bin/env bash
# Build on the benchmark host. The source tree and all build outputs stay outside emberkv.
set -euo pipefail

tag=v11.14.0
commit=3f56cbf410d680da46af16e6f19ab10da52be2f5
remote=https://github.com/facebook/rocksdb
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo=$(cd -- "$here/../.." && pwd -P)
compiler=${CXX:-g++}
jobs=${H5_BUILD_JOBS:-1}

if [[ ${1:-} == --help ]]; then
    echo "Usage: $0 [external-build-directory]  (CXX=g++, H5_BUILD_JOBS=1)"
    exit 0
fi
if (($# > 1)) || [[ ! $jobs =~ ^[1-9][0-9]*$ ]]; then
    echo "Usage: $0 [external-build-directory]  (CXX=g++, H5_BUILD_JOBS=1)" >&2
    exit 2
fi

declare -a missing=()
command -v git >/dev/null || missing+=(git)
command -v make >/dev/null || missing+=(make)
command -v "$compiler" >/dev/null || missing+=("g++ (GCC 11+) or clang++ with C++20")
command -v ar >/dev/null || missing+=(binutils)
command -v sha256sum >/dev/null || missing+=(coreutils)
if (("${#missing[@]}")); then
    printf 'Missing build package: %s\n' "${missing[@]}" >&2
    exit 1
fi
if ! printf '#include <atomic>\n#include <version>\nstatic_assert(__cplusplus >= 202002L);\n' |
    "$compiler" -std=c++20 -x c++ -fsyntax-only - >/dev/null 2>&1; then
    echo "Missing C++20 toolchain or standard headers (g++ 11+/libstdc++-dev or clang++ with C++20)." >&2
    exit 1
fi

root=$(realpath -m -- "${1:-${BENCH_ROOT:-$HOME/.local/share/emberkv-bench}/h5}")
existing=$root
while [[ ! -d $existing ]]; do
    existing=$(dirname -- "$existing")
done
if [[ $root == "$repo" || $root == "$repo/"* ]] ||
    git -C "$existing" rev-parse --git-dir >/dev/null 2>&1; then
    echo "Use a build directory outside $repo" >&2
    exit 2
fi
mkdir -p -- "$root"
src="$root/rocksdb-$tag"
if [[ -L $src || -L $root/h5_driver ]]; then
    echo "Refusing symlinked RocksDB checkout or driver output" >&2
    exit 2
fi
if [[ ! -e $src ]]; then
    git clone --depth 1 --branch "$tag" -- "$remote" "$src"
fi
if [[ ! -d $src/.git ]] ||
    [[ $(git -C "$src" rev-parse HEAD) != "$commit" ]] ||
    [[ $(git -C "$src" rev-parse "$tag^{commit}") != "$commit" ]] ||
    [[ -n $(git -C "$src" status --porcelain --untracked-files=no) ]]; then
    echo "Expected a clean RocksDB $tag checkout at $commit in $src" >&2
    exit 1
fi

# H5 uses no compression or upstream tools. Keep native optimizations, and
# link the platform libraries selected by the pinned Makefile (e.g. liburing).
export ROCKSDB_DISABLE_SNAPPY=1 ROCKSDB_DISABLE_ZLIB=1 ROCKSDB_DISABLE_BZIP=1
export ROCKSDB_DISABLE_LZ4=1 ROCKSDB_DISABLE_ZSTD=1 ROCKSDB_DISABLE_GFLAGS=1
# Without any compression library one parameter is unused; a warning of the pinned
# tree on a newer compiler must not stop the build.
export DISABLE_WARNING_AS_ERROR=1
make -C "$src" -j "$jobs" CXX="$compiler" DEBUG_LEVEL=0 PORTABLE=0 static_lib
make -C "$src" CXX="$compiler" DEBUG_LEVEL=0 PORTABLE=0 gen-pc
read -r -a platform_libs <<<"$(sed -n 's/^Libs.private: //p' "$src/rocksdb.pc")"
"$compiler" -std=c++17 -O3 -DNDEBUG -ffp-contract=off -pthread \
    -I"$src/include" "$here/h5_driver.cc" "$src/librocksdb.a" "${platform_libs[@]}" \
    -o "$root/h5_driver"
printf 'RocksDB %s (%s)\nDriver: %s\n' "$tag" "$commit" "$root/h5_driver"

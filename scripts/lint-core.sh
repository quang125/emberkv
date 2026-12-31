#!/usr/bin/env bash
# Machine check for rule R4 / INV-14: emberkv-core stays a pure state machine.
#
#   scripts/lint-core.sh              scan crates/emberkv-core, and look for state shared
#                                     between threads; last line "LINT OK" on success
#   scripts/lint-core.sh --self-test  prove the scanner catches every forbidden form
#
# Source scan, over every file under crates/emberkv-core/src (any extension, symlinks
# followed; an unreadable file or a broken link fails the scan), in two passes:
#   1. Text pass, the T-0.3 contract taken literally: on lines that do not start with //,
#      fail on the strings std::fs, std::net, std::thread, std::time::Instant,
#      std::time::SystemTime, HashMap, HashSet, rand::, and the word unsafe on its own
#      (so #![forbid(unsafe_code)] passes).
#   2. Token pass: the file is tokenized as Rust (comments, strings, chars and raw
#      identifiers handled) and every `use` tree is expanded. It fails on
#        - any std path outside an allowlist of pure modules (STD_ALLOWED below:
#          collections, fmt, rc, cmp, mem, ops, iter, ...), in any position (absolute
#          ::std, crate::std, nested use groups, globs, raw identifiers); time is
#          allowed only as std::time::Duration, a plain value type that reads no clock.
#          core:: and alloc:: are not restricted (they hold no I/O), except core::arch
#          (hardware clock and random instructions); the print macros (print!, println!,
#          eprint!, eprintln!, dbg!) fail, and HashMap/HashSet/RandomState fail as
#          identifiers too; the library root must be under src/ and no build script;
#        - importing or re-exporting std itself or a glob of it (`use std;`,
#          `pub use std;`, `use std as s`, `use std::{self as s}`, `use std::*`),
#          and `extern crate`;
#        - `path = ...` inside an attribute (`#[path]`, `#[cfg_attr(.., path = ..)]`)
#          and the identifier `include` anywhere (the include! macro under any name,
#          alias or re-export), which pull in code this scan does not see; a pure
#          function named include is a false positive accepted by D-21.
#          include_str!/include_bytes! embed data, not code, and stay allowed;
#        - the keyword unsafe.
#      Not caught (D-21: this is a text check, review under R4 covers the rest):
#      macros that assemble a std path from separate arguments, and I/O reached only
#      through type inference on values of allowed std types.
# Manifest scan: the dependency list comes from `cargo metadata`, so every TOML spelling
# counts. The only dependencies allowed, of any kind and on any target, are emberkv-buf
# and emberkv-hash, under their own names, as the sibling crates in the workspace.
#
# Shared-state scan (T-8.2, criterion 3): shards share nothing but the stop flag. Every
# file under crates/emberkv-uring/src and crates/emberkv-core/src is tokenized, and each
# line that names Mutex, RwLock, mpsc, Atomic*, or another std type that threads share
# (SHARED_NAMES below) must be in SHARED_ALLOWED, word for word and as many times as
# listed there; an entry that no longer matches fails too. Comments, strings and inline
# `#[cfg(test)] mod x { .. }` modules do not count; any other test-only code does.
# Not caught: sharing through Arc, a static with a hand-written Sync, or a file
# descriptor. Review covers those.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CORE_DIR="$ROOT/crates/emberkv-core"
ALLOWED_DEPS=("emberkv-buf" "emberkv-hash")

# scan_sources <dir>: print each offending location to stderr; return 1 if any.
scan_sources() {
    scan core "$1"
}

# scan_shared <crates dir>: the shared-state scan of emberkv-uring and emberkv-core.
scan_shared() {
    scan shared "$1"
}

scan() { # scan core|shared <dir>
    timeout 120 python3 -I - "$2" "$1" <<'PY'
import os
import re
import sys
import unicodedata

ROOT = sys.argv[1]
MODE = sys.argv[2]

# Pass 1: the strings of the T-0.3 contract, on lines that do not start with //.
TEXT_RULES = [
    ("std::fs", re.compile(r"std::fs")),
    ("std::net", re.compile(r"std::net")),
    ("std::thread", re.compile(r"std::thread")),
    ("std::time::Instant", re.compile(r"std::time::Instant")),
    ("std::time::SystemTime", re.compile(r"std::time::SystemTime")),
    ("HashMap", re.compile(r"HashMap")),
    ("HashSet", re.compile(r"HashSet")),
    ("RandomState", re.compile(r"RandomState")),
    ("rand::", re.compile(r"rand::")),
]
WORD_RULES = ["unsafe"]


def has_word(text, word):
    """True if word occurs with no identifier character on either side (Unicode-aware)."""
    start = text.find(word)
    while start >= 0:
        end = start + len(word)
        before = text[start - 1] if start > 0 else " "
        after = text[end] if end < len(text) else " "
        if not is_ident_char(before) and not is_ident_char(after):
            return True
        start = text.find(word, start + 1)
    return False
# std modules core code may name. Anything else (fs, net, thread, io, env, process,
# os, path, sync, hash, prelude, ...) fails. Extend only with a D-n.
STD_ALLOWED = {
    "any", "array", "ascii", "borrow", "boxed", "cell", "char", "clone", "cmp",
    "collections", "convert", "default", "error", "f32", "f64", "fmt", "hint", "i8",
    "i16", "i32", "i64", "i128", "isize", "iter", "marker", "mem", "num", "ops",
    "option", "primitive", "rc", "result", "slice", "str", "string", "u8", "u16",
    "u32", "u64", "u128", "usize", "vec",
}
RAW_STR = re.compile(r'(?:b|c)?r(#*)"')


def is_ident_start(c):
    return c == "_" or c.isalpha()


def is_ident_char(c):
    return c == "_" or c.isalnum() or unicodedata.category(c) in ("Mn", "Mc", "Pc", "Nd", "Nl")


# Rust's Pattern_White_Space, beyond what str.isspace covers.
EXTRA_SPACE = {"\u200e", "\u200f", "\u2028", "\u2029", "\x85"}


def tokenize(src):
    """Rough Rust tokenizer: returns (kind, value, line) with comments and literals removed."""
    toks = []
    i, n, line = 0, len(src), 1

    def skip_string(j, raw_hashes=None):
        # j points just after the opening quote; returns index after the closing quote.
        nonlocal line
        while j < n:
            c = src[j]
            if c == "\n":
                line += 1
            if raw_hashes is None:
                if c == "\\":
                    if src.startswith("\n", j + 1):
                        line += 1
                    j += 2
                    continue
                if c == '"':
                    return j + 1
            elif c == '"' and src.startswith("#" * raw_hashes, j + 1):
                return j + 1 + raw_hashes
            j += 1
        return n

    while i < n:
        c = src[i]
        if c == "\n":
            line += 1
            i += 1
        elif c.isspace() or c in EXTRA_SPACE:
            i += 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    if src[i] == "\n":
                        line += 1
                    i += 1
        elif c == '"':
            toks.append(("lit", "", line))
            i = skip_string(i + 1)
        elif c in "bcr" and RAW_STR.match(src, i):
            m = RAW_STR.match(src, i)
            toks.append(("lit", "", line))
            i = skip_string(m.end(), len(m.group(1)))
        elif c in "bc" and i + 1 < n and src[i + 1] == '"':
            toks.append(("lit", "", line))
            i = skip_string(i + 2)
        elif c == "b" and i + 1 < n and src[i + 1] == "'":
            m = re.match(r"b'(\\x[0-9A-Fa-f]{2}|\\.|[^\\'])'", src[i:])
            toks.append(("lit", "", line))
            i += m.end() if m else 2
        elif c == "'":
            m = re.match(r"'(\\u\{[0-9A-Fa-f_]*\}|\\x[0-9A-Fa-f]{2}|\\.|[^\\'\n])'", src[i:])
            if m:
                toks.append(("lit", "", line))
                i += m.end()
            else:  # lifetime or label, possibly raw ('r#name)
                j = i + 1
                if src.startswith("r#", j):
                    j += 2
                while j < n and is_ident_char(src[j]):
                    j += 1
                toks.append(("lifetime", src[i:j], line))
                i = j
        elif c == "r" and src.startswith("r#", i) and i + 2 < n and is_ident_start(src[i + 2]):
            j = i + 2
            while j < n and is_ident_char(src[j]):
                j += 1
            toks.append(("rawident", src[i + 2:j], line))
            i = j
        elif is_ident_start(c):
            j = i + 1
            while j < n and is_ident_char(src[j]):
                j += 1
            toks.append(("ident", src[i:j], line))
            i = j
        elif c.isdigit():
            j = i + 1
            while j < n and (is_ident_char(src[j]) or src[j] == "."):
                if src[j] == "." and j + 1 < n and src[j + 1] == ".":
                    break
                j += 1
            toks.append(("num", src[i:j], line))
            i = j
        elif src.startswith("::", i):
            toks.append(("punct", "::", line))
            i += 2
        else:
            toks.append(("punct", c, line))
            i += 1
    return toks


class UseParser:
    """Expands a `use` tree into flat paths: (segments, alias, line)."""

    def __init__(self, toks, i):
        self.t, self.i = toks, i

    def peek(self):
        return self.t[self.i] if self.i < len(self.t) else ("eof", "", 0)

    def take(self):
        tok = self.peek()
        self.i += 1
        return tok

    def tree(self, prefix):
        out = []
        while True:
            kind, val, line = self.peek()
            if val == "::" and kind == "punct":
                self.take()
                if not prefix:
                    prefix = [""]
                continue
            if kind == "punct" and val == "{":
                self.take()
                while True:
                    k2, v2, _ = self.peek()
                    if k2 == "eof":
                        return out
                    if k2 == "punct" and v2 == "}":
                        self.take()
                        return out
                    if k2 == "punct" and v2 == ",":
                        self.take()
                        continue
                    before = self.i
                    out.extend(self.tree(list(prefix)))
                    if self.i == before:  # token tree() does not understand: skip it
                        self.take()
            if kind == "punct" and val == "*":
                self.take()
                out.append((prefix + ["*"], None, line))
                return out
            if kind in ("ident", "rawident"):
                self.take()
                prefix = prefix + [val]
                k2, v2, _ = self.peek()
                if k2 == "punct" and v2 == "::":
                    continue
                alias = None
                if k2 == "ident" and v2 == "as":
                    self.take()
                    alias = self.take()[1]
                out.append((prefix, alias, line))
                return out
            return out


def std_tail_forbidden(tail):
    """tail = segments after `std`; return a reason if the path is forbidden."""
    if not tail:
        return "import or re-export of std itself"
    if tail[0] == "*":
        return "glob import of std"
    if tail[0] == "time":
        if len(tail) >= 2 and tail[1] == "Duration":
            return None
        return "std::time other than std::time::Duration"
    if tail[0] not in STD_ALLOWED:
        return "std::%s is not in the allowlist of pure std modules" % tail[0]
    return None


def check_path(segs, alias, line, report):
    segs = [s for s in segs if s != ""]
    # Resolve self inside a group: std::{self} -> std.
    while "self" in segs[1:]:
        k = segs.index("self", 1)
        segs = segs[:k] + segs[k + 1:]
    for k, seg in enumerate(segs):
        if seg == "std":
            why = std_tail_forbidden(segs[k + 1:])
            if why:
                report(line, "%s (use %s)" % (why, "::".join(segs)))


def is_use_item(vals, idx):
    """True if the `use` keyword at idx starts a use declaration.

    The only other use of the keyword is precise capturing, `impl T + use<..>`, which
    is always followed by `<`; a use declaration never is.
    """
    if vals[idx] != ("ident", "use"):
        return False
    return not (idx + 1 < len(vals) and vals[idx + 1] == ("punct", "<"))


PRINT_MACROS = {"print", "println", "eprint", "eprintln", "dbg"}
HASHED = {"HashMap", "HashSet", "RandomState"}


def scan_tokens(toks, report):
    vals = [(k, v) for k, v, _ in toks]
    for idx, (kind, val, line) in enumerate(toks):
        nxt = vals[idx + 1] if idx + 1 < len(vals) else ("eof", "")
        if kind == "ident" and val == "unsafe":
            report(line, "unsafe")
        if kind == "ident" and val == "extern" and nxt == ("ident", "crate"):
            report(line, "extern crate")
        if kind in ("ident", "rawident") and val == "include":
            report(line, "identifier include (include! under any name)")
        if (kind in ("ident", "rawident") and val in PRINT_MACROS and nxt == ("punct", "!")
                and idx + 2 < len(vals) and vals[idx + 2] in (("punct", "("), ("punct", "["), ("punct", "{"))):
            report(line, "%s! writes to stdout/stderr" % val)
        if kind in ("ident", "rawident") and val in HASHED:
            report(line, "identifier %s" % val)
        if (kind in ("ident", "rawident") and val == "core" and nxt == ("punct", "::")
                and idx + 2 < len(vals) and vals[idx + 2][1] == "arch"):
            report(line, "core::arch (hardware clock and random instructions)")
        if kind == "punct" and val == "#":
            j = idx + 1
            if j < len(vals) and vals[j] == ("punct", "!"):
                j += 1
            if j < len(vals) and vals[j] == ("punct", "["):
                depth, j = 1, j + 1
                while j < len(vals) and depth:
                    if vals[j] == ("punct", "["):
                        depth += 1
                    elif vals[j] == ("punct", "]"):
                        depth -= 1
                    elif (vals[j][0] in ("ident", "rawident") and vals[j][1] == "path"
                          and j + 1 < len(vals) and vals[j + 1] == ("punct", "=")):
                        report(line, "`path =` inside an attribute")
                        break
                    j += 1
        if is_use_item(vals, idx):
            for segs, alias, l2 in UseParser(toks, idx + 1).tree([]):
                check_path(segs, alias, l2, report)
        # std :: <module> anywhere, whatever comes before it.
        if kind in ("ident", "rawident") and val == "std":
            if nxt == ("punct", "::") and idx + 2 < len(vals):
                tail = [vals[idx + 2][1]]
                if idx + 4 < len(vals) and vals[idx + 3] == ("punct", "::"):
                    tail.append(vals[idx + 4][1])
                # `std::{..}` and `std::time::{..}` only occur in use trees, judged there.
                group = tail[0] == "{" or (tail[0] == "time" and tail[1:] == ["{"])
                if not group and (vals[idx + 2][0] in ("ident", "rawident") or tail[0] == "*"):
                    why = std_tail_forbidden(tail)
                    if why:
                        report(line, why)
            if nxt == ("ident", "as"):
                report(line, "alias of std")


def after_trivia(src, i):
    """src from index i with leading whitespace and comments (line, nested block) removed."""
    n = len(src)
    while i < n:
        if src[i].isspace() or src[i] in EXTRA_SPACE:
            i += 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
        else:
            break
    return src[i:]


# The shared-state scan. Names of std types and modules through which threads share state.
SHARED_CRATES = ["emberkv-uring", "emberkv-core"]
SHARED_NAMES = re.compile(r"Mutex|RwLock|mpsc|mpmc|Atomic|Condvar|Barrier|OnceLock|LazyLock")
# (file, line of code, number of times). Every entry needs a reason.
SHARED_ALLOWED = [
    # The stop flag: set by the signal handler, read by the loop of every shard.
    ("emberkv-uring/src/sys.rs", "use std::sync::atomic::{AtomicBool, Ordering};", 1),
    ("emberkv-uring/src/sys.rs", "static STOP: AtomicBool = AtomicBool::new(false);", 1),
    ("emberkv-uring/src/sys.rs", "pub fn stop_flag() -> io::Result<&'static AtomicBool> {", 1),
    ("emberkv-uring/src/driver.rs", "use std::sync::atomic::{AtomicBool, Ordering};", 1),
    ("emberkv-uring/src/driver.rs", "pub fn run(&mut self, stop: &AtomicBool) -> io::Result<()> {", 1),
    # Installing its signal handlers once, before any shard runs.
    ("emberkv-uring/src/sys.rs", "use std::sync::OnceLock;", 1),
    ("emberkv-uring/src/sys.rs", "static INSTALLED: OnceLock<Result<(), i32>> = OnceLock::new();", 1),
    # The wakeup of `Driver::run_embedded` (T-9.1): between the caller and one shard,
    # inside emberkv-bench. `Driver::run`, which the server uses, never touches it.
    ("emberkv-uring/src/driver.rs", "signaled: Arc<AtomicBool>,", 2),
    ("emberkv-uring/src/driver.rs", "let signaled = Arc::new(AtomicBool::new(false));", 1),
    ("emberkv-uring/src/driver.rs", "fn drain_wake(&mut self, signaled: &AtomicBool) {", 1),
]


def without_test_modules(toks):
    """toks without the inline modules marked with exactly `#[cfg(test)]`."""
    marker = [
        ("punct", "#"), ("punct", "["), ("ident", "cfg"), ("punct", "("),
        ("ident", "test"), ("punct", ")"), ("punct", "]"), ("ident", "mod"),
    ]
    kv = [(k, v) for k, v, _ in toks]
    out, i = [], 0
    while i < len(toks):
        if (kv[i:i + 8] == marker
                and i + 9 < len(toks)
                and toks[i + 8][0] in ("ident", "rawident")
                and kv[i + 9] == ("punct", "{")):
            depth, i = 1, i + 10
            while i < len(toks) and depth:
                if toks[i][0] == "punct":
                    depth += {"{": 1, "}": -1}.get(toks[i][1], 0)
                i += 1
        else:
            out.append(toks[i])
            i += 1
    return out


def scan_shared():
    problems, found = [], {}
    for crate in SHARED_CRATES:
        src = os.path.join(ROOT, crate, "src")
        if not os.path.isdir(src):
            problems.append("source directory not found: %s" % src)
        for dirpath, dirnames, filenames in os.walk(src, followlinks=True, onerror=lambda e: problems.append("%s: %s" % (e.filename, e.strerror))):
            dirnames.sort()
            for name in sorted(filenames):
                path = os.path.join(dirpath, name)
                try:
                    with open(path, "rb") as f:
                        text = f.read().decode("utf-8", errors="replace")
                except OSError as e:
                    problems.append("%s: cannot read (%s)" % (path, e.strerror or e))
                    continue
                lines = text.split("\n")
                hits = {line for kind, val, line in without_test_modules(tokenize(text))
                        if kind in ("ident", "rawident") and SHARED_NAMES.search(val)}
                for line in sorted(hits):
                    key = (os.path.relpath(path, ROOT), lines[line - 1].strip())
                    found.setdefault(key, []).append(line)
    for path, code, times in SHARED_ALLOWED:
        lines = found.pop((path, code), [])
        if len(lines) != times:
            problems.append("%s: allowed %d time(s), found on lines %s: %s" % (path, times, lines, code))
    for (path, code), lines in found.items():
        for line in lines:
            problems.append("%s:%d: %s" % (path, line, code))
    if problems:
        print("state shared between threads (only the stop flag is allowed):", file=sys.stderr)
        for p in problems:
            print("  " + p, file=sys.stderr)
        return 1
    return 0


def main():
    if not os.path.isdir(ROOT):
        print("lint: source directory not found: %s" % ROOT, file=sys.stderr)
        return 1
    problems = []
    for dirpath, dirnames, filenames in os.walk(ROOT, followlinks=True, onerror=lambda e: problems.append("%s: %s" % (e.filename, e.strerror))):
        dirnames.sort()
        for name in sorted(filenames):
            path = os.path.join(dirpath, name)
            try:
                with open(path, "rb") as f:
                    text = f.read().decode("utf-8", errors="replace")
            except OSError as e:
                problems.append("%s: cannot read (%s)" % (path, e.strerror or e))
                continue

            def report(line, what, path=path):
                problems.append("%s:%d: %s" % (path, line, what))

            code = text[1:] if text.startswith("\ufeff") else text
            if code.startswith("#!") and not after_trivia(code, 2).startswith("["):
                nl = code.find("\n")
                code = "" if nl < 0 else code[nl:]
            text = code
            for lineno, raw in enumerate(text.split("\n"), start=1):
                if raw.lstrip().startswith("//"):
                    continue
                for label, rx in TEXT_RULES:
                    if rx.search(raw):
                        report(lineno, "forbidden string %s: %s" % (label, raw.strip()))
                for word in WORD_RULES:
                    if has_word(raw, word):
                        report(lineno, "forbidden word %s: %s" % (word, raw.strip()))
            scan_tokens(tokenize(code), report)
    if problems:
        print("forbidden in emberkv-core:", file=sys.stderr)
        for p in dict.fromkeys(problems):
            print("  " + p, file=sys.stderr)
        return 1
    return 0


sys.exit(scan_shared() if MODE == "shared" else main())
PY
}

# scan_manifest <Cargo.toml>: ask cargo for the dependency list and check it.
scan_manifest() {
    local manifest="$1" meta err report
    if [ ! -f "$manifest" ]; then
        echo "lint: manifest not found: $manifest" >&2
        return 1
    fi
    err="$(mktemp)"
    if ! meta="$(cargo metadata --no-deps --offline --format-version 1 --manifest-path "$manifest" 2>"$err")"; then
        printf 'lint: cargo metadata failed for %s:\n%s\n' "$manifest" "$(cat "$err")" >&2
        rm -f "$err"
        return 1
    fi
    rm -f "$err"
    if ! report="$(printf '%s' "$meta" | python3 -I -c '
import json, os, sys
manifest = os.path.realpath(sys.argv[1])
crates_dir = os.path.dirname(os.path.dirname(manifest))
allowed = set(sys.argv[2:])
pkgs = [p for p in json.load(sys.stdin)["packages"]
        if os.path.realpath(p["manifest_path"]) == manifest]
if len(pkgs) != 1:
    print("package of %s not found in cargo metadata" % manifest)
    sys.exit(1)
bad = []
src_dir = os.path.join(os.path.dirname(manifest), "src") + os.sep
for t in pkgs[0]["targets"]:
    kinds = t.get("kind") or []
    if "custom-build" in kinds:
        bad.append("build script %s is not allowed" % t["src_path"])
    elif "lib" in kinds and not os.path.realpath(t["src_path"]).startswith(src_dir):
        bad.append("library root %s is outside src/" % t["src_path"])
for d in pkgs[0]["dependencies"]:
    kind = d.get("kind") or "normal"
    where = "%s dependency %r" % (kind, d.get("rename") or d["name"])
    if d.get("target"):
        where += " (target %s)" % d["target"]
    expected = os.path.realpath(os.path.join(crates_dir, d["name"]))
    if d["name"] not in allowed:
        bad.append(where + ": package %r is not allowed" % d["name"])
    elif d.get("rename") not in (None, d["name"]):
        bad.append(where + ": renamed dependency")
    elif not d.get("path") or os.path.realpath(d["path"]) != expected:
        bad.append(where + ": must be the sibling workspace crate %s" % expected)
for line in bad:
    print(line)
sys.exit(1 if bad else 0)
' "$manifest" "${ALLOWED_DEPS[@]}")"; then
        printf 'forbidden dependency or manifest setting of emberkv-core (%s):\n%s\n' "$manifest" "$report" >&2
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
        local out
        if ! out="$(scan_sources "$2" 2>&1)"; then
            echo "self-test: scan rejected clean code: $1" >&2
            printf '%s\n' "$out" >&2
            failed=1
        fi
    }

    # One temp file per forbidden string of the T-0.3 contract, then the forms found in review.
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
        'pub type CoreHashMapWrapper = u32;'
        'pub type CoreHashSetWrapper = u32;'
        'use std::time::{Duration, Instant};'
        'use std::time::{SystemTime, UNIX_EPOCH};'
        'use std::{fs, net, thread};'
        $'use std::{\n    fs,\n};'
        $'use std::{\n    collections::BTreeMap,\n    net as n,\n};'
        $'use std::time;\nfn f() { let _ = time::Instant::now(); }'
        'use std::time::*;'
        'use std::*;'
        'use std::{*};'
        'use std :: fs;'
        $'use std::\n    thread;'
        'use std::{fs::{read}};'
        'use std::{time::*};'
        'use std::{self as s};'
        'use std as s;'
        'use ::std::fs;'
        'use std::r#fs;'
        'use std::/* module */fs;'
        'fn f() { let _ = std::fs::read("."); }'
        'fn f() { let _ = std :: /* x */ thread::current(); }'
        'fn f() { let _ = std::time::UNIX_EPOCH; }'
        'pub fn p() -> bool { return ::std::time::UNIX_EPOCH.elapsed().is_ok(); }'
        'pub fn p() -> bool { return ::std::r#fs::metadata(".").is_ok(); }'
        'pub use std;'
        'use std;'
        $'pub use std;\nuse crate::std::time::{Duration, Instant};'
        'use std::time::{self};'
        '#[cfg_attr(unix, path = "../platform.rs")] mod platform;'
        '#![cfg_attr(all(), path = "x")]'
        'pub fn p(path: &std::path::Path) -> bool { path.exists() }'
        'use std::path::Path;'
        'fn f() -> Option<String> { std::env::var("X").ok() }'
        'fn f() { std::process::exit(0) }'
        $'pub const C: [char; 2] = [\'\\x1b\',\'"\'];\nuse std::{fs};'
        $'use std::\u200efs;'
        'use std::include as include_platform;'
        'r#include!("../platform.rs");'
        'use std::time::{Duration, Instant as Now};'
        'pub fn p() -> impl std::fmt::Debug + use<> { std::time::UNIX_EPOCH.elapsed() }'
        'use core::include as inc;'
        'use include as load;'
        $'use std::prelude::v1 as prelude;\nuse prelude::include as load;'
        'use core::prelude::v1::include as load;'
        $'pub fn p<\'r#use>(_x: &\'r#use u8) -> bool { std::time::UNIX_EPOCH.elapsed().is_ok() }'
        'fn f() { let _ = std::io::stdin(); }'
        'pub fn step(x: u32) { println!("step {x}"); }'
        'pub fn step(x: u32) { eprintln!("step {x}"); }'
        'pub fn step(x: u32) { print!("{x}"); }'
        'pub fn step(x: u32) { eprint!("{x}"); }'
        'pub fn step(x: u32) -> u32 { dbg!(x) }'
        $'pub const S: &str = "\n//"; pub type M = std::collections::HashSet<u8>;'
        $'/* note\n// */ pub type R = std::collections::hash_map::RandomState;'
        'pub fn r(x: &mut u64) { let _ = core::arch::x86_64::_rdrand64_step; let _ = x; }'
        'use std::io::Read;'
        'use std::sync::Mutex;'
        'use std::hash::RandomState;'
        'use std::{collections::BTreeMap, io};'
        $'\xef\xbb\xbfuse std::{fs};'
        $'#!/usr/bin/env rust-script\nuse std::{fs};'
        'extern crate std as s;'
        '#[path = "io.inc"] mod io;'
        $'#[\npath = "../outside/moved.rs"] mod moved;'
        'include!("x.inc");'
        $'include\n!("../outside/moved.rs");'
    )
    for src in "${cases[@]}"; do
        i=$((i + 1))
        mkdir -p "$tmp/case$i"
        printf 'fn g() {}\n%s\n' "$src" > "$tmp/case$i/lib.rs"
        expect_fail "$src" "$tmp/case$i"
    done

    # Files that are not plain readable .rs files are scanned too, or fail the scan.
    mkdir -p "$tmp/nonrs" "$tmp/outside" "$tmp/symlink" "$tmp/nul" "$tmp/broken"
    printf 'use std::fs;\n' > "$tmp/nonrs/io.inc"
    expect_fail "non-.rs file" "$tmp/nonrs"
    printf 'use std::fs;\n' > "$tmp/outside/io.rs"
    ln -s "$tmp/outside/io.rs" "$tmp/symlink/io.rs"
    expect_fail "symlinked file" "$tmp/symlink"
    printf '// \0\nuse std::fs;\n' > "$tmp/nul/lib.rs"
    expect_fail "file with a NUL byte" "$tmp/nul"
    ln -s "$tmp/does-not-exist.rs" "$tmp/broken/io.rs"
    expect_fail "broken symlink" "$tmp/broken"
    expect_fail "missing directory" "$tmp/does-not-exist"
    # BOM and shebang really at the start of a file, and `#! [` (an inner attribute).
    mkdir -p "$tmp/bom" "$tmp/shebang" "$tmp/attrspace"
    printf '\xef\xbb\xbfuse std::{fs};\n' > "$tmp/bom/lib.rs"
    expect_fail "BOM before use" "$tmp/bom"
    printf '#!/usr/bin/env rust-script\nuse std::{fs};\n' > "$tmp/shebang/lib.rs"
    expect_fail "shebang before use" "$tmp/shebang"
    printf '#! [allow(unused_imports)] use std::{fs};\n' > "$tmp/attrspace/lib.rs"
    expect_fail "inner attribute with a space" "$tmp/attrspace"
    mkdir -p "$tmp/attrcomment" "$tmp/attrlinecomment"
    printf '#! /* c */ [forbid(unsafe_code)] use std::{fs};\n' > "$tmp/attrcomment/lib.rs"
    expect_fail "inner attribute after a block comment" "$tmp/attrcomment"
    printf '#! // c\n[forbid(unsafe_code)] use std::{fs};\n' > "$tmp/attrlinecomment/lib.rs"
    expect_fail "inner attribute after a line comment" "$tmp/attrlinecomment"
    mkdir -p "$tmp/bomclean"
    printf '\xef\xbb\xbf// Example: std::fs\npub fn f() {}\n' > "$tmp/bomclean/lib.rs"
    expect_pass "BOM before a // comment" "$tmp/bomclean"

    # Clean code must pass: comments, strings, lookalike names, other std modules.
    mkdir -p "$tmp/clean"
    cat > "$tmp/clean/lib.rs" <<'RS'
#![forbid(unsafe_code)]
//! Doc comment mentioning HashMap, std::fs and Instant is fine.
// A plain comment with unsafe, std::thread and use std::{fs}; is fine too.
/* A block comment: extern crate x; include!("y"); #[path = "z"] mod z; */
use std::collections::BTreeMap;
use std::{cmp::Ordering, fmt};
use std::fmt::*;
use core::mem;
pub type Instant = u64;
pub const EXAMPLE: &str = "include! and #[path] in a string";
pub fn add(a: u32, b: u32) -> u32 {
    a + b
}
pub fn fs_count(m: &BTreeMap<u32, u32>) -> usize {
    let fs = m.len();
    fs
}
pub fn order(a: u32, b: u32) -> Ordering {
    a.cmp(&b)
}
pub fn show(x: &dyn fmt::Debug) -> String {
    format!("{x:?}")
}
pub fn label<'a>(s: &'a str) -> &'a str {
    let _c = '\'';
    let _r = r#"use std as s; extern crate x; include!("q");"#;
    s
}
pub fn size() -> usize {
    mem::size_of::<u64>()
}
use std::time::Duration;
use std::time::{Duration as Tick};
pub const TICK: Duration = Duration::from_millis(1);
pub const TICK2: Tick = Tick::from_millis(2);
pub const CTRL: [char; 2] = ['\x1b','\x7f'];
#[cfg(path)]
pub fn cfg_named_path() {}
pub const SELF_SRC: &str = include_str!("lib.rs");
pub struct Cfg { pub print: bool, pub dbg: u8 }
pub fn differ(a: &Cfg, b: &Cfg) -> bool { a.print != b.print || a.dbg != b.dbg }
use std::rc::Rc;
pub fn shared() -> Rc<u8> {
    Rc::new(1)
}
pub fn fmt_size(f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}", core::mem::size_of::<u64>())
}
pub fn captures<'a>(x: &'a u8) -> impl Copy + use<'a> {
    *x
}
pub fn devanagari() -> usize {
    let unsafeि = 1;
    unsafeि
}
pub fn tick() -> std::time::Duration {
    TICK
}
pub fn probe() -> usize {
    let unsafeé = 1;
    let unsaféx = 2;
    unsafeé + unsaféx
}
#[allow(non_camel_case_types)]
pub struct r#use {
    pub size: usize,
}
macro_rules! import_std {
    ($name:ident) => {
        use core::{$name};
    };
}
import_std!(fmt);
#[cfg_attr(test, derive(Debug))]
pub struct Plain;
RS
    expect_pass "clean file" "$tmp/clean"

    # Manifest check. Each case is a standalone package next to stub copies of the
    # allowed crates, so cargo metadata can read it offline.
    mkdir -p "$tmp/m/emberkv-buf/src" "$tmp/m/emberkv-hash/src" "$tmp/m/other/src" "$tmp/shadow/emberkv-buf/src"
    local stub
    for stub in emberkv-buf emberkv-hash other; do
        printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$stub" > "$tmp/m/$stub/Cargo.toml"
        : > "$tmp/m/$stub/src/lib.rs"
    done
    printf '[package]\nname = "emberkv-buf"\nversion = "0.2.0"\nedition = "2021"\n' > "$tmp/shadow/emberkv-buf/Cargo.toml"
    : > "$tmp/shadow/emberkv-buf/src/lib.rs"
    local mcase=0
    manifest_case() { # manifest_case <expect pass|fail> <label> <toml body after [package]>
        mcase=$((mcase + 1))
        local dir="$tmp/m/case$mcase"
        mkdir -p "$dir/src"
        : > "$dir/src/lib.rs"
        printf '[package]\nname = "emberkv-core"\nversion = "0.1.0"\nedition = "2021"\n\n%s\n' "$3" > "$dir/Cargo.toml"
        case "$2" in
            "library root outside src") mkdir -p "$dir/lib"; : > "$dir/lib/core.rs" ;;
            "build script") printf 'fn main() {}\n' > "$dir/build.rs" ;;
        esac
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
    manifest_case fail "allowed name outside the workspace" $'[dependencies]\nemberkv-buf = { path = "../../shadow/emberkv-buf" }'
    manifest_case fail "registry dependency" $'[dev-dependencies]\nrand = "0.8"'
    manifest_case fail "library root outside src" $'[lib]\npath = "lib/core.rs"'
    manifest_case fail "build script" $'[package.metadata.x]\n'
    if scan_manifest "$tmp/m/missing/Cargo.toml" 2>/dev/null; then
        echo "self-test: missing manifest passed" >&2
        failed=1
    fi

    # Shared-state scan: the real sources pass; each planted line fails.
    local tree="$tmp/shared" file line
    fresh_tree() {
        rm -rf "$tree"
        mkdir -p "$tree/emberkv-uring" "$tree/emberkv-core"
        cp -r "$ROOT/crates/emberkv-uring/src" "$tree/emberkv-uring/src"
        cp -r "$ROOT/crates/emberkv-core/src" "$tree/emberkv-core/src"
    }
    expect_shared() { # expect_shared <pass|fail> <label>
        if scan_shared "$tree" 2>/dev/null; then
            [ "$1" = pass ] || { echo "self-test: shared-state scan missed: $2" >&2; failed=1; }
        else
            [ "$1" = fail ] || { echo "self-test: shared-state scan rejected: $2" >&2; failed=1; }
        fi
    }
    fresh_tree
    expect_shared pass "the sources as they are"
    for file in emberkv-uring/src/driver.rs emberkv-uring/src/conn.rs emberkv-core/src/shard.rs; do
        for line in \
            'static M: std::sync::Mutex<u8> = std::sync::Mutex::new(0);' \
            'use std::sync::{Arc, RwLock as L};' \
            'use std::sync::mpsc;' \
            'static N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);' \
            'pub struct P { signaled: Arc<AtomicBool>, }' \
            'static STOP: AtomicBool = AtomicBool::new(false);' \
            '#[cfg(not(test))] mod hidden { use std::sync::Mutex; }' \
            $'#[cfg(test)]\nuse std::sync::Mutex;' \
            $'pub const S: &str = "a \\\n b";\nuse std::sync::Mutex;'
        do
            fresh_tree
            printf '%s\n' "$line" >> "$tree/$file"
            expect_shared fail "$file: $line"
        done
        fresh_tree
        printf '%s\n' '// A Mutex in a comment.' 'pub const T: &str = "AtomicU8";' \
            '#[cfg(test)] mod more { use std::sync::Mutex; }' >> "$tree/$file"
        expect_shared pass "$file: comment, string and test module"
    done
    # A copy of an allowed line is one too many; an allowed line that is gone is stale.
    fresh_tree
    printf 'pub struct P {\n    signaled: Arc<AtomicBool>,\n}\n' >> "$tree/emberkv-uring/src/driver.rs"
    expect_shared fail "an allowed line once more"
    fresh_tree
    sed -i '/^use std::sync::OnceLock;$/d' "$tree/emberkv-uring/src/sys.rs"
    expect_shared fail "an allowed line that is gone"
    fresh_tree
    printf 'use std::sync::Mutex;\n' > "$tree/emberkv-uring/src/extra.inc"
    expect_shared fail "a new file"
    fresh_tree
    rm -rf "$tree/emberkv-core"
    expect_shared fail "a missing crate"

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
        scan_shared "$ROOT/crates" || status=1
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

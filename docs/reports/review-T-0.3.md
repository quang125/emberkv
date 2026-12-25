# Review T-0.3

- **Commit:** 87c09a4 (`T-0.3: add core lint script with self-test [INV-14]`)
- **Gates rerun:** Stage 0 does not have `check.sh` and `sim.sh` yet, so under the section "Stage 0 exception" only the three Acceptance commands were rerun. (1) `scripts/lint-core.sh`: passes, prints `LINT OK`, exit 0. (2) `scripts/lint-core.sh --self-test`: passes, prints `LINT SELF-TEST OK`, exit 0. (3) Temporarily add `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs`: fails (`lib.rs:8`, `LINT FAILED`, exit 1). Remove that line: passes (`LINT OK`). Then `git status` is clean.
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `scripts/lint-core.sh:17-26`, `:37` | The source scan only matches fully written paths (`std::time::Instant`, `std::fs`…). Grouped imports, which are the normal way to write Rust, pass through. INV-14 forbids *using* these items and says "checked by: lint", so the lint is the only guard for the invariant. The goal is "do not rely on the agent's self-discipline". Changing the script still matches the Contract: the Contract says which strings must fail. It does not forbid failing on more strings. Fix direction: fail when `Instant`/`SystemTime` appears alone (as is already done for `HashMap`), fail when `fs`/`net`/`thread`/`time` appears inside a `std::{…}` group, including a group written over several lines, or ban `use std::{` outright. Add these cases to `--self-test`. | Append each line below to the end of `crates/emberkv-core/src/lib.rs`, then run `scripts/lint-core.sh`. Each case prints `LINT OK` and exits 0: `use std::time::{Duration, Instant};` · `use std::time::{SystemTime, UNIX_EPOCH};` · `use std::{fs, net, thread};` · `use std::{` / `    fs,` / `};` (three lines) · `use std::time;` plus `fn f() { let _ = time::Instant::now(); }` · `use std::time::*;` |
| 2 | BLOCKER | `scripts/lint-core.sh:49-77` (title match at `:50-56`, key match at `:67`) | The `Cargo.toml` check (the Contract requires it, including `[dev-dependencies]` and `[build-dependencies]`) is a hand-written TOML reader in awk. It misses several valid TOML forms that cargo still reads as dependencies. (a) A table header with a trailing comment, such as `[dependencies] # core deps`: after spaces are removed, the header no longer matches `\]$`, so `in_deps=0` and every dependency below is skipped. This form is very common. (b) A literal-string key `'rand' = "0.8"`: the regex at `:67` does not allow a leading `'`. (c) Dotted keys at file root, such as `dependencies.rand = "0.8"` placed before `[package]`, or under `[target.'cfg(unix)']`. Fix direction: take the dependency list from cargo itself (`cargo metadata --no-deps --offline --format-version 1`, field `packages[].dependencies`, which provides `name`, `kind`, `target`, `rename`) instead of awk. Add the cases above to `--self-test`. | Build a copy of the repo layout in a temp dir (`scripts/lint-core.sh` and `crates/emberkv-core/{Cargo.toml,src/lib.rs}`). Set `Cargo.toml` to `[package]…`, then add each of these in turn: `[dependencies] # core deps` + `rand = "0.8"` · `[dev-dependencies] # test only` + `rand = "0.8"` · `[dependencies]` + `'rand' = "0.8"` · first line of the file `dependencies.rand = "0.8"` · `[target.'cfg(unix)']` + `dependencies.rand = "0.8"`. The lint prints `LINT OK` in every case. With the same manifests, `cargo metadata --no-deps` lists `rand` as a dependency. |
| 3 | SHOULD FIX | `scripts/lint-core.sh:71-75` | The check compares the key name, not the real package name. When `package =` is used, the name before it can be any package. The fix in finding 2 (`cargo metadata`: `name` is the real package, `rename` is the key name) also resolves this. | `[dependencies]` + `emberkv-buf = { package = "rand", version = "0.8" }`, or `emberkv-hash = { package = "emberkv-uring", path = "../emberkv-uring" }`: the lint prints `LINT OK`. `cargo metadata` shows `rand` (renamed `emberkv-buf`). |
| 4 | SHOULD FIX | `scripts/lint-core.sh:37-38`, `:49-77`, `:167-169` | The lint fails open when its input is missing: if the input is missing, it still reports a pass. `\|\| true` swallows exit code 2 from `grep` when the directory does not exist. `awk` on a missing file gives an empty list, so the result is "no forbidden dependencies". `set -e` cannot help, because the two functions are called in a `\|\| status=1` context, so errexit is disabled inside them. If the crate is renamed or moved, the lint prints `LINT OK` without checking anything. Fix direction: check `[ -d "$CORE_DIR/src" ]` and `[ -f "$CORE_DIR/Cargo.toml" ]`, and tell grep's exit code 1 apart from 2. | In the layout copy: delete `crates/emberkv-core/Cargo.toml` and the lint prints `LINT OK` with exit 0. Delete `crates/emberkv-core/src` and the lint prints `LINT OK` with exit 0 (grep prints errors to stderr only). |
| 5 | SHOULD FIX | `scripts/lint-core.sh:37` | Some files in the crate are not scanned. (a) `grep -r` does not follow symlinks inside the directory tree, so a `.rs` file or subdirectory that is a symlink is skipped even though cargo compiles it. (b) `--include='*.rs'` skips files with other extensions pulled in by `#[path = "io.inc"] mod io;` or `include!("x.inc")`. Fix direction: use `grep -R`, and scan every file under `src` (or fail when a non-`.rs` file or symlink is found there). | `ln -s ../../../outside/io.rs crates/emberkv-core/src/io.rs` (the target contains `use std::fs;`) + `mod io;` in `lib.rs`: `LINT OK`. Similarly with a directory symlink `src/sub` and `mod sub;`. Create `src/io.inc` containing `use std::fs;` + `#[path = "io.inc"] mod io;`: `LINT OK`. |
| 6 | NOTE | `scripts/lint-core.sh:37` | One NUL byte in a `.rs` file (rustc accepts NUL in comments; `cargo check` was tried and passed) makes GNU grep 3.11 treat the file as binary. The message "binary file matches" goes to stderr, stdout is empty, so the lint passes. This needs a deliberate effort to hit, but adding `-a` to grep fixes it. | `printf '// \0\nuse std::fs;\n' > crates/emberkv-core/src/bin.rs` + `mod bin;`: `LINT OK`. |
| 7 | NOTE | `scripts/lint-core.sh:17-27` | The string-based lint cannot catch aliases or extra whitespace: `use std as s; s::fs::read(..)`, `extern crate std as s;`, `use std :: fs;`. To block them, one could ban `use std as`, `extern crate`, and remove spaces around `::` before matching. Recorded here to note the limit; not counted as a defect of the work. | Append each line above to `lib.rs`: `LINT OK`. |
| 8 | NOTE | `docs/invariants.md:49`, `docs/stages/stage-0.md` (T-0.3, Contract) | This is a gap in the spec, not in the code. R4 forbids "I/O, clocks, random numbers, threads", while the INV-14 list and the Contract list are narrower: they do not include `std::io`, `std::env`, `std::process`, `println!`/`eprintln!`, `std::hash::RandomState`/`hash_map::RandomState` (which take a random seed from the OS), or `std::sync`. The Contract also scans only `src`, so `build.rs` and code it generates into `OUT_DIR` and then `include!`s are not scanned. Extending it requires a spec change or a `D-n`; the author does not need to change anything. | `use std::io::Write;` or `use std::hash::RandomState;` in `lib.rs`: `LINT OK`. |

## What was checked

- Read `AGENTS.md`, the T-0.3 spec and the section "Stage 0 exception" in `docs/stages/stage-0.md`, INV-14 in `docs/invariants.md`, section 5 of `process/PROCESS.md`, and P3 of `process/PROMPTS.md`.
- `git show 87c09a4`: the commit only touches `scripts/lint-core.sh` (a new file, with execute permission) and the T-0.3 line in `docs/STATE.md` (`REVIEW`). Both are in scope. The message has the correct R7 prefix.
- Reran the three Acceptance commands (see "Gates rerun"). Restored `lib.rs` from the backup, and `git status` is clean.
- Contract points that pass:
  - `set -euo pipefail` on line 10, the first command after the shebang and comments.
  - Runs correctly from `crates/emberkv-core/src` and from `/` (called by absolute path), thanks to `BASH_SOURCE`.
  - Lines starting with `//` are skipped (including `//!`, `///`, and indented ones). Code after `/* */` on the same line is still caught.
  - A standalone `unsafe` word is caught. `#![forbid(unsafe_code)]` and `#[allow(unsafe_code)]` are not counted.
  - The standard forms `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, `[target.….dependencies]`, `[dev-dependencies.rand]`, `[dependencies."rand"]` are all checked correctly.
  - `--self-test` uses `mktemp -d`, respects `TMPDIR`, puts each forbidden string and `unsafe` in its own file, confirms that the scan fails, has a clean case and a manifest case, and cleans up the temp dir (counted before and after, including when `TMPDIR` is set).
  - The last line is `LINT OK` / `LINT SELF-TEST OK`. On failure it prints `LINT FAILED` to stderr and exits 1. An unknown argument exits 2.
- Tried to break it with real inputs in a copy of the repo layout in a temp dir: 34 cases, results in the table above. The manifests that got past the lint were confirmed with `cargo metadata --no-deps --offline`: cargo sees `rand` as a real dependency. The NUL byte was confirmed with `cargo check`.
- Checked whether the acceptance criteria are really tested. All three Acceptance commands really run and give the right results. However, `--self-test` only tries forbidden strings written contiguously inside a string literal, and manifests in standard form, so it does not detect findings 1 and 2.

## Re-review 2

- **Commit:** `722abd2` (`T-0.3: fix review: catch grouped imports, read deps from cargo metadata`)
- **Gates rerun:** All three Acceptance steps pass under the Stage 0 exception. (1) `scripts/lint-core.sh` on the worktree prints `LINT OK`, exit 0. (2) `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0. (3) On a copy in `/tmp`, adding `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs` makes the lint print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.
- **Verdict:** BLOCK

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `scripts/lint-core.sh:38–45` | Grouped imports with nested branches or a `*` still allow use of the items INV-14 forbids. | Add each case to `lib.rs`: `use std::{fs::{read}};` then call `read(".")`, or `use std::{time::*};` then call `UNIX_EPOCH.elapsed()`. Both cases pass `cargo check --offline -p emberkv-core` and print `LINT OK`. |
| 2 | BLOCKER | `scripts/lint-core.sh:32`, `:38–45`, `:69` | Group aliases, raw identifiers and comments between tokens still let `std::fs` use slip through. | Try separately `use std::{self as s};` then call `s::fs::read(".")`, `use std::r#fs;`, or `use std::/* module */fs;`. All three pass Cargo and the lint. |
| 3 | BLOCKER | `scripts/lint-core.sh:34–35`, `:66–75` | Splitting a line in `#[path]` or `include!` brings forbidden code from outside `src` into the crate. | Create `outside/moved.rs` at the root of the copy, containing `pub fn probe() { let _ = std::fs::read("."); }`. In `lib.rs`, write `include` on one line and `!("../../../outside/moved.rs");` on the next line. Both Cargo and the lint pass. Placing `#[` on one line and then `path = "../../../outside/moved.rs"] mod moved;` on the next also gives the same result. |
| 4 | BLOCKER | `scripts/lint-core.sh:27–28` | The Contract requires failing when `HashMap` or `HashSet` appears. The new regex only catches these two strings when they stand alone. | Add `pub type CoreHashMapWrapper = u32;` or `pub type CoreHashSetWrapper = u32;` to `lib.rs`. The lint prints `LINT OK` in both cases. |
| 5 | BLOCKER | `scripts/lint-core.sh:109–114` | The check only compares the package name and the last part of the path, so it accepts a package with the same name outside the workspace. | Create package `emberkv-buf` version `0.2.0` at `shadow/emberkv-buf` next to the repo copy, and change the dependency path to `../../../shadow/emberkv-buf`. The lint prints `LINT OK`, and `cargo check --offline -p emberkv-core` uses the package outside the workspace. |
| 6 | SHOULD FIX | `scripts/lint-core.sh:50–55`, `:67–69`, `:258` | Source-read errors are printed, but the scan's exit code is ignored. | Create `src/unreadable.rs` containing `unsafe fn probe() {}`, then set permissions to `000`. Run as an account without read permission: grep reports `Permission denied` and exit code 2, while the lint prints `LINT OK` and exits 0. A symlink pointing to a missing file gives a similar result. |
| 7 | SHOULD FIX | `scripts/lint-core.sh:29`, `:35`, `:45` | The new patterns also block valid core code. | Add separately `pub const EXAMPLE: &str = "include!";`, `pub type Instant = u64;`, or `use std::fmt::*;` to `lib.rs`. All three pass Cargo and are rejected by the lint. |
| 8 | SHOULD FIX | `scripts/lint-core.sh:90–99` | The script mixes `cargo metadata`'s stderr into the JSON, so a Cargo warning can make the lint fail even when the manifest is valid. | Create two empty files `.cargo/config` and `.cargo/config.toml` in `crates/emberkv-core` on the copy. Run the lint from the crate directory. Cargo exits 0 and prints valid JSON on stdout, but the warning on stderr makes the lint report `JSONDecodeError` and exit 1. |

### What was checked

- Used `git show` to check the single fix commit in the range `d65b12e..HEAD`. All test inputs were put in `/tmp`, and the worktree was clean after the check.
- Reran exactly the cases of the five BLOCKER and SHOULD FIX findings from round 1. All six old import cases, five TOML forms, two package-rename cases, two missing-input cases, file and directory symlinks, and the `#[path]` case pointing to `.inc` fail as required. The `include!` case pointing to `.inc` and the NUL byte case from round 1 also fail.
- Confirmed `set -euo pipefail` is the first command after the comments. The lint runs from the root directory, from `crates/emberkv-core/src`, and from `/` when called by absolute path. Lines `//`, `//!` and `///` are skipped. A standalone `unsafe` word is blocked, and `#![forbid(unsafe_code)]` passes.
- Checked normal, dev, build and per-target dependencies with `cargo metadata`. Checked that `--self-test` creates its own test files in the temp directory set by `TMPDIR` and cleans up after the run. Both modes print the correct last line according to the Contract.
- A variable named `fs` or `fs_count`, and `use std::{fmt, cmp};`, pass both the lint and Cargo. The false positives and misses that were confirmed are in the table.

### Not checked

No item in the assigned review scope is still waiting to be checked.## Re-review 3

- **Commit:** `c0cf14d` (`T-0.3: fix review: token-based scan of use trees and std paths`), the only commit in `a978975..HEAD`.
- **Gates rerun:** All three Acceptance steps pass under the Stage 0 exception. `scripts/lint-core.sh` prints `LINT OK`, exit 0. `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0. On a copy in `/tmp`, adding `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs` makes the lint print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.
- **Verdict:** BLOCK

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [scripts/lint-core.sh:246](scripts/lint-core.sh:246) | `cfg_attr` can set `path` to compile a module outside the `src` tree that the lint does not scan. | Create `crates/emberkv-core/platform.rs` containing `pub fn probe() { let _ = std::fs::read("."); }`. Add `#[cfg_attr(unix, path = "../platform.rs")] mod platform;` and `pub use platform::probe;` to `lib.rs`. On Unix, Cargo passes and the lint prints `LINT OK`. |
| 2 | BLOCKER | [scripts/lint-core.sh:255](scripts/lint-core.sh:255) | After `return`, the detection treats `::std` as a continuation of the previous token and skips the absolute path. | Add `pub fn probe() -> bool { return ::std::time::UNIX_EPOCH.elapsed().is_ok(); }` to `lib.rs`. The case `return ::std::r#fs::metadata(".").is_ok();` in the same function body also gets through. Both cases pass Cargo and the lint prints `LINT OK`. |
| 3 | BLOCKER | [scripts/lint-core.sh:217](scripts/lint-core.sh:217) | Re-exporting `std` under its own name allows access to forbidden items through `crate::std`. The check skips `use` trees whose first segment is `crate`. | Add `pub use std;`, `use crate::std::time::{Duration, Instant};` and `pub fn probe() -> Duration { Instant::now().elapsed() }` to `lib.rs`. Cargo passes and the lint prints `LINT OK`. |
| 4 | SHOULD FIX | [scripts/lint-core.sh:185](scripts/lint-core.sh:185) | The loop that reads `use` groups can run forever when it meets a token that `tree()` returns without consuming. The raw identifier `r#use` is also taken as the `use` keyword. | Add `pub struct r#use { pub size: usize }` to `lib.rs`. Cargo passes, but the lint keeps running after 2 seconds and is stopped by the timeout. A valid macro containing `use std::{$name};` gives the same result when called with `fmt`. |
| 5 | SHOULD FIX | [scripts/lint-core.sh:52](scripts/lint-core.sh:52) | The token pass forbids `std::time::Duration`, a type for time spans that the core can use without reading the clock. | Add `use std::time::Duration;` and `pub const TICK: Duration = Duration::from_millis(1);`. Cargo passes, and the lint reports `path through std::time` and exits 1. |
| 6 | SHOULD FIX | [scripts/lint-core.sh:50](scripts/lint-core.sh:50) | The regex uses ASCII boundaries, so it reports a standalone `unsafe` inside a valid Unicode identifier. | Add `pub fn probe() -> usize { let unsafeé = 1; unsafeé }`. Cargo passes, and the lint reports `forbidden string unsafe` and exits 1. |
| 7 | NOTE | [scripts/lint-core.sh:236](scripts/lint-core.sh:236) | A macro that deliberately builds a path from its arguments can create a call that the text scan does not see. | Define `macro_rules! io_path { ($lib:ident, $module:ident) => { $lib::$module::read(".").is_ok() }; }`, then call `io_path!(std, fs)` in a function returning `bool`. Cargo passes and the lint prints `LINT OK`. |

### What was checked

- Used `git show` to check `c0cf14d`. Reran exactly the BLOCKER and SHOULD FIX cases of the two earlier reports. All old reproduction cases give the expected results, including grouped imports and glob, raw identifiers, `#[path]` and `include!` split across lines, TOML with comments or quoted keys and dotted keys, renamed packages or same-name packages outside the workspace, missing inputs, symlinks and unreadable files. The three old false positives all pass. Warnings from Cargo no longer break the JSON.
- Confirmed `set -euo pipefail` is the first command after the comments. The lint runs from the repo root, from `crates/emberkv-core/src`, and from `/` by absolute path. Manifests were checked for normal, dev, build and per-target dependencies.
- Lines starting with `//`, including indented lines and doc comments, are skipped. A standalone `unsafe` is caught. `#![forbid(unsafe_code)]`, the variable `fs` and `fs_count`, the string `"include!"`, and `use std::{fmt, cmp};` all pass. Forbidden strings in a literal or a block comment are still caught, as the Contract requires.
- Confirmed that self-test creates a separate file for each forbidden pattern under `TMPDIR`, cleans up after running, and prints the correct last line. The new Rust cases in the table were checked with `cargo check --offline -p emberkv-core`. All test changes were in `/tmp`. `git status` of the worktree is clean.

### Not checked

All three Acceptance steps and the reproduction cases assigned were checked. The survey of generated code tried only one `macro_rules!` case.## Re-review 4

- **Commit:** `6393b5d` (`T-0.3: fix review: stricter std, attribute and use-tree rules`). The range `c0cf14d..HEAD` also includes `d2d1baf`, the commit that records the round 3 report.
- **Gates rerun:** All three Acceptance steps pass under the Stage 0 exception. `scripts/lint-core.sh` prints `LINT OK`, exit 0. `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0. On a copy in `/tmp`, adding `use std::collections::HashMap;` to `lib.rs` makes the lint print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.
- **Verdict:** **BLOCK**

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [scripts/lint-core.sh:279](scripts/lint-core.sh:279) | Ordinary `Path` APIs let a method call on `std::fs::DirEntry` and `std::time::SystemTime` be inferred by type. The core can read directories, metadata and the system clock while the lint still reports a pass. | Add a function that takes `path: &std::path::Path`. In the body, write `let entry = path.read_dir().unwrap().next().unwrap().unwrap();`, then return `entry.metadata().unwrap().modified().unwrap().elapsed().is_ok()`. Cargo passes and the lint prints `LINT OK`. |
| 2 | BLOCKER | [scripts/lint-core.sh:127](scripts/lint-core.sh:127) | The token splitter misses the `\xNN` escape in a `char` literal. With two literals written next to each other with a comma, it reads the `"` of the second literal as the start of a string and skips the `use` on the next line. | Add `pub const CONTROLS: [char; 2] = ['\x1b','"'];`, next line `use std::{fs};`, then `pub fn probe(path: &str) -> bool { fs::metadata(path).is_ok() }`. Cargo passes, and the lint prints `LINT OK`. Adding a space after the comma makes the lint catch the import. |
| 3 | SHOULD FIX | [scripts/lint-core.sh:279](scripts/lint-core.sh:279) | The direct path check rejects a group import that contains only `Duration`, even though `Duration` is allowed and the `use` tree already recognizes this type. | Add `use std::time::{Duration};` or `use std::time::{Duration as Tick};`. Both pass Cargo, but the lint reports `path through std::time` and exits 1. |
| 4 | SHOULD FIX | [scripts/lint-core.sh:55](scripts/lint-core.sh:55), [scripts/lint-core.sh:65](scripts/lint-core.sh:65) | The `unsafeé` case from round 3 passed. Both passes still wrongly take a standalone `unsafe` when the valid identifier uses a Unicode combining mark. | Add `pub fn probe() -> usize { let unsafé = 1; unsafé }`, with U+0301 right after the letter `e` in both places. Cargo passes, and the lint exits 1 and reports the error in both passes. |
| 5 | SHOULD FIX | [scripts/lint-core.sh:272](scripts/lint-core.sh:272) | The `path` check inside an attribute also rejects a valid configuration flag named `path`. | Add `#[cfg(path)] pub fn probe() {}`. Cargo passes, and the lint reports `` `path` inside an attribute `` and exits 1. |
| 6 | NOTE | [scripts/lint-core.sh:97](scripts/lint-core.sh:97) | Rust accepts U+200E and U+200F as whitespace between tokens. The token splitter misses paths when one of these invisible directional marks sits between them. | Insert U+200E or U+200F right after `::` in `use std::fs;`. Both cases pass Cargo and the lint. |
| 7 | NOTE | [scripts/lint-core.sh:259](scripts/lint-core.sh:259) | `include!` through an alias or a raw identifier can still load code from outside `src`. The `macro_rules!` case that builds a path from round 3 also still gets through. | Place `platform.rs` next to the crate's `Cargo.toml`, containing `pub fn probe() { let _ = std::fs::read("."); }`. In `lib.rs`, try `use std::include as include_platform;` then `include_platform!("../platform.rs");`, or try `r#include!("../platform.rs");`. Both cases pass Cargo and the lint. |

### What was checked

- Used `git show` to check the two commits in the assigned range. Reran each BLOCKER and SHOULD FIX case from the three earlier reports. All old reproduction cases give the expected results, including grouped imports and aliases, `cfg_attr`, absolute paths after `return`, the forms of dependency declarations, same-name packages outside the workspace, broken symlinks, unreadable files and Cargo warnings.
- Checked that `set -euo pipefail` is the first command after the comments. The lint runs from the repo root, from `crates/emberkv-core/src`, and from `/` by absolute path. Lines starting with `//` are skipped. A standalone `unsafe` is caught, `#![forbid(unsafe_code)]` passes, and forbidden strings in a literal or block comment are caught as the Contract requires.
- Checked normal, dev, build and per-target dependencies. Observed that self-test creates nine separate files for the nine forbidden patterns under `TMPDIR`, cleans up the temp dir, and prints the correct last line.
- The variable `fs`, `fs_count`, the string `"include!"` and `use std::{fmt, cmp};` all pass. The path `std :: fs` that points to a self-named module `std` is rejected, by the coordinator's decision. All test edits were in `/tmp`. `git status --porcelain=v1` of the worktree is empty.

### Not checked

All three Acceptance steps and the assigned reproduction cases were checked. The survey of generated code is limited to `macro_rules!` and `include!`.## Re-review 5

- **Commit:** `3b8ca67` (`T-0.3: fix review: forbid std path/env/process/os, fix char escapes`). The range `6393b5d..HEAD` also includes `97fa663` (D-21) and `d00d455` (the round 4 report).
- **Gates rerun:** All three Acceptance steps pass under the Stage 0 exception. `scripts/lint-core.sh` prints `LINT OK`, exit 0. `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0. On a copy in `/tmp`, adding `use std::collections::HashMap;` to `lib.rs` makes the lint print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.
- **Verdict:** **BLOCK**

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | **BLOCKER** | `scripts/lint-core.sh:263–268, :297` | The lint takes `use<>` in an `impl Trait` return type for an import statement. The path pass skips the tokens from there to the first `;` or the end of the file, so the path `std::time` written directly in a function body gets through. | Add `pub fn probe() -> impl std::fmt::Debug + use<> { std::time::UNIX_EPOCH.elapsed() }` to `lib.rs`. `cargo check --offline -p emberkv-core` passes and the lint prints `LINT OK`. If you only remove `+ use<>`, Cargo still passes, and the lint reports `path through std::time` and exits 1. |
| 2 | SHOULD FIX | `scripts/lint-core.sh:251–252` | The `include!` import check also blocks a plain function named `include`. | Add `mod local { pub fn include() -> bool { true } } use local::include; pub fn probe() -> bool { include() }`. Cargo passes, and the lint reports `use of an include macro` and exits 1. |
| 3 | SHOULD FIX | `scripts/lint-core.sh:58` | The U+0301 combining-mark case from round 4 passed. The string pass still wrongly reports a standalone `unsafe` for a valid combining mark outside the listed ranges, such as U+093F. | Add `pub fn probe() -> usize { let unsafeि = 1; unsafeि }`. Cargo passes, and the lint reports `forbidden string unsafe` and exits 1. |
| 4 | NOTE | `scripts/lint-core.sh:26–28` | The `macro_rules!` case that builds a path from round 3 still gets through. This falls under the limit recorded in D-21. | Rerun `io_path!(std, fs)` with a macro that joins its two arguments into a path calling `read(".")`. Cargo passes and the lint prints `LINT OK`. |

### What was checked

- Read INV-14, D-21 and the three commits in the range with `git show`. Reran each BLOCKER and SHOULD FIX case from rounds 1 to 4. All old cases give the expected results, including nested imports and aliases, loading code from outside `src`, dependency declarations in TOML, same-name fake packages, missing or unreadable inputs, broken symlinks and Cargo warnings.
- Confirmed separately both BLOCKER cases from round 4. The call chain through `std::path::Path` and the `'\x1b'` literal right next to `'"'` are both blocked. A group import containing only `Duration`, an identifier with U+0301, and `#[cfg(path)]` all pass.
- Checked that `set -euo pipefail` is the first command after the comments. The script runs from the repo root, from `crates/emberkv-core/src`, and from `/` by absolute path. Lines starting with `//` are skipped, a standalone `unsafe` is blocked, and `#![forbid(unsafe_code)]` passes. Forbidden strings in a literal or block comment are still blocked, as the Contract requires. The variable `fs`, `fs_count`, the string `"include!"`, and `use std::{fmt, cmp};` all pass.
- Checked manifests with normal, dev, build and per-target dependencies. Observed self-test create separate files for the nine forbidden patterns of the Contract under `TMPDIR`, clean up the temp dir, and print the correct last line. All test changes were in `/tmp`. The worktree was clean after the check.

### Not checked

Not yet surveyed: proc-macros and code generated by build scripts.## Re-review 6

- **Commit:** `0c59102` (`T-0.3: fix review: use declarations only at item position`). Both this commit and `a169292`, the commit that records the round 5 report, were read with `git show`.
- **Gates rerun:** All three Acceptance steps pass under the Stage 0 exception. `scripts/lint-core.sh` prints `LINT OK`, exit 0. `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0. On a copy in `/tmp`, adding `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs` makes the lint print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.
- **Verdict:** **BLOCK**. Two regressions let code use `std::fs` past both Cargo and the lint. The lint at `3b8ca67` blocks both.

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [scripts/lint-core.sh:277](scripts/lint-core.sh:277) | A UTF-8 BOM at the start of the file makes the lint skip the first `use` statement. The import tree `std::{fs}` then passes both scan passes. | Create `src/other.rs` starting with a UTF-8 BOM (`EF BB BF`), followed by `use std::{fs};` and `pub fn probe() -> bool { fs::metadata(".").is_ok() }`. Add `mod other; pub use other::probe;` to `lib.rs`. `cargo check --offline -p emberkv-core` passes and the lint prints `LINT OK`. Removing the BOM makes the lint fail. Replacing the BOM with a shebang line `#!/usr/bin/env rust-script` also reproduces the bug. |
| 2 | BLOCKER | [scripts/lint-core.sh:264](scripts/lint-core.sh:264) | Rust allows importing the built-in `include` macro under a bare name. The check only recognizes imports with a `std`, `core` or `alloc` prefix, so an alias can load a whole file from outside `src`, the way D-21 requires blocking. | Create `platform.rs` next to the crate's `Cargo.toml`, containing `pub fn probe() -> bool { std::fs::metadata(".").is_ok() }`. Add `use include as load;` and `load!("../platform.rs");` to `lib.rs`. Cargo passes and the lint prints `LINT OK`. Changing the import to `use std::include as load;` makes the lint fail. |
| 3 | NOTE | [scripts/lint-core.sh:26](scripts/lint-core.sh:26) | A macro that joins its arguments into a path still gets through, which is exactly the limit recorded in D-21. | Rerun the case `io_path!(std, fs)` from round 3, in which the macro joins two arguments to call `read(".")`. Cargo passes and the lint prints `LINT OK`. |

### What was checked

- Reran each BLOCKER and SHOULD FIX case from rounds 1 to 5. All old cases give the expected results, including nested imports and globs, `#[path]` and `include!` split across lines, `cfg_attr`, absolute paths after `return`, `char` literals, `use<>`, the plain function named `include`, and the Unicode identifiers already reported.
- Checked normal, dev, build and per-target dependencies, including the TOML forms with comments or dotted keys, renamed packages, and same-name packages outside the workspace. Missing inputs, broken symlinks and files with `000` permissions all make the lint fail. Cargo warnings still let the lint read the metadata result.
- Confirmed `set -euo pipefail` is the first command after the comments. The lint runs from the root directory, the `crates/emberkv-core/src` directory, and `/` by absolute path. Lines starting with `//` are skipped. A standalone `unsafe` word is blocked, `unsafe_code` passes, and forbidden strings in a literal or block comment are still blocked, as the Contract requires.
- Confirmed that `Duration`, the variable `fs` and `fs_count`, the string `"include!"`, and `use std::{fmt, cmp};` all pass. A self-named module `std` with the path `std :: fs` is blocked, by the coordinator's decision.
- Observed self-test create a separate file for each forbidden pattern under `TMPDIR`, print the correct last line, and clean up the temp dir. All test changes were in `/tmp`. The worktree was clean after the check.

### Not checked

Generated code from proc-macros or build scripts has not been surveyed.## Re-review 7

- **Commit:** `2a99da2` (`T-0.3: fix review: BOM, shebang and bare include imports`). Both commits in `0c59102..HEAD` were read with `git show`, including `4aff605`, which records the round 6 report.
- **Gates rerun:** All three Acceptance steps pass under the Stage 0 exception. On the worktree, `scripts/lint-core.sh` prints `LINT OK`, exit 0, and `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0. On a copy in `/tmp`, adding `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs` makes the lint print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.
- **Verdict:** **BLOCK**. Two regressions let forbidden paths written directly in Rust slip past. One way of aliasing `include!` can still load code from outside `src`.

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [scripts/lint-core.sh:152](scripts/lint-core.sh:152), [line 288](scripts/lint-core.sh:288) | The token splitter reads the raw lifetime `'r#use` as several tokens, one of which is `use`. The lint takes the rest up to the `;` as an import statement and skips the direct path check. | Add `pub fn probe<'r#use>(_x: &'r#use u8) -> bool { std::time::UNIX_EPOCH.elapsed().is_ok() }` to `lib.rs`. Cargo passes and the lint prints `LINT OK`. Changing the lifetime to `'a` makes the lint fail. The same `'r#use` case was blocked by the lint at `0c59102`. |
| 2 | BLOCKER | [scripts/lint-core.sh:363](scripts/lint-core.sh:363) | The lint mistakes a crate-level attribute with a space between `#!` and `[` for a shebang, then drops the whole line from the token pass. | Put `#! [allow(unused_imports)] use std::{fs};` on the first line of `lib.rs`, followed by `pub fn probe() -> bool { fs::metadata(".").is_ok() }`. Cargo passes and the lint prints `LINT OK`. Writing `#![` without a space, or running the lint at `0c59102`, makes the lint fail. |
| 3 | BLOCKER | [scripts/lint-core.sh:264](scripts/lint-core.sh:264) | The check misses `include!` imported through a prelude alias. D-21 requires blocking this way of loading code. | Create `platform.rs` next to the crate's `Cargo.toml`, containing `pub fn probe() -> bool { std::fs::metadata(".").is_ok() }`. In `lib.rs`, add `use std::prelude::v1 as prelude;`, `use prelude::include as load;` and `load!("../platform.rs");`. Cargo passes and the lint prints `LINT OK`. Using `use std::include as load;` makes the lint fail. |
| 4 | SHOULD FIX | [scripts/lint-core.sh:264](scripts/lint-core.sh:264) | The new rule also blocks re-exporting a plain function named `include`. | Add `pub fn include() -> bool { true }` and `pub use include as check;` to `lib.rs`. Cargo passes, the lint reports `use of an include macro`, and it exits 1. |
| 5 | SHOULD FIX | [scripts/lint-core.sh:354](scripts/lint-core.sh:354) | The string pass keeps the BOM, so it does not recognize a `//` comment at the very start of the file. | Put a UTF-8 BOM before the first line `// Example: std::fs`. Cargo passes, and the lint reports `forbidden string std::fs`. Removing the BOM makes the lint pass. |
| 6 | SHOULD FIX | [scripts/lint-core.sh:511](scripts/lint-core.sh:511) | The two new self-test cases place the BOM and the shebang after `fn g() {}`, so they do not test the branches that handle them at the start of the file. | Check the contents of the temp files when running `--self-test`. Both `case53/lib.rs` and `case54/lib.rs` begin with `fn g() {}`. |
| 7 | NOTE | [scripts/lint-core.sh:26](scripts/lint-core.sh:26) | The limits recorded in D-21 can still be reproduced. | The `io_path!(std, fs)` case from round 3, and a function that calls `std::io::stdin().read_line(buf)` through an inferred `Stdin` type, both pass Cargo and the lint. |

### What was checked

- Reran each BLOCKER and SHOULD FIX case from rounds 1 to 6. All old cases give the expected results, including a real BOM and shebang at the start of the file, the bare alias `include`, `use` trees, `char` literals, `use<>`, the Unicode cases, symlinks and files with `000` permissions.
- Checked `set -euo pipefail`, ran the lint from the root directory, from `crates/emberkv-core/src`, and from `/` by absolute path. Checked that `//` comment lines are skipped, that a standalone `unsafe` is recognized, that `unsafe_code` passes, and that forbidden strings in a literal or block comment are blocked as the Contract requires.
- Confirmed `Duration`, the variable `fs` and `fs_count`, the string `"include!"`, and `use std::{fmt, cmp};` all pass. The sequence `std :: fs` pointing to a self-named module `std` is blocked, by the coordinator's decision.
- Checked normal, dev, build and per-target dependencies, including the TOML forms already reported, renamed packages, same-name packages outside the workspace, and Cargo warnings. Confirmed self-test creates separate files for the nine forbidden patterns under `TMPDIR`, prints the correct last line, and cleans up the temp dir.
- All test edits were in `/tmp`. `git status --porcelain=v1` of the worktree is empty after the check.

### Not checked

Generated code from proc-macros or build scripts has not been surveyed.
## Re-review 8

- **Commit:** `52d9076` (`T-0.3: fix review: allowlist of pure std modules, ban the include ident`)
- **Verdict:** BLOCK (the Codex session stopped partway through, with no full report)

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `scripts/lint-core.sh` (shebang detection) | A crate-level attribute written as `#! /* comment */ [..]` is taken for a shebang, and the first line is dropped from the token pass, so `use std::{fs};` on that line gets through. | First line of `lib.rs`: `#! /* crate config */ [forbid(unsafe_code)] use std::{fs};`, then a function calling `fs::read_to_string`. Cargo passes and the lint prints `LINT OK`. Removing the comment makes the lint fail. |

### Coordinator's note

The Codex (GPT) session stopped with the provider's security filter error ("flagged for possible cybersecurity risk") after it had recorded the case above in the log `~/code/gpt-logs/review-T-0.3/review-8.log`. The table above was copied from that log. Later reviews of T-0.3 were done by a fresh-context Claude subagent.
## Re-review 9

- **Commit:** `d0cd0a5` (`T-0.3: fix review: skip comments after #! when telling a shebang`). The range `52d9076..HEAD` has two commits: `dd87080` (the round 8 report) and `d0cd0a5`. Both were read with `git show`. `d0cd0a5` only touches `scripts/lint-core.sh` (adds the function `after_trivia` and two self-test cases) and the T-0.3 line in `docs/STATE.md`. Both files are in scope. The commit prefix follows R7.
- **Gates rerun:** Under the Stage 0 exception, only the three Acceptance commands were run, and all three pass. (1) `scripts/lint-core.sh` on the worktree prints `LINT OK`, exit 0. Run from `crates/emberkv-core/src` and from `/` by absolute path, it also prints `LINT OK`. (2) `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0, and runs for about 2.2 seconds. (3) On a copy in `/tmp/r9`, adding `use std::collections::HashMap;` to the end of `crates/emberkv-core/src/lib.rs` makes the lint report `lib.rs:8: forbidden string HashMap`, print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0. After the check, `git status --porcelain=v1` of the worktree is empty.
- **Verdict:** **BLOCK**. The only finding of round 8 has been fixed, including its variants. All BLOCKER and SHOULD FIX findings from rounds 1 to 8 are still correct as fixed. The lint does not give false positives on the real core code of the later branches. The reason for BLOCK is one remaining gap: the print macros of the std prelude (`println!`, `eprintln!`, `print!`, `eprint!`, `dbg!`) perform I/O without writing any std path. Cargo, clippy and the lint all pass them. Under the criteria for round 9, this gap does not fall in group (a) or (b) of D-21 (see finding 1). If the coordinator puts these macros in the "including through macros" part that D-21 assigns to review by eye, finding 1 drops to NOTE and this round passes.

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | `scripts/lint-core.sh:298-340` (`scan_tokens`), `:29-31` | The lint lets I/O to stdout/stderr through the macros of the std prelude: `println!`, `print!`, `eprintln!`, `eprint!`, `dbg!`. This is the most ordinary way to write Rust, and a core writer is most likely to use it by accident (debug printing). No `std::` path is written, so there is nothing for the allowlist to check. This gap is not in group (a) of D-21: there is no type inference on a value of a std type. It is not in group (b) either: the author does not build tokens, and the std macro expands itself to `$crate::io::_print`. Under the coordinator's decision (3), a path inside a macro is allowed through only when its name is on the allowlist or is built from separate arguments. `io` falls in neither case. The lint has blocked `std::println!` (`std::println is not in the allowlist`) and `std::io::stdin()`; only the bare form gets through. clippy does not catch it either, because `print_stdout` and `dbg_macro` belong to the restriction group, which is not in `clippy::all`. Round 1 noted `println!`/`eprintln!` at level NOTE #8, as a gap in the spec before D-21. The cheap fix, like the one already used for `include`: in the token pass, fail when the identifiers `print`, `println`, `eprint`, `eprintln` or `dbg` appear directly before `!`. Add these cases to `--self-test`. | Add to the end of `lib.rs` of the copy (keep `#![forbid(unsafe_code)]`): `pub fn step(x: u32) -> u32 { println!("step {x}"); eprintln!("debug {x}"); dbg!(x) + 1 }`. `cargo check --offline -p emberkv-core` passes, `cargo build` passes, `cargo clippy --offline -p emberkv-core -- -D warnings` passes (exit 0), and the lint prints `LINT OK`, exit 0. Placing `eprintln!` or `dbg!` in `src/sub/mod.rs` gives the same result. Writing `std::println!(..)` makes the lint fail. |
| 2 | NOTE | `scripts/lint-core.sh:52-62`, `:391-392`, `:298-340` | `HashMap`, `HashSet` and `RandomState` are checked only by the string pass. The token pass lets `std::collections::…` through, because `collections` is on the allowlist. The string pass skips every line that begins with `//`, even when that line is actually inside a multi-line string or a block comment, and real code comes right after the closing delimiter. A writer must do this on purpose, and `cargo fmt` moves the item to a new line, so the lint catches it again (tried with `rustfmt`). So this is recorded only as NOTE. The one-line fix: the token pass should also fail when it meets the identifiers `HashMap`, `HashSet` and `RandomState`. | `lib.rs`: line 1 `pub const S: &str = "`, line 2 `//"; pub type M = std::collections::HashSet<u8>;`. Cargo passes, and the lint prints `LINT OK`. Similarly: line 1 `/* multi-line note`, line 2 `// */ pub type R = std::collections::hash_map::RandomState;`. Cargo passes, and the lint prints `LINT OK`. |
| 3 | NOTE | `scripts/lint-core.sh:413-457`, `:717` | The lint scans only `src` (exactly the Contract's wording), but the manifest can move the library root outside `src`. The manifest check looks only at dependencies. The script already blocks `#[path]` because it pulls in code the scan cannot see. `[lib] path` and `build.rs` are the same kind of case, but at the manifest level. This needs a deliberate effort to hit, similar to the build-script group that the prompt puts under NOTE. A cheap fix is available: `cargo metadata` already returns `targets[].src_path`, so it only needs to require every target except `custom-build` to be under `src`. | In the copy: create `crates/emberkv-core/lib/core.rs` containing `#![forbid(unsafe_code)]` and `pub fn p() -> bool { std::fs::metadata(".").is_ok() }`, then add `[lib]` + `path = "lib/core.rs"` to `crates/emberkv-core/Cargo.toml`. Cargo passes, and the lint prints `LINT OK`. A `build.rs` next to `Cargo.toml` that calls `std::fs::read_dir` also passes both. |
| 4 | NOTE | `scripts/lint-core.sh:19` | The header comment says `core::` is not restricted because "they hold no I/O". That is true for I/O, but `core::arch` has instructions that read a timer and generate hardware random numbers. On toolchain 1.101, `_rdtsc` is still `unsafe`. `_rdrand64_step` alone can be called without `unsafe` inside a `#[target_feature(enable = "rdrand")]` function. Calling that function from ordinary code needs `unsafe`, unless the whole crate is built with the target-feature flag, which would be deliberate. Suggestion: also block `core::arch` to be safe. | `#[target_feature(enable = "rdrand")] fn r() -> u64 { let mut x = 0; core::arch::x86_64::_rdrand64_step(&mut x); x }`: Cargo passes, lint passes. Adding `pub fn call() -> u64 { r() }` makes Cargo report E0133. `core::arch::global_asm!` is blocked by `#![forbid(unsafe_code)]`. |
| 5 | NOTE | `scripts/lint-core.sh:29-31` | Some other forms close to R4 are not caught by the lint. They are not in the INV-14 list and are left to review by eye: `thread_local!` (hidden state per thread), `env!`/`option_env!` (reads environment variables at compile time), `&x as *const u8 as usize` (a value that depends on ASLR; if used as a sort key, determinism is lost). The D-21 limits can still be reproduced: for example `macro_rules! call { ($m:ident) => { std::$m::read(".").is_ok() }; }` called with `call!(fs)`. | Add each line below separately to `lib.rs`; each passes Cargo and the lint: `thread_local! { static C: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }` · `pub const H: &str = env!("HOME");` · `pub fn seed() -> usize { let x = 0u8; &x as *const u8 as usize }` · the `call!(fs)` macro above. |
| 6 | NOTE | `scripts/lint-core.sh:61`, `:79-85`, `:306` | The remaining false positives all fall in accepted categories. (a) `rand::` matches a substring exactly as the Contract wording says, so a core module named `operand`, `brand`… is rejected. (b) `std::hash::Hash`, `std::ptr::NonNull`, `std::sync::Arc`, `std::alloc::Layout` are rejected under decision (1); `core::hash::Hash` passes, so `impl Hash` can still be written. (c) The field `include` and the string `"unsafe"` are rejected under decision (2) and under the Contract. No fix is needed. Recorded so the core writer knows in advance. | `pub mod operand { pub struct Kind; } pub fn p() -> operand::Kind { operand::Kind }`: Cargo passes, the lint reports `forbidden string rand::`. `use std::hash::{Hash, Hasher};`: the lint reports `std::hash is not in the allowlist`. |

### What was checked

- Read `AGENTS.md`, the T-0.3 spec and the section "Stage 0 exception" in `docs/stages/stage-0.md`, INV-14, D-21 (the version updated to an allowlist), `process/TEMPLATES.md`, and the reports of rounds 1 to 8.
- **The round 8 finding has been fixed.** `#! /* crate config */ [forbid(unsafe_code)] use std::{fs};` is blocked. The variants are also blocked: a line comment `#! // …` followed by `[` on the next line, a nested comment `/* a /* b */ c */`, several comments in a row, a BOM at the start, and U+200E between `#!` and `[`. A real shebang (`#!/usr/bin/env rust-script`) still has exactly one line dropped, and the `use` on line 2 is caught. The only deviation from rustc goes in the safe direction: rustc treats a doc comment or NBSP after `#!` as a token, so it drops the line as a shebang, while the lint still scans that line.
- **Reran the BLOCKER and SHOULD FIX cases from rounds 1 to 7 on the real layout** (copy `/tmp/r9`), checking each case with `cargo check --offline -p emberkv-core`. The following all fail, as expected:
  - grouped imports, multi-line, nested, globs; `std::{self as s}`; `r#fs`; comments between tokens;
  - `include` and `#[path]` split across lines; `cfg_attr(.., path = ..)`; `return ::std::…`; `pub use std` together with `crate::std::…`;
  - `Path::read_dir`; `'\x1b','"'`; U+200E; `include` aliases (through `std::`, bare name, `r#include`, `std::prelude::v1`); `use<>`; `'r#use`; `#! [`.
  - The cases that were reported as false positives all pass: `Duration` (direct, in a group, with an alias), `unsafé` with U+0301, `unsafeि`, `#[cfg(path)]`, `struct r#use`, and a BOM before `//`.
  - The manifest and input cases all fail: `[dependencies] # …`, `[target.'cfg(unix)'.dev-dependencies]`, `[build-dependencies]`, `package =` renames, a fake `emberkv-buf` package outside the workspace, missing `Cargo.toml`, missing `src`, a file with `000` permissions, a broken symlink, a file with NUL, a `.inc` file, and file and directory symlinks. Two empty `.cargo/config` files no longer break the JSON: the lint prints `LINT OK`. An unknown argument gives exit 2.
- **Tried to break the new version** (about 60 Rust cases):
  - The following `use` forms are all caught: `use {std::fs}`, `use {std::{fs}}`, `use std::{{fs}}`, `use ::{std::{fs}}`, `use std::time::{{Instant}}`, `std::time::{self as t}`, `std::{fs::{self}}`, `std::{collections::BTreeMap, *}`, and `use std::{fs}` generated by `macro_rules!`.
  - Other path positions are also caught: `<std::time::Instant>::now()`, `Vec<std::time::Instant>`, `where T: Into<std::time::SystemTime>`.
  - The token splitter is not fooled by the literals `c"…"`, `br##"…"##`, `'\u{1F600}'`, `b'\''`, `'\\'`, a string broken across lines with `\`, the label `'outer`, a lifetime right before a char literal, and the number `1.max(2)`.
  - The cases that get through are recorded in findings 1 to 5.
- **False positives:** a 124-line core file passes both Cargo and the lint. The file uses most modules on the allowlist: `any`, `borrow`, `cell`, `cmp`, `collections` (including `btree_map::{self, Entry}` and `self as coll`), `convert`, `error`, `fmt` (including `Write as _`), `hint`, `iter`, `marker`, `mem`, `num`, `ops`, `rc`, `str`, `string`, `vec`, `boxed`/`option`/`result` in one group, `time::Duration as Dur`, `f64::consts`, `ascii`, `array`, `slice`, `char`, `core::hash`, `core::sync::atomic`. It also has a self-named module `fs` and `time`, a variable `fs`, `fsync_count`, `operand`, strings containing `include!` and `use std::{fs}`, `include_str!`/`include_bytes!`, an enum variant `Instant`, `#[cfg(test)]`. `use std::{fmt, cmp};` also passes.
- **Real core code of the later branches:** copied the current lint into the `git archive` of `task/T-1.9`, `T-2.4` (7,988 core lines), `T-2.5`, `T-2.7`, `T-2.8`, `T-2.9`. All six copies print `LINT OK`. The T-2.4 core only uses `std::collections::BTreeMap`, `std::fmt`, `std::rc::Rc`, `core::mem`, `core::array`. The T-2.4 `emberkv-buf` and `emberkv-hash` do no I/O and do not re-export `HashMap`.
- **Contract:**
  - `set -euo pipefail` on line 35, the first command after the comments. The script runs from any directory.
  - Lines starting with `//` are skipped. A standalone `unsafe` is caught, and `unsafe_code` passes.
  - Manifests are checked for normal, dev, build and per-target dependencies.
  - `--self-test` creates its directory with `mktemp -d` under `TMPDIR` (tried with `TMPDIR=/tmp/r9tmpdir`), puts each forbidden string in its own file, and cleans up after the run (0 items left).
  - The last line is `LINT OK` / `LINT SELF-TEST OK`.
- All tests were in `/tmp`. Nothing in the worktree was changed.

### Not checked

- Proc-macros not tried: every dependency outside `emberkv-buf`/`emberkv-hash` is blocked by the manifest check, so no case could be built in the core. The `#[macro_export]` macros of `emberkv-buf`/`emberkv-hash` doing I/O for the core were not tried; that belongs to the review of those crates.
- Ran only on WSL Ubuntu 24.04 with GNU coreutils (`timeout`, `mktemp`) and the machine's Python 3. Not tried on macOS/BSD.
- If self-test is interrupted partway (SIGINT/SIGPIPE), it leaves the temp dir behind, because the `RETURN` trap does not run. The Contract does not require this, so it is only recorded.

_Round 9 review done by a fresh-context Claude subagent (the Codex security filter blocked reviews of the lint)._
## Re-review 10

- **Commit:** `2dcb8b9` (`T-0.3: fix review: print macros, hashed identifiers, core::arch, lib root and build script`). The range `98ae308..HEAD` has only this commit, read with `git show`. The commit touches two files: `scripts/lint-core.sh` (+37/−2) and the T-0.3 line in `docs/STATE.md` (moved to REVIEW). Both are in scope. The commit prefix follows R7.
- **Gates rerun:** Under the Stage 0 exception, only the three Acceptance commands were run. All three pass.
  1. `scripts/lint-core.sh` on the worktree prints `LINT OK`, exit 0. Run from `/`, from `crates/emberkv-core/src`, and through a symlink path to the repo, it also prints `LINT OK`.
  2. `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`, exit 0, and runs for about 5.3 seconds.
  3. On a copy `/tmp/r10`: adding `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs` makes the lint report `lib.rs:8: forbidden string HashMap` and `lib.rs:8: identifier HashMap`, print `LINT FAILED`, exit 1. Removing that line makes the lint print `LINT OK`, exit 0.

  After the check, `git status --porcelain=v1` of the worktree is empty.
- **Verdict:** **PASS**. The only BLOCKER finding of round 9 (the prelude print macros) has been fixed, including its variants. NOTE 2–4 of round 9 have been handled. No regression is seen on the old BLOCKER and SHOULD FIX cases. The lint prints `LINT OK` on the real core code of six branches. No ordinary Rust form outside groups (a) and (b) of D-21 gets past the lint. The strongest new finding is only SHOULD FIX: a false positive when a variable or field named `print` or `dbg` comes before `!=` (finding 1).

### Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | `scripts/lint-core.sh:315-316`, `:196-199` (token splitter) | The new print-macro check has false positives on valid core code. The cause: the token splitter cuts `!=` into two punctuation tokens `!` and `=`. So an identifier `print`, `println`, `eprint`, `eprintln` or `dbg` right before `!=` is reported as `print! writes to stdout/stderr`. A struct field or bool variable named `print` or `dbg` is ordinary Rust, though not common. The error message also points at the wrong place, so a core writer finds it hard to see why they are blocked. Cheap fix: report only when the token after `!` is `(`, `[` or `{`, i.e. add a check that `vals[idx+2]` is one of those three. Or the token splitter keeps `!=` as one punct. Add a `pass` case to `--self-test`. | Add to `lib.rs` of the copy: `pub struct Cfg { pub print: bool, pub dbg: u8 }` and `pub fn diff(a: &Cfg, b: &Cfg) -> bool { a.print != b.print \|\| a.dbg != b.dbg }`. `cargo check` passes. The lint reports `lib.rs:9: print! writes to stdout/stderr` and `lib.rs:9: dbg! writes to stdout/stderr`, and prints `LINT FAILED`. These two other forms also fail the same way: `pub fn f(print: u32) -> bool { print != 0 }` and `let println = x; println!=0`. The forms `!dbg` and `print == 1` pass. |
| 2 | NOTE | `scripts/lint-core.sh:319-321` | The `core::arch` check only catches it when `core`, `::` and `arch` stand next to each other. The grouped form in `use` gets past: `use core::{arch::x86_64::_rdtsc};`, `use ::core::{arch};`, `use core::{arch::x86_64 as a};`. The alias form `use core::arch as a;` is caught. The effect is still blocked elsewhere. Calling `_rdtsc()` from an ordinary function gives E0133 (it needs `unsafe`, which both `#![forbid(unsafe_code)]` and the lint ban `unsafe`). `_rdrand64_step` can only be called inside a `#[target_feature(enable = "rdrand")]` function, and calling that function from ordinary code needs `unsafe`. So, as in finding 4 of round 9, this is only NOTE. To close it fully, let `core` go through the same `use`-tree analysis that `std` uses (banning the `arch` branch). | `use core::{arch::x86_64::_rdtsc}; pub fn r() -> bool { _rdtsc as usize != 0 }`: Cargo passes, lint `LINT OK`. `#[target_feature(enable = "rdrand")] fn r() -> u64 { use core::{arch::x86_64 as a}; let mut x = 0; a::_rdrand64_step(&mut x); x }`: Cargo passes, lint `LINT OK`. Adding `pub fn r2() -> u64 { _rdtsc() }` makes Cargo report E0133. |
| 3 | NOTE | `scripts/lint-core.sh:474`, `:451-457` | The errors for a library root outside `src/` and for a build script are printed under the heading `forbidden dependency of emberkv-core (…)`, even though these are not dependencies. This is only a wording issue and does not change the result. The heading could be changed to `forbidden manifest setting`. | Add a `build.rs` next to the core's `Cargo.toml`. The lint prints `forbidden dependency of emberkv-core (crates/emberkv-core/Cargo.toml):`, followed by `build script crates/emberkv-core/build.rs is not allowed`. |

NOTE 5–6 of round 9 (`thread_local!`, `env!`, pointer-to-number, path-joining macro; false positives `rand::`/`std::hash`) stay as they are under D-21. They are not recorded again as new findings.

### What was checked

- Read the spec in the round 10 prompt, the D-21 section and the coordinator's decisions restated there, INV-14, `process/TEMPLATES.md`, and the round 9 report (findings 1 to 6).
- **Finding 1 of round 9 has been fixed.** The lint catches the following cases:
  - `println!`, `eprintln!` and `dbg!` in the same function;
  - `println /* c */ ! (..)`, with a comment in between;
  - `r#println!`;
  - `::std::println!`;
  - aliases `use std::prelude::v1::println as say;` and `use std::eprintln as e;` (both fail because `std::prelude`/`std::eprintln` are not on the allowlist);
  - `use std::prelude::rust_2021::*;`;
  - a `macro_rules! log` that wraps `eprintln!`.
- **NOTE 2 of round 9:** the two reproduction cases (a multi-line string `"\n//"; …HashSet` and a block comment `/* …\n// */ …RandomState`) now fail thanks to the token pass (`identifier HashSet`, `identifier RandomState`).
- **NOTE 3 of round 9:** the lint fails on the cases `[lib] path = "lib/core.rs"`, `path = "src/../lib/core.rs"` (checked after realpath), `build.rs` auto-detected, and `build = "tools/b.rs"`. The lint passes on the cases `build = false` with a `build.rs`, library root `src/core.rs`, and integration tests in `tests/` that use `std::panic`.
- **NOTE 4 of round 9:** `core::arch::…` and `use core::arch as a` are caught. The grouped form gets through, see finding 2. `std::arch::is_x86_feature_detected!` fails because `std::arch` is not on the allowlist.
- **Self-test catches mutations:** turned off each new check in turn (print macros, `HASHED`, `core::arch`, `custom-build`, library root outside `src`). Each time, `--self-test` printed `LINT SELF-TEST FAILED`, along with the exact case that got through.
- **Regression of the old BLOCKER and SHOULD FIX cases** (each checked with `cargo check --offline -p emberkv-core`):
  - The following cases still fail: `use std::{fs}`, `std::{collections::BTreeMap, fs::{self as f}}`, `std::r#fs`, `::std::fs::…`, `std::time::{Duration, Instant}`, `SystemTime`/`UNIX_EPOCH`, `std::thread`, `std::net`, `std::env`, `std::io::stdin`, `use std;`, `use std::*;`, `extern crate std as s;`, `use std::include as load;`, `#[path = …]`, `unsafe {}`.
- **False positives:** the following cases pass both Cargo and the lint:
  - `use std::{fmt, cmp};`;
  - the group `std::{collections::{BTreeMap, VecDeque}, rc::Rc, cell::RefCell, fmt::{self, Write as _}, time::Duration as D}`;
  - `std::time::Duration` and `core::time::Duration`;
  - `use std::collections::*;`, `hash_map::DefaultHasher`, `hash_map::Entry as E`;
  - doc comment `/// Unlike HashMap …`;
  - the string `"call include!(x) or println!(y)"`;
  - variables `fs`, `fsync`;
  - module `archive` and variable named `core`;
  - `!dbg`, `print == 1` in `#[cfg(test)]`.

  Only the `print != …` case is reported wrongly, see finding 1.
- **Real core code of the branches:** copied the current lint into the `git archive` of each branch. All six branches print `LINT OK`:
  - `task/T-1.9` (`fabdace`), `T-2.8` (`0b68d64`), `T-2.9` (`95978c7`): about 1,668 core lines each;
  - `T-2.4` (`4125707`): 7,988 lines;
  - `T-2.5` (`9598e73`): 7,900 lines;
  - `T-2.2` (`e830833`): 3,801 lines. This branch **moved** the test that uses `std::panic` to `crates/emberkv-core/tests/index_panic.rs`.
- **Contract:**
  - `set -euo pipefail` on line 38. The script runs from any directory.
  - `--self-test` uses `mktemp -d` under `TMPDIR` (tried with `TMPDIR=/tmp/r10tmp`) and cleans up after the run (0 items left).
  - The last line is `LINT OK` / `LINT SELF-TEST OK`.
- All tests were in `/tmp` (deleted when done). Nothing in the worktree was changed.

### Not checked

- This round was kept short, as requested. The full set of about 60 token-splitter breaking cases from round 9 was not rerun, nor were the old manifest cases (`000` permissions, broken symlinks, NUL, `.cargo/config`). Reason: this commit does not touch the token splitter or the input reading. The manifest check only gained a `targets` loop.
- Proc-macros and the `#[macro_export]` macros of `emberkv-buf`/`emberkv-hash` were not tried (same as round 9).
- Ran only on WSL Ubuntu 24.04 with the machine's Python 3 and GNU coreutils.

_Round 10 review done by a fresh-context Claude subagent._

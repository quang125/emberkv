# Stage 0: Environment and repo skeleton

Spec status: APPROVED

## Goal

An empty Rust workspace that builds, laid out as in `architecture.md` section 3, together with the gate scripts. After this stage, every later task goes through the same set of gates.

## Scope

- In: environment, git, workspace, lint for the core, gate scripts.
- Out: any logic of the store.

## Environment check

Run each command and record the result. If a command does not pass, stop and report.

| Command | Expected |
|---|---|
| `uname -sr` | `Linux`, version 6.1 or later |
| `cat /etc/os-release` | The distribution name (Ubuntu 22.04 or later is enough; see the note on the kernel) |
| `nproc` | 4 or more |
| `grep MemTotal /proc/meminfo` | 7,500,000 kB or more |
| `df -h .` | 20 GB or more free |
| `git --version` | git is present |
| `git config user.name && git config user.email` | Both have values |
| `gcc --version` | A C compiler is present (package `build-essential`) |
| `rustup --version` | rustup is present |
| `rustc --version && cargo --version` | Rust stable is present |
| `cargo fmt --version && cargo clippy --version` | rustfmt and clippy are present |
| `cargo search xxhash-rust --limit 1` | Prints one result line (the machine can reach crates.io) |
| `cat /proc/sys/kernel/io_uring_disabled` | `0`, or the file does not exist |
| `pwd` | Not under `/mnt/` (on WSL2, the repo must be in the Linux file system) |

Notes:

- RAM: on WSL2, raise it with `memory=` in `%UserProfile%\.wslconfig`.
- Kernel: Ubuntu 22.04 installed directly on the machine needs the HWE kernel, version 6.1 or later.

If anything is missing, stop and report to the human. Install commands need `sudo`, so the human runs them; they are in `README.md`, step 1.

## Exceptions for stage 0

This stage builds the gates themselves, so some steps of the task loop (`process/PROCESS.md` section 4.2) cannot yet be applied to the first tasks.

- Stage 0 is already open in `docs/STATE.md`. There is no commit `stage-0: open`.
- The "tests" of a stage 0 task are the commands in its Acceptance. Run each command and paste the result into the task report. Step 3 of the loop (write the test first) does not apply to this stage.
- T-0.1 and T-0.2 run before the gates exist, so step 5 of the loop (run `scripts/check.sh` and `scripts/sim.sh quick`) is skipped.
- T-0.3 runs when `scripts/check.sh` and `scripts/sim.sh` do not exist yet. At step 5 it runs only the commands in its own Acceptance. The review session for T-0.3 also reruns exactly those commands and records the results in the "Gates rerun" line of the report.
- For these three tasks, rule R3 applies to the commands in the Acceptance: while any command fails, the task is not done. From T-0.4 on, the loop runs step 5 in full.
- T-0.1 has no commit of its own, because there is no git repo yet.
- The first commit of the repo has the message `docs: import handoff package`. It contains the package as is, plus `docs/reports/env.md` and the part of `docs/STATE.md` that T-0.1 wrote. The second commit is `T-0.2: …`.

## Tasks

### T-0.1 Check the environment and record it

- **Goal:** Be sure the machine qualifies, and have a record to compare against later.
- **Read first:** the section "Environment check" above.
- **Files touched:** `docs/reports/env.md`.
- **Contract:**
  - `env.md` is a table: command, result verbatim, passed or not.
  - Questions still open after prompt P0 are recorded in `docs/STATE.md`, section "Open questions".
- **Acceptance:**
  1. Every row of the environment check table has a result.
  2. No row is "not passed". If one is, the task stops here.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** none.

### T-0.2 Initialize the repo and workspace

- **Goal:** A workspace of nine empty crates, with the right names and dependencies.
- **Read first:** `architecture.md` sections 2 and 3.
- **Files touched:** `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.gitignore`, `crates/*/Cargo.toml`, `crates/*/src/lib.rs`, and `src/main.rs` of the three program crates.
- **Contract:**
  - `git init`, branch `main`. The first commit follows the section "Exceptions for stage 0": the documentation package, no code yet.
  - `Cargo.toml` at the root is a workspace with no root crate, with `resolver = "2"`.
  - `rust-toolchain.toml` pins the exact stable version that is installed (`channel = "<x.y.z>"`), with `components = ["rustfmt", "clippy"]`.
  - Library crates: `emberkv-buf`, `emberkv-hash`, `emberkv-core`, `emberkv-proto`, `emberkv-uring`, `emberkv-client`. Program crates: `emberkv-sim`, `emberkv-server`, `emberkv-bench`.
  - Every crate has `Cargo.toml` and `src/lib.rs`. The three program crates also have `src/main.rs`.
  - `emberkv-sim` has `src/lib.rs` containing all modules (`pub mod …`) and `src/main.rs` that only parses the command line and then calls into the library. `emberkv-server` and `emberkv-bench` follow the same form (a library and a thin main) so that integration tests can call them.
  - Dependencies between crates match the diagram in `architecture.md` section 3. The parts of the diagram marked "from stage 9" are not added yet. No external library is added yet.
  - `crates/emberkv-core/src/lib.rs` has `#![forbid(unsafe_code)]`. So do `crates/emberkv-server/src/lib.rs` and `crates/emberkv-server/src/main.rs`.
  - `[workspace.lints]` enables `clippy::all` at warning level; every crate inherits it.
  - `[profile.release]` has `debug = true` and `overflow-checks = true`. `[profile.dev]` has `opt-level = 1`: `cargo test` runs before every commit, and many tests in stages 1 and 2 compute CRC over hundreds of MB.
  - `.gitignore` has `target/`, `*.dat`, `data/`, `traces/`.
  - `Cargo.lock` is committed.
- **Acceptance:**
  1. `cargo build --workspace` passes, with no warnings.
  2. `cargo test --workspace` passes (there are no tests yet).
  3. `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass.
  4. `cargo tree -p emberkv-core` does not contain `emberkv-uring`, `emberkv-sim`, `emberkv-proto`.
  5. After the commit of this task, `git log --oneline` has exactly two lines: `docs: import handoff package`, then `T-0.2: …`.
- **Invariants:** INV-14.
- **Review:** not needed.
- **Depends on:** T-0.1.

### T-0.3 Lint for the core

- **Goal:** A machine checks rule R4, without relying on the agent's own discipline.
- **Read first:** `invariants.md` INV-14.
- **Files touched:** `scripts/lint-core.sh`.
- **Contract:**
  - The script starts with `set -euo pipefail` and runs from any directory in the repo.
  - It scans every `.rs` file under `crates/emberkv-core/src`. It fails if it finds one of these strings: `std::fs`, `std::net`, `std::thread`, `std::time::Instant`, `std::time::SystemTime`, `HashMap`, `HashSet`, `rand::`, and the word `unsafe` standing alone (the string `unsafe_code` in `#![forbid(unsafe_code)]` does not count).
  - Comment lines that start with `//` are skipped.
  - One more check: `crates/emberkv-core/Cargo.toml` depends only on `emberkv-buf` and `emberkv-hash`. The check includes `[dev-dependencies]` and `[build-dependencies]`.
  - `scripts/lint-core.sh --self-test`: for each forbidden string, it creates a temporary file in the system temporary directory, runs the scan on it, and confirms that the scan fails. It prints `LINT SELF-TEST OK`.
  - On success, the last line is: `LINT OK`.
- **Acceptance:**
  1. `scripts/lint-core.sh` prints `LINT OK` on the current repo.
  2. `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`.
  3. Temporarily add `use std::collections::HashMap;` to `crates/emberkv-core/src/lib.rs`; then `scripts/lint-core.sh`, run directly, fails; remove it and it passes.
- **Invariants:** INV-14.
- **Review:** required.
- **Depends on:** T-0.2.

### T-0.4 Gate scripts

- **Goal:** The three remaining scripts of the gate set. Together with `scripts/lint-core.sh` from T-0.3, every later task uses them as gates.
- **Read first:** `process/PROCESS.md` section 3; `sim.md` section 7.
- **Files touched:** `scripts/check.sh`, `scripts/sim.sh`, `scripts/bench.sh`, `crates/emberkv-sim/regressions.txt`, `crates/emberkv-sim/src/lib.rs`, `crates/emberkv-sim/src/main.rs`.
- **Contract:**
  - Every script starts with `set -euo pipefail` and runs from any directory in the repo.
  - `check.sh` runs in order: `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`; `scripts/lint-core.sh`. It stops at the first command that fails. On success the last line is: `CHECK OK`.
  - `sim.sh quick|full` calls `cargo run --release -p emberkv-sim -- ...`. The full contract of the script is in `sim.md` section 7. In stage 0 there is no simulator yet, so both `quick` and `full` run only `emberkv-sim --regressions`. On success the last line is: `SIM OK <total seeds run>`. The rest of the script is written by T-1.10.
  - In stage 0, `emberkv-sim` understands only `--regressions`: it reads `regressions.txt`, skips blank lines and lines that start with `#`, prints the last line `PASS <seeds read>`, and exits 0. `sim.sh` adds up the numbers on the `PASS` lines to get the number in the `SIM OK` line. The file reading is in `src/lib.rs`; `src/main.rs` only parses the command line and then calls into the library.
  - `bench.sh <name>` prints `no measurements yet` and exits with code 2. Later, each measurement adds a name; the script only prints the measured numbers and does not compare them with thresholds itself.
  - `regressions.txt` has one comment line describing the format: `<seed> <scenario> # <BUG-n or note>`.
- **Acceptance:**
  1. `scripts/check.sh` prints `CHECK OK`.
  2. Deliberately break the formatting of a file: `check.sh` exits non-zero; fix it and it passes.
  3. `scripts/sim.sh quick` prints `SIM OK 0`.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-0.3.

### T-0.5 Dry run of one pass through the process

- **Goal:** Prove that the task loop runs from start to end before there is real code.
- **Read first:** `process/PROCESS.md` sections 4.2 and 6.
- **Files touched:** `README.md`, `docs/bugs/.gitkeep`.
- **Contract:**
  - Add to `README.md` a section "Running the gates": the three commands `scripts/check.sh`, `scripts/sim.sh quick`, `scripts/sim.sh full`, each with a one-line explanation.
  - Create `docs/bugs/.gitkeep`. The directory `docs/reports/` already exists since T-0.1.
- **Acceptance:**
  1. `scripts/check.sh` and `scripts/sim.sh quick` pass.
  2. After the commit of this task, `git log --oneline` shows that each of the tasks T-0.2 to T-0.5 has exactly one commit with the prefix `T-0.x:` (review commits and post-review fix commits are not counted).
  3. After that commit, every task of stage 0 is `DONE` in `docs/STATE.md`.
- **Invariants:** none.
- **Review:** not needed.
- **Depends on:** T-0.4.

## Stage gates

- `scripts/check.sh` prints `CHECK OK`.
- `scripts/lint-core.sh --self-test` prints `LINT SELF-TEST OK`.
- `scripts/sim.sh quick` prints `SIM OK 0`.
- Review of T-0.3 is PASS.

## Risks and decisions for the human

- **Project name.** It is settled as `emberkv` (D-6). To change it again, change it right away in this stage, before T-0.2.
- **Kernel older than 6.1.** On WSL2, run `wsl --update` from PowerShell and reopen. If it is still old, stop and report.
- **Repo under `/mnt/c`.** Move it into the Linux home directory before continuing.

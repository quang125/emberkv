# emberkv: repo rules (always loaded)

This repo builds a hybrid RAM and SSD key-value store in Rust. `emberkv` is the project name (D-6).
The documents in `docs/` are the source of truth. Code follows the documents, not the other way around.
The full process is in `process/PROCESS.md`. This file keeps only what must be remembered at all times.

## Before editing any file

1. Read `docs/STATE.md` to learn the open stage and the current task.
2. Read `docs/stages/stage-N.md` of the open stage.
3. Read the document sections that the current task points to (its "Read first" section).
4. Print exactly one line `Loaded: <list of files>` and only then begin.

After the context is compacted, or when a new session starts, redo all four steps.

## Hard rules

| ID | Rule |
|---|---|
| R1 | **Provenance.** Every change must belong to a task `T-N.x` of the open stage, an open `BUG-n`, a decision `D-n` the human has approved, or a process step the human ordered (open a stage, approve a spec, close a stage, review, answer an open question, fix a spec with the human's agreement). If it belongs to none of these, stop and ask. |
| R2 | **The documents are the truth.** If code deviates from the documents, stop. Either fix the code to match, or propose a `D-n` to change the documents and wait for the human's approval. Documents and code change in the same commit. |
| R3 | **A red gate means not done.** A task is done only when `scripts/check.sh` and the simulation gate of that task both pass. Do not disable tests, do not change tests to make them pass, do not relax invariants. |
| R4 | **Pure core.** `emberkv-core` has no I/O, no clock, no random numbers, no threads, no standard `HashMap`/`HashSet`, no `unsafe`. `scripts/lint-core.sh` checks this. |
| R5 | **External libraries.** Use only libraries in the table in `docs/architecture.md` section 2. Adding one needs a `D-n`. |
| R6 | **Bugs become tests.** Every bug must have a reproducing test (a simulation seed or a unit test) before it is fixed. |
| R7 | **One task, one code commit.** A review commit and a fix commit after a review count separately. Message prefix: follow the "Commit prefixes" table right below this table of rules. |
| R8 | **Do not guess.** If the documents are missing something or contradict each other, record it in `docs/STATE.md` under "Open questions" and ask the human. Do not pick a reading yourself. |
| R9 | **Do not edit the process.** Do not edit `AGENTS.md`, `CLAUDE.md` or `process/` unless the human explicitly asks. |
| R10 | **Language.** Documentation, identifiers, comments, commit messages, branch names and reports are written in English. The review labels are `PASS` and `BLOCK`. The human may still give commands in Vietnamese; the Vietnamese phrases in the "The human's commands" table are the only Vietnamese kept in the repo. |
| R11 | **Simulated data only.** Use only generated data or public traces. Do not put code, accounts or data of any company into the repo. |
| R12 | **Never open a stage yourself.** Opening and closing stages is the human's decision. |

Commit prefixes (rule R7):

| Prefix | Used for |
|---|---|
| `T-N.x: <summary> [INV-a, INV-b]` | A task commit. Drop the square brackets when the task has no related invariants |
| `T-N.x: fix review <summary>` | A fix after a review with verdict `BLOCK` |
| `review T-N.x: PASS` or `review T-N.x: BLOCK` | The review report and the task's status line |
| `BUG-n: <summary>` | A bug fix, with its reproducing test |
| `D-n: <summary>` | A change made under an approved decision, when it is not part of a task |
| `stage-N: open`, `stage-N: close`, `stage-N: split T-N.x` | Stage process steps |
| `docs: <summary>` | Importing the package, answers to open questions, spec fixes the human agreed to |

## What to read for which task

| When doing | Read |
|---|---|
| Any task | `docs/STATE.md`, the spec of the open stage |
| Data structures, bytes on disk | `docs/formats.md` |
| Processing flow, algorithms, crate boundaries | `docs/architecture.md` |
| Network protocol, clients | `docs/protocol.md` |
| The simulator, the reference model, fault injection | `docs/sim.md` |
| Writing or fixing a test for an invariant | `docs/invariants.md` |
| You think you need to do something different from the documents | `docs/decisions.md`, then `process/PROCESS.md` section 7 |
| You want to understand why the design is the way it is | `docs/design.md` |

## The human's commands

The human speaks in plain words, in English or in Vietnamese. Map them to actions as follows; the details of each command are in `process/PROCESS.md` section 5.

| The human says | What to do |
|---|---|
| "open stage N" ("mở chặng N") | Check the spec of stage N against the existing code, write additions to the spec as a proposal, raise questions, wait for the human's answers |
| "approve the spec of stage N" ("duyệt spec chặng N") | Apply the human's answers to the spec, set `APPROVED`, record the task list in `STATE.md`, commit `stage-N: open` |
| "do T-N.x" ("làm T-N.x") | Carry out exactly one task following the task loop |
| "review T-N.x" | Review with fresh eyes. Write the report and record the verdict on the task's line in `STATE.md`. Do not edit code |
| "close stage N" ("đóng chặng N") | Run the stage gate, measure the hypotheses, write the stage closing report |
| "report bug ..." ("báo bug ...") | Open `BUG-n`, write the reproducing test first |
| "propose changing ..." ("đề xuất đổi ...") | Write a `D-n` with status PROPOSED, wait for approval |
| "continue" ("tiếp tục") | Read `STATE.md`, do the next unfinished task of the open stage |

## Stop and ask when

- The task needs to edit a file outside its "Files touched" and outside the "Always in scope" list.
- A gate does not pass after three fixes.
- You must choose between two readings of the documents.
- A library must be added, an invariant relaxed, an on-disk format changed or the protocol changed.
- You are about to delete data, delete a branch, or overwrite git history.

Five situations already have a way out in `process/PROCESS.md` section 10: splitting a task, a bug the agent finds itself, a spec fix mid-stage, a long-running gate, a gate that does not pass after three fixes.

## Always in scope for every task

A task may edit the following without them being in its "Files touched":

- `docs/STATE.md`.
- `Cargo.lock`.
- The `mod`, `pub mod`, `pub use` lines in `lib.rs` or `main.rs` of the crate the task touches.
- The `[dependencies]` and `[dev-dependencies]` sections of the `Cargo.toml` of the crate the task touches, only for libraries in the table in `docs/architecture.md` section 2 or for workspace crates according to the dependency diagram in section 3.
- `crates/emberkv-core/src/stats.rs` when the task adds a counter that is in the table in `docs/architecture.md` section 19.
- Test files under `tests/` of the crate the task touches, and under `crates/emberkv-sim/tests/` for tests that need a fake disk.
- `crates/emberkv-sim/mutants/` and `crates/emberkv-sim/regressions.txt`.

# Document templates

Copy the template, fill it in, do not rename the sections.

## Task template (in the stage spec)

```
### T-N.x <task name>

- **Goal:** one sentence.
- **Read first:** document sections, for example `formats.md` section 3, `architecture.md` section 6.
- **Files touched:** list of files or directories. Anything outside this list and outside the "Always in scope" list in `AGENTS.md` is out of scope.
- **Contract:** the data types and public function signatures that the task must produce.
- **Acceptance:** a numbered list. Each line is something checkable by a test or a command.
- **Invariants:** INV-a, INV-b.
- **Review:** required | not needed.
- **Depends on:** the tasks that must be done first.
```

## Stage spec template

```
# Stage N: <name>

Spec status: DRAFT | APPROVED

## Goal
One paragraph: what runs after this stage that did not exist before.

## Scope
- In: ...
- Out: ...

## Tasks
(the tasks, using the task template)

## Stage gates
- `scripts/check.sh` prints `CHECK OK`.
- `scripts/sim.sh full` passes with the lines below.
- sim-full: <number of seeds> <scenario>
- `scripts/mutants.sh <T-N.x>` prints `MUTANTS OK <n>/<n>` (if the stage has planted bugs).
- The measurement Hn has been run and is in the stage closing report (threshold ...).
- Review of <the tasks marked "required"> passes.

## Risks and decisions for the human
```

## Decision template

```
## D-n: <title>

- **Status:** PROPOSED | APPROVED | REJECTED
- **Date:** YYYY-MM-DD
- **Context:** what forces a choice.
- **Options:** A, B, ... (including "keep as is").
- **Choice:** which option and why.
- **Cost:** what is lost by choosing it.
- **Affects:** documents, invariants, tasks that change.
```

D-1 to D-19 were written briefly when the package was assembled. A new decision must have every field.

## Bug template

```
# BUG-n: <title>

- **Status:** OPEN | FIXED
- **Level:** BLOCKER | NORMAL
- **Found by:** simulation (seed ...) | test | the human
- **Symptom:** what was observed.
- **Reproduction:** a command or a test name.
- **Invariant violated:** INV-n.
- **Root cause:** why it happens, not only where.
- **Fix:** a summary. The fix commit carries the prefix `BUG-n:`.
- **Regression test:** a test name or a line in regressions.txt.
```

## Review report template

```
# Review T-N.x

- **Commit:** <hash, found with `git log --oneline --grep='^T-N.x:'`>
- **Gates rerun:** check.sh: passed | failed. sim quick: passed | failed.
- **Verdict:** PASS | BLOCK

## Findings
| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|

## What was checked
A short list: which invariants, which paths, which acceptance criteria.

## Not checked
What lies beyond what this session could check.
```

A re-review is appended at the very end of that file, under the heading `## Re-review <k>`, with the same fields. It examines only the commits made after the previous review.

## Stage closing report template

```
# Closing stage N

- **Last commit:** <hash>
- **Date:** YYYY-MM-DD

## Tasks
| Task | Commit | Review |
|---|---|---|

## Gates
| Gate | Command | Result (last line of the command) |
|---|---|---|

## Measurements
| Hypothesis | Threshold | Measured | Machine and configuration | Result | The human's decision |
|---|---|---|---|---|---|

The "Result" column takes one of three values: `MET`, `MISSED`, `INCONCLUSIVE` (with the reason). The last column: accepted, or the number of the `D-n` that was opened.

## Deviations from the documents
Each line: the deviation, and its D-n. A deviation with no D-n must be dealt with before closing.

## Bugs of the stage
| Bug | Status | Invariant |
|---|---|---|

## Core files to reread
At most 5 files. One sentence per file about what to understand.

## Carried to the next stage
```

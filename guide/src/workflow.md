# The workflow

## One task

```mermaid
flowchart TD
    S[Task with contract and acceptance criteria] --> B[Coordinator writes a brief<br/>and creates an isolated worktree]
    B --> T[Coder writes tests, then code]
    T --> G{Coordinator reruns the gates}
    G -->|fail| T
    G -->|pass| R[Reviewer from another session<br/>often another vendor]
    R -->|BLOCK, with a reproduction| T
    R -->|PASS| M[Merge into the stage branch]
    M --> G2[Gates again on the merged tree]
    G2 --> P[Push]
```

1. **The brief** names the branch, the sections to read, the files that may change, the points most likely to go wrong and the form of the report. It does not repeat the specification.
2. **Isolation.** Every agent has its own git worktree or clone, so several can work at once and a failed attempt costs nothing.
3. **Tests first**, at least one per acceptance criterion.
4. **Trust, but rerun.** A report is a claim. The coordinator runs the gates again before committing, also because some agents work in sandboxes that cannot run every test.
5. **Review by fresh eyes.** Where possible another vendor reviews: Gemini read the Opus code of T-5.2, and Opus read the Gemini code of T-5.1. The reviewer sees the contract and the code, not the coder's reasoning. It may block only with a reproduction, and it plants bugs of its own to test the tests.
6. **CI.** GitHub Actions runs the same gate scripts on every push, and more seeds and all planted bugs on `main` every night.
7. **Merge.** Task branches go to `stage/N`. `main` moves only when a whole stage has closed.

## One stage

Open the stage and complete its contracts, run the tasks (in parallel where their files do not overlap), then close it: all gates, the full simulation, the planted bugs, the measurements and a closing report.

## Rules that keep agents honest

- **The documents are the truth.** An agent that finds a contradiction reports it instead of guessing.
- **Every change has a source:** a task, a bug, a decision or a process step.
- **Never weaken a test, a check or an invariant** to get a green gate.
- **A bug becomes a test** before it is fixed.
- **Say what was not tested.** Every report ends with that list.
- **Decisions are written down** with context, options and cost, so the human can judge them later.

## Autonomy and its limits

The human may delegate technical decisions, for example overnight. The coordinator then decides, records each decision and collects the ones worth a second look.

Some things stay with the human whatever the mode: signing in to accounts, spending money, making something public and rewriting published history.

## What it looks like in numbers

Counted from the git history and the review reports on 25 December 2026, in the middle of stage 4:

| | |
|---|---|
| Stages closed | 4 (stages 0 to 3), in about 18 hours from the first commit |
| Rust in the repository, tests included | about 59,000 lines (55,000 non-blank) |
| Tests | about 1,040 |
| Review reports on tasks | 21, up to T-4.6 |
| Blocked at the first review | 10 of 21 |
| Most review rounds for one task | 10 (T-0.3, the lint that guards the core) |

Nearly half of the reviewed work was sent back the first time, although a coder has to pass every gate before handing over. That is the main argument for independent review.

# Working process

This process is for one human working with one coding agent. It keeps six ideas from the heavy AI-SDLC frameworks and drops the rest.

| Idea kept | Form used here |
|---|---|
| A thin rules file, thick documents loaded on demand | A short `AGENTS.md`; documents in `docs/` are loaded only when a task needs them |
| Rules and invariants with stable IDs | `R1` to `R12`, `INV-n`, `T-N.x`, `D-n`, `BUG-n`, `H1` to `H8` |
| The agent judges, the machine verifies | Gates are scripts: build, lint, test, simulation |
| Checking with fresh eyes | The review session is separate from the writing session |
| Every change has a source | Rule R1 |
| Deviations are recorded, not hidden | Rule R2 and the decision log |

Not included: PRD, user stories, sprints, manual approval of each task, PM or QA roles.

## 1. Roles

| Who | Does | Does not |
|---|---|---|
| The human | Opens and closes stages. Approves stage specs. Approves decisions `D-n`. Rereads the core parts when a stage closes. | Does not need to read every line of code. |
| Writing agent | Does each task `T-N.x`: code, tests, updates `STATE.md`. | Does not open stages, does not approve `D-n`, does not review its own tasks. |
| Review agent | A new session. Compares the diff with the spec and invariants, writes a report, records the verdict on the task's line in `STATE.md`. | Does not edit code. Does not edit any file other than those two. |
| The machine | Runs the gates. The machine's result beats any claim. | |

## 2. Files and IDs

| File | Contains | Changes when |
|---|---|---|
| `AGENTS.md` | The always-loaded rules | Only when the human asks |
| `docs/STATE.md` | Open stage, task status, bugs, open questions, ID counters | At the end of each task, and at each process step the human orders |
| `docs/design.md` | The overall design and the reasons | When a `D-n` changes direction |
| `docs/architecture.md`, `formats.md`, `protocol.md`, `sim.md` | The detailed design | In the same commit as the code that makes it deviate, after the `D-n` is approved |
| `docs/invariants.md` | The invariants `INV-n` and the tests that check them | When a test or an invariant is added |
| `docs/decisions.md` | The `D-n` log | Every time something other than the documents is chosen |
| `docs/roadmap.md` | Stage order, gates, hypotheses | When a stage closes |
| `docs/stages/stage-N.md` | The spec and task list of stage N | When stage N opens, when a task is split, and when the human agrees to a spec fix (section 10) |
| `docs/bugs/BUG-n.md` | One bug | When the bug is opened and when it is closed |
| `docs/reports/stage-N-close.md` | The stage closing report | When the stage closes |
| `docs/reports/review-T-N.x.md` | The review report | After each review |

IDs never change and are never reused. The next numbers for `BUG` and `D` are in `docs/STATE.md`. IDs of rules and hypotheses are written without a hyphen: `R1` to `R12`, `H1` to `H8`.

## 3. Gates

A gate is a command. The agent runs the command, pastes the tail of its output into its answer, and does not draw its own conclusion in place of the command.

| Gate | Command | Includes | When |
|---|---|---|---|
| Quick check | `scripts/check.sh` | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --workspace`, `scripts/lint-core.sh` | Before every commit |
| Quick simulation | `scripts/sim.sh quick` | 200 seeds of the default scenario, with fault injection, then every seed in `regressions.txt` | Before every commit, from stage 0 (in stage 0 it runs only `--regressions`) |
| Full simulation | `scripts/sim.sh full` | Every `sim-full` line in the "Stage gates" section of the open stage's spec, then every seed in `regressions.txt` | When closing a stage |
| Planted bugs | `scripts/mutants.sh <T-N.x>` or `scripts/mutants.sh all` | Applies each planted-bug patch file to a temporary copy of the repo, then runs the simulation. The simulation must catch every bug | In the task that creates the planted bug; `all` when closing a stage. From stage 2 |
| Measurement | `scripts/bench.sh <name>` | The measurement of hypothesis `Hn` | When closing a stage that has hypotheses |

GitHub Actions runs the two quick gates on every push, and a longer simulation and all planted bugs on `main` every night (D-29). The full simulation of a stage may run there too, split over several machines (`sim-full.yml`).

The contract of `scripts/sim.sh` is in `docs/sim.md` section 7. The contract of planted bugs and of `scripts/mutants.sh` is in `docs/sim.md` section 10.

Rules of the gates:

- If a gate fails, fix the cause. Do not fix the gate.
- If a test is considered wrong, a `D-n` is needed before changing it. When the error is in the acceptance criteria of the spec, follow section 10.3 instead.
- A seed that made the simulation fail is copied into `crates/emberkv-sim/regressions.txt` and stays there forever. The agent copies the seed in the fix commit. Seeds of `toy-*` scenarios and of planted bugs must not be put in this file.
- A measurement result is recorded together with the machine configuration, the command that was run and the commit.
- `scripts/bench.sh` only prints the measured numbers; it does not compare them with a threshold itself. The comparison with the threshold belongs in the stage closing report (section 5).
- Long-running gates run in the background (section 10.4).

## 4. Loops

### 4.1 The loop of a stage

1. **Open the stage.** The human says "open stage N". The agent compares the stage spec with the existing code, writes additions to the spec as a proposal, and asks about anything unclear. The human answers and then says "approve the spec of stage N". The agent applies the answers, sets the spec to `APPROVED`, and records the stage and the task list in `STATE.md`.
2. **Do the tasks one by one.** Follow the loop in 4.2, in the order given in the spec unless the spec says they may run in parallel.
3. **Review.** Every task labeled `**Review:** required` in the spec must pass a new review session before it moves to `DONE`. A task that depends on it starts only after that.
4. **Close the stage.** The human says "close stage N". The agent runs the full simulation, reruns the planted bugs, runs the stage's measurements, and writes `docs/reports/stage-N-close.md`.
5. **The human rereads.** The human reads the report and the core files that the report lists. The stage closes only once they understand it.

### 4.2 The loop of a task

1. Load according to `AGENTS.md`. Print the line `Loaded: ...`.
2. Change the task's status to `DOING` in `STATE.md`.
3. Write tests first for the task's acceptance criteria. The tests must fail because the code does not exist yet.
4. Write code until the tests pass.
5. Run `scripts/check.sh` and `scripts/sim.sh quick`.
6. Self-check against the list in section 6.
7. Record the task's new status in `STATE.md`: `REVIEW` if the task needs review, otherwise `DONE`. Then commit according to rule R7. The new status goes in the task's own commit.
8. Write a short report: what was done, how the gates came out, and what deviates from the spec (if anything).

The file scope of a task is its "Files touched" section plus the "Always in scope for every task" list in `AGENTS.md`. If a file outside those two places needs editing, stop and ask.

`STATE.md` records no hashes. Look up the commit of a task with `git log --oneline --grep='^T-N.x:'`.

The "deviation from the spec" that may be reported at step 8 consists only of the two kinds named at the end of section 6. Any other deviation must stop work before the commit.

A task too large for one session stops at step 2 and proposes how to split it. The agent does not split it on its own. The splitting procedure is in section 10.1.

The first tasks of stage 0 run before the gates exist. Their exceptions are in `docs/stages/stage-0.md`, in the section "Exceptions for stage 0".

## 5. The human's commands, in detail

### "open stage N" ("mở chặng N")

1. Check `STATE.md`: the previous stage must already be closed.
2. Read `docs/stages/stage-N.md` and the document sections it points to.
3. Read the existing code in the crates that the stage will touch.
4. Write additions into `docs/stages/stage-N.md` as a proposal: fix places where the spec no longer matches the code, add places where the spec is missing something. A spec with an unapproved proposal has the status line `DRAFT`. Do not commit yet; the human views the proposal with `git diff docs/stages/stage-N.md`.
5. List the questions the human must decide. Write no code. Wait for the human's answers.

From stage 4 onward, the specs in the original package are only at the level of "what to do and how to accept it". At step 4 the agent must also write, for each task, the two sections "Files touched" and "Contract". The acceptance criteria are already in the spec.

### "approve the spec of stage N" ("duyệt spec chặng N")

Used after the human has answered the questions of the stage-opening step.

1. Apply the human's answers to `docs/stages/stage-N.md`.
2. Set the status line of the spec to "Spec status: APPROVED".
3. In `STATE.md`: set the "Open stage" cell to N and record the stage's task list, all at `TODO`.
4. Commit `stage-N: open`.

### "do T-N.x" ("làm T-N.x")

Follow loop 4.2. Only one task at a time.

### "review T-N.x"

Runs in a new session; do not reuse the session that wrote the task.

1. Read the task's spec, the invariants it touches, and the diff of the commit. Find the commit with `git log --oneline --grep='^T-N.x:'`.
2. Rerun the gates: `scripts/check.sh` and `scripts/sim.sh quick`. Tasks of stage 0 follow the section "Exceptions for stage 0" in that stage's spec.
3. Write `docs/reports/review-T-N.x.md` using the template in `process/TEMPLATES.md`. Each finding gets a level: `BLOCKER`, `SHOULD FIX`, `NOTE`.
4. Update the task's line in `docs/STATE.md`. Verdict PASS: move the task to `DONE`. A `BLOCKER`: move it back to `DOING`.
5. Commit those two files with the message `review T-N.x: PASS` or `review T-N.x: BLOCK`.

The review session may edit exactly two files: the report `docs/reports/review-T-N.x.md` and the task's line in `docs/STATE.md`. It does not edit code.

Fix after review: the writing session fixes the `BLOCKER` findings, commits `T-N.x: fix review <summary>`, and moves the task back to `REVIEW` in that commit. The task is reviewed again, on the new diff only. A re-review is appended to the same report file.

`SHOULD FIX`: the human decides whether to fix it now or record it in the task's Notes column; it does not block `DONE`. If it is fixed now, it is also committed as `T-N.x: fix review <summary>` and the task is reviewed again as above.

### "close stage N" ("đóng chặng N")

1. Check that every task of the stage is `DONE` or `SPLIT` and that no `BLOCKER`-level bug remains.
2. Run `scripts/check.sh`, `scripts/sim.sh full`, `scripts/mutants.sh all` (from stage 2), and the stage's measurements. For long-running commands, follow section 10.4.
3. Compare the code with the detailed documents. List every deviation that has no `D-n` yet.
4. Give each hypothesis of the stage one of three results: `MET`, `MISSED`, `INCONCLUSIVE` (with the reason).
5. Write `docs/reports/stage-N-close.md` using the template.
6. Wait for the human's confirmation. Then update `STATE.md` (the "Closed stage" cell), add a line to `docs/roadmap.md` section 6, commit `stage-N: close` on `stage/N`, merge `stage/N` into `main` with `--no-ff`, and put the tag `stage-N` on that merge commit (section 8, D-20).

`MISSED` and `INCONCLUSIVE` do not block closing the stage. The human records a decision in the stage closing report: accept it, or open a `D-n`. Thresholds are never changed after the numbers have been seen.

If a planted-bug patch file can no longer be applied, refresh it and keep the intent of the bug unchanged. That change goes in the `stage-N: close` commit.

### "report bug ..." ("báo bug ...")

1. Take the next `BUG` number from `STATE.md` and increment the counter. Create `docs/bugs/BUG-n.md` from the template. Record the bug in the "Open bugs" section of `STATE.md`. The human sets the level `BLOCKER` or `NORMAL`.
2. Write the reproducing test. The test must fail.
3. Find the root cause. Record which invariant was violated.
4. Fix it. Run the gates. Change the bug's status to `FIXED` and remove it from "Open bugs". Commit with the message `BUG-n: <summary>`, including the reproducing test.

For a bug the agent finds on its own, follow section 10.2.

### "propose changing ..." ("đề xuất đổi ...")

See section 7.

### "continue" ("tiếp tục")

Read `STATE.md`, then choose in this order:

- If a task is `DOING`, continue that task. For a task sent back by a review, read `docs/reports/review-T-N.x.md` first. If two tasks are `DOING`, fix the one sent back by the review first.
- If no task is `DOING`, take the first `TODO` task. If that first `TODO` task depends on a task still at `REVIEW`, stop and remind the human to run P3.
- If no `TODO` task remains but a task is at `REVIEW`, remind the human to run P3.
- If every task is `DONE`, tell the human that the stage is ready to close.

## 6. Self-check list before committing

- Every acceptance criterion of the task has a matching test, or a command that was run under the general code rule below.
- Every edited file is in the task's "Files touched" or in the "Always in scope for every task" list in `AGENTS.md`.
- There is no `unwrap()`, `expect()` or `panic!` on a path that handles data from disk or from the network. External data can always be wrong.
- There are no magic numbers. Every constant has a name and is declared exactly once (`docs/formats.md` section 1).
- Every addition or multiplication on lengths and offsets uses an overflow-checked operation.
- No `TODO` or `FIXME` remains without a task ID.
- No `#[allow(dead_code)]` line remains that carries the ID of this very task.
- `emberkv-core` does not depend on anything forbidden by rule R4.
- Every document that the code made deviate has been fixed in the same commit, and has a `D-n`.
- `STATE.md` records the task's new status.

General code rules, applying to every task:

- Every function and type named in the "Contract" of a library crate is `pub`, in a `pub` module. An item that has no user yet because its user comes later, and still draws a warning, gets `#[allow(dead_code)] // T-N.y`, where T-N.y is the task that will use it; that task must remove this line.
- Adding `is_empty`, `Default`, `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Ord` to a type in a contract, to pass clippy or to write tests, does not count as deviating from the spec.
- Criteria of the form "N seeds pass" and measurement criteria are run as commands (`emberkv-sim --seeds 0..N --scenario …`, `scripts/bench.sh …`), not written as `cargo test`. The last line of the command is pasted into the task report.
- Comments in "Contract" blocks are written in English and are copied into code as they are (rule R10).
- The "deviation from the spec" that may be reported after the work consists only of the two kinds in the first two bullets of this list. Any other deviation must stop work before the commit.

## 7. When something other than the documents is needed

The documents will have mistakes. When you meet one, do not quietly do something else, and do not try to follow what is wrong.

1. Stop the current work.
2. Write a `D-n` entry in `docs/decisions.md` with status `PROPOSED`: context, options, the recommended option, cost, the documents and invariants affected.
3. Ask the human. Wait.
4. If approved, change the status to `APPROVED`, fix the affected documents, and carry on. If rejected, change it to `REJECTED` and follow the documents.

A change made under an approved `D-n` goes in the commit of the current task. When it is not part of any task, it gets its own commit with the prefix `D-n:`.

Four kinds of change always need a `D-n`, even when small: the on-disk format, the network protocol, an invariant, and external libraries.

Fixing a stage spec without touching those four kinds needs no `D-n`. The procedure is in section 10.3.

## 8. Git

Following D-20:

- `main` receives only closed stages: one `--no-ff` merge commit per stage from `stage/N`. No direct commits to `main`.
- Each stage has an integration branch `stage/N`, branched from `main` when the stage opens. The stage's process commits (`stage-N: open`, `stage-N: close`, `docs: …`) go on `stage/N`.
- Each task is done on a branch `task/T-N.x` branched from `stage/N`. This branch holds the task's code commit (one commit, rule R7), the review commit and the fix commit after review. When the gates pass and, if the task needs review, the review is `PASS`, the task branch is rebased onto the head of `stage/N` and then merged into `stage/N` with `--no-ff` and the message `merge task/T-N.x`.
- A bug is done on `bug/BUG-n`, and a decision that is not part of any task on `decision/D-n`, merged into `stage/N` the same way.
- The prefix of every kind of commit follows the table under rule R7 in `AGENTS.md`. The message of a merge commit does not start with a task prefix.
- No `git push --force`, no rewriting the history of `main` and `stage/N`, no deleting a branch without asking. Rebase is used only for task branches that are not yet merged.
- The tag `stage-N` is placed by the agent on the commit that merges `stage/N` into `main`.
- Do not commit build output, test data files, or downloaded trace files. `.gitignore` takes care of this from stage 0. `Cargo.lock` is committed.

## 9. What this process deliberately does not have

- No manual approval step for each task. The machine gate takes its place.
- No business requirements document. The "requirements" are `docs/design.md` together with the hypotheses `H1` to `H8`.
- No multiple agent roles. There is only the writing session and the review session.

## 10. Five situations outside the loops

The following five situations lie outside the two loops in section 4. Each has a fixed way out.

### 10.1 Splitting a task

If a task is too large for one session, the agent stops and proposes how to split it (section 4.2). After the human agrees:

- The agent edits the spec and `STATE.md` in one commit `stage-N: split T-N.x`.
- The new tasks take the next unused numbers of the stage.
- The old ID is marked `SPLIT`. In `STATE.md` that is the status of the old line. In the spec, the old ID's section keeps only one line saying which tasks it was split into.
- Every place in the spec that points to the old ID (the "Depends on" line, the "Review … passes" line of the stage gate) is changed to the new IDs in the same commit.

### 10.2 A bug the agent finds on its own

If a gate fails because of code outside the scope of the current task, the agent does not fix it quietly. The agent opens a `BUG-n` itself following section 5 "report bug", writes the reproducing test, then stops and waits for the human to confirm the level `BLOCKER` or `NORMAL`. After the human confirms, the agent continues from step 3 of "report bug". The current task stays at `DOING`.

### 10.3 Fixing the spec mid-stage

The stage spec is missing something or wrong, for example a file missing from "Files touched" or a wrong acceptance criterion. The human agrees to the fix in chat. The agent records the question together with the answer in the "Open questions" section of `STATE.md`, fixes the spec, and commits `docs: <summary>`. No `D-n` is needed, except for the four kinds in section 7.

### 10.4 Long-running gates

`scripts/sim.sh full`, the 24-hour measurement and the 80 GB load take longer than one command call of the agent. They run in the background. `scripts/sim.sh full` writes its log to `target/sim-full.log` and prints progress every 1,000 seeds. The agent reads the log, or the human runs it and pastes the last 20 lines.

### 10.5 A gate that does not pass after three fixes

The agent records a summary of the three attempts in the task's Notes column in `STATE.md`, keeps the changes uncommitted, then stops and asks the human.

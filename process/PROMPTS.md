# Ready-to-paste prompts

Paste each prompt below verbatim to the coding agent. The parts in `<...>` are to be filled in. Any agent that can read `AGENTS.md` or `CLAUDE.md` can use them.

The order of use within a stage: P1, P9, then repeat P2 (and P3 if the task needs review), and finally P4.

## P0. First time on a new machine

Use once, right after unpacking this package into an empty directory.

```
The current directory contains a documentation package for the emberkv project. There is no code yet.

What to do:
1. Read AGENTS.md, process/PROCESS.md, docs/STATE.md, docs/roadmap.md, docs/stages/stage-0.md.
2. Print a line "Loaded: ..." listing the files you read.
3. Summarize in at most 10 lines: what the project builds, how the work process goes, which tasks stage 0 consists of.
4. List everything in the files above that you find missing or contradictory. Fix nothing yet. After I answer, record the questions that are still open in docs/STATE.md under "Open questions" in T-0.1.
5. Check the environment following the section "Environment check" of stage-0.md and report the result of each command. If anything is missing, tell me; do not install it yourself.

Do not create any file yet, do not run git init. Wait for my answers before doing T-0.1.
```

## P1. Open a stage

```
Open stage <N>.

Follow exactly section 5 "open stage N" in process/PROCESS.md:
- Compare docs/stages/stage-<N>.md with the existing code.
- Write additions into docs/stages/stage-<N>.md as a proposal: places where the spec no longer matches the code, places where the spec is missing something. If N >= 4: add "Files touched" and "Contract" for each task. The spec status stays DRAFT.
- List the questions I need to decide.

Write no code. Commit nothing yet.
```

## P2. Do one task

```
Do <T-N.x>.

Follow loop 4.2 in process/PROCESS.md. Three reminders:
- Write tests first, one for each acceptance criterion of the task.
- Touch only the files the task lists and the files in the "Always in scope for every task" list of AGENTS.md. If you need to touch another file, stop and ask.
- Finish with: the result of scripts/check.sh, the result of scripts/sim.sh quick, the commit hash, and the list of deviations from the spec (or write "none"). The deviations from the spec that may be reported here consist only of the two kinds named at the end of section 6 of process/PROCESS.md. Any other deviation must stop work before the commit.

If the task belongs to stage 0, also follow the section "Exceptions for stage 0" in docs/stages/stage-0.md.
If the task is too large for one session, stop and propose how to split it. Do not split it yourself.
```

## P3. Review with fresh eyes

Run in a new session. Do not reuse the session that wrote the task.

```
Review <T-N.x>. You are the reviewer, not the writer. Do not edit code.

Follow exactly section 5 "review T-N.x" in process/PROCESS.md:
1. Read AGENTS.md, the task's spec in docs/stages/stage-<N>.md, and the INV invariants that the task lists as related.
2. Find the task's commit: git log --oneline --grep='^<T-N.x>:'. View the diff of each commit with git show. If this is a re-review, look only at the commits made after the previous review.
3. Rerun scripts/check.sh and scripts/sim.sh quick.
4. Write docs/reports/review-<T-N.x>.md using the template in process/TEMPLATES.md.
5. Update the task's line in docs/STATE.md: verdict PASS moves it to DONE, a BLOCKER moves it back to DOING. Commit those two files with the message "review <T-N.x>: PASS" or "review <T-N.x>: BLOCK".

You may edit exactly two files: the review report and the task's line in docs/STATE.md.

Look in this order of priority:
a. Code that breaks an invariant, or a path where an invariant is not checked.
b. An acceptance criterion with no test, or a test that does not really check what it claims.
c. Code that deviates from docs/architecture.md or docs/formats.md without a D-n.
d. Data from disk or from the network that is trusted without checking (length, checksum, overflow).
e. Anything that breaks the determinism of the core.

For each finding record: level (BLOCKER, SHOULD FIX, NOTE), file and line, why it is wrong, how to reproduce it.
If you find nothing at BLOCKER level, say clearly what you checked.
```

## P4. Close a stage

```
Close stage <N>.

Follow exactly section 5 "close stage N" in process/PROCESS.md:
- Run scripts/check.sh, scripts/sim.sh full, scripts/mutants.sh all (from stage 2), and the measurements listed in the stage spec. For long-running commands, run them in the background and read the log.
- Compare the code with docs/architecture.md, docs/formats.md, docs/protocol.md. List the deviations that have no D-n yet.
- Give each hypothesis of the stage a result: MET, MISSED, or INCONCLUSIVE with the reason. Do not change thresholds.
- Write docs/reports/stage-<N>-close.md using the template.

In the report, the section "Core files to reread" must list at most 5 files, with one sentence on what to understand in each file.
Do not update STATE.md and roadmap.md, do not commit, do not place the tag until I have confirmed.
```

## P5. Report a bug

```
Report bug: <description of the symptom, seed or reproduction command if any>. Level: <BLOCKER | NORMAL>.

Follow exactly section 5 "report bug" in process/PROCESS.md.
Write the reproducing test first and show me that it fails. Only then find the cause and fix it.
State clearly which INV invariant was violated. If no invariant covers this bug, propose a new invariant through a D-n.
```

## P6. Propose a design change

```
Propose a change: <what to change and why>.

Write a D-n entry in docs/decisions.md with status PROPOSED, using the template. It must have:
- at least two options, including the option "keep as is";
- the cost of the recommended option;
- which documents, invariants and tasks are affected.

Change no code or other document until I approve.
```

## P7. Continue after losing context

Use when opening a new session midway, or when the agent seems to have forgotten the rules.

```
Continue.

First reload following the section "Before editing any file" of AGENTS.md and print the line "Loaded: ...".
Then run git status and git log -5 --oneline, compare with docs/STATE.md, and report:
- which task is DOING,
- whether the working directory has any uncommitted changes,
- what the next step is.

If STATE.md and git do not match, stop and ask me.
Matching means: the DOING task (if any) is the only task with uncommitted changes; every REVIEW or DONE task has a commit carrying its prefix (check with git log --oneline --grep='^<T-N.x>:'). T-0.1 alone has no commit of its own.
```

## P8. Walk through the core

Use when closing a stage, so that the human understands the code and does not just see green gates.

```
Walk me through <the durable-class write path | the cold read path | crash recovery | the cleaner | ...> according to the current code.

Requirements:
- Follow one concrete request from the moment it comes in to the moment it is answered, step by step.
- For each step give the file and function name, and which state is changed.
- Point out where each invariant is protected (give the ID).
- Point out where the code differs from docs/architecture.md, if anywhere.
- Change nothing.
```

## P9. Approve a stage spec

Use after P1, once you have read the proposal and have answers to the agent's questions.

```
Approve the spec of stage <N>.

My answers: <answer each question; state clearly which proposals are not accepted>.

Follow exactly section 5 "approve the spec of stage N" in process/PROCESS.md:
- Apply my answers to docs/stages/stage-<N>.md.
- Set the status line of the spec to "Spec status: APPROVED".
- In docs/STATE.md: set the open stage to <N>, record the stage's task list, all at TODO.
- Commit with the message "stage-<N>: open".

Do not do any task of the stage yet.
```

## P10. Review a measurement report

Run in a new session. Do not reuse the session that wrote the report.

```
Review the measurement report <path of the report, for example docs/reports/final.md>. You are the reviewer, not the writer.

1. Read the report and the result files in docs/reports/raw/ that it rests on.
2. For each concluding sentence, check three things:
   a. The sentence has a number behind it.
   b. The number can be traced to a file in docs/reports/raw/.
   c. The sentence is not stronger than its number.
3. Write a comment for each sentence that fails: quote the sentence, say which of the three checks it fails, and why.

Do not edit the report, do not edit any file. Write the comments only in your answer.
If every sentence passes, say clearly which sentences you checked.
```

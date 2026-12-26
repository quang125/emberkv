# Spending tokens well

Quota is the scarce resource, not time. The rules below grew out of running out of it.

## Pick the model by difficulty

| Work | Who | Why |
|---|---|---|
| Whole-system design | Fable, maximum effort, once | Mistakes here are the most expensive |
| `unsafe`, crash recovery, disk format, contracts of a stage | Opus | A subtle error loses data |
| Large, hard tasks with a contract | GPT, high effort | Strong at long coding tasks, separate budget |
| Ordinary coding with a complete contract, ordinary reviews | Gemini or Sonnet | The contract carries the difficulty |
| Research on public web pages | Gemini web app, on trial | Reads many pages on a separate budget; every fact is checked afterwards |
| Translation, lookups | Haiku | Volume, not depth |
| Gates on every push, nightly simulation, publishing this guide | GitHub Actions | Costs no tokens, and anyone can see the result |
| Merges, comparing files, reading quotas | A script | Costs no tokens and makes no typos |

[Who does what](team.md#which-model-did-what) lists the exact models and their tasks.

If a cheaper model fails twice on a task, the task moves up one level.

## Keep contexts small

- A new agent with a short brief is cheaper than a long-lived one that carries its history into every step.
- Briefs point to sections instead of whole documents.
- Reports have a length limit, and logs stay in files.
- A second review reads only what changed since the first.
- Shared rules live in one file that every brief refers to.

## Budgets with floors

Each vendor has a floor. Before a job starts, a script reads the remaining quota and refuses below the floor, at the moment 20% for Gemini and 15% for GPT. During a Gemini run it reads the quota again every two minutes and stops the run at the floor. When Claude ran low, work moved to GPT and Gemini, and it moved back after the reset.

Long jobs keep notes of their progress, so that another agent can continue if a quota runs out halfway.

## Verify by script where possible

When all documents were translated into English, eleven agents worked on it: nine translators in parallel, one second reader and the coordinator. A script compared every file with its original: headings, table rows, list items, code, IDs, numbers. It caught dropped list items that nobody had noticed. Only the core specifications were then read again for meaning.

Let the machine check what a machine can check, and spend tokens on judgement.

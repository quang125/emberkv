# Who does what

One person directs the project. The agents come from three vendors, and each has a role that suits its strengths and its price.

```mermaid
flowchart LR
    H[Human<br/>goals, limits, final say] --> F[Architect: Claude Fable, maximum effort<br/>design, stages, tasks, rules]
    F -->|handover package| O[Coordinator: Claude Opus in Claude Code<br/>briefs, assignments, gates, merges]
    H -->|direction and budgets| O
    O --> OP[Claude Opus<br/>crash recovery, unsafe, disk format]
    O --> SO[Claude Sonnet<br/>tasks with a complete contract]
    O --> HA[Claude Haiku<br/>translation, lookups]
    O --> GP[GPT through Codex<br/>hard coding tasks, reviews]
    O --> GE[Gemini through Antigravity<br/>ordinary coding, reviews]
    O --> SC[Scripts<br/>merges, gates, quotas, comparisons]
```

| Role | Played by | Responsibility |
|---|---|---|
| Human | the project owner | The goal, the working rules, how far agents may decide alone, budgets, accounts, anything public |
| Architect | Claude Fable, maximum effort | The document package the project started from: design, formats, 24 invariants, ten stages cut into tasks with acceptance criteria, the process itself |
| Coordinator | Claude Opus | Chooses the next task and the agent, writes briefs, reruns every gate, commits, merges, records decisions |
| Coder | Opus, Sonnet, GPT, Gemini | One task, on one branch, against a written contract |
| Reviewer | an agent that did not write the code | Tries to break it and writes a report |

## Why the architect comes first

The strongest model at its highest effort was used once, at the start, to think the whole system through. Its output was not code but a package any other agent can follow: what to build, which bytes go where, which properties must always hold and how each task is accepted.

This is what makes cheaper models useful later. A coder with a precise contract does not need to understand the whole project.

The contract of each later stage is completed when that stage opens, against the code that exists by then.

## Three vendors on purpose

- **Independent eyes.** Models of one family tend to share blind spots. BUG-2 was found by Gemini in code written by Claude.
- **Separate budgets.** When one quota runs out, the work moves to another.
- **Comparison.** The same process shows which model handles which kind of task.

A typical chain in stage 4: Sonnet wrote the cold read path (T-4.1), Gemini reviewed it, GPT fixed the findings and Opus built the next task on top.

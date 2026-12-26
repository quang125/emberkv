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
    O --> GW[Gemini on the web, through Chrome<br/>web research, on trial]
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

A typical chain in stage 4: Sonnet wrote the cold read path (T-4.1), Gemini reviewed it, GPT fixed the findings, and Opus built T-4.2 on top.

## Which model did what

The exact models, taken from the run logs on 26 December 2026, in the middle of stages 4 and 5.

| How it is called | Model | Used for |
|---|---|---|
| Claude Code, main session | `claude-opus-5-5`, later `claude-opus-5-6` | Coordination: briefs, gates, merges, decisions, small fixes |
| Claude Code subagent | `claude-opus-5-5`, `claude-opus-5-6` | Most code of stages 1 and 2; T-3.1 to T-3.4, T-4.2, T-4.5, D-24, D-27, T-5.2; contracts of stages 4 and 5; reviews of risky tasks |
| Claude Code subagent | `claude-sonnet-5-5` | T-2.6, T-2.10, T-2.11, T-3.5, T-3.6, T-4.1, T-4.4, T-4.6; translation of the specifications |
| Claude Code subagent | `claude-haiku-5-5` | Translation of the reports |
| Codex CLI, `codex exec` | `gpt-6.2-sol`, effort high | 27 review runs in stages 0 to 2; code of T-4.3 and the fixes of T-4.1 |
| Codex CLI, `codex exec` | `gpt-6.3-astra`, effort high | Code of T-8.1, written ahead |
| Antigravity CLI, `agy -p` | `gemini-4-neon-high` | T-4.7, the draft of the stage 5 contracts, counting durable writes in the simulator, reviews of T-4.1 and T-4.6 |
| Antigravity CLI, `agy -p` | `gemini-helium-high` | Code of BUG-2, T-5.1, T-5.5 part A, T-5.6 and the `burst` scenario; T-6.1, T-7.2, T-8.3, T-9.1 and T-9.2 written ahead; reviews of D-27, T-4.4 and T-5.2; checks of the translation and of this guide |
| Gemini web app, driven through Claude in Chrome | Neon, as the app names it | Web research for T-9.3, one trial |

- **Written ahead** means that the code waits on its own branch. It is reviewed and merged when its stage opens.
- Antigravity also offers Claude models. One run of T-4.3 with `claude-opus-5-5-high` used up its five-hour quota in about four minutes and returned nothing. GPT then did the task, and Claude models are no longer called that way.

### The Gemini web app: what the trial showed

The web app cannot see the working tree or run a test, so it gets no code to write. It suits questions whose answers are on public web pages.

The trial asked how four other stores are installed, made durable and measured. Checked against GitHub:

| | |
|---|---|
| Good | It wrote NOT FOUND instead of guessing, gave a link for each fact, and found an open issue that shows Garnet acknowledging writes without an `fsync` |
| Wrong | Two of the four main version numbers were out of date (RocksDB and CacheLib) |
| Overstated | It said Garnet cannot make acknowledged writes durable. The issue it cited names a device type that opens its files with `O_SYNC` and lost nothing in the same test |

So its answers are a first draft of research. The coordinator checks every version, flag and claim at the source before it enters a document.

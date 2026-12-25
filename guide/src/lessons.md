# What went wrong

- **Too many expensive agents at once.** Eight or nine Opus agents in parallel used up a five-hour quota by late morning. Since then the model is chosen by difficulty.
- **A premium model on a borrowed budget.** One attempt to run a top model through a second provider's plan used its entire five-hour allowance in about four minutes and produced no code. The task went to another vendor and was finished there.
- **"Review not needed" was wrong.** The plan exempted T-4.6 because it looked like plumbing. A review done anyway found BUG-2.
- **A green simulator that proved nothing.** It accepted a store that refused every durable write. See [Bugs worth reading about](bugs.md).
- **Ten rounds on a lint.** The lint that keeps the core pure was reviewed ten times, because reviewers kept finding ways around a text-based check. Rounds need a limit, and then a person or a different approach.
- **Sandboxes hide failures.** Some agents cannot run `io_uring` or network tests. Their reports say so, and the coordinator runs those tests outside.
- **An overloaded machine.** Several simulations and builds at once pushed one laptop far past its core count until commands timed out. Agents now have limits for jobs and memory.
- **Language as an afterthought.** The documents were written in one language and the code in another. Translating them late cost more than starting in English would have.

## What worked

- Spending the most on the design at the start.
- Contracts that a cheaper model can follow.
- Reviewers from another vendor, with permission to break things.
- Planted bugs as a test of the tests.
- Rerunning every gate instead of trusting a report.
- Writing decisions down with their cost.

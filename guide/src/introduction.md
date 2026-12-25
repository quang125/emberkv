# Introduction

This guide covers two things.

**The store.** emberkv is a key-value store for one machine, written in Rust. It treats RAM and SSD as one system and offers two guarantees side by side: a *durable* class, whose acknowledged writes survive a crash, and a *cache* class, which is fast and may be dropped.

**The team that builds it.** One person directs a group of AI coding agents from three vendors. The agents write the code, review each other's work and try to break it. The second part describes the roles, the workflow, the way models are chosen and the mistakes made on the way.

The project is in progress. Stages 0 to 3 of ten are closed and stage 4 is open. The numbers in this guide come from the git history and from the reports in `docs/reports/`.

| Read this if you want | Start at |
|---|---|
| To know what the store does and why | [The problem](problem.md) |
| To understand the design in ten minutes | [Architecture](architecture.md), then [The life of a write](write-path.md) |
| To see how crash safety is checked | [Testing by simulation](testing.md) |
| To see how the agents are organized | [Who does what](team.md), then [The workflow](workflow.md) |
| Every byte and every rule | `docs/` in the repository |

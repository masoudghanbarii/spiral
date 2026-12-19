---
issue: 342
pr: 2058
area: core
status: shipped
date: 2026-12-19
---

# Agent long-term memory for cross-session knowledge retention

Agents can now persist knowledge across sessions — repo conventions, past fixes, architectural decisions, and failure patterns — through a native memory subsystem. After a run, relevant knowledge is extracted and stored; before the next run, it's injected into the agent's context. Memory entries are scoped to repositories and paths, and credential-like content is automatically redacted before storage.
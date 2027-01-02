---
issue: 1818
pr: 2109
area: core
status: shipped
date: 2026-12-21
---
# Per-user identity and workspace isolation

Spans now carry an optional `principal` field identifying the acting user.
Scorecards attribute each run to its principal, enabling per-user outcome
filtering. Workspace scopes can be acquired for a specific principal with a
dedicated workspace root, and the registry enforces that one principal cannot
access another's scope.
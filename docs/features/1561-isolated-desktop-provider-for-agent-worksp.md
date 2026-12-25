---
issue: 1561
pr: 1581
area: runs
status: shipped
date: 2026-12-25
---
# Isolated desktop provider for agent workspaces

Agent runs that request a desktop get an isolated VM workspace when the host supports it: the daemon detects host capability once at startup, enforces the factory's desktop budgets (concurrency, disk ceiling, boot deadline), and reports structured `UnsupportedReason` refusals through `GET /api/desktop` and the daemon log. Provision, ready and teardown are recorded as spans, and per-run disk and boot-time costs land in run scorecards.

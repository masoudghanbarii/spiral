---
issue: 169
pr: 876
area: intake
status: shipped
date: 2026-12-17
---
# Task-intent fast path: pings and questions answer without a build

An event the intake classifies as a health-check ping or an informational
question now resolves at admission — one response comment, one
`fast_path_resolved` span, the ledger's acknowledged disposition — and never
enters the build queue, starts no run and leases no fleet, so a "ping" can
stall nobody. Code-change requests walk the full pipeline exactly as before,
and an unreadable payload conservatively classifies as one. The work-items
board marks fast-path resolutions with an intent pill beside their `answered`
state, and the lifecycle assignment map shows no phantom in-flight run.

When an agent invocation never started, the failure records structured
recovery instructions — the required directories and the suggested
environment fixes derived from the spawn error's own words — which the work
item view, the next attempt's context envelope and the chain-exhausted
comment all carry, so a restart reads the fix where the failure was reported
instead of hunting the transcript log.

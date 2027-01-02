---
issue: 339
pr: 2055
area: core
status: shipped
date: 2026-12-19
---
# Run lifecycle controls with stale-lease recovery

Adds pause, resume, and cancel commands for agent runs with ownership leases
that expire after a TTL, allowing recovery after daemon or agent crashes.

Operators steer one work item through `POST /api/runs/{item}/pause|resume|
cancel` (dashboard buttons read the same pure fold), the batch runner reads
the item's trail before each action so a pause holds and a cancel denies the
next dispatch, and lifecycle spans record every command on the append-only
trace. Pure planning plus edge integration (trace-store spans, JSON API,
dashboard, runner); six failure-mode regressions cover stale leases, cancel
timeout, session migration, cache expiry, workspace cleanup and mid-turn
cancellation.

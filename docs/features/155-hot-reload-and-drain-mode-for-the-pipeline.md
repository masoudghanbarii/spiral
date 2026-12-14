---
issue: 155
pr: 277
area: intake
status: shipped
date: 2026-12-14
---
# Hot reload and drain mode for pipeline configuration changes

The intake daemon now watches `factory/` while it runs: a saved change to the
pipeline definition is picked up without restarting the daemon — the current
stream drains at a clean frame boundary, nothing half-read, nothing silently
dropped. Queued runs are re-queued with fresh run ids on the reloaded wiring,
and a run already in flight always finishes and is never marked failed.

Definitions that should not be adopted are named, not silently ignored: a
mid-edit factory that does not load (or whose target owners the account
directory cannot hold) keeps the current wiring and says exactly what broke,
once per state; sub-tables no mode reads are warned about with a concrete
alternative. A re-run of `spiral workspace init` over an already-completed
setup names the flags it ignored. Orphaned worktrees are pruned, and the
whole story lands in the trace as fleet-level spans (`drain_started`,
`run_requeued`, `factory_reloaded`, `factory_reload_rejected`,
`drain_cleanup`).

---
issue: 224
pr: 544
area: intake
status: shipped
date: 2026-12-15
---
# Rerun contention guard and base-branch watch

A rerun or reply event arriving while its item's run is already queued or
in flight no longer slips through unnoticed: the intake's contention
guard resolves it by the factory's `[contention]` `policy` — `reject`
drops the event, `defer` queues it behind the active run (the previous
behavior, the default), `replace` retires the waiting run and hands the
queue's head to the newest event — and every verdict lands in the trail
as its own `contention` span naming the policy, the resolution and the
contender. While a daemon stays up, a quiet branch watch also reports
its checkouts' reality: when a repo's checked-out branch moves, the
affected item's trail gains a `base_branch_changed` span (old and new
branch named), run-start spans record the branch a run set out from,
and the item view keeps the current branch, the change count and the
newest contention resolution for the dashboard and `/api/workitems`.

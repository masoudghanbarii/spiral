---
issue: 284
pr: 1140
area: runs
status: shipped
date: 2026-12-17
---
# Pluggable agent backends with resumable sessions and tracker synchronization

Spiral's run loop now dispatches its agent through a pluggable backend
interface, so the single-agent path it has always run stays selectable
by name and a new resumable backend can be swapped in without touching
the daemon. The resumable backend keeps each work item's session and
token usage in the item's own span trail, so a crashed process resumes
the work instead of orphaning it, a replayed usage report adds only its
delta, and the factory's `[backend]` budgets (parallel-dispatch slots,
a per-item token ceiling) are enforced before the agent is ever
invoked: a run over budget parks immediately, never deadlocks. A
`[tracker]` table maps an external project board's item states onto
Spiral's internal ones through idempotent `tracker_event` spans — the
same external fact delivered twice records once.

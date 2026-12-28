---
issue: 4689
pr: 4943
area: runs
status: shipped
date: 2026-12-28
---
# Thread-lease lifecycle: ownership a run records, holds and gives up

Every agent-thread reservation is now a durable fact: the run that owns the
thread acquires the hold as a trace-store span, renews it on a scheduler
while it lives, and releases it after its trail is durable — named with a
reason, visible in the dashboard and the JSON API next to the work-item
states. A delivery that arrives while a run is draining either rides to a
still-live owner or starts the queued message under a fresh one; a delivery
whose owner has ended is refused on the record, never silently dropped, and
a takeover's stale hold heals on the next scheduling pass without a restart.

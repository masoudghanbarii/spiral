---
issue: 242
pr: 532
area: runs
status: shipped
date: 2026-12-15
---
# The fleet scheduler: priority, dependency ordering, concurrency caps and retry limits

The runner's waiting line is now planned, not popped flat. Before every
dispatch the pass folds the trace store's fleet and plans: a spent retry
budget parks the item with its own trail span and removes it from the
line, open blockers defer it in place, a group at its cap holds the next
dispatch, and higher priority weight overtakes the order.

The configuration is a factory decision: `[scheduling]` carries the
priority weights, the dependency declarations (`owner/repo#n` blockers),
the per-group concurrency caps and the retry limits (default plus
per-label overrides, at or under the invariants ceiling). Absent the
table nothing changes: arrival order, nothing deferred, capped or
parked. Every decision is observable: each changed plan appends a
`scheduling_decided` span, each parking a `parked` span, and
`GET /api/scheduling` reads the whole picture. Operator force-starts
(issue #141) bypass every gate.

---
issue: 360
pr: 0
area: ui
status: shipped
date: 2026-12-20
---
# Lifecycle grouping by owner

The lifecycle view can group its runs, in-flight work and queue by the
owner who opened them, not just by status: collapsible owner sections in
the fleet list, a single-owner filter, and a " (you)" suffix on the
current user's section. The grouping preference persists across restarts
and falls back to status grouping whenever the stored value is unknown.

Owners are resolved once per query in a single batched account lookup,
never per item. A departed or unknown owner id reads under its raw id
string, a missing or unparseable owner lands in a shared unnamed bucket,
and no item is ever dropped or panicked on. `GET /api/lifecycle` accepts
`group_by=owner`; any other value returns the flat status payload with a
`grouped_by` metadata flag and performs zero owner lookups.

---
issue: 1853
pr: 2104
area: ui
status: shipped
date: 2026-12-21
---
# Sidebar scope: filter the work-items list by repo, state, and pinned-first

The Fleet sidebar's work-items screen now offers a scope: pick a lifecycle state (building, verifying, queued, failed, parked, merged) or turn on "pinned first" to lead the list with agent-pinned items. While any scope choice is active, archived items are excluded from the list and pinned items lead it; "Clear scope" removes the choices in one click. An unset scope is no selection — the list stays unrestricted, exactly as before — and clearing a choice that was never set changes nothing.

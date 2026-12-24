---
issue: 1646
pr: 2954
area: fleet
status: shipped
date: 2026-12-22
---
# Session-centric fleet view: `GET /api/work-sessions`

The serve JSON API now answers from the sessions' point of view: one
session per issue, with a stable `ws-…` id derived from the issue's
identity (never from a worktree path), so deleting a worktree never orphans
its session and its history. The list route groups sessions by normalized
repo identity — an https clone, an ssh remote, a local path and a plain
slug of the same repository all fold into one group — and by lifecycle
badge, with `?repo=` and `?status=` narrows; the detail route returns one
session's full fold. A no-isolation task is a first-class session like any
other, and the read is gated by its own `read:work_sessions` scope.

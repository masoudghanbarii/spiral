---
issue: 189
pr: 768
area: runs
status: shipped
date: 2026-12-16
---
# Archived work-item view with an explicit restore path

`POST /api/items/{item}/archive` (body `{"confirm": true}`) appends one
`archived` span — the append-only store is never rewritten — and the
fold answers `archived`, remembering the pre-archive state; later
ambient spans fold back to `archived` with no fake transitions, so the
item cannot regress mid-loop. `POST /api/items/{item}/restore` refuses
an unarchived item with an explicit 409 `not_archived` (never a silent
no-op) and folds back to the archive moment's state (`queued` for a
never-started one). Both endpoints are loopback-only, sharing the
retry action's `runs` write permission and double-submit window.
`/api/workitems` gains `?status=`: default reads keep every item
(archived never dropped); filtered reads serve the listed states with
`archived` beside `closed`/`parked`/`rolled_back`. The dashboard adds
an **Archived work items** board with restore buttons, an archive
column on the items table, and never a pipeline-stage stop.

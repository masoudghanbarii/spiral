---
issue: 193
pr: 765
area: runs
status: shipped
date: 2026-12-16
---
# failed-run diagnostic logs in the dashboard, the JSON API and the desktop app (#193)

A failed (or parked, interrupted, partial, rolled-back) item's diagnostic log is one click away everywhere: the fold's `ItemView.failure_log` names the stop run's canonical run-log file under `logs/runs/`; `anchored_tail` reads a capped, complete-line window ending at an anchor with a page-back pointer; `GET /api/items/{item}/failure-log` answers `{log_slices, offsets, truncated}` — terminal spans as evidence, the anchored window, the failure reason, a `missing` array and no filesystem paths, `?offset=` paging.

The dashboard card's in-page viewer and the desktop Run tab's panel read the same route/worker slice (512 KiB cap, `older lines` to page back); the panel auto-opens on a failed item and announces a rotated-away log. Backfill of items whose runs recorded no log name is out of scope.

---
issue: 1567
pr: 0
area: ui
status: shipped
date: 2026-12-24
---
# Auto-refreshing diff tabs driven by working-tree writes

The desktop app's Diff tab and the `spiral serve` JSON API now show a worktree diff
that refreshes on its own while the run is live. A per-run worktree watcher polls the
worktree directory, coalesces write bursts into ~250 ms debounce windows, and drives
incremental diff re-reads with a freshness stamp - so an editor save or a `touch` that
never produced a trace event still moves the diff.

The scroll position survives the refresh (anchored to the file region, released only
when the operator scrolls away), and annotations, selected hunks and review notes live
in the separate app-state store keyed by (file, line), so nothing unsaved is lost.
Watchers attach and dispose with the run lifecycle; no watcher outlives its run. The
serve side exposes `GET /api/items/{item}/diff` behind the `read:diff` scope and
publishes `worktree` run events carrying `{freshness, changed_files, diff}`.

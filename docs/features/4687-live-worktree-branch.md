---
issue: 4687
pr: 4699
area: core
status: shipped
date: 2026-12-28
---
# Live Git branch state for agent worktrees

`GET /api/items/{item}/branch` (scope `read:branch`) reads the branch of the worktree of the
item's newest run at the moment of asking; when that one is gone, an older run's never stands
in. The newest run is told by the time stamp in the worktree's name, not by its run number. `state` is `on_branch`, `unborn`, `detached`,
`rebase_in_progress`, `bisect_in_progress`, `merge_in_progress`, `not_a_repository` or
`missing_path`. During a rebase or bisect `branch` is the branch Git reserves, beside the
`reason`; it is `null` whenever no branch is certain. A failing Git is a `502`.
The branch recorded at dispatch is the checkout's, and is returned apart under `recorded`,
marked historical.

The desktop Inspector's Branch row shows the same read for a live run's worktree, `unknown`
with its reason when there is no branch, and names a pull request's branch as such. A run
dispatched on a detached checkout now records no base branch instead of the word `HEAD`.

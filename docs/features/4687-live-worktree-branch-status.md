---
issue: 4687
pr: 4948
area: fleet
status: shipped
date: 2026-12-28
---
# Live Git branch state for agent worktrees

Worktree branch identity is now read at query time, not remembered: `spiral_core::worktree_status` answers the live branch when HEAD points at one, and reads detached HEAD, mid-rebase, mid-merge, unborn, not-a-repository, missing-path and Git failures as their own states — never a recorded name. `GET /api/items/{item}/worktree_branch` serves it with an explicit unknown wording, the `/diff` payload carries it, and the desktop Inspector's Branch row paints the live read the change view returns.

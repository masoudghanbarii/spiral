---
issue: 177
pr: 181
area: runs
status: shipped
date: 2026-12-13
---
# Empty-run gate: runs that produce no code fail instead of faking success

An agent run whose process exits clean but writes no commits is now
classified as a failure, not a success. The runner reads the run's
worktrees directly from git after the agent finishes, and a measured
zero-commit verdict stops the pipeline: no completion report, no pull
request, no merge or review, and the work item ends as failed with the
`empty-run` signature on its trail. An unmeasurable worktree never
fails a run — the gate only acts on what it can read.

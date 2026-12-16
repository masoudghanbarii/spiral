---
issue: 264
pr: 280
area: runs
status: shipped
date: 2026-12-14
---
# Batch orchestration: bounded-concurrency agent batches with retries, timeouts and a PR rate cap

You can now hand the agent a list of tasks and have it work them as a
managed batch: `spiral batch submit --items owner/repo#1,...` schedules
them so at most N run at once, each in its own fresh worktree, retried on
a fresh tree up to a budget, killed at a per-task timeout, and stopped
from opening more than a sliding-window cap of pull requests per
repository. `spiral batch status` and `spiral batch export` (and the
loopback API's `POST/GET /api/batch` endpoints) report per-task state,
attempts, durations, failures and worktrees, and export one JSON line
per task for bulk processing.

---
issue: 5306
pr: 5830
area: ui
status: shipped
date: 2026-12-30
---
# Follow the latest file and mark frozen paths in a run's diff

While a run works in its worktree, "Follow latest" reads the diff every two
seconds and opens it at the file written last. A file under the repository's
frozen paths (`factory/factory.toml` on the base branch) reads `frozen` in the
error color, in a live diff and in a pull request's.

---
issue: 1656
pr: 2946
area: core
status: shipped
date: 2026-12-24
---
# Worktree snapshot cache with a generation counter

The worktree module keeps a per-worktree snapshot cache whose reads and
writes are fenced by a generation counter: a stale reader sees its
generation superseded and re-reads or fails closed instead of
overwriting newer state. The API is pure over the cache store, so run
code asserts on generations rather than wall clocks.

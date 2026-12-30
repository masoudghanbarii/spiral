---
issue: 5299
pr: 5341
area: core
status: shipped
date: 2026-12-30
---
# Worktree branch ownership through rebase and bisect

A worktree stopped in a rebase or bisect reports the branch Git reserves for it, from
`GET /api/items/{item}/branch` and in the desktop Inspector's Branch row. That row carries a
badge for a live run's worktree: `owned` (HEAD is on the branch), `reserved` (a rebase or
bisect holds it) or `unknown`. Branch names are never trimmed of Unicode whitespace.

---
issue: 3783
pr: 3786
area: ui
status: shipped
date: 2026-12-24
---
# Follow a run's log in the GPUI shell

The Inspector shows the run's newest command, its worktree, stream age and
context size. "Open conversation" shows the whole run as block cards: what the
agent said, each command with its time and exit code, and the output. It follows
a live run, and secrets are redacted.

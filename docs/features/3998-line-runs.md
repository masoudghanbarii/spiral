---
issue: 3998
pr: 4350
area: factory
status: shipped
date: 2026-12-26
---
# A factory line runs, from prompt to release

`spiral factory line run` takes a prompt through the project's line: agents
write and review in a worktree of the run's own, Spiral opens the draft pull
request, waits for checks, merges the reviewed commit, releases it and tells
Slack, Jira or Linear. A step without its grant waits and says what it lacks.
A person can answer or waive from outside, and a run that was cut off goes on
with `spiral factory line go`.

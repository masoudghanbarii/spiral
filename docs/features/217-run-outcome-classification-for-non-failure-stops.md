---
issue: 217
pr: 545
area: runs
status: shipped
date: 2026-12-15
---
# Run outcome classification: non-failure stops never read as failures

One structured classifier (`scorecard::classify_outcome`) answers "is
this run a real failure?" for every consumer — metrics, retry, the API
— stamping each scorecard beside its outcome, never string-matching.

Runs that stop on purpose stop reading as failures: the agent marks
`.spiral-status` in its worktree before a clean exit — `split` (this
run shipped its portion of divided work; the item folds `Partial` and
waits) or `no_change_needed` (agreeing with the measured no-op; the
item folds `Closed`). A harness-ended run — limit kill, signal, outside
terminator — finishes `interrupted`, never failed (legacy `timeout`
still reads). The measurement always outranks the mark: gate refusals,
the silent empty run and a marked run's failed actions stay failures.

The vocabulary ships everywhere: fleet metrics gain `split_rate`, the
retry plan refuses the stops by state, and the dashboard, theme and API
filter all speak `interrupted` / `split` / `no_change_needed`.

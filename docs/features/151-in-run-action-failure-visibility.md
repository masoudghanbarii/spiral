---
issue: 151
pr: 275
area: runs
status: shipped
date: 2026-12-14
---
# Per-action failure visibility in run logs, states and scorecards

Every discrete agent action inside a run — a file edit, a shell command,
a tool call — lands in the run's log stream with its explicit outcome
recorded: `succeeded`, `failed` or `ambiguous`, taken from the record
itself and never inferred from an exit code (file edits and tool calls
have none). A failed action fails the work item and masks the run's
reported success — in the state fold, on the run scorecard and among the
failure signatures — and an ambiguous action (an empty change list) is
surfaced for review instead of quietly counting as a success, so no green
run hides failures inside it.

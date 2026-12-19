---
issue: 257
pr: 456
area: runs
status: shipped
date: 2026-12-14
---
# Run outcome taxonomy: interrupted and no-change-needed, with the failure classifier

Run scorecards now carry two first-class non-failure stops beside the existing
outcome vocabulary: `interrupted` — a run whose agent left without a recorded
finish (the process died with the daemon) — and `no_change_needed` — a run whose
only stop reason was the measured empty worktree. An explicit failure classifier
(`Outcome::is_failure`) decides what counts as a failure in one place, so the
two stops never inflate the fleet's failure rate; the metrics table gains
`no_change_rate` and `interrupted_rate`, making a restart's loss visible instead
of hiding behind an eternal in-flight.

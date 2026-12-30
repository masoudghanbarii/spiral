---
issue: 5293
pr: 5423
area: factory
status: shipped
date: 2026-12-30
---
# A run is measured from where it started

Switching branches in your checkout while an agent works no longer counts the
old branch's commits as the run's own. The empty-run, churn and diff-size
checks and commit attribution read only what the run added.

---
issue: 349
pr: 2061
area: ui
status: shipped
date: 2026-12-20
---
# Turn-scoped activity indicators in the live run view

The Run tab's status row now reports what the *current turn* is actually doing
rather than the run's overall status. A step that fails or is rejected settles
the indicator right away, so an operator watching the fleet never sees a
"working" signal on a run that has already stopped making progress.
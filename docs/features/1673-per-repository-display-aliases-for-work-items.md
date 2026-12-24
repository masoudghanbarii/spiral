---
issue: 1673
pr: 0000
area: ui
status: shipped
date: 2026-12-22
---
# Per-repository display aliases for work items

The app can now rename any work item with a short label of its own — "spiral
core", not "masoudghanbarii/spiral#11" — and that label follows the item
everywhere the app names it: the fleet list, the inspector and the run view.
Aliases live in a lock-guarded JSON table beside the trace store, are set from
the command palette (Cmd-K, "Alias: rename the selected item"), are stamped as
spans that replay cannot fold away, and are pure display: every API, span and
run still carries the raw issue identity.

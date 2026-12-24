---
issue: 235
pr: 235
area: verify
status: shipped
date: 2026-12-15
---
# Deterministic merge-gate tripwire in observe mode

A pull request's diff is now checked against declarative tripwire
rules before anything about it is trusted: `spiral gate evaluate`
reads the PR's diff, matches each rule's path globs, added-line
content patterns and size caps (deterministic — no judge, no grace
window), and `spiral gate apply` posts one idempotent verdict comment
and labels the fired rules (`gate-*`, one label per rule id) with
stale-prefixed labels cleaned first. The shipped rules watch the
frozen paths, CI workflow edits and outsized diffs. The gate starts
in `observe`: every evaluation is recorded (spans, panel, and
`GET /api/merge_gate`), fired rules are reported, and nothing holds —
promoting to `enforce` (where a fired rule holds the merge) is a
deliberate factory change the operator makes after reading the
observe record.

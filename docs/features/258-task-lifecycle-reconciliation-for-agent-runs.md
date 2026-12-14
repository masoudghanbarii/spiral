---
issue: 258
pr: 444
area: verify
status: shipped
date: 2026-12-14
---
# Task-lifecycle reconciliation for agent runs

When the tracker and the Git host drift apart — a lost webhook, an unseen
review event, a check result the dashboard never showed — the verifier
now re-derives the truth instead of waiting for a fact that already
happened: pull requests read back reconciled bounded and idempotently
(a merged one records the merge, an unread-able one is reported, never
silently closed), review histories are ordered by the host's submission
time so a lost read never counts as an approval, and the newest CI check
conclusion is surfaced on the work item itself. Switching a run's model
source no longer carries unvalidated effort settings across providers:
compatible ones are kept, unsupported ones reset to the destination's
default or drop, so a misconfigured run fails before it starts instead
of mid-flight.

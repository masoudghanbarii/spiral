---
issue: 131
pr: 171
area: core
status: shipped
date: 2026-12-13
---
# Integration event triggers for configurable automations with merge handoff tracking (#131)

Anyone can now define automation rules over the events Spiral already ingests:
a pull request merged, CI completed, an issue labeled or closed, a release
published. Each rule scopes itself by repository, work item or label and either
moves the work item to a chosen pipeline stage or only records the decision.

Merge handoff tracking keeps the automations honest across a re-opened PR: every
work item carries its freshest merge's PR, and a stale PR's closure is skipped
on the record instead of misfiring or blocking a later PR.

The feature is strictly opt-in: `spiral triggers up` migrates a store, and until
then ingest behaves exactly as before; the rules are also readable and managed
from the loopback API and the desktop app's Triggers screen.

---
issue: 129
pr: 168
area: core
status: shipped
date: 2026-12-13
---
# Human review gate before merge

A factory target can now require a human approval before anything ships:
work that finished verification waits in a review-pending state, with a
round opened for one reviewer and a token that names that turn. The
dashboard's reviews ledger shows the open rounds and the recorded
decisions, and a decision API records approve, reject or dismiss — the
merge lands only once the round is approved, and a refusal (or a later
superseding decision) is itself part of the trace.

---
issue: 182
pr: 000
area: intake
status: shipped
date: 2026-12-15
---
# Durable Git sync source storage with reconciliation of open PR rows

Every watched repository's sync plane now has a durable, versioned record:
its generation counter, event cursor, active claim and durable inbox survive
restarts, and a webhook burst commits in one write before anything processes.
Open PR rows the tracker believes unresolved converge against the Git host on
a bounded, idempotent, rate-limit-aware reconciliation pass that is serialized
across replicas — deleted repositories and removed PRs surface as named sync
errors, never as silent closures, and the run scorecards stay consistent with
the JSON API's counts because both read the same folds.

---
issue: 243
pr: 531
area: runs
status: shipped
date: 2026-12-15
---
# The diff-size guardrail: oversized agent changesets are refused before anything could publish

An agent run whose changeset measures above the operator's reviewable budget now
fails in the build phase — no pull request, no verify, no review, no merge. The
refusal note names the actual counted lines, the configured limit, the top
contributing files and the exclusions that were applied, so the next run knows
exactly what to shrink.

The budget is a factory decision: `[diff_guard]` sets `max_diff_lines`
(2000 by default) and the exclusion globs — lock files and generated snapshot
churn never count toward it — and every `[[target]]` can carry its own
`max_diff_lines` override for repos with different diff budgets. Like the
empty-run and anti-churn gates, an unreadable measurement never fails a run:
the guard judges only what it could measure.

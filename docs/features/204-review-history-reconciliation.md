---
issue: 204
pr: 746
area: verify
status: shipped
date: 2026-12-16
---
# review-history reconciliation with authoritative reviewer decisions

Spiral now folds a pull request's fetched review history into one
authoritative reviewer decision at verify time, and the work item carries
that decision (`approved`, `changes_requested`, `none` or `unknown`) in its
trace — updated in the background after every run, not only inside one
run's output.

Recorded review events (a webhook rejection or dismissal) are hints: when
the fetched history contradicts them, they no longer veto a newer approval
or block a merge. A failed lookup records `unknown` — routed to the retry
path, never misread as an approval or a block.

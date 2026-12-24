---
issue: 1699
pr: 2937
area: fleet
status: shipped
date: 2026-12-22
---
# Environment-eligibility and fallback visibility in the assignment map, API and desktop

Every environment evaluation the daemon makes — eligible or not — lands in
the work item's trace with a machine-checkable reason code, a human message,
the observed values and the evaluation timestamp, and every rejected candidate
is carried, not just the chosen one. A reassignment without a fallback span
naming the rejected environment, its reason and the replacement is
unspellable; recovered environments are reevaluated with old records marked
stale. The JSON API exposes the record at `GET /api/items/{item}/eligibility`
— verdicts and reason codes serialize machine-readably, and the desktop UI
shows verdict and reason inline with hard and soft conditions distinguished.

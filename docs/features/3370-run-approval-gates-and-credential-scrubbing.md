---
issue: 3370
pr: 7373
area: runs
status: shipped
date: 2027-01-02
---
# Run approval gates and credential scrubbing

Factories can declare `approval_policy` rules that pause a mid-run tool action in `awaiting-approval` until an operator approves or denies it from the dashboard API, with denial failing the run for a structured reason. Agent output and stored spans are scrubbed of credentials before they reach the trace log, and stale or unacknowledged runs stay visible until an operator confirms they stopped.

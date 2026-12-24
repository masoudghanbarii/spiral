---
issue: 174
pr: 528
area: runs
status: shipped
date: 2026-12-15
---
# Follow-up steering on the rerun flow (issue #174)

A retry of a failed run can now carry a short follow-up message that reaches the
next attempt's prompt — no new job, no new API route. The existing retry
endpoint (`POST /api/runs/{item}/retry`) accepts an optional `follow_up` body
param that rides the `retry_initiated` span's attrs; the runner's idle-pass
reconcile serves the ticket into the same work item's queue (normal priority,
restart-safe, never twice), materializing the issue's live context beside the
steering; and the builder prompt renders the message in its own block — the
original issue material stays, the steering augments it. The timeline shows the
steering on the retry ticket, the queue's serve marker and the attempt's start
span; an in-flight run refuses steering with the endpoint's own 409.

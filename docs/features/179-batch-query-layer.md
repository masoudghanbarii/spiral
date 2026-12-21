---
issue: 179
pr: 518
area: fleet
status: shipped
date: 2026-12-14
---
# The fleet listings answer in one batched query

Every fleet view — the queue snapshot, scorecards, reviews, sessions,
stage history, metrics and the CLI's fleet passes — reads the trace store
in one bulk query instead of one query per work item, so the dashboard's
polling stays fast as the fleet grows: a 100-item listing issues 1 store
operation (it used to issue 101) and measures 4.5x faster. Large explicit
identifier scans are served chunked (200 ids per fetch) without dropping
anything. Each queue response states how many store operations it took
(`trace_reads`), the observable that keeps the pattern from sneaking
back.

---
issue: 253
pr: 517
area: runs
status: shipped
date: 2026-12-14
---
# Check-run publishing for the verification lifecycle

A verification showed up only as a bare commit status: the pull
request's checks section had nothing to watch — no spinner while an
assessment ran, no green or red to read after it delivered. Every
verification status write now also publishes its check-run twin on the
exact commit it verifies — `in_progress` while the assessment runs, a
terminal `success`/`failure` when the verdict lands. The run carries a
stable, deterministic external id, so a retried or replayed publish
recovers the run it already made instead of duplicating it; terminal
stands are respected (a delayed pending never reopens a delivered
result, a replayed failure never downgrades a completed success), and a
new push supersedes the previous cycle's still-running spinner as
`cancelled` instead of leaving it pending forever. Permission refusals
retry a bounded number of times before surfacing as a typed error;
every other failure reports immediately.

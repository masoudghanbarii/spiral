---
issue: 256
pr: 514
area: runs
status: partial
date: 2026-12-14
---
# Run lifecycle resilience: attribution, snapshot, terminal gate

Every run record now snapshots the model its first attempt resolved
(`model`, the chain entry at start, with `model_source`), so a later
change of the workspace default never rewrites a run's history. Failed
HTTP exchanges carry a structured `error_source` — provider quota,
platform billing, provider application error — plus a bounded
`provider_detail` holding the original non-HTML error body's opening,
and token-authority refusals keep the endpoint's own words in their
typed reason. The state fold's terminal phases (merged, released, live,
closed, rolled back) cannot be dragged back to building by a bare run
record; only an explicit phase signal restarts a delivered item.

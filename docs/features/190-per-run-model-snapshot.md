---
issue: 190
pr: 767
area: runs
status: shipped
date: 2026-12-16
---
# Per-run provider and model snapshot, end to end

Every run record now answers "which model was requested, and which one
actually produced?" as distinct fields: the requested model is resolved
once at queue time (the intake snapshot) and stamped again at dispatch,
while the scorecard carries `model_requested`, `model_executed` and
`reached_sdk` — so a fallback promotion reads as exactly that, and a run
halted before the SDK produced is filterable from a completed run. The
queue snapshot and the assignment map surface the same attribution per
row, and the snapshots ride the traces, not live config: changing the
workspace default or the model catalog mid-flight rewrites nothing.

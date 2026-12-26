---
issue: 3794
pr: 3794
area: repo
status: shipped
date: 2026-12-25
---
# CI throughput: pull-request shards, second runner, scripted cancel policy

Pull-request full checks now run as three parallel shards (`lint`, `cargo`,
`tests`) instead of one serial job, so a second runner (or any third) works on
the same PR at once; burst nights queue roughly half as long and a PR's wall
is its slowest shard rather than position-in-queue × ~6 minutes. Cancel and
rerun are a scripted policy (queued dead-PR runs cancel; orphaned phantom-red
runs rerun once), replacing ad-hoc manual sweeps. The checks themselves are
unchanged - the shard union is exactly what `full` ran before
(docs/adr/0003-ci-throughput.md).

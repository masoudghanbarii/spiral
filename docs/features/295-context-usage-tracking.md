---
issue: 295
pr: 1150
area: core
status: shipped
date: 2026-12-18
---
# Context-usage tracking with compaction-aware bucket selection

Spiral's trace store now meters each run's context usage: `context_usage`
observations name a token bucket, a filling and a reading, and a
`context_compacted` event is recorded when a bucket's same-role fill
drops more than 30% between readings. The scorecard reads each run's
meter back the way the runner would live — the most recently active
agent-role bucket when the profile switches buckets, never the stale
default nor a pinned maximum, falling back to the maximum only when the
run recorded no agent-role reading — so a condenser's small footprint
never misreports the agent's fill. Every scorecard, the run-detail line
and the dashboard's scorecard table now carry the run's peak fill,
final fill and compaction count, and `/api/scorecards` serves all
three.

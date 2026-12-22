---
issue: 336
pr: 0
area: core
status: shipped
date: 2026-12-19
---
# settings-fetch resilience: provenance-marked fallbacks and capped retry

A settings read that fails no longer masquerades as the truth: every
answer carries a `Freshness` provenance (`Fresh` or `Fallback`), a
fallback names when the last success was, and it is never cached as
fresh (zero TTL) nor allowed to raise decision prompts (`may_prompt`
is false on fallback). Retry follows a capped exponential backoff —
starting at one second, doubling, capped at ten — so one outage
neither strands the app on stale data nor hammers the source.

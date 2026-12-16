---
issue: 209
pr: 0
area: delivery
status: shipped
date: 2026-12-16
---
# Observability integration catalog: webhooks and metrics adapters fed from the state fold

A catalog file (`observability.toml`, resolved by `--observability`, then
`SPIRAL_OBSERVABILITY_CATALOG`, then the cwd) names webhook endpoints and
Prometheus adapters per event filter, with rate ceiling and per-push
timeout. Serve folds the store each interval, turns each moved item into a
snake_case event and delivers it once per destination: a bounded queue
(full queues drop and count, never stall the fold), a rate ceiling, and a
seen-set so re-ingested items never re-emit under one catalog generation.
Delivery is one bounded attempt per event through the sandboxed curl edge;
the credential's env-var value rides only at push time, never persisted.

The delivery health lands in `<home>/observability/health.json` each pass
(atomic, owner-only) and feeds `GET /api/integrations` (the resolved
catalog merged with per-destination counters), the ungated
`GET /metrics` and the dashboard's Integrations screen. Absent or
foreign-schema files read as the empty posture.

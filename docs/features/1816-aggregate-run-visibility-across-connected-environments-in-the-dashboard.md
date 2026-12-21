---
issue: 1816
pr: 2110
area: ui
status: shipped
date: 2026-12-21
---
# Aggregate run visibility across connected environments in the dashboard

The dashboard's default run list now aggregates spans from all connected
environments instead of showing only the local environment. Each run is
identified by an environment-qualified key (environment identifier + run ID),
preventing ID collisions across multiple daemon endpoints.

Run references in links and replies route through these qualified keys.
Unreachable environments display a staleness state rather than silently
reporting "closed" — operators can distinguish between a genuinely closed
run and one whose environment has gone offline.

Single-environment deployments render identically to the previous behavior:
the environment field is optional and defaults to `None`, and the dashboard
falls back to the existing layout when only one environment is connected.

The implementation adds an `environment` field to the `Span` struct, extends
the ingestion pipeline to carry an environment identifier per span, and
threads this through the sync planning and daemon sync passes. Future work
will extend run-keyed structures (queue snapshots, assignment maps,
scorecards) and update the JSON API to accept environment-qualified keys.
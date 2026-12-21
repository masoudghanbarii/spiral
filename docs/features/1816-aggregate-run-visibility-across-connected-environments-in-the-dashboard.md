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
preventing ID collisions across multiple daemon endpoints. Run references in
links and replies route through these qualified keys.

Unreachable environments display a staleness state rather than silently
reporting "closed". Single-environment deployments render identically to the
previous behavior. The implementation adds an `environment` field to the
`Span` struct and extends the ingestion pipeline to carry an environment
identifier per span.
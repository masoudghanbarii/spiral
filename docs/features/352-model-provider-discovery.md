---
issue: 352
pr: 2062
area: core
status: shipped
date: 2026-12-20
---
# Model provider discovery: endpoints, live probes, cache, and the liveness-aware fallback chain

A model provider can now be declared in `factory/factory.toml` (`[[providers]]` with
name, URL, kind and optional auth), and `spiral serve` / `spiral models providers` probe
each one live — `/api/tags` for local, `/v1/models` for remote — to answer reachability,
model count and last probe time. Probed listings land in a TTL'd discovery cache that is
invalidated the moment a connection opens or closes (not only when the TTL expires), the
fallback chain deprioritizes — never drops — entries discovery cannot vouch for, and the
dashboard plus `GET /api/providers` surface the provider-status view. Model identifiers
with slashes and colons survive parsing untouched.
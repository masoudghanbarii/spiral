---
issue: 339
pr: 2055
area: core
status: partial
date: 2026-12-19
---
# Run lifecycle controls with stale-lease recovery

Adds pause, resume, and cancel commands for agent runs with ownership leases
that expire after a TTL, allowing recovery after daemon or agent crashes.

Operators can pause runs at turn boundaries, resume from the last clean
boundary, and cancel with workspace cleanup. Stale leases are automatically
reclaimed after TTL. Session state versioning supports forward migration,
cache TTL tracking records cost impact of resumed runs, and mid-turn cancel
detection snapshots clean boundaries for safe recovery.
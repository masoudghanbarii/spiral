---
issue: 1839
pr: 2107
area: ui
status: shipped
date: 2026-12-21
---
# Routable LAN endpoint selection for dashboard advertisement

`spiral serve` now reports a routable LAN advertisement alongside the loopback URL: the selection picks a globally routable interface address (link-local 169.254/16 and fe80::/10 filtered out per family), falls back to a labeled last-resort endpoint on isolated machines, and always honors an explicit operator bind. The server itself still binds loopback only and refuses foreign binds — the advertisement is informational, for future LAN pairing surfaces.
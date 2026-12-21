---
issue: 362
pr: 2075
area: ui
status: shipped
date: 2026-12-20
---
# Dashboard health probe and route-permission matrix contract

`GET /api/health` reports real readiness instead of a bare 200: it opens
the trace store the way the server does, reads the item index, and
answers `200 {"status":"ok"}` when the backend can actually serve, or
`503 {"status":"degraded"}` with a truncated reason when it cannot. The
route is gated like the other diagnostic routes — a new `read:health`
scope — so unauthenticated probes get a 401 and scoped credentials work
end to end.

The dashboard's two route tables (dispatch arms and permission entries)
are now held to one source of truth by a contract test that scans
`serve.rs`: every dispatched `/api` route needs a permission entry (a
documented ungated allowlist covers static pages and the metrics
scrape), duplicates fail, and the test caught five drifted routes — the
corrupted-items and error-slots families — which now have permission
entries.

---
issue: 1599
pr: 3098
area: ui
status: shipped
date: 2026-12-23
---
# Operation-handle flow for long operations in the dashboard API (#1599)

A cold scan or slow view submitted to the dashboard API no longer holds the
request open: `POST /api/operations` enqueues the work and returns a handle
(`{id, state, timeout_class_s}`), `GET /api/operations/{id}` reports the state
and the settled result, and `GET /api/operations` lists every operation. A
cold scan outlives the short read timeout and is retrieved through the handle;
each operation class carries its own timeout (5 s views, 10 s maps/scorecards,
120 s cold scan), unknown classes, missing adapters and failed operations all
answer with visible typed errors, and the state vocabulary matches the one the
desktop renders.

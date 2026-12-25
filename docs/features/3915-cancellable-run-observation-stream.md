---
issue: 3915
pr: 3937
area: runs
status: shipped
date: 2026-12-25
---
# Cancellable run observation streams

A live run stream's consumer (a dashboard panel, a script, a disconnecting HTTP client) can now cancel its subscription explicitly: the operation is idempotent, quiet on finished or resource-free streams, safe while a producer is emitting, and releases the subscription at once. Disconnecting a client stops its stream; run state and scorecards are never touched by a cancel.

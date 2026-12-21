---
issue: 2029
pr: 2293
area: runs
status: shipped
date: 2026-12-21
---
# Live run event streams: ordered buffering, boundary flushes, fencing (issue #2029)

A `GET /api/stream?item=<ref>&events=1` WebSocket subscription now carries a
continuous per-run event feed — span-activity ticks, every state-fold
transition, and health ticks — instead of the one-shot snapshot plus pings.
Publishes are batched into single transport writes with a flush only at
boundary events (state transitions, gap markers, stream close), so a fast
span fold no longer trickles at transport latency.

The pipeline is a bounded, ordered ring per work item: producers (the
span-ingest watcher) never block the append-only trace store, a consumer the
store outpaces reads an explicit resync marker naming the lost range instead
of a silent skip, sequence numbers let a reconnecting client replay from its
acknowledged floor (in order, gap markers preserved, snapshot sync when the
floor fell out), and reconnecting with the same session id fences the stale
writer so exactly one writer publishes a run's events.

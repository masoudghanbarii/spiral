---
issue: 1777
pr: 2612
area: core
status: shipped
date: 2026-12-21
---
# Session-scoped lookup-cache invalidation and metrics

The shared lookup cache is now keyed by (session id, factory version) so two sessions never share entries, and each session carries a generation counter that makes a stale fold's insert fail instead of overwriting a newer value. `invalidate_session` clears exactly one session, `reap_settled` evicts entries and counters for settled sessions under a budget, and every lookup reports hit/miss stats through `/api/metrics` (CLI prints an empty cache block for parity).
---
area: core
issue: 339
title: Run lifecycle controls with stale-lease recovery
---

# Run lifecycle controls with stale-lease recovery

## Summary

Adds pause, resume, and cancel commands for agent runs with ownership leases
that expire after a TTL, allowing recovery after daemon or agent crashes.

## User-visible changes

- Operators can now pause in-flight runs at turn boundaries
- Operators can resume paused runs from the last clean boundary
- Operators can cancel runs and clean up workspace directories
- Stale leases from crashed processes are automatically reclaimed after TTL
- Session state versioning allows forward migration across versions
- Cache TTL tracking records cost impact of resumed runs after cache expiry
- Mid-turn cancel detection snapshots clean boundaries for safe resume

## Implementation

New `run_control` module in `spiral-core` with:

- `RunCommand` enum (pause/resume/cancel)
- `OwnershipLease` and `LeaseRegistry` with TTL-based stale detection
- `SessionState` with schema versioning and migration
- `CacheTracker` for prompt cache TTL monitoring
- `WorkspaceCleanup` for terminal state cleanup tracking
- `TurnBoundary` for mid-turn cancel snapshot recovery

All implementations follow the purity constraint (ADR-0001 D2): no I/O, no
clock, no process spawning. Time is passed as a parameter for testability.

## Tests

5 regression tests covering lease recovery, session migration, cache expiry,
lease cleanup, and turn boundary snapshots.
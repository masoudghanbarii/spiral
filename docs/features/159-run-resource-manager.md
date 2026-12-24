---
issue: 159
pr: 0
area: runs
status: shipped
date: 2026-12-21
---
# Run resource manager: process isolation, usage telemetry, and verified teardown

The run resource manager wraps step execution with three guarantees: every
step spawns into its own process group so a kill reaps the whole tree, a
background heartbeat emitter reports incremental usage during long runs, and
cancellation sends SIGTERM → SIGKILL then verifies no orphans remain before
releasing the execution slot. Operators see the run is alive via heartbeat
spans, and subsequent jobs cannot be blocked by orphaned children.
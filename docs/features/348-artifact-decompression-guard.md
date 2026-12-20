---
issue: 348
pr: 2060
area: factory
status: shipped
date: 2026-12-19
---

# Streaming decompression guard for artifact unpacking

Implements a streaming decompression guard that enforces size budgets during artifact unpacking to prevent memory exhaustion from maliciously compressed payloads (zip bombs).

**New module:** `spiral_exec::artifact_guard` streams gzip decompression in 64 KiB chunks, aborting immediately when the cumulative output exceeds the budget. Uses the system `gzip` command via subprocess (ADR-0001 D13 dependency constraints).

**Factory definition:** Added `max_artifact_inflated_bytes` field to `Budgets` (default 1 GiB).

**Tests:** 7 regression tests covering budget enforcement, early rejection, zero-budget handling, and stats reporting.
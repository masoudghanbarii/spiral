---
issue: 1921
pr: 0
area: core
status: shipped
date: 2026-12-21
---

# Clear-aware patch-merge semantics for the live run view

## Problem

The live run view displays derived fields from raw span data. When a raw field is cleared (`null`), its derived fields must also be invalidated—never showing stale values.

## Solution

A pure merge layer (`run_view_merge.rs`) that distinguishes omitted from cleared fields, invalidates all transitively-dependent fields on clear (full-closure traversal), and recomputes from current state only.

## Implementation

`apply_patch(fields, patch)` returns updated fields and changes (`Set`, `Cleared`, `Derived`, `Invalidated`). Dependency map covers `command_summary`, `detail_line`, `tool_call_id` and is extensible.

## Testing

Six regression tests: omitted field, clear→invalidate, full-closure invalidation, clear-then-set uses new value, fold cannot bypass merge, dependency map coverage.
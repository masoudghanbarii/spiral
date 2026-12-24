---
issue: 156
pr: 278
area: verify
status: shipped
date: 2026-12-14
---
# Deterministic test-timing infrastructure for timing-sensitive suites

The suite gains `spiral-test-timing` (std only): the injectable `TestClock`
with a wall and a virtual clock (sleeps advance simulated time instantly),
a readiness gate that replaces arbitrary delays with a signalled barrier, a
build-once cache for expensive shared fixtures, and timeout-headroom
validation that rejects under-margined configurations at setup. The shipped
poll loop (`wait_for`) is refactored onto the clock — the wall clock ships,
tests inject the virtual one — and the last arbitrary test sleep
(`begin_drain_wakes_a_parked_serve`) is gone. Regression suites
demonstrate no-sleep-under-load, concurrent-startup races, timestamp
ordering, build-once counting and headroom rejection on the harness itself.

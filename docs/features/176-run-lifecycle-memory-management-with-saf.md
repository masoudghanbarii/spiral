---
issue: 176
pr: 776
area: runs
status: shipped
date: 2026-12-16
---
# Run-lifecycle memory management with safe time parsing and shared handler logic

The long-lived server no longer holds a slot for every run it ever served: the
dashboard's retry/force-start/archive/restore guard drains expired in-memory
run slots on a fixed schedule with a pure retention policy, so process memory
tracks the work in flight — including runs that completed somewhere else and
never released their slot.

Malformed, multibyte or absurd-magnitude timestamps from any producer are
answered with typed errors and dropped rows through the ingest edges, never a
panic — the hand-rolled clock's layered safety contract is pinned by
regression tests.

The five conversation routes share one handler plumbing (one JSON sender, one
refusal shaper, one session-id read, one locate-or-404, one append): identical
inputs get identical answers on every edge, and a fix reaches them all at once.

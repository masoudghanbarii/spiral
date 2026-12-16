---
issue: 220
pr: 546
area: core
status: shipped
date: 2026-12-15
---
# Harden file I/O and subprocess capture against corruption, exhaustion, and races

An interrupted write can no longer corrupt the trace store: the ingest
cursors are replaced atomically (temporary file, flush, rename), so a
crash mid-write leaves the previous positions whole instead of a
truncated document, and agents' trace files are appended under a
per-store lock that stops concurrent writers from interleaving partial
lines or double-appending a span.

The store also stops guessing when it cannot read: a missing cursor
still means "start fresh", but an unreadable or corrupt cursor is
surfaced as a typed error instead of silently resetting the positions,
and a failed stamp write can never blank the known run-log stamps.

Finally, one daemon-log pass reads a bounded window past its cursor —
complete lines only, whatever the log's size — so a runaway daemon log
can no longer exhaust a pass's memory; an oversized line counts as one
lost record and the pass keeps moving. (Stderr capture: issue #255.)


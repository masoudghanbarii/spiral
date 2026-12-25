---
issue: 1565
pr: 3792
area: runs
status: shipped
date: 2026-12-25
---
# Chunked transcript rendering for oversized run-log lines

The live run view no longer stalls on a multi-megabyte agent reply that
arrives on a single log line. An over-long plain-text line now surfaces as
one windowed block per bounded chunk — each with its own "Show more" fold —
so the transcript keeps painting incrementally while the tail keeps up with
the log, instead of freezing the UI on one unbounded block. Typed JSON
lines keep their exact parse path, so a partial chunk never masquerades as
parseable JSON.

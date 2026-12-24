---
issue: 289
pr: 1145
area: runs
status: shipped
date: 2026-12-17
---
# Run detail that tells the truth

Every run answers "what started it" from a dedicated origin —
scheduled, manual, retry, fallback — shown as the first badge on the
dashboard and the run history, never inferred from a shared command id,
so two runs born of one automation still say their own word. A schedule
edit, on any surface that submits one, must pass the submission gate:
empty, whitespace and non-numeric input on a numeric field come back as
field-level inline messages, a cleared field keeps its stored original
(never zero-coerced), and any error leaves the stored schedule
untouched. A run detail whose source answers not-found is final — the
not-found notice shows once, alert-style, and the polling stops rather
than retrying a deleted run forever. Downloads name themselves after
their payload: gzip bytes land as `.jsonl.gz` (tarballs as `.tar.gz`),
plain history as `.jsonl`, so an extraction tool is never handed a
compressed file dressed as a plain one.

---
issue: 2031
pr: 2405
area: core
status: shipped
date: 2026-12-21
---
# Versioned run journal with capability declaration and graceful fallback (issue #2031)

Run state now has a journal contract: stores declare which journal versions
they serve up front (V1 appends, V2 adds fence-gated guarded writes),
callers negotiate before writing, and the answer is either the served
version, the snapshot fallback with a visible warning, or a typed
"requested version not declared" error — never a silently different mode.

The file-backed journal reuses the trace's JSONL discipline: one whole line
per entry, atomic sequence allocation behind a single lock, duplicate
appends deduping on `(run id, sequence)` across instances, V2 guarded
appends refused once a newer writer advanced the fence, and crash-restart
that drops the torn tail. Reads fold incrementally per read state; a byte
cursor resumes where the caller left off (snapshot mode never advertises
cursor support). The negotiated mode rides spans, stream health and the
JSON API (`journal.mode` / `journal.warning`).

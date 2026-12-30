---
issue: 5323
pr: 5831
area: runs
status: shipped
date: 2026-12-30
---
# Live run events say when they were produced (issue #5323)

Every event on `GET /api/stream?item=<ref>&events=1` now carries `ts`, the
RFC 3339 UTC instant it was produced. State and span events carry the stored
span's own time, so a reconnect or a server restart reports the same instants.
Health and worktree events carry the time the server made them. Durations come
from these stamps: a client must not substitute its own clock. An event with
no reliable instant, such as a resync marker, has no `ts`.

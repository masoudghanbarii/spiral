---
issue: 3783
pr: 3784
area: ui
status: shipped
date: 2026-12-24
---
# The GPUI Fleet screen runs on live data

The Fleet screen refreshes itself: it runs `spiral ingest` every ten seconds
and reads the issue agent's registry and queue every two, so "building" and
"queued" mean now. "Stream healthy" needs an ingest pass from the last minute.
Rows show issue titles. Clicking a row or an agent, the stage and sort chips,
both search fields (⌘F), the arrow keys and the Inspector's ✕ all work.

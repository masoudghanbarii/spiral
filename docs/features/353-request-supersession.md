---
issue: 353
pr: 2063
area: ui
status: shipped
date: 2026-12-20
---
# Request supersession: fast navigation never shows stale data or a stuck spinner

Navigating the app quickly — fleet, timeline, run view, factory, triggers, log tail — no
longer lets a slow response overwrite fresh data: every outgoing request carries a
generation token, a late answer for a superseded request is discarded whole (primary data,
error flags, timestamps and derived state included), and each stream's loading indicator
clears only when the latest request settles, so no spinner can get stuck on an old answer.
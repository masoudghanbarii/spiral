---
issue: 187
pr: 770
area: runs
status: shipped
date: 2026-12-16
---
# Persistent per-task chat with policy-checked actions

Every work item carries a persistent conversation thread — an
append-only log plus a versioned state artifact, surviving restarts —
over `GET`/`POST /api/items/{item}/chat`: message, typed request,
confirm, question, answer. Requests classify at intake (`observe` <
`mutate` < `run_command`) and gate by policy: observations execute at
once, the rest answer `202 needs_confirmation` and execute exactly once
on the confirm edge, replays idempotent (content-addressed ids: a
re-send replays, a same-id different payload is a 409). Run commands
bind a run at intake (live action vs resubmission) and revalidate at
execution; a confirmed park appends the fold's `parked` span, a
re-queue `retry_initiated` linked to its run. The conversation mirrors
to the timeline under the fold's chat barrier and never moves the item;
questions hold, answer, and expire with their fallback; every mutation
is a versioned CAS — a stale writer a conflict, never a lost update.

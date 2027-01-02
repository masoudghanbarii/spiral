---
issue: 4684
pr: 0
area: core
status: shipped
date: 2026-12-28
---
# A failed turn closes on the record, its background work still answered

A prompt error at the protocol layer stamps an `agent_turn_finalized` span -
the turn closed for new input, a continuation marker, and the ids of the tool
and subagent rows still outstanding - so the state fold moves a mid-flight
item to `failed` for input instead of building forever, and the projection
applies the background's late answers: rows update in place on continuation
turns (no duplicates), and rows that never answer heal with an explicit
outcome at the drain or the continuation's deadline.

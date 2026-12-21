---
issue: 2030
pr: 2339
area: runs
status: shipped
date: 2026-12-21
---
# Ownership-epoch fencing of run finish callbacks (issue #2030)

Every work-item run now claims a durable ownership epoch before its first
span lands (`ownership/items.json` under the store home, 0600), and a
forced takeover — a new run over a live record — advances that epoch
atomically and logs the superseded run in the record's history. Every span
the run emits carries `attrs.ownership_epoch`; the trace store's single
append path refuses spans whose epoch is no longer current, so a superseded
execution never persists anything.

The finish callback path reads the durable record fresh (never a cached
flag): a run the ledger has stepped past never emits — its whole finish
payload is quarantined under `ownership/quarantined.json` for audit, never
merged — and a payload whose fields do not all trace to one epoch is
rejected wholesale. Accounting, work-item state and scorecards therefore
only ever fold a single winning run's payload.

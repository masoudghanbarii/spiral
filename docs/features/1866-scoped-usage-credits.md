---
issue: 1866
pr: 2102
area: core
status: shipped
date: 2026-12-21
---
# Scoped usage-credit tracking with per-window redemption

Usage credits now carry scope metadata: each credit declares which usage window it applies to (or all windows, by default). The credit ledger stores scoped credits in an append-only JSONL store, and the API surfaces account-level and per-window views. The runner's credit gate redeems one window-valid or all-scope credit for each run, recording a span with the credit's id. Every redemption is auditable in the trace store.
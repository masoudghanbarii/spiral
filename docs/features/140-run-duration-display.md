---
issue: 140
pr: 227
area: fleet
status: shipped
date: 2026-12-13
---
# Run duration: one server-side total, shown in both views

Every run record now carries a server-computed `total_run_s` — the queue
entry to the terminal stamp — with its `queue_s`, `execution_s` and `wait_s`
phase split. The lifecycle dashboard's run table labels the column "total
run time" and reads the same field whether the run is live in flight or
finished in history, so the two views can no longer disagree about the same
run; the tooltip annotates the phase split so a partial sum is never
mistaken for the whole. Also fixed en route: the queue stamp never paired
for log entries that pre-date the repo/issue fields (a fold parity bug against
the Python original).

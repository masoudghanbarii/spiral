---
issue: 179
pr: 516
area: runs
status: shipped
date: 2026-12-14
---
# Batch query layer: fleet listings read the trace store in one pass

The fleet listing endpoints (the `/api/workitems` queue snapshot, the
`/api/scorecards` run listing, `/api/experiments`, `/api/metrics`,
`/api/stage_history` and the desktop app's fleet views) read the trace
store's item files in bulk: one `read_items` pass that chunks
identifiers at 200 per pass, reads each chunk's files in parallel across
bounded workers, and folds the returned spans into per-item views in one
walk. Per-item read loops are gone from every listing hot path, with
read-pass counts (100+ reads per listing before → 1 pass) provable from
the store. Results are byte-identical to single-item reads — same
order, same parse-error counts, empty inputs issue no reads at all.

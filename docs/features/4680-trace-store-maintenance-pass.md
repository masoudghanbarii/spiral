---
issue: 4680
pr: 4950
area: runs
status: shipped
date: 2026-12-28
---
# Trace-store maintenance: bounded passes, backoff, reclaim

The trace store is append-only, so delivered work items' span files only ever grew and every state fold re-read the whole tail. `spiral-store::trace_maintenance` adds bounded passes that compact those files: a one-span ablation against the pure fold decides every drop - a span stays only when the fold over the kept list is byte-equal to the fold over the original - and the rewrites rebuild the kind-index sidecar with the file.

Each pass runs on an explicit wall-clock budget, stops cleanly at it, batches its rewrites one commit per chunk under the store's shared append lock (ingestion waits at most one chunk flush, never the analysis), and records what it examined, skipped, deferred and reclaimed. The scheduler doubles the cadence on consecutive capped passes up to a ceiling and resets it on any pass that completes under budget; each compacted file's fingerprint lets later passes skip its analysis, so a settled store costs one hash read per file. Pass results and the current backoff ride the lifecycle payload's `maintenance` key and the dashboard's daemon panel; `spiral maintain [--budget-secs N] [--home <dir>]` runs the same pass on demand.

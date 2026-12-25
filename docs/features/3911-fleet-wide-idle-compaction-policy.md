---
issue: 3911
pr: 3965
area: core
status: shipped
date: 2026-12-26
---
# Fleet-wide idle-compaction policy

Warm per-thread agent context is now guarded by one policy: the fleet view reduces every thread to the earliest next run among its enabled tasks (disabled tasks and other threads never vote), and the compaction gate proceeds only when that earliest reuse falls outside the cache window. Every decision records a `compaction_decided` span with the thread, the window, the earliest next run and a human-readable reason — visible in the store, the fold timeline, and any dashboard that reads spans.

---
issue: 114
pr: 132
area: runs
status: shipped
date: 2026-12-13
---
# scoped credential rotation for agent runner tokens (#114)

Backfilled from merged PR #132 (2026-12-13); no feature record existed at
merge time. Extended by the additional-pitfalls pass: credential-refresh
recovery on top of the rotation ticket, guarding the eight further pitfalls
the #114 review added — recovery arms only on genuine tool-execution events,
the three refresh failure modes classify distinctly (`invalid_grant`,
`refresh_unavailable`, `connection_contended`, each with its own guidance),
the refresh budget is the refresh's own window rather than the task's
remaining time, a refreshed credential recovers a transient failure without
re-invoking the tool, no secret prints in any `{:?}`/error/log (redacted
`Debug` on `ScopedToken`/`Issued`, `recovery::scrub` on the halt path), a
renewal cannot escalate the original grant's scopes (refused before
delivery), a long task is kept alive by the proactive renewal instead of
dying at the startup TTL, and a failed publication names its failed step
and restores the previously confirmed token.

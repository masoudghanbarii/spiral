---
issue: 198
pr: 761
area: runs
status: shipped
date: 2026-12-16
---
# lock-free sync planning with attempt-tagged errors (issue #198)

Work-item state reconciliation is split into a planning half and an apply
half. Planning runs read-only (`TraceStoreReader`, `plan_eligibility` /
`plan_daemon_sync`): file reads only — no appends, no cursor writes, no
directory creation, no lock a writer ever holds; a stuck row lock cannot
stall the plan.

Every plan is stamped with a `SyncAttemptId`; every sync error is tagged
(`SyncPlanError`: transient, contention, ineligible, internal) and carries
the attempt. `safe_message` and `SyncClass.name()` never name the internal
cause — `detail()` (the log side) does — and `apply_daemon_sync` stays the
only writer, same semantics.

The work-items API reads through the reader, ships an additive `attempt_id` per request,
and classifies internal failures on the payload (`error` sanitized, plus `error_class`
and `attempt_id`) while the full cause goes to the log beside the same id. Tests pin
the window, plan/apply equality, planning under a held row lock, and the correlation.

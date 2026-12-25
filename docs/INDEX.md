# Handoff index (newest first)

- [2026-12-15 — issue #174: follow-up steering on the rerun flow — the retry body's `follow_up` param rides the `retry_initiated` span attrs, the runner's store-requeue reconcile (the force-start pattern) serves it, `queued`/`run_started` attrs record it, and the builder prompt renders it as its own block beside the triggering-comment path](handoffs/2026-12-15_issue174_rerun_followup.md) — OPEN (2026-12-15)
- [2026-12-14 — issue #182: durable Git sync source storage (`sync/` artifact: versioned source record with generation+cursor, batched durable inbox, push coalescing, claim/generation fencing, lock ordering, service-actor registry) and the bounded reconciliation of open PR rows](handoffs/2026-12-14_issue182_git_sync_source.md) — SHIPPED fced6ae (2026-12-15, v2026.12.59)
- [2026-12-14 — issue #180: agent governance — GOVERNANCE.md (hard invariants, pillars, stop rule, improvement-PR intake), the anti-churn gate (pure module + runner enforcement before run_build acceptance) and the churn stop-rule park](handoffs/2026-12-14_issue180_agent_governance.md) — PARTIAL (2026-12-14)
- [2026-12-14 — issue #179: batch query layer for the fleet listing endpoints — one-pass bulk trace reads, chunked explicit-id fetches, batch fold; N+1 eliminated from queue snapshot, scorecards, reviews, sessions, stage history, metrics and the fleet passes](handoffs/2026-12-14_issue179_batch_query_layer.md) — SHIPPED (2026-12-14)
- [2026-12-13 — issue #151: per-action failure spans (action_failed) with counters and the in-run completion mask](handoffs/2026-12-13_issue151_action_failures.md) — SHIPPED (2026-12-13)
- [2026-12-13 — issue #140: canonical run duration (total + phases) computed server-side per run; live and historical views share it](handoffs/2026-12-13_issue140_run_duration.md) — SHIPPED (2026-12-13)

# Capability index

- [2026-12-09 — agent lifecycle UI (loopback dashboard for the issue-agent fleet, incl. #38 silent-queue case)](handoffs/2026-12-09_agent_lifecycle_ui_handoff.md) — SHIPPED 15096bed (2026-12-09, v0.1.0)

# Capability index

- [`docs/capabilities.md`](capabilities.md) — generated from
  [`docs/features/`](features/README.md); one record per shipped capability.
  Change digests: [`docs/digest/`](digest/).

# Architecture decision records

- [ADR-0001: Spiral is a Rust desktop app and an autonomous software factory](adr/0001-software-factory-in-rust.md) (accepted 2026-12-10). Backlog: [`adr/0001/issues/`](adr/0001/issues/)
- [ADR-0003: CI throughput — PR shard jobs, second runner + split cargo cache, scripted cancel/phantom-rerun policy](adr/0003-ci-throughput.md) (accepted 2026-12-25)

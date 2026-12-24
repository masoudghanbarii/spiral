---
issue: 249
pr: 522
area: intake
status: shipped
date: 2026-12-14
---
# Durable event-admission ledger: redeliveries refuse after job deletion

An append-only JSONL admission ledger (`intake/admissions.jsonl`, mirroring
the claim registry's file pattern) records each consumed event under its
delivery-independent admission key — the registry identity with the webhook
body's FNV-1a occurrence hash — so a redelivery on a fresh GUID, or after
the job history it queued is deleted, is still refused. The ledger's
insert-or-check consults, appends, and re-reads with a per-attempt tag so
racing relays see exactly one admission; run ids and acknowledgement
dispositions are notes that never remove an entry (a failed acknowledgement
keeps the event consumed). Startup compaction keeps at least twice the
cooldown and fourteen days — longer than the delivery-dedupe prune and
every cooldown window — and run-less admitted entries older than an hour
are reconciled with a startup warning.

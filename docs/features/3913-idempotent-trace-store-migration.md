---
issue: 3913
pr: 3964
area: core
status: shipped
date: 2026-12-25
---
# Idempotent trace-store schema migration

The trace store records its schema version (`traces/schema.json`) and an ordered, idempotent registry migrates a store to the current shape on startup - `spiral migrate --init`, and one run before the first read of every `spiral serve` / `spiral ingest`. A populated legacy store upgrades without losing a record (a missing marker reads as v1, never as fresh), reads treat missing fields as their defaults, re-runs change nothing, and each applied migration logs its from→to versions.

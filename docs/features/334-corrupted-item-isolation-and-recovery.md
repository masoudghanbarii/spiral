---
issue: 334
pr: 2053
area: core
status: shipped
date: 2026-12-19
---
# corrupted-item isolation and recovery for the trace store and dashboard

The trace store now isolates corrupted records instead of failing the entire ingest pass. When a malformed trace record is encountered, it is recorded in a corrupted-item registry with its span ID, work-item ID (if extractable), parse error reason, and timestamp, while healthy records continue to load normally.

Users can now list corrupted items via `GET /api/corrupted_items` and delete individual items via `POST /api/corrupted_items/delete` without affecting other records. The dashboard also includes per-agent-role error slot isolation, ensuring that errors from different agents (planner, main, verifier) are stored independently and do not overwrite each other.
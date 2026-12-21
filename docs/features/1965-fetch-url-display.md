---
id: 1965
title: Fetch URL display in timeline
type: feature
status: complete
date: 2026-12-21
---

# Fetch URL Display (Issue #1965)

The fetch tool's requested URLs now appear in the timeline view, distinct from response URLs.

## Changes

### Presentation Layer (page.rs)
- Timeline displays fetch URL count after the models chain
- Shows "fetch N URL(s)" pill when URLs are present
- Uses existing `dim` styling to match other timeline metadata

### Data Layer (lifecycle.rs)
- Added `requested_urls` field to all three run builders:
  - `new_run()`: extracts from daemon log entry
  - `orphan_finish()`: extracts from finish entry
  - `ledger_only_run()`: extracts from ledger row
- Defaults to empty array when no fetch calls occurred

### Tests
- 4 regression tests in `lifecycle_fetch_enrichment_tests.rs`:
  - Run with fetch calls carries URLs through the fold
  - Run without fetch calls carries empty array
  - Ledger merge preserves requested_urls
  - Orphan finish carries requested_urls

## Related Work

This completes the fetch enrichment pipeline:
- PR #2094: URL extraction module (`fetch_enrichment.rs`)
- PR #2095: Integration into span ingestion (`ingest_daemon.rs`)
- PR #2096: UI display (this PR)
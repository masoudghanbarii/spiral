---
issue: 1644
pr: 1645
area: delivery
status: shipped
date: 2026-12-23
---

# Bundled, Hash-Verified Web Client (SPR-1410)

## Summary

Implement a versioned, hash-verified bundled web client for `spiral serve`. The client is embedded at build time, verified on startup, and exposes its state through the `/api/client` route and lifecycle payload.

## What Changed

- **`client_bundle.rs`**: new module with `ClientFile`, `ClientState` (Verified/Unverified/Unavailable), `resolve_state()`, `verify_entries()`, `pack()`, manifest JSON, version stamps, startup warnings
- **`serve.rs`**: `EMBEDDED_CLIENT_FILES` const table, `client_state()` resolver, `/api/client` route, lifecycle payload `"client"` field, unavailable page
- **`Options`**: `client_dir` field, `--client-dir` flag, `SPIRAL_CLIENT_DIR` env var
- **Scopes**: added `read:client` to `DASHBOARD_SCOPES`
- **Quality budget**: `panicking_calls` limit 2476 → 2522 (46 test verdicts in `client_bundle_contract.rs`)
- **Tests**: 24 new tests covering verification, mismatch detection, supplied dirs, legacy path, API contract

## Rationale

Embedded client with integrity verification, content-addressed versioning, graceful degradation for legacy artifacts, and external override via `--client-dir`.

## Breaking Changes

None. Backward compatible with pre-manifest artifacts through the legacy path.
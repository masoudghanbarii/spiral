---
issue: 297
pr: 1157
area: core
status: shipped
date: 2026-12-18
---
# Persistent per-user key-value preferences

Spiral now keeps each user's preferences in a backend-authoritative key-value store: one `user_state/` document per identity under the spiral home (schema-stamped JSON, owner-only permissions, a row lock serializing writers), written only through `spiral serve` — `GET /api/user_state` reads a caller's whole map (an `?ns=` filter narrows it) and `POST /api/user_state` upserts one namespaced key, stamped by the store and carrying an optional compare-and-swap token whose mismatch is an HTTP 409 that returns the current entry. Malformed names and oversized values are refused, a held lock is a retryable 503, and the route sits behind the existing credential scope gate.

The desktop app's settings become this store's offline cache: on launch the app fetches the map and merges it remote-wins (unknown keys ignored, type repairs re-uploaded, local-only choices uploaded once); onboarding's finish write-throughs the diff with the compare-and-swap token it last saw; a store that never answers parks writes in a bounded (64-entry) offline queue the settings file persists, replayed on a 30-second tick cadence; conflicts resolve last-write-wins — a newer backend value folds back into the settings, a newer local value ships as an unconditional override. The git identity stays machine-local and is never synced.

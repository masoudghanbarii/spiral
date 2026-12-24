---
issue: 296
pr: 1151
area: core
status: shipped
date: 2026-12-18
---
# Credential and session security for the served dashboard

Spiral's dashboard can now run gated by a bearer token: setting `AGENT_DASHBOARD_AUTH_TOKEN` arms a middleware that answers 401 with a named reason code (missing, malformed, unknown, expired, revoked, stale_generation) on every API route unless the request carries the master token or a minted session pair — the page and favicon stay public, and an untokenized start serves exactly as before.

The master holder mints opaque session tokens at `POST /api/auth/sessions` (a 15-minute maximum lifetime, the secret handed out exactly once, constant-time compares only) and revokes them at `POST /api/auth/sessions/revoke`; a minted session id may also ride a hardening cookie, which by itself never authenticates a request.

The legacy plaintext credential registry migrates on gated startup: each entry is sealed at rest under a store keyed by the credential's digest (the raw key never rides the disk in any form), the plaintext file is deleted, and the same presented keys keep resolving through the sealed index. Desktop transcript text is painted through a sanitizer that neutralizes terminal escape sequences and control bytes.

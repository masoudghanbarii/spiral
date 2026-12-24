---
issue: 304
pr: 2049
area: core
status: shipped
date: 2026-12-18
---
# Secret redaction for logs, errors and API responses (issue #304)

Credentials that reach Spiral's user-facing surfaces now render as `[REDACTED]` instead of the secret. A pure pattern-registry redactor (in spiral-core) scrubs the free-form fields of every stored span, the daemon log lines the ingest converts, every JSON and plain-text API response at the server's single send boundary, and the run-log tail the dashboard renders — with no new dependencies, in line with ADR-0001. Provider token shapes (OpenAI, Anthropic, GitHub, Google, Slack, Stripe, and peers), the `Bearer` scheme, JWTs and a generic high-entropy shape are registered in one place; whole-token, word-boundary matching keeps ordinary prose, ids and hashes untouched, and the placeholder is idempotent, so layering the pass never double-scrubs and span ids stay stable.

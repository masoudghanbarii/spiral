---
issue: 299
pr: 2047
area: factory
status: shipped
date: 2026-12-18
---
# Factory spec lifecycle: preflight, install, update, delete, and outcome streams

A factory spec installs and updates through one gated path: the preflight
validates the proposed TOML tables and names every change the update makes, so
a destructive one — a shrunk budget, a removed target, a frozen path added or
removed — needs the confirmation token the preview answers, while growth
applies directly. Member-protected specs refuse generic renames and patches;
the lifecycle's own preview-then-apply is the legal path. Every spec version
writes an append-only outcome stream, and the spec's delete removes the record
alone — every stream stays readable under its original id. The JSON routes and
the `spiral factory spec` verbs share one dispatcher and one contract, with a
hidden `factory qa-spec` walking all 14 lifecycle edges in one isolated store.

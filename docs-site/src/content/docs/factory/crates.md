---
title: The crate map
description: The Rust workspace layout — what each crate owns and what it may depend on.
---

The Rust workspace lives in `rust/` with exactly five crates (ADR-0001, D13). Dependencies are limited to `serde`, `serde_json` and `toml`; Phase 5 adds `sha2` and `hmac` for webhook signature verification.

| Crate | What it owns |
| --- | --- |
| `spiral-core` | Pure lifecycle domain logic — takes data and returns data: no I/O, no clock, no process spawning |
| `spiral-store` | The append-only JSONL trace store: one file per work item, the fleet day file, cursors |
| `spiral-exec` | Everything that spawns: `gh` reads/writes, the agent runner, health probes, the SSE transport |
| `spiral-cli` | The CLI edge: `serve`, `ingest`, `metrics`, `score`, `analyze`, `run`, `intake` |
| `spiral-app` | The desktop application shell (eframe/egui), headless UI tests |

The dependency direction is strict: core has no dependencies; store depends on core; exec depends on core; cli depends on all; app depends on core. Anything else needs an ADR amendment.

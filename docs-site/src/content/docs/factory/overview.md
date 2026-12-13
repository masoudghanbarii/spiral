---
title: Factory overview
description: What the software factory is and how its pieces fit — the loop engine that turns issues into shipped changes.
---

The **software factory** turns GitHub issues into shipped changes autonomously. Three pieces make the loop:

| Piece | Where | What it does |
| --- | --- | --- |
| issue-agent daemon | `~/repositories/issue-agent` (Python, outside this repo) | Receives GitHub issues and comment webhooks through a relay, verifies HMAC, dedupes, applies cooldown and cap, queues, then runs one headless OpenCode agent at a time with a model fallback chain |
| Spiral | this repo (`rust/` + the loopback dashboard) | The mission control: trace store, scorecards, metrics, the Rust intake (Phase 5) and the desktop app shell |
| Target pipelines | each watched repo | CI on pull requests; some repos add a release step and a deploy step |

## The loop, end to end

```mermaid flowchart LR
  A[Issue or comment] --> B[Webhook relay]
  B --> C[Intake gates]
  C --> D[Queue]
  D --> E[Agent run]
  E --> F[PR + CI]
  F --> G[Verdict + scorecard]
  G --> H[Release + deploy]
  H --> I[Delivery-quality score]
  I --> A
```

Each hop is a **span** in the trace store. Nothing gates a human: human input comes from `trusted_authors` and steers work; it never blocks the factory.

## Where to read next

- [The crate map](/spiral/factory/crates/) — the Rust workspace layout
- [Modes and promotion](/spiral/factory/modes/) — off / shadow / on per capability
- [The daemon intake](/spiral/daemon/intake/) — the nine gates, ported contract

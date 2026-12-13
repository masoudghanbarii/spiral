---
title: Run lifecycle
description: Every run walks the same span chain, from webhook to verdict.
---

```
event_seen → queued → run_started → (model retries) → agent_exit → run_finished
```

The reporter posts the same chain onto the issue (start / progress / done / fail / summary), each carrying the anti-loop marker so the daemon never triggers on its own output. Wall clock per run includes the queue wait: the runner is strictly serial.

## Spans, not stories

Every hop is a span in the trace store (see [the span store](/spiral/factory/traces/)). The dashboard reads the store read-only; nothing gates a human.

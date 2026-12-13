---
title: The Rust runner
description: \`spiral run\` — the reactor loop that consumed the Python daemon at Phase 5.
---

`spiral run` is the reactor loop (issue #26): it drains the intake queue, spawns one headless agent at a time through the model chain, applies the bounded run timeout, and reports progress onto the issue.

## Model chain

First usable model wins; on a failed run the next entry is tried automatically. The chain lives in `factory.toml` under `[models]`.

## Cutover

When the runner is verified: keep the Python daemon stopped, point the webhook at the Rust intake, and remove the old launchd job. The [cutover map](/spiral/guides/cutover/) lists the exact steps.

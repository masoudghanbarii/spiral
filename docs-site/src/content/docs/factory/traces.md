---
title: Traces — the span store
description: Everything is a span in an append-only JSONL store, one file per work item.
---

Everything that happens is a **span**: a webhook delivery, a run start, a model retry, a CI result, a verifier verdict, a release, a health probe, a delivery-quality check. Each has a `source` (`daemon`, `github`, `ci`, `deploy`, `runtime`, `spiral`, `human`).

## Layout

- `traces/<owner>__<repo>/<issue>.jsonl` — every span for one work item
- `traces/_fleet/<yyyy-mm-dd>.jsonl` — spans that belong to no item
- `cursors/<source>.json` — per-source ingest positions
- Home: `$SPIRAL_HOME` (default `~/.spiral`), directories `0700`, files `0600`

## The delivery-quality spans

The delivery sweep appends per issue: `delivery_verified` or `delivery_gap`, each carrying the issue's Delivery Quality Score (`dqs`, `max`) and the named gaps:

```json
{"kind": "delivery_gap", "source": "spiral", "attrs": {"dqs": 2, "max": 4, "gaps": [{"gate": "released"}]}}
```

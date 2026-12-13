---
title: The delivery-quality loop
description: Every closed issue is scored on the five delivery gates; failures open improvement issues automatically.
---

`spiral verify deliveries` scores every closed issue of each target on five gates, two points each:

| Gate | Evidence |
| --- | --- |
| implemented on master | the merged pull request descends into the master tip |
| released | a release's target commit descends from the merge |
| deployed | the `deployed` marker descends from the merge (targets with a deploy step) |
| verified at ship | a green full CI run on the released tree |
| runtime-asserted | the issue's surface probe returned 200 |

## The score

Absent gates scale the maximum (a repo without a deploy step scores out of 8). Failed gates become named gaps: `merged_on_master`, `released`, `deployed`, `verified_at_ship`, `runtime_asserted`.

## The loop

```mermaid flowchart LR
  A[sweep every closed issue] --> B{gaps?}
  B -- none --> C[delivery_verified span]
  B -- failed --> D[delivery_gap span]
  D --> E[one improvement issue per failed gate]
  E --> F[the factory implements and verifies]
  F --> A
```

The results surface in the [dashboard](/spiral/guides/dashboard/) (`delivery_quality` in the lifecycle payload) and in [`spiral metrics`](/spiral/factory/overview/).

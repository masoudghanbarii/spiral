---
issue: 200
pr: 759
area: intake
status: shipped
date: 2026-12-16
---
# User-defined stage pipelines on production lines

A line can now declare its own ordered stages in `factory.toml` under
`[[pipeline.stages]]` — each stage names its steps, its own admission
capacity and whether finished dispatches hand off automatically — and
queued items enter at stage 0 with their stage visible in the queue
snapshot. Stages admit on their own capacity (live definitions win over
per-item snapshots), retries re-open exactly the failed step while
settling later stages, and a `stage_editing` flag gates stage
add/rename/removal, whose removal plan is transactional: the stage's
queued rows cancel, its automations delete, and operator-made manual
moves survive.

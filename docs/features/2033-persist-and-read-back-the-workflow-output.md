---
issue: 2033
pr: 0
area: core
status: shipped
date: 2026-12-21
---
# Persist and read back the workflow output (issue #2033)

At run completion (terminal states), store the workflow's top-level output as a first-class `RunOutput` record at `<store>/results/runs/<owner>/<repo>/<issue>.json`. Expose via `GET /api/runs/{item}/result`.

The `RunOutput` newtype rejects step-shaped records at compile time. Pre-existing bad-shape rows are normalized at read time. Capture points: `runner.rs::run_finished_span`, `run_resource_manager.rs::emit_run_finished_span`. Terminal states: merged, released, closed, failed, rolled back, answered, interrupted, partial, parked. Checkpoint/parked runs persist nothing.
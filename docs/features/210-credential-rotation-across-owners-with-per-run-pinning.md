---
issue: 210
pr: 690
area: runs
status: shipped
date: 2026-12-16
---
# credential rotation across owners with per-run ownership pinning (issue #210)

The #107 rotation's pitfall list, finished.

- A **configured** rotation (the `rotation.json` document exists) that cannot
  dispatch — an empty or fully-ineligible pool above all — parks the dequeued
  run loudly: a `parked` span (id `parked:assignment:<item>:<run>`, note
  `assignment: <reason>`), the job requeued front keeping its run id, one
  stderr line per (item, run, reason) — **never** a silent unpinned fallback.
  The engine refuses whole, so the job assigns normally once a member is back.
- The unconfigured rotation dispatches unpinned as #107 shipped; a redelivered
  delivery is unpinned too. `RotationState.turn` counts each real task's turn
  (duplicates move nothing; a taskless reservation shares its task's number),
  `Assignment.turn` hands it back, and it serde-defaults to zero on old docs.
- The pin rides the trail: `run_started` spans gain `attrs.turn`; the state
  fold, scorecards, lifecycle run rows, queue snapshot, assignment map and
  the dashboard surface owner and turn. Log-rotation behavior untouched.

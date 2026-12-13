---
issue: 141
pr: 226
area: runs
status: shipped
date: 2026-12-13
---
# Force-start manual runs: JSON API + desktop Force start button (issue #141)

An operator can now start a run on demand for any work item an enabled trigger
covers, straight to the front of the queue, skipping the pre-analysis gates:
`POST /api/runs/{item}/force-start` answers for the CLI and the dashboard, and
the fleet app's inspector carries a Force start button that folds from the very
same status read the endpoint answers. A refused press explains itself (run in
flight, already queued, trigger gone, wrong state); a queued one pulses its
confirmation, records the operator and note on the trace, and the runner picks
it up ahead of every waiting run — restart-safe, never enqueueing the same
request twice.

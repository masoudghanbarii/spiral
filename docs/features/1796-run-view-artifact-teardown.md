---
issue: 1796
pr: 2298
area: core
status: shipped
date: 2026-12-21
---
# per-run view teardown tied to run settlement

The desktop app now owns a per-run artifact registry: every run that shows in a live view owns a renderer artifact, and the moment the fold sees that run settle (Merged, Released, Closed, Answered, and the other done states) its artifact is queued for disposal on the reader thread instead of being dropped with the tab. A teardown that re-engages a run that came back in flight is dropped and the artifact re-instated; a stuck disposal times out after 30 seconds and is force-retired so the queue keeps moving; a generation counter keeps a rebuilt run's teardown from disposing the new view. Waiting states (ReviewPending, Partial, AwaitingInput) are pauses, not settlements, so a paused run keeps its view.
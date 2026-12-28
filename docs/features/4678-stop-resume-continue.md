---
issue: 4678
pr: 4910
area: runs
status: partial
date: 2026-12-28
---
# Stop, resume and continue a builder run

From the dashboard's item timeline, or the egui app, stop a running build and
have its processes end. While it is stopped, queued work waits. Resume the same
provider session, or continue with a new attempt that carries the interrupted
run's context. The main desktop app (GPUI) has no controls for this yet.

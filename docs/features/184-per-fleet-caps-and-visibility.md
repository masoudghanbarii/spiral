---
issue: 184
pr: 773
area: fleet
status: shipped
date: 2026-12-16
---
# Every fleet carries its own concurrency ceiling, and every surface names the fleet

A fleet may now declare `max_concurrent` — the scheduler consults the
ceiling exactly as it consults the groups' caps: the in-flight membership
counts first, a job at its fleet's ceiling defers with the fleet and the
arithmetic named (`fleet 'name' at cap (n/m)`), and a force-started job
passes the gate as it passes every other. The decision record carries the
per-fleet usage beside the per-group one (declared caps only; a cap-less
deployment's decisions serialise byte-identically).

The fleet a run belongs to reads off every surface: the item view folds
the newest queued-or-started stamp, the lifecycle run rows carry the
dispatch-side stamp (top-level `runner` and the routed `attrs.runner`
spelling both read, a fleet-less row exactly null), and the assignment
map names the fleet each in-flight run is holding. Beside #208's
resolution and access checks, the fleet's cap is now its third
configuration dimension.

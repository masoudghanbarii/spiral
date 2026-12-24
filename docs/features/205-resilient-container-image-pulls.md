---
issue: 205
pr: 742
area: fleet
status: shipped
date: 2026-12-16
---
# Resilient container-image pulls for concurrent agent runs (#205)

When many agent runs start at once and the sandbox fleet answers rate limits
(HTTP 429), the run no longer fails or silently drops its sandbox: the pull is
gated, throttled and automatically retried. Concurrent pulls share one
concurrency budget, each rate-limited pull opens an exponentially growing
backoff window (jittered per run, configurable in the `[fleet]` table), and
every pull waiting inside the window is answered from it without touching the
fleet again.

The serve loop parks throttled jobs in arrival order — loudly, once per run,
run ids kept — and re-dispatches everything the moment the fleet becomes
answerable, so no item is lost or reordered. One `sandbox_burst` summary span
records each burst: the parks, the stable `sandbox_rate_limited` reason and
the seconds the line waited out. Any other pull failure keeps today's
graceful degrade behavior untouched.

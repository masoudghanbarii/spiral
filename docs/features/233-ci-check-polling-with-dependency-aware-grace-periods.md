---
issue: 233
pr: 537
area: factory
status: shipped
date: 2026-12-15
---
# CI check polling with dependency-aware grace periods

The CI-wait step between opening the pull request and the merge decision is
now a call the daemon can make: `spiral ci poll` reads the PR's status
rollup and answers one JSON line with why the run is still waiting, so the
daemon polls at a configurable interval instead of merging blind or
abandoning healthy PRs. The grace clock is reset to zero while any
prerequisite check is pending or in progress, so an aggregator check whose
prerequisite jobs are still running can never expire the window; the clock
only burns once everything registered is terminal. An expiry (or a concluded
check failure) marks the run as failed with the reason, and every step
records a `ci_poll` span — an expiry its `ci_grace_expired` span.

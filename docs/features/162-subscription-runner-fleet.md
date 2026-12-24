---
issue: 162
pr: 000
area: fleet
status: shipped
date: 2026-12-21
---
# Subscription-runner fleet: the flag-gated external agent runner

A runner fleet may now declare `subscription = true` in `factory.toml` — a
fleet that dispatches through the owner's subscription rather than a
per-run credential. While `SPIRAL_FLAG_SUBSCRIPTION_RUNNER` is off, every
layer refuses that fleet's work with the one named `flag_off` denial: the
JSON API's retry and force-start routes answer 403 with the stable code,
the intake/enqueue seam emits a `flag_off` skip span and stops the enqueue,
and the runner's dispatch denies the run. The `subscription_runner` policy
module carries the flag, the pluggable runner registry, the owner's model
catalog (with the named `empty_catalog` error — never a silent fallback),
the credential state machine, enqueue pinning, the dispatch decision and
the provenance (recorded model == resolved model); `false` (every other
fleet, the pre-#162 posture) keeps dispatching exactly as before.
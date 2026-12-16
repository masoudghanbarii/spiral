---
issue: 175
pr: 777
area: delivery
status: shipped
date: 2026-12-16
---
# Payload size bounds on the worker delivery (#175)

Spiral now refuses — never truncates — a work item whose payload outgrows the configured delivery bound. A webhook payload serialized over `[delivery_limits]`'s `max_payload_bytes` skips at admission (`payload_too_large`, the skip reason carries the measured and allowed sizes); a context envelope over the same ceiling aborts the run before the agent works: the `delivery_decode_failure` span names the size it measured and the bound it crossed, and the run finishes failed. The runner counts an item's consecutive refusals: inside the configured `decode_failure_threshold` the job retries as a fresh run at the line's front, at the threshold the item parks with a loud `parked` span and a warn comment — the trail and the timeline show exactly why. `0` disables a bound; the defaults (1 MiB, three refusals) match the pre-#175 factory byte for byte.

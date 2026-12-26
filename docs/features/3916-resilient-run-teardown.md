---
issue: 3916
pr: 3927
area: runs
status: shipped
date: 2026-12-25
---
# Resilient run teardown

A run's release steps - in-flight visibility, queue slot, sandbox lease, credential lease and token scheduler - now go through one named-step cleanup runner: every step runs whatever the earlier ones did, a step's synchronous panic is caught, each failure is exactly one log record, and the lease/scheduler (transport) releases always execute last. A failing teardown step can no longer skip the steps after it or change the run's outcome.

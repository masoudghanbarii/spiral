---
issue: 4420
pr: 7394
area: core
status: shipped
date: 2027-01-02
---
# Main-process hang watchdog with stall detection and self-recovery

Spiral now watches how long its main loop has gone without making progress,
not merely whether the process is still alive. When progress stops for too
long, Spiral records a stall span with a stack sample and memory and disk
readings, shows a stall banner and last-progress age on the dashboard and
API, and restarts itself cleanly after saving its records — no manual
restart needed. Operators can tune or switch off self-restart in the
`[watchdog]` section of `factory.toml`; sensible thresholds apply by default.

---
issue: 260
pr: 315
area: ui
status: shipped
date: 2026-12-14
---
# Exponential backoff for the active-run poll

The dashboard's lifecycle poll no longer hammers a fixed five-second
interval all day: while a run is in flight or queued it reads every
five seconds, and while the fleet is idle the interval doubles up to a
48-second ceiling, with the current cadence shown next to the last
update. A failed read returns to the fast cadence, so a transient
fault cannot hide a run that just started.

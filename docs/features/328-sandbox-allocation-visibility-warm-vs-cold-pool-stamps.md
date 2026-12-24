---
issue: 328
pr: 2052
area: runs
status: shipped
date: 2026-12-19
---
# Sandbox allocation visibility: warm vs cold pool stamps

Every run now shows whether its sandbox came from the warm pool or a cold provision. The allocation rides the run's own event spans, flows into the item timeline and scorecards, and aggregates into fleet metrics — the pool hit rate and cold-start rate — so a slow fleet can be traced to how its sandboxes were allocated. A missing or unparseable allocation reads as "unknown" and never invents a mode.

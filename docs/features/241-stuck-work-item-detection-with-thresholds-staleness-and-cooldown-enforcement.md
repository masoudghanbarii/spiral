---
issue: 241
pr: 0
area: runs
status: shipped
date: 2026-02-06
---
# Stuck-work-item detection with thresholds, staleness and cooldown enforcement

Stuck work items are detected mechanically: activity thresholds and staleness windows mark the item, cooldowns keep the detector from thrashing, and the folded view carries the verdict so the fleet panel flags the jam.

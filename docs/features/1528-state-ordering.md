---
issue: 1528
pr: 3924
area: core
status: shipped
date: 2026-12-25
---
# Canonical state ordering for work items

All work-item states now have a deterministic ranking (Seen through Archived) with stable tie-breaking by state name and work-item ID. The fleet UI, JSON API, and queue views use the same canonical ordering, eliminating non-deterministic display order from insertion or recency.

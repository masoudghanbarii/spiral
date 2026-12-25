---
issue: 1517
pr: 0
area: ui
status: shipped
date: 2026-12-25
---
# Clicking a notification lands you on the work item it names

Merged and rolled-back items now raise their own notifications alongside the
failed, parked and gate-held ones. Clicking a notification — warm or cold —
brings the desktop shell forward and navigates straight to the item's row:
the run timeline, park note or merge gate it refers to. A click that finds
the app already running forwards through a handoff instead of opening a
second window; an unknown kind falls back to the fleet list with the payload
logged, never dropped.

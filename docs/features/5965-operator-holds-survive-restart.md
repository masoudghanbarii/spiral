---
issue: 5965
pr: 6889
area: fleet
status: shipped
date: 2027-01-02
---
# Operator holds on work items survive restarts

Operators can park a work item indefinitely or snooze it until a set expiry instant, and both holds survive daemon and app restarts and abrupt crashes. Held items stay in the fleet list and JSON API and are exempt from count-based eviction until cleared or expired, so the factory does not silently pick them up. When a snooze expires the item re-enters the visible queue with a transition recorded on its timeline, and re-opening a held item reuses its existing run rather than starting a second one.

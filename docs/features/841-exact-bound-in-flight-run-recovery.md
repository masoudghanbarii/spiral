---
issue: 841
pr: 7395
area: runs
status: shipped
date: 2027-01-02
---
# Exact-bound recovery of in-flight agent runs after a daemon restart

When the daemon restarts while a child agent is still running, Spiral now recovers the run by its exact dispatch call identifier and shows it live as resumed across the fleet list, assignments, run pairing and queue view instead of leaving it stopped or re-enqueueing it. Runs with an explicit kill on record are never resurrected, temporary metadata read failures defer rather than marking a run dead, and unverifiable or unreadable records never fall back to transcript text.

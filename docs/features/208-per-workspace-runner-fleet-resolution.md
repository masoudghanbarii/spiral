---
issue: 208
pr: 702
area: fleet
status: shipped
date: 2026-12-16
---
# Every workspace runs on its own fleet, checked at the edges

Each workspace now decides which runner fleet its jobs dispatch onto — the
factory target's explicit pick, else the workspace's own `local.toml`
mapping, else the labeled fallback — and a restricted fleet admits only its
members. A dispatch whose owner's authority lapsed mid-queue is denied
deterministically (`run_denied`, stable `owner_unresolved`), and an event
its fleet refuses never queues (a `skipped` span names the fleet and the
reason); scorecards and the queue view carry the fleet every run went to.

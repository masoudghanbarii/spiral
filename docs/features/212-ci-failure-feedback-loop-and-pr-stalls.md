---
issue: 212
pr: 675
area: runs
status: shipped
date: 2026-12-15
---
# CI failure feedback loop, failed-step detail and PR-stall detection

When a pull request's checks go red, the fleet can answer in one step:
the newest failing CI fact is evaluated against the feedback rounds its
head SHA already spent, and the decision is one of `retried`, `in_flight`
(a round is queued and unanswered — the per-PR lock), `exhausted`
(spent; the line is recorded once and escalates) or `no_failure`.
`spiral ci feedback` runs that edge with `--check` (read-only) and
`--record`; each round span dedups per PR+SHA+round, so concurrent
requeues never stack, and a bounded log tail rides the plan.

Failure scorecards and fold views name the failing step — the finish's
own attribute, the newest failed action, or a measured gate — instead of
`failed` with no lead, and a mergeable-but-unmerged pull request waiting
past its threshold with no movement is flagged as a PR stall (transient
grace before the alert). Strict trace readers close the door on silent
reads: a never-written item stays empty, a failing store read propagates.

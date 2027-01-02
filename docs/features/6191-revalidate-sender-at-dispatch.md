---
issue: 6191
pr: 6885
area: intake
status: shipped
date: 2027-01-02
---
# Re-check sender permission right before queued work starts

Spiral now checks a sender's permission twice: when an event is admitted and
again right before a queued job would start work. If the sender lost trust or
was paused while their job waited, the job is cancelled instead of starting an
agent run, worktree, branch or pull request. Cancelled jobs leave the queue at
once and show on the dashboard as cancelled with the reason named, without
counting toward a run that never happened or spending extra rate-limit budget.
Queued follow-up answers and choices are re-checked on their own, and operators
can list paused senders or turn the second check off in `factory.toml` during
rollout.

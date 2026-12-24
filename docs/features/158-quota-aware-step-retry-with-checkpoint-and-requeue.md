---
issue: 158
pr: 1137
area: runs
status: shipped
date: 2026-12-17
---
# quota-aware step retry: a run pauses on a provider quota, waits out the window, and requeues

An agent run whose every chain step died on a live provider quota, with
nothing started, now pauses instead of failing: the queue slot is released,
the pause posts a comment that names the provider and a reusable token, and
the wait's window rides a durable record — parsed from the attempt's own
words, with a sane horizon and a per-item retry budget behind it. The
requeued run answers the token, reuses the recorded worktree, carries the
attempt's story in its prompt and counts the lineage on a fresh run id; a
cancel payload, an expired deadline, a spent budget or an absurd window
resolve the pause cleanly, and a restart sweep requeues the wait out of the
durable record.

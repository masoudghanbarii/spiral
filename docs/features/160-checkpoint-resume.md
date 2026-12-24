---
issue: 160
pr: 1136
area: runs
status: shipped
date: 2026-12-17
---
# mid-step human input checkpoints: an agent run pauses, the slot frees, an answer resumes it

An agent run that needs a human mid-step can now stop at a named checkpoint
instead of failing or guessing: the queue slot is released (another item runs
while the pause waits), the question is posted as a comment with a reusable
token, and the run's state persists on disk. A `resume` job answers the
checkpoint and the run continues from its recorded position — its worktree,
model and plan intact; a `cancel_checkpoint` job (or an expired deadline)
fails the pause cleanly, and dependents stay queued until their predecessor's
story is decided.

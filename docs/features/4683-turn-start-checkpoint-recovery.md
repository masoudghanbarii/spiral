---
issue: 4683
pr: 0
area: runs
status: shipped
date: 2026-12-28
---
# Turn-start checkpoint recovery re-reads the projection after every pass

A run interrupted mid-turn left its item at `Interrupted`, and the queue
stalled with no error: the interrupted run's item kept the line down, the
run behind it kept waiting, past every clock advance and resume. The
recovery stage now runs before the queue admits a job and takes the whole
batch. One directive a pass: the pass re-queues the item (the fold's
`recovery_pass` arm, from `Interrupted` only) and leaves the settled cut
(`recovery_cut`) naming the run; the projection is read fresh after every
pass — a missing or undefined cut is an incomplete pass, never a success,
and a projection that still names interruption re-passes instead of
trusting the first effect. Past `recover::MAX_PASSES` the run parks with
its reason (`recovery_parked`), and the stage holds the pop while any run
is pending, so the queue only advances on settled or parked runs.

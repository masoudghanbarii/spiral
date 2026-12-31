---
issue: 3706
pr: 3791
area: runs
status: shipped
date: 2026-12-25
---
# A validated retry-of surface on the command line

`spiral retry (--retry-of <ref> | <ref>)` is the command line's operator
twin of `POST /api/runs/{item}/retry`: the same pure `spiral-core` verdicts
and the same `retry_initiated` signal appended to the item's trace. The
reference is a work item (`owner/repo#n`) or a run (a bare integer any one
item's `run_started` span carries). A missing value is a usage error; a
blank one is refused **before the store opens**, so it never degrades into
a fresh task; an unknown reference starts nothing; a fleet dispatching
through the subscription while the flag is off refuses with the named
denial. A refusal leaves the store untouched.

A retry, resume or continue reads the issue body again (issue #5071):
acceptance criteria listed there replace the frozen ones. A body that
lists none keeps the old ones.

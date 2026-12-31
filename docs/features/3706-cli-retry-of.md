---
issue: 3706
pr: 3791
area: runs
status: shipped
date: 2026-12-25
---
# A validated retry-of surface on the command line

`spiral retry (--retry-of <ref> | <ref>)` is the command line's
operator twin of `POST /api/runs/{item}/retry`: the same pure
`spiral-core` retry verdicts, the same `retry_initiated` restart signal
appended to the work item's trace. The reference is a work item
(`owner/repo#n`) or a run (a bare integer any one item's `run_started`
span carries; the lookup maps the run number back to its item). Presence
and blankness are separate facts: a missing value is a usage error, a
present-but-blank one is refused with its own message **before the store
opens**, so a blank reference can never degrade into a fresh task; a
well-formed reference that no trace carries is a distinct "unknown
reference" refusal that starts nothing; a fleet that dispatches through
the subscription while the flag is off refuses with the named denial.
The grouped help carries the verb; the store is untouched by every
refusal.

A retry reads the issue body again (issue #5071), as a resume or a
continue does: acceptance criteria listed there replace the ones frozen
when the item first ran. A body that lists none keeps the old ones.

---
issue: 239
pr: PENDING
area: delivery
status: shipped
date: 2026-12-15
---
# DORA delivery metrics per repository and ISO week

The four DORA metrics — deployment frequency, lead time, change failure
rate and time to restore — now fold straight off the trace store, one row
per repository per ISO 8601 week (UTC). A deployment is a
`release_published` span; a rollback links back to its change through
`attrs.revert_of` or its own item ref, and a revert with neither is
excluded from every rate, counted and warned — never silently folded in.
Incomplete lifecycles are a first-class output (`incomplete_items`,
`lead_time_incomplete`, `time_to_restore_incomplete`): a zero or an
`n/a` is always the truth, never a silent zero. Cross-repository work
items attribute each span to the repository its own ref names. The rows
serve over `GET /api/dora?repo=&from=&to=`, print through `spiral dora`,
and paint in the desktop app's fleet panel beside the merge gate.

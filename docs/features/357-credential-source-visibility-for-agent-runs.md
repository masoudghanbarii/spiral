---
issue: 357
pr: 2066
area: runs
status: shipped
date: 2026-12-20
---
# Credential source visibility for agent runs

Every run now says where its credential came from — a run override, a
saved secret, a connected account, or the ambient environment default —
as a dedicated `credential_source` field on the run record, carried
through the JSON API (workitems cards and lifecycle runs) and shown as
a badge on the dashboard's run detail, even when the answer is the
invisible environment default. The resolution contract is one ordered
list consumed by the daemon, the factory manifest (an optional
`credential_binding` with a divergence warning), and the trace store:
each run logs a `credential_resolved` span naming the source kind and
identifier — never the secret value — so "which run used what" answers
from spans alone.
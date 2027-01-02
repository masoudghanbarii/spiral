---
issue: 1570
pr: 3623
area: ui
status: shipped
date: 2026-12-24
---
# Live working-state indicator and Stop control on the desktop run view

The desktop run view now shows whether the selected run is working, stalled
or idle, derived from the freshness of its span ingest rather than a stored
flag: a run whose latest span landed within the freshness window reads
working, a run whose ingest has gone quiet reads stalled, and a settled or
unselected run reads idle. A Stop button appears next to a live run and
cancels it end to end, with the result reported back as a toast.

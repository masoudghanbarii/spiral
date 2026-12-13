---
issue: 117
pr: 170
area: runs
status: shipped
date: 2026-12-13
---
# Automation names speak plain and the summaries count runs, not groups

A run dispatched by an automation can be named anything that automation
likes, and the reviews and dashboards still read as words: a name that
carries markdown link syntax shows only its name everywhere the run
summaries paint it — the board badges and tooltips, the timeline
headers, the dashboard's label cell, the provenance pill — with the
URL treated as markup and never shown. A name that merely looks like
markdown keeps every byte, and a name of markup alone is treated as
unnamed, falling back to the built-in label.

Every count the summaries carry speaks for the individual runs, not
the groups their spans arrived in: an item's run list, the timeline,
the fleet's badge rows and the stage lists count run by run — one
entry per run per stage a run touched — however the runs arrived.

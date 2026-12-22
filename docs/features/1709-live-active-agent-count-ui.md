---
issue: 1709
pr: 2931
area: ui
status: shipped
date: 2026-12-22
---
# Live active-agent count with a one-revision agent sheet

The Fleet view always shows how many agents are running right now — a
count in the top bar and a pill in the dashboard header — and clicking
either opens an agent sheet listing every active agent with its phase.
The count and the sheet read the same snapshot revision, so the number
and the rows can never disagree, and the sheet's rows refresh on a
1-second live tick without ever blocking the UI thread.
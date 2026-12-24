---
issue: 2956
pr: 2956
area: ui
status: shipped
date: 2026-12-23
---
# The GPUI window has the Fleet, Work items and Inspector zones

The desktop shell opens on the three-zone Fleet layout: the agent sidebar,
the work-items list, and an Inspector for the selected item. The Inspector
composes only while an item is selected and shows its lifecycle and the
details the trace provides (absent values are `—`). Fleet, Work items and
Inspector take focus by click, Tab, or Cmd+1/2/3, and the focused zone shows
the gold focus ring. Lists stay empty until the trace ingest lands.

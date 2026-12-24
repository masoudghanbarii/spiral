---
issue: 3781
pr: 3782
area: ui
status: shipped
date: 2026-12-24
---
# The GPUI Fleet screen matches its Kite frame

The Fleet screen follows the *Fleet — Work items — Inspector* frame: 53px work
rows with mono state chips, a gold primary "+ Assign", and an Inspector with
the latest block and its two actions. The Inspector says "No block recorded"
when the trace has none. The Work items list scrolls, so its footer stays
visible. The actions are drawn but not wired yet.

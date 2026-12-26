---
issue: 3998
pr: 4346
area: factory
status: shipped
date: 2026-12-26
---
# The engine that decides what a factory line does next

From the events of a run the engine says which step comes next: branches and
joins, loops with limits, waits, approvals, other lines, undo after a failure,
and a Done gate that wants proof from someone other than the author. It keeps
no state of its own, so a run goes on after a restart.

---
issue: 2115
pr: 2292
area: runs
status: shipped
date: 2026-12-21
---
# Guarded archival: an agent run may put away the work item it created

A run can now archive a work item it created itself, through the factory's
`[modes] agent_archive` ladder — off refuses, shadow evaluates the guards and
answers without touching the trace, on archives. The guards are the issue's
own: only the creating run (the provenance stamp's answer) may archive it, the
item must be idle (no active run, no open pull request, no in-flight stage),
and the only result an archival may name is `archived`. The guards run inside a
per-item row lock the manual start shares, so an archival and a force-start of
the same item serialize — exactly one wins — and the archived history is
terminal but never blocks re-creation: the restore and a fresh run work as
before.

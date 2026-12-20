---
issue: 196
pr: 763
area: factory
status: shipped
date: 2026-12-16
---
# Pull-request import with line owner selection plus live settings sync

Open pull requests can now be imported onto a factory line with one command
(`spiral pr import`, or the dashboard's import route): the operator names the
owning line — defaulted only when the definition declares exactly one — and
each import lands as a queued work item stamped with the PR's number, branch,
head, author and the line's rendered automation id, so it enters the pipeline
exactly as an intake event does. A typo'd line or an ambiguous definition
refuses by name instead of rerouting.

The definition also reaches the workspace it describes: `spiral factory sync`
applies the declared concurrency, review thresholds and fleet memberships onto
the live settings, preserves everything it does not declare, writes nothing on
a no-op (the file stays byte-identical) and seeds the live values into a
fresh definition on first load. Stage renames migrate their in-flight rows —
a task already building rebinds to the new stage name and runs on; a rename
that would strand a row aborts whole with the row named.

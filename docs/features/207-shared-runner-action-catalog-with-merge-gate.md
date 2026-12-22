---
issue: 207
pr: 712
area: core
status: shipped
date: 2026-12-16
---
# shared runner action catalog with capability checks and merge-gate enforcement

Every action the runner takes is now declared once in a shared action catalog
(through the dashboard's `GET /api/actions`), so anyone can see what the agent
may do, which capability governs it and whether it is read-only, a mutation or
a ship action. Dispatch checks the table on every pass: a cancelled run issues
nothing, off/shadow/on policies are enforced per class, actions outside the
run's declared repositories are refused before any effect and logged as
denials, and releasing a version is only possible through the attested
merge-gate path — the dashboard, ordinary runs and un-attested routines
cannot ship.

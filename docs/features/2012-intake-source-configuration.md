---
issue: 2012
pr: 2090
area: intake
status: shipped
date: 2026-12-25
---
# Intake source configuration schema and resolution

A factory definition can declare its intake sources — teams and projects —
with each source's identity, scope and team-first grouping. Projectless team
items are handled explicitly: either parked with a reason shown in the queue,
or refused unless a fallback project is configured. Invalid source
configurations fail the factory check with every problem listed at once.

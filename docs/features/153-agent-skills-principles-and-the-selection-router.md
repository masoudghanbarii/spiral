---
issue: 153
pr: 276
area: factory
status: shipped
date: 2026-12-14
---
# Agent skills and principles: definitions, a selection router and stop rules

The factory now defines agent skills and engineering principles as versioned
definition files that ship with the factory definition. At every dispatch a
router picks the skill that matches the work item — in priority order,
first-match, ambiguous matches rejected — records what it decided as a span,
and injects the selected skill's note and the principles into the agent's
context. Every skill carries explicit selection criteria and stop rules
(criteria-less skills are not registered, rules fire on settled states, run
ceilings or missing acceptance criteria), so an agent always knows when to
start and when to stop.

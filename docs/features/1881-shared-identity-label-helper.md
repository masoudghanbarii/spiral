---
issue: 1881
pr: 000
area: core
status: shipped
date: 2026-12-21
---
# One shared identity-label helper: every surface names agents and accounts the same way

Every surface that shows who or what did something — fleet list rows, run
scorecards, item timelines, the dashboard, the JSON API — renders agent and
account display labels through one shared helper instead of each inventing its
own convention. Identities that collide on their short name or initials are
disambiguated deterministically and never render raw, and every lookup is
scoped to the item's own project/factory/account context, so the same item
always resolves identically no matter which surface asks.
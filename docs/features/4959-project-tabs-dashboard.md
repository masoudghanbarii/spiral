---
issue: 4959
area: ui
status: in-review
date: 2026-12-30
---
# Project tabs and a Dashboard of recorded figures

A project's screens carry five tabs, Sessions, Agents, Skills, Factory and
Dashboard, by mouse or ⌃1 to ⌃5. The palette also opens the Dashboard.

The Dashboard reads the trace store under `~/.spiral` off the UI thread,
read only, again every 5 seconds while it shows. It opens narrowed to the
project's own repository when the store has runs of it. Chips pick a
repository (its one factory is its Spiral) and a factory version; the date
filter has presets and a month that marks each version's first run and each
release. Keys: R, V, D, F, and in the calendar arrows, `[`, `]`, ⏎, A, esc,
1, 7, 3, 0. The filter is kept in memory.

A figure with no record says why and shows no number:

- Merges, time per PR, done rate and CI results need GitHub facts in the
  store. A store fed by the issue agent alone has none.
- Eval score and the human attention budget have no source at all.
- Cost needs a run that records `usage_cost`.
- Boundary blocks are recorded by `spiral analyze` from this change on, as
  `proposal_blocked` spans.

Not built: human approval of a proposal, applying it as a new version, and
rollback (W91, W93, W94). Spiral has no store of approvals and no engine that
applies or rolls back a factory version; the trial of an improvement keeps or
reverts it through a GitHub issue with no person approving.

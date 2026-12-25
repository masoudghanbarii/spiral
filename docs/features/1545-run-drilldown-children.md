---
issue: 1545
pr: 3919
area: ui
status: shipped
date: 2026-12-25
---
# Run drill-down: child entities per active run (#1545)

The desktop fleet UI and the JSON API now expose each active run's child
entities — agent attempts, model fallback steps, verification stages,
retries — derived from the existing span stream. Every busy indicator is
traceable to a named child through the API, and an active run with no
child spans reads indeterminate instead of falsely busy. The work-item
row carries a direct expander (never an overflow menu); automation- and
background-sourced children stay visible until the run's terminal span.

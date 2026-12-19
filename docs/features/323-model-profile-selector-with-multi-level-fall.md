---
issue: 323
pr: 2050
area: core
status: shipped
date: 2026-12-19
---
# Model/profile resolution with a multi-level fallback chain (issue #323)

The run display now always shows a resolvable model name. A pure resolver in spiral-core takes any model identifier and walks a three-level chain — exact profile match, the active profile, then the raw identifier string — so a span recorded with a retired, renamed or never-registered model (including router-style composite strings) never renders blank or as a placeholder in scorecards and run views. The resolution level is recorded alongside the display name so the UI can indicate when a name was resolved by fallback.
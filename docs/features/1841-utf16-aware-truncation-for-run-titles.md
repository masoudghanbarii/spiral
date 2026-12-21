---
issue: 1841
pr: 2106
area: core
status: shipped
date: 2026-12-21
---
# UTF-16-aware truncation for run titles

The JSON API now returns bounded run titles (60 UTF-16 units) extracted from span attrs, safe to render in fleet list and timeline views. The truncation never splits surrogate pairs or grapheme clusters and uses bounded-scan performance.
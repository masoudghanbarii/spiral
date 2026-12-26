---
issue: 3999
pr: 4356
area: factory
status: shipped
date: 2026-12-27
---
# How a line and the Open Factory Spec meet

- **A spike, no code:** ADR-0005 compares `spiral.factory.yaml` with Warp's Open Factory
  Spec v0.2.0, part by part.
- **Export is possible** with the line kept whole under `x-spiral`; **import only as a
  draft**, because the other format has no evidence conditions, loop limits, joins or
  Done criteria.
- **Proposal:** export first, and not before the format has stood still for one version.

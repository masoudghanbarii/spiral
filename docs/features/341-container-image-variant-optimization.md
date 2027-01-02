---
issue: 341
pr: 2057
area: factory
status: shipped
date: 2026-12-23
---
# Container image variant optimization subsystem

Each factory target may declare named container image variants: a base
image, the tools required with minimum version constraints, and optional
deferred tools installed on demand. Build-time validation probes every
required tool against the build environment and collects all problems in
one report; run-started spans carry the variant name and, when known, the
compressed image size. The pure variant logic (version comparison,
resolution) lives in spiral-core; the probing and deferred installation
live in the I/O layer.

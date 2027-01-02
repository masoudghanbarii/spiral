---
issue: 1582
pr: 3415
area: fleet
status: partial
date: 2026-12-24
---
# Mobile companion runtime record schema

Durable runtime record schema for mobile companion state sync without live desktop queries. Introduces `spiral_store::runtime_record` with liveness marking, deterministic replay from spans, and grace-window staleness detection.

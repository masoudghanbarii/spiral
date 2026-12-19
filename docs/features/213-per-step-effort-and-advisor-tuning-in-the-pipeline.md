---
issue: 213
pr: 664
area: factory
status: shipped
date: 2026-12-15
---
# per-step effort and advisor tuning in the pipeline definition

A pipeline can now name, next to each step's model chain in `factory.toml`, the effort level to think at and the advisor model to consult — per chain entry or as the pipeline default — and the tuned definition validates (`spiral factory validate`) like any other. Every agent invocation rides the step's resolved pair as explicit invocation parameters, a harness switch or fallback chain carries the same settings with it, and the JSON API and the dashboard show the effort and advisor each run actually dispatched at.

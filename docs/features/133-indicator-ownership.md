---
issue: 133
pr: 2082
area: ui
status: shipped
date: 2026-12-20
---
# Indicator ownership prevents duplicate loading spinners

The desktop app now enforces a single-owner pattern for loading indicators: exactly one component renders the spinner for each async state (planning, building, verifying). During planning, the plan-row widget owns the indicator; during building and verifying, the status badge owns it. This prevents visual clutter and confusion when multiple components observe the same state.
---
issue: 180
pr: 526
area: runs
status: partial
date: 2026-12-14
---
# Agent governance: the anti-churn gate and the churn stop-rule park

Agent runs whose worktree diffs are churn — cosmetic sweeps, speculative
type declarations, coverage-deleting reshuffles and megadiffs past the
ceiling — are now rejected by an anti-churn gate: a pure classifier
(`spiral_core::governance`) the runner enforces on every measured run,
with its rejection spans and failure signatures riding the trace store.
An item whose last two runs were both gate-rejected parks itself by the
stop rule, so a churn loop never runs forever. The factory's hard
invariants are written down as numbered rules in `GOVERNANCE.md`;
the improvement-PR intake protocol lands as documented rules only and
awaits its runtime wiring.

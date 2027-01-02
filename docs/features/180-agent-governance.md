---
issue: 180
pr: 774
area: runs
status: shipped
date: 2026-12-16
---
# Agent governance: the anti-churn gate and the churn stop-rule park

Churn worktree diffs are rejected by an anti-churn gate
(`spiral_core::governance`) on every measured run; two rejected runs in
a row park the item. `GOVERNANCE.md` numbers the factory's invariants.

The completion slice (this PR): the improvement-PR intake is code. A PR
body carries a `<!-- governance-proposal -->` block; `parse_proposal`
and `intake_verdict` judge it fail-closed (one lane, the lane's
invariant named, a ranked pillar, no empty words; no block is the
no-proposal rejection). `spiral governance intake` is the CLI face,
armed by `[governance_intake]` (`off` default, `shadow` records, `on`
enforces) recording a `governance_intake` span the fold turns into a
failed item. `PILLARS` ranks the five pillars; `select_pillar` answers
the top-ranked one with open work. Padding also flags added tests
asserting on nothing (an 8-line window).

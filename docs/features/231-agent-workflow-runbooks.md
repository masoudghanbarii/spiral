---
issue: 231
pr: 539
area: runs
status: shipped
date: 2026-12-15
---
# agent workflow runbooks: delivery playbook, RSI runbook, scheduled automation recipes

Owners can encode delivery standards in `factory.toml` as runbooks; every
agent run follows them. `[runbook.delivery]` declares ordered steps
(independent review, format check, test suite, lint) with a context
requirement and a block/warn gate: the verify→merge transition holds until
every blocking step has a passing `runbook_step` outcome recorded for the
head SHA, so a pass verdict can no longer skip review. The build runs the
format check over a filesystem walk of the worktree — untracked files
included — and the fresh verifier records review outcomes.
`[runbook.rsi]` gives self-improvement runs circuit breakers (consecutive
failures, consumed budget, cooldown) enforced from the trace before an
improve pass starts; a tripped breaker parks the loop. `[runbook.scheduled]`
declares a cadence with breakers plus distinct merge and deploy authorities
(equal values rejected at load); its constraints ride every run's context
envelope. All three sections are optional; factories without runbooks run as before.

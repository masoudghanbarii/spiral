---
issue: 362
pr: 2075
area: factory
status: shipped
date: 2026-12-20
---
# Pinned workflow refs and a declared, self-checking test matrix

Workflow `uses:` references are checked on every CI run: a lint script
scans `.github/workflows/*.yml` and fails the build on branch-like refs
(`@main`, `@master`, `@latest`), on mutable tags that are not baselined,
and on baseline entries no workflow uses any more. The six refs still
tag-pinned today are mapped in `docs/audit/workflow-pins.md` to the
immutable commit SHA each resolves to, so moving a pin to a SHA is a
one-step edit. Workflows stay owner-maintained (ADR-0001 D11); the lint
runs from the script-tests step.

The test matrix is declared, not implied: `factory/test-matrix.toml`
lists the steps each CI mode runs and the suite files behind them, and a
pytest alignment test fails in both directions when the declaration and
`scripts/ci.sh` drift.

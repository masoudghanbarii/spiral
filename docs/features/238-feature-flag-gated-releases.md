---
issue: 238
pr: 534
area: factory
status: shipped
date: 2026-12-15
---
# Feature-flag gated releases: a merge can ship dark

The factory's `[flags]` table now separates merge from release. A pull
request that changes user-facing behavior must declare its gate with a
`Flags:` line in its body; an undeclared or off-convention change parks
the run — the merge never lands in the trace, so the item is never
released and the issue stays open. A declared merge records a
`flag_evaluated` companion that says whether the flag was dark when the
change landed; the behavior stays invisible until its name is added to
`[flags].enabled`, the deliberate, auditable flip. Flag values read from
the factory policy, `SPIRAL_FLAG_*` environment variables or a config
file, and absent means off. A factory without `[flags]` folds exactly as
before.

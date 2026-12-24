---
issue: 185
pr: 772
area: factory
status: shipped
date: 2026-12-16
---
# Agent defaults with hand-spelled duration timeouts and explicit run contexts

The factory definition carries a single agent block for the agent-level
defaults: run timeout, additional instructions, thinking level, run
context, and the set-up steps a run may bypass. Durations are written the
way people spell them ("90m", "1h30m", a bare whole-second number) and
refuse fractional, negative and overflowing spellings with errors named
for that failure — never a silent truncation. Every target can override
any of those defaults for its own runs, inheriting whatever it does not
name, and the resolved context travels on the run's own record.

Definitions still written the old way keep loading: the renamed keys move
to their modern homes with one migration hint on the check, never
silently. The removed parallelism cap and any disagreeing duplicate
values refuse the load naming their replacement or the ambiguity, and
credential-shaped keys are omitted on import so the export can never
carry them.

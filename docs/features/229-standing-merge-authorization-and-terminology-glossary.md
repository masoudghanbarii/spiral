---
issue: 229
pr: 541
area: factory
status: shipped
date: 2026-12-15
---
# standing merge authorization and the shared terminology glossary

An operator can arm an auto-merge in `factory.toml`: the `[merge_policy]`
table lets the daemon merge an interactive agent run's pull request once
CI passed on the exact reviewed head, the verify capability is named, and
a gated target's human approval is live — with no separate human merge
instruction. The reviewed-commit pin cannot be turned off, and every other
merge still lands through its reviewer, so disabling the table restores the
old behaviour.

Alongside it, `docs/glossary.md` becomes the shared terminology source:
canonical terms, their aliases and where legacy spellings still read, with
a drift regression (`tests/test_glossary_terms.py`) failing when a new
state, phase or mode lands without a glossary entry.

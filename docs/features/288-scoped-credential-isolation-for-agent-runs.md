---
issue: 288
pr: 1144
area: runs
status: shipped
date: 2026-12-17
---
# Scoped credential isolation for agent runs

Spiral's factory definition can now map each run type to the one named
credential set its agent may hold, and the runtime hands out exactly that
set — every other credential, including the parent's global tokens, is
stripped from the child environment first. Grants live inside explicit
windows that fail closed: a use outside its window, a revoked run, a
late child, or a request outside the set's host allowlist is refused
with an explicit typed error, never an empty or default credential.
Every grant, revoke and denial lands in the item's trace as a
`credential_granted` / `credential_denied` span, so the audit question
"which run held what, when, and what was refused" answers from spans
alone.

---
issue: 293
pr: 0
area: factory
status: shipped
date: 2026-12-17
---
# Plugin and extension loading validation for factory targets

A target's `[[target.plugins]]` references (name, source, optional
revision pin, optional secret reference) are validated at three
points: the definition's load, every job's queue insertion and every
run's dispatch re-read the spiral home's plugin catalog, and a
reference that resolves not — a gone source, a pin off the resolved
state, a failed authentication, an unreachable transport, an
unexpanded secret — denies the job with a classified error and one
span per failed reference, never a silent fallback and never a lazy
fetch at run time. The whole failure prose rides the spans and the
JSON API's status note untruncated; secret keys never leave the
server's expansion table, the reference name is the only thing a
failure states. A definition with no `plugins` keys queues and
dispatches exactly as before.

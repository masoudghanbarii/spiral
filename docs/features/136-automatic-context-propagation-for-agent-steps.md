---
issue: 136
pr: 219
area: runs
status: shipped
date: 2026-12-13
---
# automatic context propagation for agent steps (issue #136)

Every builder invocation now receives work-item context without wiring: the
runner assembles a `ContextEnvelope` from the item's trail — identity and
title, the trace fold's state, acceptance criteria, the diff reference, CI
results, the recent span history and the run's configuration — serializes it
beside the transcript and hands the file to the agent
(`SPIRAL_AGENT_CONTEXT_FILE`), recording the handoff as a `context_assembled`
span. An optional override expression (`{{placeholder}}` over the envelope's
fields) narrows the default — `augment` keeps the derived context, `replace`
replaces it — and one that renders to nothing falls back to the full default
envelope with a `context_warning` span; the agent never sees an empty
context. Assembly is idempotent and deterministic: the same trace state
assembles the identical envelope whatever order the spans arrive in, so a
retry reads consistent context.

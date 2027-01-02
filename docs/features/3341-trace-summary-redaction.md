---
issue: 3341
pr: 7362
area: core
status: shipped
date: 2027-01-02
---
# Redacted trace summaries for provider handoff

When Spiral hands a run's recent trace activity to a downstream model or verifier, tool names are checked against an allowlist and unrecognized names become `unknown`. Tool arguments, file paths and embedded command text are stripped from summary titles, and each entry keeps its item ID so full detail stays retrievable from the trace store. Stored trace spans and cost records are never modified.

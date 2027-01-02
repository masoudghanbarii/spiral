---
issue: 4688
pr: 0
area: verify
status: shipped
date: 2026-12-26
---
# Aggregate eval verdicts per scorer and threshold, never collapsing a distinct bound

`spiral_core::verdict_aggregation` folds the trace store's scored turns
(`verdict_score` spans, and `verdict` spans a scorer stamped with
scorer/turn/bound/score attrs) into one decision per scorer per
normalized threshold band: bounds quantize to a 6-decimals key, so
`0.9`/`0.900`/`0.9000004` pool their samples while a differing bound is
its own band; each band compares its own average against its own bound
on a stable sort, and the roll-up fails if any band fails, carrying each
failing band's threshold and observed average.

The `decide` gate honors the roll-up beside the latest `verdict` span:
a passing verifier verdict can no longer stamp over a losing band — the
status fails with the bands' reason in the comment, and rule 7 never
fires behind it. Without observations (or with a foreign sha's set) the
gate reads the latest verdict exactly as before; every other consumer
parses stores carrying the new kinds unchanged.

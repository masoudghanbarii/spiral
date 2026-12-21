---
issue: 1966
pr: 2093
area: delivery
status: shipped
date: 2026-12-21
---
# Compaction-safe result delivery: folded child results with flat headroom

A delegating parent run no longer absorbs child results verbatim into its
live context. With `result_delivery = on` in `[modes]`, each child result
lands in the append-only trace store as a paired `result_delivered` span,
and every parent wake materializes one batched digest — per-kind summaries
plus store references only — so live-context bytes attributable to child
results stay flat across wakes while the full payloads stay retrievable
behind their references. Off by default; `shadow` records what the
protocol would do; unknown payload kinds fail closed; the scorecard gains
delivered-payload-bytes, wake-fold and digest-count metrics.
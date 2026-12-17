---
issue: 283
pr: 283
area: runs
status: shipped
date: 2026-12-17
---
# Provider-aware token accounting at the credential proxy

Every proxied provider request now records what it costs in tokens:
the credential proxy reads the usage answer off the provider response
and normalizes it at the adapter boundary into four disjoint buckets
(uncached input, cached input, output, reasoning), so providers that
include details inside their totals are split instead of summed —
token totals no longer double count and cost figures stop inflating.
`spiral credproxy status` reports the folded bucket totals, and
providers whose usage cannot be interpreted read as visible zeros
instead of silent guesses.

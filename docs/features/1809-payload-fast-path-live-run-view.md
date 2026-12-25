---
issue: 1809
pr: 2113
area: runs
status: shipped
date: 2026-12-25
---
# The payload fast path: unchanged tool output is never re-encoded

The live run view and the JSON API share one cached representation via
`spiral_core::payload::PayloadRef` — an Arc-wrapped immutable payload
paired with the encoding derived from it. `same_payload()` recognizes the
unchanged case in constant time (Arc::ptr_eq) with a content fallback, and
mutation is copy-on-write at the boundary, so a changed buffer can never
alias a stale handle. The Run tab's fold skips the transcript re-parse
when a tick re-delivers the same tail, and the work-items endpoint re-uses
each item's encoded row when its spans and trigger rows are unchanged —
a 1Hz tick against a multi-megabyte tool output stops re-serializing it.

---
issue: 4735
pr: 7374
area: core
status: shipped
date: 2027-01-02
---
# Secret redaction guard for diagnostics and retry suggestions

Secrets passed as key-value assignments or credential flags in error text, spans, and retry suggestions are now replaced with a length indicator before reaching the trace store, dashboard, live stream, or JSON API. Keys, separators, surrounding diagnostic text, and command structure stay intact, and retry commands remain reconstructable from their unredacted source unless an uncertain outcome calls for inspecting target state first.

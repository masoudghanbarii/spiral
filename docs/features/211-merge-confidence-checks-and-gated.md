---
issue: 211
pr: 683
area: verify
status: shipped
date: 2026-12-16
---
# Merge-confidence checks and the gated auto-merge (#211)

Every pull request the factory verifies now carries a
`spiral/merge-confidence` check run: the confidence score, level and
component signals of the exact head, published while the item verifies —
no fake red, no spinner held over an unfinished reading. A factory (or a
single target) that turns the gate past `shadow` refuses a weak merge as a
recorded fact — the `merge_refused` span, never a blanket merge-on-green;
`off`, the default, keeps every merge folding exactly as before.

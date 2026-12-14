---
issue: 152
pr: 268
area: runs
status: shipped
date: 2026-12-14
---
# Per-kind span index: O(1)-seek kind queries over the append-only store

The trace store's JSONL span lines are indexed by kind at append time into
a sidecar file (`<item>.idx.jsonl`, escaped `\n` form) — byte offset and
length per line, so readers seek directly to a kind's spans instead of
deserializing the whole file. A legacy item without a sidecar rebuilds the
index on first open (the artifact is a cache; malformed lines never crash).

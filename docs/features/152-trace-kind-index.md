---
issue: 152
pr: 272
area: runs
status: shipped
date: 2026-12-14
---
# Per-kind span index: O(1)-seek kind queries over the append-only store

The trace store's JSONL span lines are indexed by kind at append time into
a sidecar file (`<item>.idx.jsonl`) — byte offset and length per line, so
readers seek directly to a kind's spans instead of deserializing the whole
file. A legacy item without a sidecar rebuilds the index on first scan
(the artifact is a cache; malformed lines never crash). The websocket
upgrade literal corrupted by an earlier merge is repaired too.

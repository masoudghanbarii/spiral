---
issue: 186
pr: 771
area: core
status: shipped
date: 2026-12-16
---
# the park's status note on the work-item view

A parked work item's own reason — the verifier's park words, the spent
retry budget, the anti-churn stop rule, or a denied dispatch — was
recorded only in the raw span log. The state fold, the work-items API
and the desktop inspector now carry the newest park's note, so the
operator reads why an item sits parked straight from the row instead of
digging through spans. The note shows only while the item is parked;
a re-queued or delivered item no longer names a stale park.

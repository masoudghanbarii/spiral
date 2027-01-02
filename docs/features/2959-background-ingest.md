---
issue: 2959
pr: 2959
area: ui
status: shipped
date: 2026-12-23
---
# The GPUI shell reads the trace store in the background

The desktop shell now fills Fleet, Work items and the Inspector from the
real trace store: a background task re-reads and folds it every two seconds
and the title bar shows stream health with the age of the newest span. It
reads through the store's read-only reader, so the UI creates nothing; a
missing or failed store marks the stream offline and keeps the last view.

---
issue: 1568
pr: 3780
area: runs
status: shipped
date: 2026-12-24
---
# Revision-keyed re-reads for the live run view

The live run view no longer re-reads an item's run log on every cadence tick
when nothing changed: a read is keyed on the item, the run, and the fold's
revision, and a matching revision is a cache hit that issues no read. When the
revision advances (a new span lands), the next tick re-reads from the start; an
in-flight read of an older revision that arrives late is discarded, and a
failed re-read keeps the last good transcript on screen while the next tick
retries. The item's revision rides the JSON API and the rename endpoint's
stale-editor lock as before.

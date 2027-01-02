---
issue: 3951
pr: 3959
area: ui
status: shipped
date: 2026-12-25
---
# The feed is healthy only while the trace is fresh

A green "stream healthy" no longer rides on the store merely opening: health is
the freshness of the newest ingested span within the feed's sixty-second
window, so hours-old data shows as offline with its age in words ("ingest 2h
38m ago", not "9519s ago").

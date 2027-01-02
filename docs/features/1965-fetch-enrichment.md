---
issue: 1965
pr: 2094
area: core
status: shipped
date: 2026-12-21
---
# Extract and display requested URLs from fetch tool calls

Users can now see which URLs were requested by fetch tool calls in the timeline and live run view. The extraction preserves all URLs from multi-value arguments, filters to HTTP/HTTPS schemes only, and redacts credentials and query strings before display.
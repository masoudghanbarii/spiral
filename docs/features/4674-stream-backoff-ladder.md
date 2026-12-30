---
issue: 4674
pr: 4700
area: intake
status: shipped
date: 2026-12-28
---
# A relay that drops sessions is retried more and more slowly

When the webhook relay accepts a connection and then drops it, the intake
retries once at once, then waits 1, 2, 4 and up to 60 seconds. A session
that stayed up for 30 seconds starts over. The dashboard's stream health
table shows when the intake is backing off and how long the wait is.

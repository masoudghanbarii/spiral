---
issue: 4681
pr: 4701
area: intake
status: shipped
date: 2026-12-28
---
# A silent relay connection is replaced without a break

When the webhook relay stops sending its keepalives, the intake opens a
second connection and drops the first only after the second one answers. If
the relay refuses the connection three times in a row, the intake waits
five minutes between tries. The dashboard's stream health table shows whether the connection is
live, silent, being replaced or parked.

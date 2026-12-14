---
issue: 234
pr: 269
area: runs
status: shipped
date: 2026-12-14
---
# Stdout sanitization across chunk boundaries

Stream chunks crossing a message boundary can split an ANSI escape or a
credential-shaped token; the sanitizer now carries boundary state across
chunks so split sequences are stripped exactly like whole ones, and the
runner's admission ledger is durable (survives restarts) so a retried
admission cannot double-count. Fleet operators see clean, secret-free
streams; retry accounting stays exact across daemon restarts.

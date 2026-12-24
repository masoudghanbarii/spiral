---
issue: 2925
pr: 000
area: intake
status: partial
date: 2026-12-23
---
# Receive relay events without waiting for a disconnect

Intake recognizes the blank line between events on a live connection,
whether the relay sends LF, CRLF or CR. A CRLF split across reads
still ends just one line.

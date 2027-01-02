---
issue: 5375
pr: 6879
area: runs
status: shipped
date: 2027-01-01
---
# Redacted failure logs for agent and server failures

When an agent or server operation fails, Spiral's failure log stream now
records a fixed message with only the operation name, exit code, and output
byte lengths. Prompt fragments, agent stderr text, file paths, and command
arguments no longer land in failure logs, while the failure copy shown to
operators stays unchanged.

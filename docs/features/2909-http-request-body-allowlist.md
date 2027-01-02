---
issue: 2909
pr: 7393
area: core
status: shipped
date: 2027-01-02
---
# Allowlist-only HTTP request bodies keep agent execution options server-owned

Browser and JSON API callers of `spiral serve` can now only set the fields each write route's contract names. Server-side execution fields such as tools, instructions, processors or memory options are stripped at the HTTP edge and stamped in the trace by field name only, while in-process callers and allowlisted requests behave exactly as before.

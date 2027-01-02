---
issue: 2200
pr: 7385
area: factory
status: shipped
date: 2027-01-02
---
# Full-access agent launches are gated by resolved permission mode

Agent runs resolve a launch permission mode from the factory intake mode and per-issue overrides, applying the full-access environment overlay only when full access is authorized and scrubbing inherited permission keys case-insensitively first. Mode switches restart env-granted runs, relays carry versioned grant tags verified by handshake, and unknown launch notes abort the launch without a grant.

---
issue: 3154
pr: 7361
area: factory
status: shipped
date: 2027-01-02
---
# Hardened secrets directory for stored and delivered run credentials

The daemon stores and delivers per-run credentials from a dedicated secrets directory restricted by an explicit DACL to the current user and SYSTEM, with inheritance disabled and every secret file protected at creation time. Startup aborts loudly if native ACL hardening is unavailable, volumes without ACL support surface a distinct warning and refuse secret writes, and runs and the dashboard show the recorded hardening state.

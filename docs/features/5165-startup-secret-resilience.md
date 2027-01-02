---
issue: 5165
pr: 7397
area: ui
status: shipped
date: 2027-01-02
---
# Startup stays live when the secret service is slow or unavailable

Spiral opens its window and fleet view before touching the secret store, and every secret read runs in the background under a deadline so a locked, missing or hung login keyring never leaves a blank window. When secrets cannot be read, a diagnostic banner explains what is pending or failed and offers a retry that recovers without restarting the app.

Startup phases and stalled probes leave trace spans tagged with the factory version, and leftover locks, sockets and session-recovery files from crashed runs are cleaned up with repeated-launch loops broken automatically.

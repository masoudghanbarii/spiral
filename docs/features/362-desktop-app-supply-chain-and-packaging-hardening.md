---
issue: 362
pr: 2075
area: ui
status: shipped
date: 2026-12-20
---
# Desktop app hardening: single-instance lock and IPC sender validation

Launching a second copy of the Spiral desktop app no longer collides on the
loopback dashboard port: the app takes a single-instance lock in the Spiral
home, and a second instance sees the holder's PID, checks it is still alive,
and exits instead of fighting over the port. Stale locks from crashed
instances are cleaned up on the next launch, and the lock is released on
clean shutdown.

Every IPC effect leaving the egui shell is checked against the session's IPC
token before it reaches the reader thread, so an effect carrying a stale or
missing token never executes a privileged operation.
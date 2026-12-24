---
issue: 1588
pr: 3413
area: ui
status: shipped
date: 2026-12-24
---
# Loopback-based connector sign-in for the desktop app

Desktop users can now sign in to connectors via OAuth-style loopback callbacks on ephemeral 127.0.0.1 ports. Each attempt gets a fresh port, random nonce, and unique revision with constant-time verification and credential ownership fencing to prevent stale overwrites.
---
issue: 1923
pr: 2098
area: core
status: shipped
date: 2026-12-21
---
# Native resilient WebSocket stream client

Spiral now maintains resilient WebSocket connections with automatic liveness detection and graceful reconnection. The client prevents silent inbound-frame death by gating the receive loop until the connection opens, ensures sessions are never reused across reconnects, and resets liveness baselines per connection to avoid false dead flags during network transitions.
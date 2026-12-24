---
issue: 135
pr: 0
area: core
status: shipped
date: 2026-01-12
---
# Connection lifecycle manager with guaranteed cleanup on process end

The CLI's connections are tracked by a lifecycle manager: every socket, temp home and spawned child is registered and reclaimed on exit paths — including interrupts — so parallel tool runs and timeouts clean up after themselves.

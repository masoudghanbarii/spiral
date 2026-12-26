---
issue: 1496
pr: 3936
area: core
status: shipped
date: 2026-12-25
---
# Configurable listening port for the dashboard

The loopback dashboard server now accepts a `--port` flag to request a specific listening port. When the port is explicitly requested and the bind fails, the server exits with a clear error naming the port and the reason, instead of silently falling back to an ephemeral port. All access links derive from the actually bound port.
---
issue: 286
pr: 1142
area: verify
status: shipped
date: 2026-12-17
---
# Cross-platform tool error classification (#286)

A data-driven `tool_errors` module in spiral-core classifies GNU/BSD
utility failures from `(utility, exit_status, stderr)` into a stable
`ErrorCategory` (`MalformedPattern`, `InvalidFlag`, `MissingFile`,
`PermissionDenied`, `Timeout`, `Unknown`). One shared registry
(`Rule { utilities, exits, shape, category }`, first match wins) makes
GNU and BSD wording of the same failure classify identically, and a new
utility is one entry — no core-logic change. Classification is pure: no
I/O, no clock, no process; exit status is the primary signal, message
shape the secondary one, with safe `Unknown` fallbacks for empty
stderr, unknown utilities, and unexpected exits. Tool-failure spans are
stamped via `tool_error_span()` with `spiral.tool.error`,
`spiral.tool.category`, and `spiral.tool.utility` attributes, and
tests pin GNU/BSD parity, macOS-only classification via exit+shape,
partial-message matching at exit 2, and test-time utility extension.

---
issue: 145
pr: 268
area: runs
status: shipped
date: 2026-12-14
---
# Kernel-audit logging for the fleet sandboxes

A fleet sandbox run can now carry its own audit pipeline. The sandbox
bootstrap provisions two dedicated OS users (`spiral-runner` runs the
runner, `spiral-agent` the agent — so the trace never shows one identity
doing both) plus the Linux auditd rules that log every delivery of a
watched signal (`SIGTERM`, `SIGKILL`, `SIGINT`, `SIGQUIT`) with the full
sender→target provenance; the runner ships each event into the trace
store `signal_audit` spans — pumped between attempts from the fleet's
forwarded spool, always flushed before the sandbox is destroyed, with a
bounded buffer whose drops are counted on the flush record, never
silent. Opt-in by `SPIRAL_AUDIT=1` (spool overridable with
`SPIRAL_AUDIT_SPOOL`); without it, runs behave exactly as before.

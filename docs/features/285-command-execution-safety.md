---
issue: 285
pr: 1141
area: runs
status: shipped
date: 2026-12-17
---
# Agent command-execution safety: no self-matching polls, no indefinite hangs

A run's shell commands are now judged by a command-execution guard. The
classic self-matching process polls (`pgrep -f`, `pkill -f`,
`ps aux | grep <name>`) that would catch the poll's own command line and
wait forever are rewritten to a safe bracket-guard form when provably safe
and refused otherwise, and an unconditional `while`/`until`-`sleep` poll
loop is wrapped in an explicit `timeout` deadline from the factory's
configured one-command budget. Every intervention is a
`command_safety_intervention` span on the run's trace, the builder prompt
carries the execution contract, and the builder environment carries the
deadline so the agent's own `timeout` wraps agree with the guard's.

---
issue: 145
pr: 000
area: runs
status: shipped
date: 2026-12-13
---
# Signal forensics for agent runs

Run spans now record how an agent attempt ended: the terminating POSIX
signal and who sent it — `runner` (the timeout kill) or `external`
(anything else: an operator, a resource killer). The forensic record
lands in the trace store through the `agent_exit` span, so fleet
reliability work can tell a timeout from an external termination just
by reading the spans. En route, the runner's `local.toml`
`opencode_path` indirection was fixed to parse the config document
(a toml-0.9 `Value` parse silently disabled the custom binary path);
the kernel-audit and VM-shipping rows of the issue apply to the Linux
runner deployments, not the in-process macOS runner this repo runs.

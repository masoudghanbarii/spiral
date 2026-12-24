---
issue: 178
pr: 775
area: runs
status: shipped
date: 2026-12-16
---
# Network-isolation enforcement and hermetic probe testing for agent runs

Agent runs get a network-isolation layer in spiral-exec: a probe that proves from
inside a run that denied destinations cannot be reached (fail-closed on a missing
egress endpoint), a proxy policy whose evaluator rejects any allowlisted hostname
resolving to a private, loopback or link-local address (DNS-rebinding safe),
validated control-file names (no traversal, absolute paths or null bytes),
credential-free environment injection with a configurable extra deny list, and
probe results that carry only status codes and safe headers — never a body. The
suite behind it is fully hermetic: mock dialers and resolvers script every
outcome, so no test opens a socket.

---
issue: 206
pr: 726
area: core
status: shipped
date: 2026-12-16
---
# Iterative pipeline steps with loop semantics and the definitions control plane (#206)

Operators can now define iterative pipelines: a definition names its steps as
`run` actions, `gate` checks and `loop` bodies, and the executor runs a loop's
body until its break condition holds — a workspace file, an iteration outcome
expression or an elapsed-seconds ceiling — bounded by `max_iterations`, with the
iteration count stamped on every span the run produces.

Definitions live as JSON documents under the store's `pipelines/` artifact
(0600/0700, created on the first store), readable and managed from the loopback
API — `GET|POST /api/pipelines`, `POST /api/pipelines/delete` and
`GET /api/pipelines/{name}/status` — behind `read:pipelines`/`write:pipelines`
dashboard scopes, every rejected document answered with its validator's report.

The trace stays first-class: each iteration is one span, and the live fold
(`live_loops`) reads them into in-flight and stopped loop states — elapsed time
running while a loop turns — which the desktop app's Pipelines screen and the
dashboard's Pipelines section render alongside the stored definitions.

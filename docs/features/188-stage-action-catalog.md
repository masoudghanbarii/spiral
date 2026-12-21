---
issue: 188
pr: 0
area: runs
status: shipped
date: 2026-12-16
---
# Stage-action catalog: gated, authorized item moves with per-item locks

Agents and runners now ask for stage moves through one typed catalog — the
`stage_move` and guarded `merge` MCP tools, `POST /api/stage_action`, and
`spiral stage move` — where every request is checkable and refused whole:
the caller must act for the item's active run and hold a covering move
scope, the capability mode gates the surface, a passing verdict guards the
merge, and a per-item cooldown keeps fast hand-offs from flapping. Moves
serialize under a per-active-run lock: a second mover gets the 409-style
conflict immediately instead of waiting, and a superseded caller loses its
authority for the item outright. Same-stage repeats without a change are
refused, option-typed updates only carry the fields they name, and the
merge is reachable only as the guarded one — a raw merge exists on no
service surface.

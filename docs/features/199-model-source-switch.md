---
issue: 199
pr: 760
area: factory
status: shipped
date: 2026-12-16
---
# workspace model-source switch with read-only preview, explicit confirm and rollback

An operator moves the fleet from one model source to another in one atomic act, and
puts it back exactly. The `[switch]` manifest (`enrolled` plus optional `source`, a
`models.chain` entry) arms it in `factory.toml` — absent, the feature stays inert.
`SPIRAL_FLAG_MODEL_SOURCE_SWITCH` gates every layer: routes, store operations and the
worker's dispatch resolve it independently.

- **Preview** plans the switch from fresh reads, store-free and zero-write on the
  happy path and on every refusal (byte-identical store-tree regression).
- **Confirm** snapshots the pre-state, journals the next state, commits one rename —
  an interrupted one finishes by that same rename before any later read; replays no-op.
- **Conversions** ride an overlay in the switch state — the automation store is never
  opened; orphaned or unresolvable automations are `blocked`, never touched.
- **Rollback** restores the snapshot exactly at a fresh revision, stamps
  `model_source_rolled_back`, and spends the snapshot only after the restore lands.
- **Audited by spans** with clock-free deterministic ids (a re-drain dedups to a no-op).

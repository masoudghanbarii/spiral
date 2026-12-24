---
issue: 1650
pr: 0000
area: ui
status: shipped
date: 2026-12-22
---
# Desktop Automations panel

The desktop app can now see what the factory runs: an Automations tab in the
Fleet sidebar lists the `automation/` store's declared automations — name,
kind, enabled, owner, model source and bindings — with an editor for create
and edit that seeds the current YAML, validates a submit through the store's
own path, and keeps the draft on an invalid one. The panel owns its fetch:
a failed read shows a panel-scoped stale-error with a Retry button and is
never masked by another panel's success, a supersession token keeps a stale
answer from overwriting a fresh one, and Escape closes the editor only when
it is the active view (⌘9 jumps to the panel). The loopback dashboard gains
a matching automations row behind the same `GET /api/automations` source
with its own independent controller, so the compact surface never shares
navigation state with the full page.
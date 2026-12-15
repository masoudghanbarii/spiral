---
issue: 236
pr: 536
area: ui
status: shipped
date: 2026-12-15
---
# Grouped CLI help and an accessible dashboard

The `spiral` command listing now renders under named categories — dashboard,
factory, fleet, diagnostics, delivery — so users find commands by domain
with `spiral --help`, and `spiral help <subcommand>` prints one entry that
names its category. Dispatcher-level failures (an unknown or missing
subcommand) answer with one structured JSON error line on stderr and exit
2; help text is never a substitute for an error.

The web dashboard's stage drawer is a true modal dialog: Tab and Shift+Tab
cycle inside it, Escape dismisses it, and focus returns to what opened it.
Every button it renders carries an explicit `type="button"`, the pipeline
board's stage headers and the drawer's close control are real
keyboard-reachable buttons, and the fleet list, run tables and stage
history navigate on the arrow keys with a roving `aria-selected`
highlight. Errors announce themselves with `role="alert"` and `aria-live`,
and a fetch failure marks the stage filter `aria-invalid`.

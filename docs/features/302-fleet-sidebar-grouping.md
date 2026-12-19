---
issue: 302
pr: 2048
area: ui
status: shipped
date: 2026-12-18
---
# Fleet sidebar grouping and filtering

The desktop sidebar stops being a flat list once the fleet grows: past a small threshold (`TREE_THRESHOLD: usize = 20` visible items) the work-items screen renders a `container → workspace → item` group tree instead — group headers carrying `name · count`, leaves carrying the item's state glyph next to its reference, a click on a header toggling, a click on a leaf selecting. Every node collapses independently, and the collapse state is persisted by *semantic keys* — `container:<repo>` and `container:<repo>|workspace:<name>` in `Settings::tree_collapsed` (the collapsed side, defaulting to expanded), machine-local like the cursor style — so it survives restarts and item churn: a parent's collapse never rewrites its children's keys, so every child keeps its own state while hidden and gets it back on the re-expand.

The tree is pure (`spiral-core::grouping`): `group_tree` filters *before* building — groups with no visible children never render, a matching child keeps its full parent chain with narrowed counts — and orders containers lexicographic, the unnamed default workspace first, leaves newest-first, mirroring the flat list's order. The workspace level files items under the newest non-empty `attrs.workspace` stamp their spans carry (`ItemView.workspace`, an opt-in field a pre-#302 trace serialises exactly without); the filter query now also matches that workspace name, and the sidebar's search field moved from the central panel to the sidebar's top above everything it narrows, keeping the window's exactly-one-text-field paint intact.

12 core tests and 7 UI regression tests cover the tree shape, the threshold boundary, filter-before-build, collapse preservation and restart persistence, and the quality budget captured the tests' verdicts through the sanctioned `spiral verify quality capture --allow-raise` flow (panicking_calls 5355 → 5361).

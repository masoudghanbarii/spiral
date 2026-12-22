---
issue: 1696
pr: 2940
area: ui
status: shipped
date: 2026-12-22
---
# Row action menu for scheduled-task rows with focus-aware in-flight handling

The work items panel now carries a row action menu (⋮ button) on every row, offering three actions: Run now, Edit, and Remove. The menu is keyboard accessible and tracks in-flight requests per row to prevent stale state issues.

## Key behaviors

- **Menu trigger stays enabled during async requests**: The ⋮ button remains painted and accessible while a request is in flight, though menu items are disabled to prevent duplicate actions.
- **Menu items read current pending state at click time**: When a menu item is clicked, it reads the current `row_in_flight` state from `AppState`, not a stale snapshot from when the menu opened.
- **Focus restoration on row deletion**: When a row with a pending request is deleted, the in-flight flag persists until the worker answers. Focus restoration to the list container or next row happens in the UI layer after the item is removed from the list.

## Implementation

- Added `row_in_flight: HashSet<ItemRef>` to track which rows have actions in flight.
- Added `open_row_menu: Option<ItemRef>` to track which row's menu is open.
- New `Msg` variants: `OpenRowMenu`, `CloseRowMenu`, `RunNow`, `EditItem`, `RemoveItem`, `RowActionFinished`.
- New `Effect::RemoveItem` for the worker to perform deletions.
- Row menu component (`components/row_menu.rs`) with trigger button and popup menu.
- Integration in `ui.rs` work_items panel: each row paints the trigger and popup.
- Worker handler for `Effect::RemoveItem` (placeholder implementation).

## Regression tests

Three regression tests in `tests/ui_tests.rs` cover the three pitfalls:
1. `row_menu_trigger_stays_enabled_during_in_flight_request`
2. `row_menu_items_read_current_pending_state_at_click_time`
3. `row_deletion_with_pending_request_restores_focus`
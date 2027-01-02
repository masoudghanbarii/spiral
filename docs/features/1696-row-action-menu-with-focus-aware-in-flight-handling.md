---
issue: 1696
pr: 2940
area: ui
status: shipped
date: 2026-12-22
---
# Row action menu with focus-aware in-flight handling

Every work-item row carries a keyboard-accessible ⋮ menu offering Run now and
Edit. The trigger stays enabled and focused while a request is in flight; only
the menu items are gated, so keyboard and screen-reader users keep their place
instead of having focus dropped to the body. Items read the live in-flight
state at click time rather than a snapshot taken when the menu opened.

## Implementation

`open_row_menu` and `row_in_flight` live in `AppState`; `OpenRowMenu`,
`CloseRowMenu`, `RunNow`, `EditItem` and `RowActionFinished` drive them, and the
worker answers through `Effect::ForceStart`. Three regression tests cover the
trigger during flight, the click-time read, and a row that disappears while its
request is pending.

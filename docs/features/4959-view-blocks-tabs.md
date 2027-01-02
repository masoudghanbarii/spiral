---
issue: 4959
pr: 5852
area: ui
status: partial
date: 2026-12-30
---
# Zoom, compact blocks, find, bookmarks and tab order in the desktop app

View > Zoom In, Zoom Out and Reset Zoom (⌘=, ⌘-, ⌘0) size the whole app from
80% to 150%; on the factory canvas the same keys zoom the canvas. Compact
mode, the block dividers, the jump-to-bottom button and the blinking cursor
are switches in Settings > Appearance. All five choices are kept in
`settings.json` and obeyed after a restart; a file that does not read is left
alone and the app says so.

In the Terminal, ⌘F finds in every block, or in the selected ones, with a
match count and ⏎ / ⇧⏎ to step. ⌘B bookmarks the selected block and ⌘⌥↑ / ⌘⌥↓
go between bookmarks. Tab > Move Tab Up and Down (⌃⇧←, ⌃⇧→) reorder a
project's sessions in the sidebar. Bookmarks and tab order last as long as the
window, like the blocks and sessions they belong to.

Tested in CI-style runs, not yet clicked through by a person.

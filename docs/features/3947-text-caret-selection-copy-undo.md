---
issue: 3947
pr: 0
area: ui
status: shipped
date: 2026-12-26
---
# The fields have a caret, a selection, a clipboard and an undo

Every text field — the searches, the New agent conversation's prompt, the
Terminal's command line and the command palette's query — edits where its
caret stands: ← and → walk it, ⌥ walks the word runs, ⌘ and Home and End
ride the line's ends, ⇧ stretches the selection, ⌘A takes the line. Typing,
⌫ and pasting take a selection as what they replace, ⌥⌫ erases a word's
run, ⌘⌫ erases to the line's start, and ⌘X and ⌘C put the selection on the
clipboard. ⌘Z gives the last edit back and ⇧⌘Z takes it again; the palette's
query keeps the same editor while it is open. The painter draws the caret
where it stands and the selection as a gold wash; the pure editor is
`spiral-core::text_edit`, the shell keeps one history for the fields.

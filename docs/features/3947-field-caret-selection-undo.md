---
issue: 3947
pr: 3978
area: ui
status: shipped
date: 2026-12-26
---
# Text fields carry a caret, a selection and undo

Every typed field — the searches, the conversation prompt, the Terminal's
command line and the palette's query — moves its caret with ← and → (⌥
jumps a word, ⌘ to the ends, ⇧ stretching the selection), ⌫ takes the
character behind the caret or the selection, ⌘⌫ clears, ⌘A selects the
line and typing replaces it, ⌘X, ⌘C and ⌘V cut, copy and paste at the
caret, and ⌘Z and ⇧⌘Z undo and redo. The caret stands in the line and a
selection lies under the gold wash while the keys may move it.

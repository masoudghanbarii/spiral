---
issue: 3947
pr: 3962
area: ui
status: shipped
date: 2026-12-26
---
# A field has a caret, a selection and an undo

Every keyed field - the searches, the prompt, the command line and the
palette's query - now carries a caret: keys land where it stands, ← and
→ walk the line (⌥ jumps a word, ⌘ runs to its ends, ⇧ stretches the
selection), ⌫ and friends take the selection first, ⌘A selects all and
typing replaces it, ⌘X, ⌘C and ⌘V cut, copy and paste at the caret, and
⌘Z and ⇧⌘Z undo and redo. Typed text no longer appends and silently
drops the line's last character.

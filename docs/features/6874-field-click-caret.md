---
issue: 6874
pr: 6876
area: ui
status: shipped
date: 2026-12-31
---
# A click places a field's caret; a double click takes the word

Clicking in any field of the main window - the searches, the prompt, the
command line, the palette's query, a rename, a factory setting - now stands
the caret where the click landed instead of only taking the field, and a
double click selects the whole word under it; a third click takes the whole
line. Before, a click could only put the keys in the field, and the word
under the pointer was out of reach.

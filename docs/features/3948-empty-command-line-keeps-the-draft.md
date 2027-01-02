---
issue: 3948
pr: 3957
area: ui
status: shipped
date: 2026-12-25
---
# A draft prompt survives an empty ⌘↵ from the Terminal

Sending ⌘↵ from the Terminal with an empty command line no longer trades the
agent prompt's unsent draft for nothing: the conversation opens with the draft
still there and nothing is sent. A command line with words on it still travels
to the agent, as before.

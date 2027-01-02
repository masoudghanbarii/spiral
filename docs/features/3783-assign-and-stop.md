---
issue: 3783
pr: 3785
area: ui
status: shipped
date: 2026-12-24
---
# Assign and stop runs from the GPUI shell

"+ Assign" puts the `agent-ready` label on the selected issue, which queues it
with the issue agent. On a queued issue the button reads "Run next" and moves it
to the front. "Stop run" in the Inspector ends a live run after a second click,
and takes the label off so the issue is not queued again.

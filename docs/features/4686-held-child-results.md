---
issue: 4686
pr: 4696
area: runs
status: shipped
date: 2026-12-27
---
# Child results wait for a parent paused on a usage limit

When a run pauses on a usage limit, the children it created keep working, and their
results are held instead of waking it. The resumed run reads all of them in one turn;
if it is cancelled, expires, fails or is replaced, the results go to the item's owner
with the reason on the issue. The board shows the pause, its reset time (or that none
is known) and how many results it holds, and marks each such child as held.

- `spiral holds list` shows the waits. `resume <token>` runs one now, `cancel <token>`
  ends it.
- `[holds] resume = "confirm"` in `factory.toml` makes held results wait for
  `spiral holds confirm <token>`, for up to a day. The default is `auto`.

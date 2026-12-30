---
issue: 5304
pr: 5332
area: runs
status: shipped
date: 2026-12-30
---
# A second server on one data folder is refused

Starting a second `spiral serve`, `spiral run` or `spiral intake` on a data
folder that one already works for now stops with a message naming the owner,
so the same work is not taken twice. After the owner ends or crashes, the
next start takes over with no cleanup.

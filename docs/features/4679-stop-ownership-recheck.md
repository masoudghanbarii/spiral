---
issue: 4679
pr: 4941
area: runs
status: partial
date: 2026-12-28
---
# A run whose ownership cannot be confirmed is interrupted

Before a builder run takes another step, the runner re-reads its stop requests
and ownership record. A failed read is retried; if it keeps failing, or another
run has taken the item over, the run is interrupted and its work is not taken
as a result. A builder left running by a crash or a failed stop is ended when
the runner next starts. Helpers that left the builder's process group and lost
their parent in a crash are not found.

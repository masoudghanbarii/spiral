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
as a result. While the ownership ledger is unwritable, waiting jobs stay in
line. A builder left running by a crash or a failed stop is ended when the
runner next starts, only if its boot and start time still match. A group whose
leader is gone and whose members were never recorded is left alone and its stop
reads unconfirmed. Helpers that left the group and lost their parent in a crash
are not found.

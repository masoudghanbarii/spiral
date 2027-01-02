---
issue: 6073
pr: 7370
area: runs
status: shipped
date: 2027-01-02
---
# Trace stores refuse writes when corrupt and preserve existing bytes

Work-item trace stores are classified before every write as absent, readable, unreadable or corrupt; zero-byte, oversized or malformed files are never treated as fresh stores.
Writes to unreadable or corrupt stores are refused with a typed reason while the original bytes stay untouched.
Operators can copy a broken store's bytes to a quarantine side location without replacing the active file, and delete or reset operations report explicit results that never claim success on failure.
The encrypted credential map rejects invalid entries instead of accepting them and supports verified resets.
Work items with unreadable or corrupt stores fold to a blocked state with store health exposed in the work-items JSON API and on the loopback dashboard so operators can see writes are refused.

---
issue: 4936
pr: 7364
area: runs
status: shipped
date: 2027-01-02
---
# Guarded nested step-path rewrites for run snapshots

Run snapshots can now be rewritten at a specific nested step path through a guard that checks every path segment, rejects empty or malformed paths, and never resolves an invalid path to the run root. Completed, failed, and cancelled runs refuse rewrites unless an explicit override with actor and reason is supplied and recorded in the snapshot. Accepted rewrites replace only the addressed step while preserving later step records and report exactly which steps changed; rejected requests leave the stored snapshot byte-identical and say so.

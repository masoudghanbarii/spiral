---
issue: 5326
pr: 7365
area: core
status: shipped
date: 2027-01-02
---
# Store homes from newer Spiral builds are never reset on startup

If you roll back to an older Spiral build after a newer build has written your store home, startup now leaves the newer home completely untouched and tells you to upgrade Spiral to open it. Previously, records from a newer build could be mistaken for an outdated schema, triggering an automatic reset that kept a backup on disk but dropped unsalvaged data from the live home.

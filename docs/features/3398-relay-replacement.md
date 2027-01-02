---
issue: 3398
pr: 7367
area: intake
status: partial
date: 2027-01-02
---
# Keep the relay connected when a replacement sends only an ID

If a replacement connection sends only an event ID and drops, intake keeps
listening on the original connection. The next delivery can still arrive there.

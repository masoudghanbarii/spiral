---
issue: 292
pr: 1148
area: core
status: shipped
date: 2026-12-17
---
# Schema-versioned contracts with capability negotiation

Every dashboard body and answer now speaks a stated schema version:
a request announces its own (`schema_version`, defaulting to 1 when
absent so existing callers continue unchanged), a body asking for a
newer version than the server speaks is refused with a readable
capability mismatch before any effect, and every JSON answer is
stamped with the version it was written for. The server publishes
a capability manifest and speaks a handshake that answers the
negotiated version, the shared capabilities, the per-route field
floor and the flags it does not support — what the daemon offers,
discoverable without reading its source. Whatever a body carries
beyond a route's named fields rides as opaque extensions, stored
verbatim on the records it changes: trigger rules, reviews, retries
and manual runs all take them, and an older server forwards a newer
client's fields without learning their names.

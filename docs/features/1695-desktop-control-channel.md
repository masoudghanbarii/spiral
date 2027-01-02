---
issue: 1695
pr: 2942
area: fleet
status: shipped
date: 2026-12-22
---
# Desktop-control channel: open-folder requests land in the foreground app

The loopback `spiral serve` process now hosts a desktop-control channel.
A running desktop app registers itself, polls for commands, and opens the
requested folder in the foreground; with no live app the request is
refused as not-delivered and nothing opens in the background. Folder
paths are restricted to the known Spiral dirs, every request and
delivery is recorded as a span on the item's trace, and the command
palette can open a folder through the same channel.

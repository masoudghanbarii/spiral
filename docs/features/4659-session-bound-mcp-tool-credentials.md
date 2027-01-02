---
issue: 4659
pr: 7396
area: core
status: shipped
date: 2027-01-02
---
# Session-bound MCP tool credentials

MCP tool calls are authorized against the owning session tree recorded in `SessionRegistry`: only the owning session and its descendants may invoke its credentials, while discovery and handshake stay open.
Batches are checked per element and refused as a whole on any unauthorized element; missing session ids and pre-creation calls fail closed; parent walks are bounded and cycle-safe; revocation compares binding identity and teardown closes admission before removing servers.
Refusals are logged and recorded in the trace store against the attempting work item.

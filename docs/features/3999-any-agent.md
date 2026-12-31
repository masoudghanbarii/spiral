---
issue: 3999
pr: 4349
area: factory
status: shipped
date: 2026-12-26
---
# Any agent, with your subscription or your key

A factory step names an agent; `agents.toml` in the Spiral home says what it runs:
Claude Code, Codex, OpenCode or a command of one's own, per project if wanted. A
program uses its own sign-in, or a key kept in the keychain with `spiral agents key`.
An agent that reviews can only read, and a repository's own settings cannot widen
that; a command of one's own reviews only when you say `read-only = true` for it.
Spiral gives no agent a connector's key. A writing Claude Code gets the servers of
`mcp.toml` that its `agents.toml` entry names in `mcp = [...]` (#4992), and can then
read the keys of those servers, as can each started server.

While it has servers or your key, the repository's settings and hooks do not load.
Claude Code still reads `CLAUDE.md`; OpenCode is named the repository's `AGENTS.md`
files. A command the agent runs sees its environment and runs as you.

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

While an agent has servers or a key of yours, the repository's own settings and hooks
do not load. Claude Code still reads its `CLAUDE.md`. OpenCode, with a key named by
`key-env`, does not read its project configuration; the `AGENTS.md` files up to the
repository's root are named to it as instructions, except a link that leads out of
the repository. An agent that
may run commands runs as you, so it can do what any program of yours can, and a
command it runs sees its environment.

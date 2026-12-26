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
An agent that reviews can only read, and none gets a connector's key.

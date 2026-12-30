---
issue: 4959
pr: 0
area: ui
status: partial
date: 2026-12-30
---
# Settings: the agent pages do what they say, or are gone

Every control on the Knowledge, MCP servers, Privacy, Profiles, Referrals,
Shell integration, Spiral Agent and Third party CLI agents pages is now wired
or removed (matrix rows SI18, SI131 to SI196, SI298 to SI308). Wired rows are
`unverified` until clicked through.

## Wired

- **Spiral Agent**: show input hint text, show agent tips, the changelog card of
  a new conversation, and what a prompt sent during a reply does (wait, the
  default, or interrupt). Kept in `settings.json`.
- **Spiral Agent, keys**: Anthropic and OpenAI API keys go to the keychain,
  where the `claude` and `codex` agents read them. Never written to a file,
  shown only as dots, and not copied out.
- **Profiles**: lists `agents.toml` and the installed agents; add and edit open
  the file.
- **MCP servers**: lists and searches `mcp.toml`; add and edit open the file.
- **Knowledge**: lists the project's `AGENTS.md` and `CLAUDE.md`; add and edit
  open them.
- **Referrals and Account > Refer a friend**: Send opens a mail draft to the
  address. The person sends it.
- **Privacy**: says what leaves the computer. It has no switches.

## Removed

- **Shell integration tab**: no subshell or SSH integration (added and
  denylisted commands, Spiralify SSH, SSH extension, ControlMaster).
- **Third party CLI agents tab**: no coding agent runs inside the Terminal
  (toolbar, four Rich Input switches, command pattern, toolbar layout).
- **Knowledge**: rules and suggested rules switches reach no agent.
- **MCP servers**: nothing spawns third party servers; the server cards were
  samples.
- **Privacy**: redaction is always on; nothing sends analytics or crash
  reports; conversations stay here; there is no network log, account page or
  policy page.
- **Referrals**: referral link, Copy link and rewards have no server (B3).
- **Spiral Agent**: nothing generates suggestions, banners, titles or commit
  text; no input auto-detection, `#` search, agent history, auto-approve,
  attribution switch, footer hint, thinking or orchestration display, layout
  choice, tools panel history, cloud agents or handoff.
- **Keys and plans**: no agent reads a Google key; no plan sign-in, credit
  fallback or routers.
- **Chips** (appearance tabs, attribution, CLI agents): samples with no layout
  to edit.
- **Shortcuts**: the seven "Not built" rows are no longer listed.

## Drawn differently from the frames

Knowledge, MCP servers, Profiles, Privacy and the keys are drawn by hand,
because the frames hold sample data. `scripts/gen_settings.py` drops the other
parts (`DROPPED`, `REMOVED_PAGES`).

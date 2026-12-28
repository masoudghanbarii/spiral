# Kite parity (26 December 2026)

Every page of the Kite file "Spiral" against the app, drawn at 1440×900 with the frame's own content.
"Differs" is the share of pixels more than 24/255 off in red, green or blue. The text is drawn by macOS in the
app and by Chrome in the pictures of the frames, so it is never 0.

The screens and settings-about are measured against the frames of 26 December. The other settings frames are
older and draw their page in the main window; their rows were measured there. The page itself is the same, now in
the Settings window at the size "Settings - Pop-up window" gives it.

| Page | Differs |
|---|---|
| design-system-components | 7.53% |
| fleet | 1.25% |
| fleet-work-items-inspector | 2.70% |
| inspector-detail | 2.38% |
| main-new-agent-conversation | 1.74% |
| main-terminal-blocks | 2.03% |
| menu-ai | 0.80% |
| menu-blocks | 0.63% |
| menu-drive | 0.48% |
| menu-edit | 0.45% |
| menu-spiral | 0.29% |
| menu-tab | 0.46% |
| menu-view | 0.60% |
| menu-window | 0.27% |
| settings-about | 3.21% |
| settings-account | 0.72% |
| settings-api-keys | 0.77% |
| settings-appearance | 1.37% |
| settings-appearance-input | 1.15% |
| settings-appearance-tabs | 1.90% |
| settings-billing-and-usage | 1.67% |
| settings-codebase-indexing | 1.07% |
| settings-editor-and-code-review | 2.27% |
| settings-environments | 0.84% |
| settings-features-general | 1.63% |
| settings-features-notifications | 1.12% |
| settings-features-terminal-input | 1.66% |
| settings-knowledge | 0.96% |
| settings-mcp-servers | 1.24% |
| settings-privacy | 1.66% |
| settings-profiles | 1.76% |
| settings-referrals | 1.03% |
| settings-shared-blocks | 0.51% |
| settings-shell-integration | 1.25% |
| settings-spiral-agent | 1.94% |
| settings-spiral-agent-attribution | 1.96% |
| settings-spiral-agent-inference | 1.80% |
| settings-spiral-drive | 0.70% |
| settings-teams | 1.02% |
| settings-third-party-cli-agents | 1.38% |

`cargo run --bin snapshot -- all <folder>` draws them all. The settings pages and menus are generated
from the exported frames by `scripts/gen_settings.py`; `scripts/ci.sh` fails when they fall behind.

## Drawn, with nothing behind it yet

- Settings: a toggle says it isn't built. The Connectors tab has no connectors yet. Lists, amounts,
  addresses and names are the frames' samples. Every other control says it isn't built.
- Projects sidebar: adding a project, a project's skills and factory, and the three shared rows.
- The logo's menu: Log out. There is no account to leave.
- Menus: 35 of the 107 lines work; the rest say they aren't built. File and Help have no frame.
- Lifecycle times, branch, worktree, diff, stream and tokens in the Inspector: the feed does not tell them.
- The Terminal runs one command at a time without a real terminal, so full-screen programs do not work.

## Where Kite disagrees with itself

- Toggles: the Components sheet draws gold600, the settings frames gold400. Each is as drawn.
- Work item rows: the Components sheet and the Work items frame differ. The app follows the
  frame, also on the gallery sheet, which is why design-system-components differs most.
- The Design Tokens sheet shows older semantic colours (success #4ADE80) than Kite's own variables
  (#86A98F). The app follows the variables.
- 6px corners, 13px text, 26px and 17px titles and the white knob are used in the frames but are not
  Kite variables. They are in `design/tokens.json`.
- Live dots: the Projects sidebar draws gold500, every list gold400. Each is as drawn.
- The app icon: the frame's spiral is larger and thicker than `design/assets/AppIcon.icns`. Not changed.

settings-shortcuts (frame "Settings - Shortcuts") has no export here yet: it is drawn by hand from the live
file and held by its own baseline in snapshots/.

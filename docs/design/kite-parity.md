# Kite parity (25 December 2026)

Every page of the Kite file "Spiral" against the app, drawn at 1440×900 with the frame's own content.
"Differs" is the share of pixels that are more than 24/255 off. The text is drawn by macOS in the
app and by Chrome in the pictures of the frames, so it is never 0.

| Page | Differs |
|---|---|
| design-system-components | 2.49% |
| fleet | 1.12% |
| fleet-work-items-inspector | 2.01% |
| inspector-detail | 1.57% |
| main-new-agent-conversation | 0.96% |
| main-terminal-blocks | 0.97% |
| menu-ai | 0.47% |
| menu-blocks | 0.62% |
| menu-drive | 0.47% |
| menu-edit | 0.44% |
| menu-spiral | 0.29% |
| menu-tab | 0.45% |
| menu-view | 0.59% |
| menu-window | 0.26% |
| settings-about | 0.67% |
| settings-account | 0.7% |
| settings-api-keys | 0.75% |
| settings-appearance | 1.33% |
| settings-appearance-input | 1.12% |
| settings-appearance-tabs | 1.85% |
| settings-billing-and-usage | 1.57% |
| settings-codebase-indexing | 1.04% |
| settings-editor-and-code-review | 2.21% |
| settings-environments | 0.81% |
| settings-features-general | 1.58% |
| settings-features-notifications | 1.09% |
| settings-features-terminal-input | 1.61% |
| settings-keyboard-shortcuts | 1.18% |
| settings-knowledge | 0.93% |
| settings-mcp-servers | 1.2% |
| settings-privacy | 1.61% |
| settings-profiles | 1.66% |
| settings-referrals | 1.0% |
| settings-shared-blocks | 0.49% |
| settings-shell-integration | 1.22% |
| settings-spiral-agent | 1.88% |
| settings-spiral-agent-attribution | 1.92% |
| settings-spiral-agent-inference | 1.76% |
| settings-spiral-drive | 0.67% |
| settings-teams | 0.99% |
| settings-third-party-cli-agents | 1.35% |

`cargo run --bin snapshot -- all <folder>` draws them all. The settings pages and menus are generated
from the exported frames by `scripts/gen_settings.py`; `scripts/ci.sh` fails when they fall behind.

## Drawn, with nothing behind it yet

- Settings: toggles turn over in the window but change nothing and are not kept. Lists, amounts,
  addresses and names are the frames' samples. Every other control says it isn't built.
- Menus: 35 of the 107 lines work; the rest say they aren't built. File and Help have no frame.
- Lifecycle times, branch, worktree, diff, stream and tokens in the Inspector: the feed does not tell them.
- The Terminal runs one command at a time without a real terminal, so full-screen programs do not work.

## Where Kite disagrees with itself

- Toggles: the Components sheet draws gold600, the settings frames gold400. Each is as drawn.
- Work item rows: the Components sheet and the Work items frame differ. The app follows the frame.
- The Design Tokens sheet shows older semantic colours (success #4ADE80) than Kite's own variables
  (#86A98F). The app follows the variables.
- 6px corners, 13px text, 26px and 17px titles and the white knob are used in the frames but are not
  Kite variables. They are in `design/tokens.json`.
- The app icon: the frame's spiral is larger and thicker than `design/assets/AppIcon.icns`. Not changed.

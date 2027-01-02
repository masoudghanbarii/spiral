# Spiral design spec - exported from Kite

Source of truth: Kite file **"Spiral - Warp parity desktop UI"** (https://kite.new/p/txkwew8hrrygddba).
These files are a read-only export for implementation agents. Kite stays the editable master;
a frame change is re-exported in a dedicated PR. Do not edit these files by hand.

Each file in `frames/` is one frame's complete markup as drawn: a `div` fragment with inline styles and `data-id` node ids (not a standalone document).
Drawings are written as `data-copy`, by the id of their node, and pictures by their address in Kite.
`about.html` is the page as it is now, drawn by hand in the app; `settings-about.html` is the earlier one.
`factory-blueprint.html` and `factory-yaml.html` are Kite's own HTML export, without the node ids.
Tokens are in [`tokens/tokens.md`](tokens/tokens.md); machine-readable mapping in [`manifest.json`](manifest.json).

## Tiers

- **Tier 1** - build spec. Must be implemented exactly; deviations need a comment on the Kite frame and human approval.
- **Tier 2** - app-relevant later work; implement only when its ticket says so.
- **Tier 3** - reference anatomy only (billing, referrals, teams, cloud, Drive). Never backlog.

## Index

| Page | Frame | File | Tier |
|---|---|---|---|
| Main window | Branding - Logo & App Icon | [`frames/branding-logo-app-icon.html`](frames/branding-logo-app-icon.html) | Tier 1 |
| Main window | Main - New agent conversation | [`frames/main-new-agent-conversation.html`](frames/main-new-agent-conversation.html) | Tier 1 |
| Main window | Main - Terminal blocks | [`frames/main-terminal-blocks.html`](frames/main-terminal-blocks.html) | Tier 1 |
| Main window | Design System - Components | [`frames/design-system-components.html`](frames/design-system-components.html) | Tier 1 |
| Main window | Fleet - Work items - Inspector | [`frames/fleet-work-items-inspector.html`](frames/fleet-work-items-inspector.html) | Tier 1 |
| Main window | Fleet | [`frames/fleet.html`](frames/fleet.html) | Tier 1 |
| Main window | Inspector - detail | [`frames/inspector-detail.html`](frames/inspector-detail.html) | Tier 1 |
| Main window | Project - Factory blueprint | [`frames/factory-blueprint.html`](frames/factory-blueprint.html) | Tier 1 |
| Main window | Project - Factory YAML | [`frames/factory-yaml.html`](frames/factory-yaml.html) | Tier 1 |
| Main window | Design Tokens | [`frames/design-tokens.html`](frames/design-tokens.html) | Tier 1 |
| Menus | Menu - Spiral | [`frames/menu-spiral.html`](frames/menu-spiral.html) | Tier 1 |
| Menus | Menu - Edit | [`frames/menu-edit.html`](frames/menu-edit.html) | Tier 1 |
| Menus | Menu - View | [`frames/menu-view.html`](frames/menu-view.html) | Tier 1 |
| Menus | Menu - Tab | [`frames/menu-tab.html`](frames/menu-tab.html) | Tier 1 |
| Menus | Menu - Blocks | [`frames/menu-blocks.html`](frames/menu-blocks.html) | Tier 1 |
| Menus | Menu - AI | [`frames/menu-ai.html`](frames/menu-ai.html) | Tier 1 |
| Menus | Menu - Drive | [`frames/menu-drive.html`](frames/menu-drive.html) | Tier 1 |
| Menus | Menu - Window | [`frames/menu-window.html`](frames/menu-window.html) | Tier 1 |
| Menus | Menu - Spiral logo (top right) | [`frames/logo-menu.html`](frames/logo-menu.html) | Tier 1 |
| Settings | Settings - Account | [`frames/settings-account.html`](frames/settings-account.html) | Tier 2 |
| Settings | Settings - Spiral Agent | [`frames/settings-spiral-agent.html`](frames/settings-spiral-agent.html) | Tier 1 |
| Settings | Settings - Spiral Agent - Inference | [`frames/settings-spiral-agent-inference.html`](frames/settings-spiral-agent-inference.html) | Tier 1 |
| Settings | Settings - Spiral Agent - Attribution | [`frames/settings-spiral-agent-attribution.html`](frames/settings-spiral-agent-attribution.html) | Tier 1 |
| Settings | Settings - Profiles | [`frames/settings-profiles.html`](frames/settings-profiles.html) | Tier 1 |
| Settings | Settings - MCP Servers | [`frames/settings-mcp-servers.html`](frames/settings-mcp-servers.html) | Tier 1 |
| Settings | Settings - Keyboard shortcuts | [`frames/settings-keyboard-shortcuts.html`](frames/settings-keyboard-shortcuts.html) | Tier 1 |
| Settings | Settings - Knowledge | [`frames/settings-knowledge.html`](frames/settings-knowledge.html) | Tier 2 |
| Settings | Settings - Third party CLI agents | [`frames/settings-third-party-cli-agents.html`](frames/settings-third-party-cli-agents.html) | Tier 2 |
| Settings | Settings - Billing and Usage | [`frames/settings-billing-and-usage.html`](frames/settings-billing-and-usage.html) | Tier 3 |
| Settings | Settings - Codebase Indexing | [`frames/settings-codebase-indexing.html`](frames/settings-codebase-indexing.html) | Tier 2 |
| Settings | Settings - Editor and Code Review | [`frames/settings-editor-and-code-review.html`](frames/settings-editor-and-code-review.html) | Tier 2 |
| Settings | Settings - Environments | [`frames/settings-environments.html`](frames/settings-environments.html) | Tier 3 |
| Settings | Settings - API keys | [`frames/settings-api-keys.html`](frames/settings-api-keys.html) | Tier 3 |
| Settings | Settings - Teams | [`frames/settings-teams.html`](frames/settings-teams.html) | Tier 3 |
| Settings | Settings - Appearance | [`frames/settings-appearance.html`](frames/settings-appearance.html) | Tier 1 |
| Settings | Settings - Appearance - Input | [`frames/settings-appearance-input.html`](frames/settings-appearance-input.html) | Tier 1 |
| Settings | Settings - Appearance - Tabs | [`frames/settings-appearance-tabs.html`](frames/settings-appearance-tabs.html) | Tier 1 |
| Settings | Settings - Features - General | [`frames/settings-features-general.html`](frames/settings-features-general.html) | Tier 1 |
| Settings | Settings - Shell integration | [`frames/settings-shell-integration.html`](frames/settings-shell-integration.html) | Tier 1 |
| Settings | Settings - Features - Notifications | [`frames/settings-features-notifications.html`](frames/settings-features-notifications.html) | Tier 2 |
| Settings | Settings - Referrals | [`frames/settings-referrals.html`](frames/settings-referrals.html) | Tier 3 |
| Settings | Settings - Shared blocks | [`frames/settings-shared-blocks.html`](frames/settings-shared-blocks.html) | Tier 2 |
| Settings | Settings - Features - Terminal Input | [`frames/settings-features-terminal-input.html`](frames/settings-features-terminal-input.html) | Tier 2 |
| Settings | Settings - Spiral Drive | [`frames/settings-spiral-drive.html`](frames/settings-spiral-drive.html) | Tier 3 |
| Settings | Settings - Privacy | [`frames/settings-privacy.html`](frames/settings-privacy.html) | Tier 2 |
| Settings | Settings - About | [`frames/settings-about.html`](frames/settings-about.html) | Tier 2 |
| Settings | Settings - Pop-up window | [`frames/window-settings.html`](frames/window-settings.html) | Tier 1 |
| Settings | Settings - Connectors | [`frames/connectors.html`](frames/connectors.html) | Tier 1 |
| Settings | Settings - About | [`frames/about.html`](frames/about.html) | Tier 2 |

## Snapshots

`snapshots/gallery.png` is the approved headless baseline for the component gallery
(SPR-2590), not a Kite export. `snapshots/gallery.before-font-colour.png` is kept as the
before image for the font/colour gate. Regenerate into a temp file with
`cargo run --bin snapshot` in `rust/crates/spiral-gpui`; after the owner approves the
image, copy it over `snapshots/gallery.png`.

`cargo run --bin snapshot -- all <folder>` draws every screen, settings page and menu;
`scripts/ci.sh` compares a set of them with the pictures here. How close each one is to its
frame is in [`../kite-parity.md`](../kite-parity.md).

## Re-exporting

Export is generated from the Kite MCP `layer_source` output; large frames arrive split across
responses and are reassembled by node id. When a frame changes, re-run the export and open a PR
whose body quotes the changed frame name and its Kite node id.

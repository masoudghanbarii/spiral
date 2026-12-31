# Parity traceability matrix (#4959)

Row IDs are frozen: new rows are appended, retired IDs are not reused. Settings frames are `SF` (were `S`).

**A row is "works" only after a click-through.** `unverified` means code handles it. `missing` includes menu lines the app does not show. TKEE = tooltip, keyboard path, error state, empty state, each proven per row (`----` none). A row is `works` only with handler, real state, persistence after restart, all four of TKEE, a test and click-through.

## Rules (owner, binding)

- Burndown by rows. One PR per row cluster of 10 to 20 rows, never across slices. At most 2 PRs open.
- Order S0 Shell, S1 Canvas, S2 Sessions, S3 Settings, S4 Dashboard and Fleet, S5 Connectors. S0 and S1 approved; later slices after these amendments.
- No control without handler, state, error and empty state, tooltip, keyboard path and test: wire it or remove it. No sample data.
- Each PR: row IDs with before and after status, acceptance script run, restart checked, screenshot against the frame, green CI, a reviewer who clicks through, matrix updated in the same PR.
- Daily report on #4959. BugPatrol and a manual click-through run beside S0; findings become rows before S3. Muse audit findings are answered before merge.

## Counts

| Section | Rows | By status |
|---|---|---|
| A. Kite: Main window (20 of 20) | 20 | 7 removed, 13 unverified |
| A. Kite: Menus (10 of 10) | 10 | 10 unverified |
| A. Kite: Settings (30 of 30) | 30 | 10 removed, 20 unverified |
| B. Menu items | 107 | 37 removed, 70 unverified |
| C. Settings items | 291 | 8 blocked, 159 removed, 124 unverified |
| D. Main window controls | 100 | 2 blocked, 2 missing, 2 removed, 91 unverified, 3 works |
| **Total** | **558** | 10 blocked, 2 missing, 215 removed, 328 unverified, 3 works |

Click-through of 12-30 (commit 4d990d38, fresh `SPIRAL_HOME`, background control): hover and typing could not be exercised reliably, so no tooltip was proven. W13, W14 and W20 rest on the TKEE and test already recorded on the row plus this click-through.

## Slices and acceptance scripts

- **S0 Shell:** fresh home opens empty; add and remove a project; back and forward by mouse, key and menu; every menu line acts or is recorded removed; restart keeps the projects.
- **S1 Canvas:** new project is empty; choose a template; drag a block to an exact point; move it and wires follow; wire, reroute and delete ports; an incompatible wire is refused with the reason; pan and zoom; double click sets a Slack channel and action, adds a port and a case; resize YAML; edit either view and see the other; restart restores positions, wires and config; Done shows evidence.
- **S2 Sessions:** two sessions, switch while one replies, restart restores; folder chip; branch picker; changes counter opens the diff sidebar; agent picker; tooltips and shortcuts.
- **S3 Settings, skills, shared:** change each kept setting, restart, see it obeyed; create a skill; import from .claude; assign to two projects; shortcuts as listed.
- **S4 Dashboard and fleet:** real numbers or empty state per metric; hill climb from trace to rollback.
- **S5 Connectors:** sign in and token per service with its scopes; keychain evidence; restart stays connected; disconnect and reconnect.

## Blockers that need the owner

- **B1** OAuth apps for GitHub (device flow), GitLab, Linear, Slack: client ids in `~/.spiral/apps.toml`.
- **B2** An email sending service and its key.
- **B4** When the issue agent may be turned on (Run next, stop).
- **B5** A Jira OAuth app (Atlassian developer console): client id and secret.
- **B6** Apple Developer ID and notarisation credentials, to sign the app.
- **B7** A Slack workspace admin to install the Slack app.
- **B8** A self-hosted GitLab host and a PAT for it, to prove self-managed sign-in.

## B3: what is removed (default, unless the owner says keep)

Pages: Billing and usage, Teams, Shared blocks, Spiral Drive, API keys, Environments, Indexing and projects, Editor and Code Review. Controls: settings sync, log out, check for updates, the referral reward list and Copy link. Refer a friend (link and form) stays. Rows move to `removed` in the PR that removes them.

## A. Kite: Main window (20 of 20)

| ID | Item | Expected behaviour | State and persistence | Test | TKEE | Status | Plan |
|---|---|---|---|---|---|---|---|
| K1 | Main: New agent conversation `033311f9` | Matches the frame at the frame size | screens/new_agent_conversation.rs | none | ---- | unverified | S2 |
| K2 | Main: Terminal blocks `9678611e` | Matches the frame at the frame size | screens/terminal.rs | none | ---- | unverified | S2 |
| K3 | Design System: Components `067750ab` | Matches the frame at the frame size | kit.rs, kit/ | none | ---- | unverified | S0; gallery snapshot within 0.150% of the committed picture (limit 0.5%) |
| K4 | Fleet: Work items: Inspector `b113b511` | Matches the frame at the frame size | screens/fleet.rs, shell.rs | none | ---- | unverified | S4 |
| K5 | Fleet `34ccb24c` | Matches the frame at the frame size | screens/fleet.rs | none | ---- | unverified | S4 |
| K6 | Inspector: detail `85b1455b` | Matches the frame at the frame size | shell.rs | none | ---- | unverified | S4 |
| K7 | Design Tokens `8188143a` | Matches the frame at the frame size | theme.rs (generated, checked in CI) | none | ---- | unverified | S0; gen_tokens --check and --audit-hex pass |
| K8 | Branding: logo and app icon `95ddfcb8` | Matches the frame at the frame size | app icon, kit/loader | none | ---- | unverified | S0; logo and loader held by kit tests; the app icon is not compared |
| K9 | Factory blueprint `34203465` | Matches the frame at the frame size | screens/factory.rs | none | ---- | unverified | S1; snapshot factory-blueprint within 0.128% of the committed picture (limit 0.5%) |
| K10 | Factory YAML `0b3cfd01` | Matches the frame at the frame size | screens/factory_yaml.rs | none | ---- | unverified | S1; snapshot factory-yaml within 0.024% of the committed picture (limit 0.5%) |
| K11 | Loop 1: Agent loop `022de5cb` | Matches the frame at the frame size | none | none | ---- | removed | S1: explanatory diagram of one loop stage with sample data, not an app screen; the factory canvas (K9) draws whatever the project's file says |
| K12 | Loop 2: Verification loop `40b5ff6a` | Matches the frame at the frame size | none | none | ---- | removed | S1: explanatory diagram of one loop stage with sample data, not an app screen; the factory canvas (K9) draws whatever the project's file says |
| K13 | Loop 3: Event loop `2e47228f` | Matches the frame at the frame size | none | none | ---- | removed | S1: explanatory diagram of one loop stage with sample data, not an app screen; the factory canvas (K9) draws whatever the project's file says |
| K14 | Loop 4: Hill climbing loop `43308797` | Matches the frame at the frame size | none | none | ---- | removed | S1: explanatory diagram of one loop stage with sample data, not an app screen; the factory canvas (K9) draws whatever the project's file says |
| K15 | Spiral hierarchy `2d7e39b4` | Matches the frame at the frame size | none | none | ---- | removed | S4: explanatory diagram of how Factory, Spirals and the project nest, not an app screen; K16 is the screen |
| K16 | Factory overview `f3132956` | Matches the frame at the frame size | screens/factory_overview.rs | spiral-exec, spiral-gpui | TKEE | unverified | S4: one card, since a project has one line; no search, proposal chip or New Spiral; no click-through |
| K17 | Dashboard analytics `173368d7` | Matches the frame at the frame size | screens/dashboard.rs | spiral-gpui | TKEE | unverified | S4: real figures only; bars instead of the line and scatter charts, repository chips, no eval score, no click-through |
| K18 | Dashboard: date filter open `0fe79851` | Matches the frame at the frame size | screens/dashboard.rs | spiral-gpui | TKEE | unverified | S4: presets, month, marked days, Apply; no click-through |
| K19 | Ship Spiral: merged hill climb sample `f11b3003` | Matches the frame at the frame size | none | none | ---- | removed | S1: a marked sample of a merged line, not an app screen; the factory canvas (K9) draws the project's own line |
| K20 | Port inspector specimen `2af6a1e4` | Matches the frame at the frame size | none | none | ---- | removed | S1: component specimen with sample data, not an app screen; a card's settings on the canvas are the inspector |

## A. Kite: Menus (10 of 10)

| ID | Item | Expected behaviour | State and persistence | Test | TKEE | Status | Plan |
|---|---|---|---|---|---|---|---|
| M1 | Menu: Spiral `48e2fb33` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M2 | Menu: Edit `879464f3` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M3 | Menu: View `638acc8a` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M4 | Menu: Tab `91ce5382` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M5 | Menu: Blocks `0f89c05f` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M6 | Menu: AI `561e24d0` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M7 | Menu: Drive `cedb4c62` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M8 | Menu: Window `bc9cd90d` | Matches the frame at the frame size | menus/ | none | ---- | unverified | S0; lines generated from the frame (gen_settings --check) and held by menus tests; look not compared |
| M9 | Menu: Spiral logo `c2dc3b66` | Matches the frame at the frame size | shell.rs logo_menu | none | ---- | unverified | S0; logo button tooltip proven; menu look not compared |
| M10 | Menu: macOS menu bar (reference) `a16ede5c` | Matches the frame at the frame size | menus/native.rs | none | ---- | unverified | S0; bar contents held by menus/native.rs tests; look not compared |

## A. Kite: Settings (30 of 30)

| ID | Item | Expected behaviour | State and persistence | Test | TKEE | Status | Plan |
|---|---|---|---|---|---|---|---|
| SF1 | Settings: Account `37795d2b` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF2 | Settings: Spiral Agent `56a22d66` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF3 | Settings: Inference `9ed8df90` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF4 | Settings: Attribution `d3a71fbe` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF5 | Settings: Profiles `5a9f0af7` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF6 | Settings: MCP Servers `77d0611f` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF7 | Settings: Knowledge `2c4bc19b` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF8 | Settings: Third party CLI agents `8ed74108` | Matches the frame at the frame size | not drawn | none | ---- | removed | S3: nothing behind any of its controls |
| SF9 | Settings: Billing and Usage `756da1d5` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF10 | Settings: Codebase Indexing `ad9541d9` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF11 | Settings: Editor and Code Review `6a66a4c2` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF12 | Settings: Environments `a88315a2` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF13 | Settings: API keys `c126bba3` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF14 | Settings: Teams `19e7f6f0` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF15 | Settings: Appearance `53f14e13` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF16 | Settings: Appearance: Input `420fc47e` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF17 | Settings: Appearance: Tabs `40abca86` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF18 | Settings: Features: General `49b5c02b` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF19 | Settings: Features: Terminal Input `1e477ab2` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF20 | Settings: Features: Notifications `4f3eb57d` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF21 | Settings: Shortcuts `ea12ee98` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF22 | Settings: Shell integration `e2cd01ff` | Matches the frame at the frame size | not drawn | none | ---- | removed | S3: nothing behind any of its controls |
| SF23 | Settings: Referrals `410625e8` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF24 | Settings: Shared blocks `74d0524c` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF25 | Settings: Spiral Drive `664ba313` | Matches the frame at the frame size | screens/settings/ | none | ---- | removed | B3: no server, so not in the app |
| SF26 | Settings: Privacy `e3f0e4f8` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF27 | Settings: About `5e839170` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF28 | Settings: Pop-up window `08d75017` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF29 | Settings: Connectors `49122225` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |
| SF30 | Settings: Connect GitHub sheet `7ecb9264` | Matches the frame at the frame size | screens/settings/ | none | ---- | unverified | S3 |

## B. Menu items

| ID | Item | Expected behaviour | State and persistence | Test | TKEE | Status | Plan |
|---|---|---|---|---|---|---|---|
| MI1 | AI > New Agent Pane (⌃Space) | Does "New Agent Pane" | menus::Command | the_keys_the_frames_print_answer | -K-- | unverified | S0; printed ⌃Space now bound (was dead; macOS may take it for input sources); no click-through |
| MI2 | AI > Attach Selection as Agent Context (⌃⇧Space) | Puts the selected Terminal blocks (last 40 lines each) on the prompt | menus::Command; prompt | blocks_are_selected_scrolled_to_copied_and_attached, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; says why with nothing to act on; no click-through |
| MI3 | AI > Open AI Command Suggestions (⌃`) | Does "Open AI Command Suggestions" | not in the native menu | none | ---- | removed | no command-suggestion feature; ⌘P and the agent prompt are what exists |
| MI4 | AI > Open AI Rules | Does "Open AI Rules" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened Settings > Knowledge; opens the Settings window (tab not asserted here) |
| MI5 | AI > Open MCP Servers | Does "Open MCP Servers" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened Settings > MCP Servers; opens the Settings window (tab not asserted here) |
| MI6 | Blocks > Clear Blocks (⌘K) | Does "Clear Blocks" | menus::Command | a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: cleared the blocks; says why with no block (was silent) |
| MI7 | Blocks > Select Previous Block (⌘↑) | Selects the block before the selection, else the newest | TerminalBlocks selection (this run) | blocks_are_selected_scrolled_to_copied_and_attached, a_line_with_nothing_to_act_on_says_why, the_keys_the_frames_print_answer | -KEE | unverified | S0; click-through 12-30: outlined the newest block; order across several blocks not checked; ⌘↑ picks; says why with no block |
| MI8 | Blocks > Select Next Block (⌘↓) | Selects the block after the selection, else the newest | TerminalBlocks selection (this run) | blocks_are_selected_scrolled_to_copied_and_attached, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; says why with no block; no click-through |
| MI9 | Blocks > Select All Blocks | Selects every Terminal block; Copy and Attach act on them | TerminalBlocks selection (this run) | blocks_are_selected_scrolled_to_copied_and_attached, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; says why with nothing to act on; no click-through |
| MI10 | Blocks > Scroll to Top of Selected Block (⇧⌘↑) | Puts the selected block's first line at the top | list scroll | blocks_are_selected_scrolled_to_copied_and_attached, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: put the block's first line at the top; says why with no block |
| MI11 | Blocks > Scroll to Bottom of Selected Block (⇧⌘↓) | Puts the selected block's last line at the foot | list scroll | blocks_are_selected_scrolled_to_copied_and_attached, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: put the block's last line at the foot; says why with no block |
| MI12 | Blocks > Share Selected Block (⇧⌘S) | Does "Share Selected Block" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI13 | Blocks > View Shared Blocks… | Does "View Shared Blocks…" | not in the native menu | menus tests | ---- | removed | B3: no server, so not in the app |
| MI14 | Blocks > Bookmark Selected Block (⌘B) | Does "Bookmark Selected Block" | the menu, ⌘B and the palette mark the selected blocks; ⌘⌥↑ and ⌘⌥↓ go between marks; the Terminal session (blocks do not outlive the app) | core terminal_blocks, viewing.rs, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0: click through; click-through 12-30: menu line pressed, no visible mark seen; not proven; says why with no block |
| MI15 | Blocks > Find Within Selected Block (⌘F) | Does "Find Within Selected Block" | the menu and ⌘F with a block selected open the find line over it; the Terminal session | viewing.rs, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0: click through; click-through 12-30: opened the find line; no query typed; says why with no block |
| MI16 | Blocks > Copy Command and Output (⌘C) | Does "Copy Command and Output" | menus::Command | a_line_with_nothing_to_act_on_says_why, the_keys_the_frames_print_answer | -KEE | unverified | S0; ⌘C now bound over a selected block (was dead); a selection on the command line still wins; no click-through |
| MI17 | Blocks > Copy Command (⇧⌘C) | Does "Copy Command" | menus::Command | a_line_with_nothing_to_act_on_says_why, the_keys_the_frames_print_answer | -KEE | unverified | S0; printed key now bound (was dead); no click-through |
| MI18 | Blocks > Copy Command Output (⌥⇧⌘C) | Does "Copy Command Output" | menus::Command | a_line_with_nothing_to_act_on_says_why, the_keys_the_frames_print_answer | -KEE | unverified | S0; printed key now bound (was dead); no click-through |
| MI19 | Blocks > Show In-band Command Blocks | Does "Show In-band Command Blocks" | not in the native menu | none | ---- | removed | the Terminal has no in-band command blocks to show or hide |
| MI20 | Blocks > Show Warpified SSH Blocks | Does "Show Warpified SSH Blocks" | not in the native menu | none | ---- | removed | the Terminal has no warpified SSH blocks to show or hide |
| MI21 | Drive > New Personal Workflow | Does "New Personal Workflow" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI22 | Drive > New Personal Notebook | Does "New Personal Notebook" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI23 | Drive > New Personal Prompt | Does "New Personal Prompt" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI24 | Drive > New Personal Environment Variables | Does "New Personal Environment Variables" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI25 | Drive > New Team Workflow | Does "New Team Workflow" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI26 | Drive > New Team Notebook | Does "New Team Notebook" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI27 | Drive > New Team Prompt | Does "New Team Prompt" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI28 | Drive > New Team Environment Variables | Does "New Team Environment Variables" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI29 | Drive > Open Left Panel (⌘\\) | Does "Open Left Panel" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; shows and hides the sidebar; no click-through |
| MI30 | Drive > Search Spiral Drive | Does "Search Spiral Drive" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI31 | Drive > Open Team Settings | Does "Open Team Settings" | not in the native menu | menus tests | ---- | removed | B3: no server, so not in the app |
| MI32 | Drive > Open AI Rules | Does "Open AI Rules" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened Settings > Knowledge; opens the Settings window (tab not asserted here) |
| MI33 | Drive > Open MCP Servers | Does "Open MCP Servers" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened Settings > MCP Servers; opens the Settings window (tab not asserted here) |
| MI34 | Drive > Share Pane | Does "Share Pane" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI35 | Drive > Share Current Session | Does "Share Current Session" | not in the native menu | none | ---- | removed | B3: no server, so not in the app |
| MI36 | Edit > Undo (⌘Z) | Does "Undo" | menus::Command | the_edit_keys_work_on_the_command_line | -K-- | unverified | S0; click-through 12-30: undid a card move on the canvas; key proven on the command line |
| MI37 | Edit > Redo (⇧⌘Z) | Does "Redo" | menus::Command | the_edit_keys_work_on_the_command_line | -K-- | unverified | S0; click-through 12-30: redid a card move on the canvas; key proven on the command line |
| MI38 | Edit > Cut (⌘X) | Does "Cut" | menus::Command | the_edit_keys_work_on_the_command_line | -K-- | unverified | S0; key proven on the command line; no click-through |
| MI39 | Edit > Copy (⌘C) | Does "Copy" | menus::Command | the_edit_keys_work_on_the_command_line | -K-- | unverified | S0; key proven on the command line; no click-through |
| MI40 | Edit > Paste (⌘V) | Does "Paste" | menus::Command | the_edit_keys_work_on_the_command_line | -K-- | unverified | S0; key proven on the command line; no click-through |
| MI41 | Edit > Select All (⌘A) | Does "Select All" | menus::Command | the_edit_keys_work_on_the_command_line | -K-- | unverified | S0; ⌘A proven on the command line; no click-through |
| MI42 | Edit > Clear Command Editor (⌃C) | Does "Clear Command Editor" | menus::Command | the_edit_keys_work_on_the_command_line | ---- | unverified | S0; line clears the field; the printed ⌃C is not bound (⌃C interrupts a command); no click-through |
| MI43 | Edit > Add Selection for Next Occurrence (⌃G) | Does "Add Selection for Next Occurrence" | not in the native menu | none | ---- | removed | editors keep one caret; several selections need a new editor model |
| MI44 | Edit > Add Cursor Above (⌃⇧↑) | Does "Add Cursor Above" | not in the native menu | none | ---- | removed | editors keep one caret; several carets need a new editor model |
| MI45 | Edit > Add Cursor Below (⌃⇧↓) | Does "Add Cursor Below" | not in the native menu | none | ---- | removed | editors keep one caret; several carets need a new editor model |
| MI46 | Edit > Find in Terminal (⌘F) | Does "Find in Terminal" | the menu and ⌘F open the find line over every block; the Terminal session | viewing.rs, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0: click through; click-through 12-30: opened the find line; no query typed; says why with nothing to search or open |
| MI47 | Edit > Go to Line (⌃G) | Asks for a line number of the factory file and puts the caret there (⌃G) | caret (this run); a toast when no file is open | go_to_line_puts_the_caret_on_the_line, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0: click through; says why with nothing to search or open; no click-through |
| MI48 | Edit > Focus Terminal Input (⌘L) | Does "Focus Terminal Input" | menus::Command | the_keys_the_frames_print_answer | -K-- | unverified | S0; printed ⌘L now bound (was dead); no click-through |
| MI49 | Edit > Synchronize Inputs (›) | Does "Synchronize Inputs" | not in the native menu | none | ---- | removed | no split panes, so there are no inputs to keep in step |
| MI50 | Edit > ✓ Use Spiral's Prompt | Does "Use Spiral's Prompt" | not in the native menu | none | ---- | removed | commands run without an interactive shell, so there is no shell prompt to swap in |
| MI51 | Edit > ✓ Copy on Select within the Terminal | Does "Copy on Select within the Terminal" | not in the native menu | none | ---- | removed | Terminal output cannot be selected as text, only as whole blocks |
| MI52 | Spiral > About Spiral | Does "About Spiral" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened Settings on About; opens the Settings window (tab not asserted here) |
| MI53 | Spiral > Invite People… | Does "Invite People…" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; opens the Settings window (tab not asserted here); no click-through |
| MI54 | Spiral > ⚙ Settings… (›) | Does "Settings…" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened Settings; opens the Settings window (tab not asserted here) |
| MI55 | Spiral > View Latest Changelog (⌥⌘O) | Does "View Latest Changelog" | menus::Command | the_keys_the_frames_print_answer, the_menu_lines_that_open_something_open_it | -K-- | unverified | S0; printed ⌥⌘O now bound (was dead); no click-through |
| MI56 | Spiral > Services (›) | Does "Services" | in the native menu | the_app_menu_carries_the_systems_services | ---- | unverified | S0: system submenu; system submenu; no click-through |
| MI57 | Spiral > Privacy Policy… | Does "Privacy Policy…" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; opens the Settings window (tab not asserted here); no click-through |
| MI58 | Spiral > Hide Spiral (⌘H) | Does "Hide Spiral" | menus::Command | menus::tests::every_bound_key_is_a_line_printed_hint | -K-- | unverified | S0; the printed key is the bound one; the act is macOS, not run on the test platform; no click-through |
| MI59 | Spiral > Hide Others (⌥⌘H) | Does "Hide Others" | menus::Command | menus::tests::every_bound_key_is_a_line_printed_hint | -K-- | unverified | S0; the printed key is the bound one; the act is macOS, not run on the test platform; no click-through |
| MI60 | Spiral > Show All | Does "Show All" | menus::Command | menus/native.rs | ---- | unverified | S0; on the bar; the act is macOS, not run on the test platform; no click-through |
| MI61 | Spiral > Set Spiral as Default Terminal | Does "Set Spiral as Default Terminal" | not in the native menu | none | ---- | removed | the app opens no scripts or shell links, so it cannot be the default terminal |
| MI62 | Spiral > Log out | Does "Log out" | not shown in the native menu | none | ---- | removed | B3: no server, left out |
| MI63 | Spiral > Quit Spiral (⌘Q) | Does "Quit Spiral" | menus::Command | menus::tests::every_bound_key_is_a_line_printed_hint | -K-- | unverified | S0; the printed key is the bound one; the act is macOS, not run on the test platform; no click-through |
| MI64 | Tab > Rename the Current Tab | Names the current conversation or Terminal from the palette line | session title, lost on restart like the session | tabs_are_renamed_navigated_and_closed, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: renamed the Terminal tab; the name was still there after restart; says why with no tab |
| MI65 | Tab > Split Pane Right (⌘D) | Does "Split Pane Right" | not in the native menu | none | ---- | removed | the app has no split panes; building them is its own feature |
| MI66 | Tab > Split Pane Left | Does "Split Pane Left" | not in the native menu | none | ---- | removed | the app has no split panes; building them is its own feature |
| MI67 | Tab > Split Pane Down (⇧⌘D) | Does "Split Pane Down" | not in the native menu | none | ---- | removed | the app has no split panes; building them is its own feature |
| MI68 | Tab > Split Pane Up | Does "Split Pane Up" | not in the native menu | none | ---- | removed | the app has no split panes; building them is its own feature |
| MI69 | Tab > Move Tab Up (⌃⇧←) | Does "Move Tab Up" | the menu and ⌃⇧← move the current session up in the sidebar; the window (sessions do not outlive the app) | tabs.rs, viewing.rs, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0: click through; says why with no tab; no click-through |
| MI70 | Tab > Move Tab Down (⌃⇧→) | Does "Move Tab Down" | the menu and ⌃⇧→ move the current session down in the sidebar; the window | tabs.rs, viewing.rs, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0: click through; says why with no tab; no click-through |
| MI71 | Tab > Switch to Next Tab (⌃→) | Does "Switch to Next Tab" | menus::Command | the_tab_and_window_lines_move_about | ---- | unverified | S0; switches both ways; keyboard is ⌘], the printed ⌃← ⌃→ are not bound (macOS Spaces takes them); no click-through |
| MI72 | Tab > Switch to Previous Tab (⌃←) | Does "Switch to Previous Tab" | menus::Command | the_tab_and_window_lines_move_about | ---- | unverified | S0; switches both ways; keyboard is ⌘], the printed ⌃← ⌃→ are not bound (macOS Spaces takes them); no click-through |
| MI73 | Tab > Activate Next Pane (⌘]) | Does "Activate Next Pane" | not in the native menu | none | ---- | removed | the app has no split panes to move between or maximize |
| MI74 | Tab > Activate Previous Pane (⌘[) | Does "Activate Previous Pane" | not in the native menu | none | ---- | removed | the app has no split panes to move between or maximize |
| MI75 | Tab > Toggle Maximize Active Pane (⇧⌘↵) | Does "Toggle Maximize Active Pane" | not in the native menu | none | ---- | removed | the app has no split panes to move between or maximize |
| MI76 | Tab > Close the Current Tab | Discards the current tab, chosen twice | window sessions | tabs_are_renamed_navigated_and_closed, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: asked "Close 1 tab?", second choice closed it; says why with no tab |
| MI77 | Tab > Close Other Tabs | Discards the project's other tabs, chosen twice | window sessions | tabs_are_renamed_navigated_and_closed, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; says why with no tab; no click-through |
| MI78 | Tab > Close Tabs Below | Discards the tabs listed below the current one, chosen twice | window sessions | tabs_are_renamed_navigated_and_closed, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; says why with no tab; no click-through |
| MI79 | View > Open Left Panel (⌘\\) | Does "Open Left Panel" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: hid and showed the left panel; shows and hides the sidebar |
| MI80 | View > Command Palette (⌘P) | Does "Command Palette" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: opened the palette; opens the command palette |
| MI81 | View > Navigation Palette (⇧⌘P) | Lists every project's sessions and goes to the one picked | none | tabs_are_renamed_navigated_and_closed, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: listed the one session and Return went to it; only one project; says why with nothing to list |
| MI82 | View > Launch Configuration Palette (⌃⌘L) | Does "Launch Configuration Palette" | not in the native menu | none | ---- | removed | Spiral has no launch configurations |
| MI83 | View > Toggle Files Palette (⌘O) | Lists the project folder's files by name (⌘O); a pick shows it in Finder | read off the UI thread; nothing kept | the_files_palette_lists_the_projects_files, a_line_with_nothing_to_act_on_says_why, the_files_palette_lists_the_projects_files | -KEE | unverified | S0: click through; click-through 12-30: listed the project files; Finder reveal not tried; ⌘O and the no-project message |
| MI84 | View > Left Panel: Project Explorer (⌃1) | Opens the projects sidebar with the keys in its search (menu and palette; ⌃1 stays the first project tab) | left panel, this run | the_project_explorer_opens_the_sidebar_on_its_search | ---- | unverified | S0: click through; click-through 12-30: put the keys in the project search; printed ⌃1 is not bound (project tabs) |
| MI85 | View > Left Panel: Agent Conversations (⌃2) | Does "Left Panel: Agent Conversations" | menus::Command | the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: no visible change from a new conversation; not proven; shows the conversation |
| MI86 | View > Left Panel: Global Search (⌃3) | Does "Left Panel: Global Search" | menus::Command | the_tab_and_window_lines_move_about | ---- | unverified | S0; click-through 12-30: opened Work items with the title bar search focused; goes to the work items search; printed ⌃3 is not bound (⌃1 to ⌃5 are project tabs) |
| MI87 | View > Show History (▲) | Lists the commands run and puts the picked one on the line | command history (this run) | the_history_puts_a_command_back_on_the_line, a_line_with_nothing_to_act_on_says_why | --EE | unverified | S0; click-through 12-30: listed the commands run; a pick went back on the line; says why with nothing to list |
| MI88 | View > Command Search (⌃R) | Does "Command Search" | menus::Command | command_search_opens_the_palette | -K-- | unverified | S0; click-through 12-30: opened the list of app commands; ⌃R |
| MI89 | View > Workflows (⌃⇧R) | Does "Workflows" | not in the native menu | none | ---- | removed | Spiral keeps no saved workflows |
| MI90 | View > ✓ Toggle Mouse Reporting | Does "Toggle Mouse Reporting" | not in the native menu | none | ---- | removed | no terminal emulator: nothing reports mouse events |
| MI91 | View > ✓ Toggle Scroll Reporting | Does "Toggle Scroll Reporting" | not in the native menu | none | ---- | removed | no terminal emulator: nothing reports scroll events |
| MI92 | View > ✓ Toggle Focus Reporting | Does "Toggle Focus Reporting" | not in the native menu | none | ---- | removed | no terminal emulator: nothing reports focus events |
| MI93 | View > Compact Mode | Does "Compact Mode" | the menu turns compact blocks on and off; settings.json compact_mode | look.rs, viewing.rs | ---- | unverified | S0: click through; click-through 12-30: wrote compact_mode to settings.json and kept it over a restart; look not compared; covered by viewing.rs tests |
| MI94 | View > Zoom In (⌘=) | Does "Zoom In" | the menu and ⌘= enlarge the app, or the canvas on the factory screen; settings.json zoom_percent | look.rs, viewing.rs, viewing.rs, the_canvas_zooms_and_a_card_still_lands_where_it_is_let_go | -K-- | unverified | S0: click through; click-through 12-30: enlarged canvas and app; zoom_percent kept after restart; keys proven |
| MI95 | View > Zoom Out (⌘-) | Does "Zoom Out" | the menu and ⌘- shrink the app, or the canvas; settings.json zoom_percent | look.rs, viewing.rs, viewing.rs, the_canvas_zooms_and_a_card_still_lands_where_it_is_let_go | -K-- | unverified | S0: click through; click-through 12-30: shrank the canvas; keys proven |
| MI96 | View > Reset Zoom (⌘0) | Does "Reset Zoom" | the menu and ⌘0 go back to 100%; settings.json zoom_percent | look.rs, viewing.rs, viewing.rs, the_canvas_zooms_and_a_card_still_lands_where_it_is_let_go | -K-- | unverified | S0: click through; click-through 12-30: returned to 100%; keys proven |
| MI97 | Window > Minimize (⌘M) | Does "Minimize" | menus::Command | menus::tests::every_bound_key_is_a_line_printed_hint | -K-- | unverified | S0; the printed key is the bound one; the act is macOS, not run on the test platform; no click-through |
| MI98 | Window > Zoom | Does "Zoom" | menus::Command | menus/native.rs | ---- | unverified | S0; on the bar; the act is macOS, not run on the test platform; no click-through |
| MI99 | Window > Fill (⌃F) | Does "Fill" | in the native menu | menus/native.rs | ---- | unverified | S0: provided by macOS; added by macOS to the Window menu; nothing of ours to test; no click-through |
| MI100 | Window > Center (⌃C) | Does "Center" | in the native menu | menus/native.rs | ---- | unverified | S0: provided by macOS; added by macOS to the Window menu; nothing of ours to test; no click-through |
| MI101 | Window > Move & Resize (›) | Does "Move & Resize" | in the native menu | menus/native.rs | ---- | unverified | S0: provided by macOS; added by macOS to the Window menu; nothing of ours to test; no click-through |
| MI102 | Window > Full Screen Tile (›) | Does "Full Screen Tile" | in the native menu | menus/native.rs | ---- | unverified | S0: provided by macOS; added by macOS to the Window menu; nothing of ours to test; no click-through |
| MI103 | Window > Move to Built-in Retina Display | Does "Move to Built-in Retina Display" | added by macOS to the Window menu when a second display is attached | menus/native.rs | ---- | unverified | S0: provided by macOS; added by macOS to the Window menu; nothing of ours to test; no click-through |
| MI104 | Window > Enter Full Screen (F) | Does "Enter Full Screen" | menus::Command | menus/native.rs | ---- | unverified | S0; on the bar; the act is macOS, not run on the test platform; no click-through |
| MI105 | Window > Bring All to Front | Does "Bring All to Front" | menus::Command | menus/native.rs | ---- | unverified | S0; on the bar; the act is macOS, not run on the test platform; no click-through |
| MI106 | Window > Remove Window from Set | Does "Remove Window from Set" | in the native menu | menus/native.rs | ---- | unverified | S0: provided by macOS; added by macOS to the Window menu; nothing of ours to test; no click-through |
| MI107 | Window > ✓ New agent conversation | Does "New agent conversation" | menus::Command | the_tab_and_window_lines_move_about | ---- | unverified | S0; shows the conversation; no click-through |

## C. Settings items

| ID | Item | Expected behaviour | State and persistence | Test | TKEE | Status | Plan |
|---|---|---|---|---|---|---|---|
| SI1 | side list > Search (cmd-f) | Filters the tabs | memory | settings_window | ---- | unverified | S3 |
| SI2 | side list > 22 tabs and arrows | Opens the tab | memory | settings_window | ---- | unverified | S3 |
| SI3 | side list > Open settings file | Opens settings.json, each line explained | settings.json _help | prefs.rs explain, main.rs open_settings_file; the_opened_file_explains_every_key_and_keeps_the_rest | ---- | unverified | S3: click through |
| SI4 | About > Copy version | Copies the version | clipboard | settings_window | ---- | unverified | S3 |
| SI5 | Shortcuts > Search, record, reset, reset all | Changes a key binding | keybindings file | settings_window | ---- | unverified | S3 |
| SI6 | Connectors > Search, filter, fold | Narrows the list | memory | settings_window | ---- | unverified | S3 |
| SI17 | account > Toggle: settings sync | Switches "settings sync" and the app obeys it after restart | none | none | ---- | removed | B3: no server, left out |
| SI18 | account > Link: Refer a friend | Opens "Refer a friend" | opens Referrals on the address field | settings_window.rs refer_a_friend | ---- | unverified | S3: click through |
| SI19 | account > Link: Check for updates | Opens "Check for updates" | none | none | ---- | removed | B3: no server, left out |
| SI20 | account > Button: Log out | Runs "Log out" and shows the result or the error | none | none | ---- | removed | B3: no server, left out |
| SI21 | api-keys > Button: + Create API Key | Runs "+ Create API Key" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI22 | api-keys > Link: Documentation | Opens "Documentation" | none | none | ---- | removed | B3: no server, so not in the app |
| SI23 | appearance-input > Select: Pin to the bottom (Spiral mode) | Picks a value for "Pin to the bottom (Spiral mode)"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: one input position: the bar is at the foot |
| SI24 | appearance-input > Toggle: dim inactive panes | Switches "dim inactive panes" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no split panes |
| SI25 | appearance-input > Toggle: focus follows mouse | Switches "focus follows mouse" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no split panes |
| SI26 | appearance-input > Toggle: compact mode | Switches "compact mode" and the app obeys it after restart | settings.json compact_mode | settings_window.rs, viewing.rs | ---- | unverified | S3: click through |
| SI27 | appearance-input > Toggle: show jump to bottom of block button | Switches "show jump to bottom of block button" and the app obeys it after restart | settings.json show_jump_to_bottom_button | settings_window.rs, viewing.rs | ---- | unverified | S3: click through |
| SI28 | appearance-input > Toggle: show block dividers | Switches "show block dividers" and the app obeys it after restart | settings.json show_block_dividers | settings_window.rs, viewing.rs | ---- | unverified | S3: click through |
| SI29 | appearance-input > Input: Hack (default) ⌄ | Takes text for "Hack (default) ⌄", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: one bundled font; Zoom sets the size |
| SI30 | appearance-input > Input: Normal ⌄ | Takes text for "Normal ⌄", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: one bundled font; Zoom sets the size |
| SI31 | appearance-input > Input: 13 | Takes text for "13", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: one bundled font; Zoom sets the size |
| SI32 | appearance-input > Input: 1.2 | Takes text for "1.2", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: one bundled font; Zoom sets the size |
| SI33 | appearance-input > Select: Hack (default) | Picks a value for "Hack (default)"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no agent font or thin-stroke choice; one bundled font |
| SI34 | appearance-input > Select: On high-DPI displays | Picks a value for "On high-DPI displays"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no agent font or thin-stroke choice; one bundled font |
| SI35 | appearance-input > Select: Only for named colors | Picks a value for "Only for named colors"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: the app has no contrast adjustment |
| SI36 | appearance-input > Toggle: show ligatures in terminal | Switches "show ligatures in terminal" and the app obeys it after restart | settings.json show_ligatures | shell.rs card_list; ligatures_are_turned_off_only_when_chosen | ---- | unverified | S3: click through |
| SI37 | appearance-tabs > Toggle: blinking cursor | Switches "blinking cursor" and the app obeys it after restart | settings.json blinking_cursor | look.rs, settings_window.rs | ---- | unverified | S3: click through |
| SI38 | appearance-tabs > Toggle: show tab indicators | Switches "show tab indicators" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab bar; sessions are listed in the sidebar |
| SI39 | appearance-tabs > Select: When windowed | Picks a value for "When windowed"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab bar; sessions are listed in the sidebar |
| SI40 | appearance-tabs > Select: Right | Picks a value for "Right"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab bar; sessions are listed in the sidebar |
| SI41 | appearance-tabs > Toggle: preserve active tab color for new tabs | Switches "preserve active tab color for new tabs" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab colors or vertical tab layout |
| SI42 | appearance-tabs > Toggle: use vertical tab layout | Switches "use vertical tab layout" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab colors or vertical tab layout |
| SI43 | appearance-tabs > Toggle: show vertical tabs panel in restored windows | Switches "show vertical tabs panel in restored windows" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab colors or vertical tab layout |
| SI44 | appearance-tabs > Toggle: hide search bar in vertical tab layout | Switches "hide search bar in vertical tab layout" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab colors or vertical tab layout |
| SI45 | appearance-tabs > Toggle: use latest user prompt as conversation title in tab names | Switches "use latest user prompt as conversation title in tab names" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tab colors or vertical tab layout |
| SI46 | appearance-tabs > Button: + Add directory color | Runs "+ Add directory color" and shows the result or the error | not drawn | gen_settings --check | ---- | removed | S3: no directory colors |
| SI47 | appearance-tabs > Toggle: use custom padding in alt screen | Switches "use custom padding in alt screen" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no full-screen programs in the Terminal |
| SI48 | appearance > Link: Create your own custom theme | Opens "Create your own custom theme" | not drawn | gen_settings --check | ---- | removed | S3: one dark theme |
| SI49 | appearance > Toggle: sync with os | Switches "sync with os" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: one dark theme |
| SI50 | appearance > Select: Default | Picks a value for "Default"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: one dark theme |
| SI51 | appearance > Toggle: show spiral in dock | Switches "show spiral in dock" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: the app cannot change its Dock presence |
| SI52 | appearance > Toggle: open new windows with custom size | Switches "open new windows with custom size" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: the frame draws no size to set |
| SI53 | appearance > Slider: Window Opacity: 100 | Sets "Window Opacity: 100" and applies it at once | not drawn | gen_settings --check | ---- | removed | S3: every surface is painted opaque |
| SI54 | appearance > Slider: Window Blur Radius: 1 ⓘ | Sets "Window Blur Radius: 1 ⓘ" and applies it at once | not drawn | gen_settings --check | ---- | removed | S3: every surface is painted opaque |
| SI55 | appearance > Select: 100% | Picks a value for "100%"; the app uses it after restart | settings.json zoom_percent | settings_window.rs | ---- | unverified | S3: click through |
| SI56 | appearance > Toggle: tools panel visibility is consistent across tabs | Switches "tools panel visibility is consistent across tabs" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tools panel |
| SI57 | appearance > Toggle: project explorer | Switches "project explorer" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tools panel |
| SI58 | appearance > Toggle: agent conversations | Switches "agent conversations" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tools panel |
| SI59 | appearance > Toggle: global search | Switches "global search" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no tools panel |
| SI60 | appearance > Toggle: spiral drive | Switches "spiral drive" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | B3: no server, so not in the app |
| SI61 | billing-and-usage > Select: Credits | Picks a value for "Credits"; the app uses it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI62 | billing-and-usage > Button: ◉ 555 | Runs "◉ 555" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI63 | billing-and-usage > Button: ◉ 1,111 | Runs "◉ 1,111" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI64 | billing-and-usage > Button: ◉ 2,777 | Runs "◉ 2,777" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI65 | billing-and-usage > Button: ◉ 5,555 | Runs "◉ 5,555" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI66 | billing-and-usage > Toggle: plan free | Switches "plan free" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI67 | billing-and-usage > Button: One-time purchase | Runs "One-time purchase" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI68 | codebase-indexing > Toggle: codebase indexing | Switches "codebase indexing" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI69 | codebase-indexing > Toggle: index new folders by default | Switches "index new folders by default" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI70 | codebase-indexing > Button: ▦ Index new folder | Runs "▦ Index new folder" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI71 | editor-and-code-review > Select: Default App | Picks a value for "Default App"; the app uses it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI72 | editor-and-code-review > Select: Spiral | Picks a value for "Spiral"; the app uses it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI73 | editor-and-code-review > Select: Split Pane | Picks a value for "Split Pane"; the app uses it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI74 | editor-and-code-review > Toggle: group files into single editor pane | Switches "group files into single editor pane" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI75 | editor-and-code-review > Toggle: open markdown files in spiral s markdown viewer by default | Switches "open markdown files in spiral s markdown viewer by default" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI76 | editor-and-code-review > Select: Absolute | Picks a value for "Absolute"; the app uses it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI77 | editor-and-code-review > Toggle: auto open code review panel | Switches "auto open code review panel" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI78 | editor-and-code-review > Toggle: show code review button | Switches "show code review button" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI79 | editor-and-code-review > Toggle: show diff stats on code review button | Switches "show diff stats on code review button" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI80 | editor-and-code-review > Toggle: project explorer | Switches "project explorer" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI81 | editor-and-code-review > Toggle: global file search | Switches "global file search" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI82 | editor-and-code-review > Toggle: show hidden files in project explorer | Switches "show hidden files in project explorer" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI83 | editor-and-code-review > Toggle: format on save requires an active language server | Switches "format on save requires an active language server" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI84 | editor-and-code-review > Toggle: auto save | Switches "auto save" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI85 | environments > Input: ⌕ Search environments… | Takes text for "⌕ Search environments…", validates and keeps it | none | none | ---- | removed | B3: no server, so not in the app |
| SI86 | environments > Button: New environment | Runs "New environment" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI87 | environments > Link: View my runs | Opens "View my runs" | none | none | ---- | removed | B3: no server, so not in the app |
| SI88 | features-general > Select: Agent | Picks a value for "Agent"; the app uses it after restart | settings.json default_session_mode | main.rs start_mode; the_start_and_the_close_obey_their_settings | ---- | unverified | S3: click through |
| SI89 | features-general > Toggle: restore windows tabs and panes on startup | Switches "restore windows tabs and panes on startup" and the app obeys it after restart | settings.json restore_on_startup | shell_history.rs; sessions_come_back_only_while_restoring_is_on | ---- | unverified | S3: click through |
| SI90 | features-general > Toggle: show sticky command header | Switches "show sticky command header" and the app obeys it after restart | settings.json sticky_command_header | screens/blocks.rs; the_terminal_shows_help_and_the_command_being_read | ---- | unverified | S3: click through |
| SI91 | features-general > Toggle: show tooltip on click on links | Switches "show tooltip on click on links" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: links in blocks cannot be clicked |
| SI92 | features-general > Toggle: show warning before quitting logging out | Switches "show warning before quitting logging out" and the app obeys it after restart | settings.json warn_before_quitting | main.rs may_close; the_start_and_the_close_obey_their_settings | ---- | unverified | S3: click through |
| SI93 | features-general > Toggle: quit when all windows are closed | Switches "quit when all windows are closed" and the app obeys it after restart | settings.json quit_when_windows_closed | settings_window.rs quit_mode; the_features_controls_keep_what_is_chosen, an_app_without_a_window_answers_a_second_launch, quitting_from_behind_still_asks_about_a_run | ---- | unverified | S3: click through |
| SI94 | features-general > Toggle: start spiral at login requires macos 13 | Switches "start spiral at login requires macos 13" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: starting at login needs a signed app bundle (B6) |
| SI95 | features-general > Toggle: show changelog toast after updates | Switches "show changelog toast after updates" and the app obeys it after restart | settings.json changelog_toast, last_seen_version | main.rs start_as_chosen; the_start_and_the_close_obey_their_settings | ---- | unverified | S3: click through |
| SI96 | features-general > Link: Make Spiral the default terminal | Opens "Make Spiral the default terminal" | not drawn | gen_settings --check | ---- | removed | S3: Spiral is not a terminal emulator |
| SI97 | features-general > Select: Default | Picks a value for "Default"; the app uses it after restart | settings.json default_shell | agent.rs shell; the_start_and_the_close_obey_their_settings | ---- | unverified | S3: click through |
| SI98 | features-general > Select: Previous session's directory | Picks a value for "Previous session's directory"; the app uses it after restart | settings.json working_directory | main.rs terminal_folder, shell_history.rs; the_start_and_the_close_obey_their_settings | ---- | unverified | S3: click through |
| SI99 | features-general > Toggle: enable reopening of closed sessions | Switches "enable reopening of closed sessions" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no session can be closed and reopened |
| SI100 | features-general > Toggle: confirm before closing shared session | Switches "confirm before closing shared session" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no shared sessions |
| SI101 | features-general > Toggle: left option key is meta | Switches "left option key is meta" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no pseudo-terminal to send Meta to |
| SI102 | features-notifications > Toggle: show help block in new sessions | Switches "show help block in new sessions" and the app obeys it after restart | settings.json help_block | screens/terminal.rs; the_terminal_shows_help_and_the_command_being_read | ---- | unverified | S3: click through |
| SI103 | features-notifications > Toggle: double click smart selection | Switches "double click smart selection" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: block text cannot be selected |
| SI104 | features-notifications > Toggle: copy on select | Switches "copy on select" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: block text cannot be selected |
| SI105 | features-notifications > Select: Deny | Picks a value for "Deny"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no program in the Terminal can reach the clipboard (no pseudo-terminal) |
| SI106 | features-notifications > Select: After current tab | Picks a value for "After current tab"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: the sidebar keeps the person's own session order |
| SI107 | features-notifications > Toggle: receive desktop notifications from spiral | Switches "receive desktop notifications from spiral" and the app obeys it after restart | settings.json desktop_notifications | main.rs finished; ends_and_bells_are_told_as_chosen | ---- | unverified | S3: click through |
| SI108 | features-notifications > Toggle: show in app agent notifications | Switches "show in app agent notifications" and the app obeys it after restart | settings.json agent_notifications | main.rs finished; ends_and_bells_are_told_as_chosen | ---- | unverified | S3: click through |
| SI109 | features-notifications > Toggle: show global workflows in command search ctrl r | Switches "show global workflows in command search ctrl r" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no workflows |
| SI110 | features-terminal-input > Toggle: error underlining for commands | Switches "error underlining for commands" and the app obeys it after restart | settings.json command_error_underline | syntax.rs, main.rs command_marks; the_command_line_obeys_its_settings | ---- | unverified | S3: click through |
| SI111 | features-terminal-input > Toggle: syntax highlighting for commands | Switches "syntax highlighting for commands" and the app obeys it after restart | settings.json command_highlighting | syntax.rs, shell.rs; the_command_line_obeys_its_settings | ---- | unverified | S3: click through |
| SI112 | features-terminal-input > Toggle: spiral completions | Switches "spiral completions" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no completion engine |
| SI113 | features-terminal-input > Toggle: open completions menu as you type | Switches "open completions menu as you type" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no completion engine |
| SI114 | features-terminal-input > Toggle: native shell completions | Switches "native shell completions" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no completion engine |
| SI115 | features-terminal-input > Toggle: suggest corrected commands | Switches "suggest corrected commands" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no correction or alias engine |
| SI116 | features-terminal-input > Toggle: expand aliases as you type | Switches "expand aliases as you type" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no correction or alias engine |
| SI117 | features-terminal-input > Toggle: middle click to paste | Switches "middle click to paste" and the app obeys it after restart | settings.json middle_click_paste | screens/prompt_bar.rs; a_middle_click_pastes_while_that_is_on | ---- | unverified | S3: click through |
| SI118 | features-terminal-input > Select: Open the context menu | Picks a value for "Open the context menu"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no context menu on the command line |
| SI119 | features-terminal-input > Toggle: show autosuggestion keybinding hint | Switches "show autosuggestion keybinding hint" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no autosuggestions |
| SI120 | features-terminal-input > Toggle: show autosuggestion ignore button | Switches "show autosuggestion ignore button" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no autosuggestions |
| SI121 | features-terminal-input > Toggle: enable context menu in terminal mode | Switches "enable context menu in terminal mode" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no context menu on the command line |
| SI122 | features-terminal-input > Toggle: enable slash commands in terminal mode | Switches "enable slash commands in terminal mode" and the app obeys it after restart | settings.json terminal_slash_commands | main.rs terminal_key; the_command_line_obeys_its_settings | ---- | unverified | S3: click through |
| SI123 | features-terminal-input > Toggle: outline codebase symbols for context menu | Switches "outline codebase symbols for context menu" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no context menu on the command line |
| SI124 | features-terminal-input > Toggle: show terminal input message line | Switches "show terminal input message line" and the app obeys it after restart | settings.json terminal_message_line | screens/terminal.rs hints; the_message_line_is_said_only_while_on | ---- | unverified | S3: click through |
| SI125 | features-terminal-input > Select: Open completions menu | Picks a value for "Open completions menu"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no completion engine |
| SI126 | features-terminal-input > Toggle: preserve input focus on block selection | Switches "preserve input focus on block selection" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: clicking a block does not move the keyboard |
| SI127 | features-terminal-input > Toggle: enable mouse reporting | Switches "enable mouse reporting" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no pseudo-terminal to report to |
| SI128 | features-terminal-input > Toggle: enable scroll reporting | Switches "enable scroll reporting" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no pseudo-terminal to report to |
| SI129 | features-terminal-input > Toggle: enable focus reporting | Switches "enable focus reporting" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no pseudo-terminal to report to |
| SI130 | features-terminal-input > Toggle: use audible bell | Switches "use audible bell" and the app obeys it after restart | settings.json audible_bell | main.rs ring; ends_and_bells_are_told_as_chosen | ---- | unverified | S3: click through |
| SI131 | knowledge > Toggle: rules | Switches "rules" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no switch for rules reaches any agent; the tab lists the rule files instead |
| SI132 | knowledge > Toggle: suggested rules | Switches "suggested rules" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no switch for rules reaches any agent; the tab lists the rule files instead |
| SI133 | knowledge > Toggle: spiral drive as agent context | Switches "spiral drive as agent context" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | B3: no server, so not in the app |
| SI134 | mcp-servers > Input: ⌕ Search MCP Servers | Takes text for "⌕ Search MCP Servers", validates and keeps it | filters the servers of ~/.spiral/mcp.toml | the_listed_pages_read_the_files_and_search_the_servers | ---- | unverified | S3: click through |
| SI135 | mcp-servers > Toggle: auto spawn servers from third party agents | Switches "auto spawn servers from third party agents" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing spawns MCP servers from other agents' configs |
| SI136 | privacy > Toggle: secret redaction | Switches "secret redaction" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: redaction is always on; no switch turns it off |
| SI137 | privacy > Toggle: help improve spiral | Switches "help improve spiral" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing is sent: no analytics and no crash reporting |
| SI138 | privacy > Toggle: send crash reports | Switches "send crash reports" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing is sent: no analytics and no crash reporting |
| SI139 | privacy > Toggle: store ai conversations in the cloud | Switches "store ai conversations in the cloud" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: conversations are kept on this computer only |
| SI140 | privacy > Link: View network logging | Opens "View network logging" | not drawn | gen_settings --check | ---- | removed | S3: there is no network log |
| SI141 | privacy > Link: Visit the data management page | Opens "Visit the data management page" | not drawn | gen_settings --check | ---- | removed | S3: there is no account to manage |
| SI142 | privacy > Link: Read Spiral's privacy policy | Opens "Read Spiral's privacy policy" | not drawn | gen_settings --check | ---- | removed | S3: there is no policy page; the Privacy tab says what leaves the computer |
| SI143 | profiles > Button: + Add Profile | Runs "+ Add Profile" and shows the result or the error | opens ~/.spiral/agents.toml, made first if absent | listed.rs what_is_listed_is_what_the_files_say | ---- | unverified | S3: click through the editor opening |
| SI144 | profiles > Button: ✎ Edit | Runs "✎ Edit" and shows the result or the error | opens ~/.spiral/agents.toml | listed.rs | ---- | unverified | S3: click through the editor opening |
| SI145 | referrals > Input: https://app.spiral.dev/referral/XXXXXX | Takes text for "https://app.spiral.dev/referral/XXXXXX", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: B3: no server, so no referral link |
| SI146 | referrals > Button: Copy link | Runs "Copy link" and shows the result or the error | not drawn | gen_settings --check | ---- | removed | S3: B3: no server, so no referral link |
| SI147 | referrals > Input: Email | Takes text for "Email", validates and keeps it | the address is read, not stored | settings_window.rs refer_a_friend | ---- | unverified | S3: click through |
| SI148 | referrals > Button: Send | Runs "Send" and shows the result or the error | opens a mail draft to the address; the person sends it | settings_window.rs refer_a_friend | ---- | unverified | S3: click through with a mail app |
| SI150 | shell-integration > Input: command (supports regex) | Takes text for "command (supports regex)", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: no subshell or SSH integration; the Shell integration tab is gone |
| SI151 | shell-integration > Toggle: spiralify ssh sessions | Switches "spiralify ssh sessions" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no subshell or SSH integration; the Shell integration tab is gone |
| SI152 | shell-integration > Select: Always ask | Picks a value for "Always ask"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: no subshell or SSH integration; the Shell integration tab is gone |
| SI153 | shell-integration > Toggle: reuse existing ssh controlmaster | Switches "reuse existing ssh controlmaster" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no subshell or SSH integration; the Shell integration tab is gone |
| SI154 | spiral-agent-attribution > Toggle: enable agent attribution | Switches "enable agent attribution" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: the desktop agent writes no attribution; the factory's is [commit_attribution] in factory.toml |
| SI155 | spiral-agent-attribution > Toggle: show spiral agent changelog in new conversation view | Switches "show spiral agent changelog in new conversation view" and the app obeys it after restart | settings.json show_agent_changelog | settings_window.rs, main.rs hints_tips_and_the_changelog_card | ---- | unverified | S3: click through |
| SI156 | spiral-agent-attribution > Toggle: show use agent footer | Switches "show use agent footer" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there is no Use Agent footer |
| SI157 | spiral-agent-attribution > Toggle: show conversation history in tools panel | Switches "show conversation history in tools panel" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there is no tools panel history to hide |
| SI158 | spiral-agent-attribution > Select: Show & collapse | Picks a value for "Show & collapse"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: replies show no thinking or orchestration blocks to collapse |
| SI159 | spiral-agent-attribution > Select: Always collapse | Picks a value for "Always collapse"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: replies show no thinking or orchestration blocks to collapse |
| SI160 | spiral-agent-attribution > Select: New Tab | Picks a value for "New Tab"; the app uses it after restart | not drawn | gen_settings --check | ---- | removed | S3: conversations open in one place |
| SI161 | spiral-agent-attribution > Toggle: computer use in cloud agents | Switches "computer use in cloud agents" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there are no cloud agents |
| SI162 | spiral-agent-inference > Toggle: cloud handoff | Switches "cloud handoff" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there are no cloud agents |
| SI163 | spiral-agent-inference > Toggle: auto handoff before sleep | Switches "auto handoff before sleep" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there are no cloud agents |
| SI164 | spiral-agent-inference > Toggle: use to trigger handoff | Switches "use to trigger handoff" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there are no cloud agents |
| SI165 | spiral-agent-inference > Input: sk- … | Takes text for "sk- …", validates and keeps it | keychain agent-codex; read by the codex agent | settings_window.rs a_key_goes_to_the_keychain, provider_keys.rs | ---- | unverified | S3: click through with the real keychain |
| SI166 | spiral-agent-inference > Input: sk-ant- … | Takes text for "sk-ant- …", validates and keeps it | keychain agent-claude; read by the claude agent | settings_window.rs a_key_goes_to_the_keychain, provider_keys.rs | ---- | unverified | S3: click through with the real keychain |
| SI167 | spiral-agent-inference > Input: AIzaSy … | Takes text for "AIzaSy …", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: no agent reads a Google key |
| SI168 | spiral-agent-inference > Button: Continue with Grok | Runs "Continue with Grok" and shows the result or the error | not drawn | gen_settings --check | ---- | removed | S3: there is no plan sign-in; each agent program signs in itself |
| SI169 | spiral-agent-inference > Button: Continue with ChatGPT | Runs "Continue with ChatGPT" and shows the result or the error | not drawn | gen_settings --check | ---- | removed | S3: there is no plan sign-in; each agent program signs in itself |
| SI170 | spiral-agent-inference > Toggle: spiral credit fallback | Switches "spiral credit fallback" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there is no Spiral credit |
| SI171 | spiral-agent-inference > Button: + Add router | Runs "+ Add router" and shows the result or the error | not drawn | gen_settings --check | ---- | removed | S3: there are no model routers |
| SI172 | spiral-agent > Toggle: next command | Switches "next command" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing generates this |
| SI173 | spiral-agent > Toggle: prompt suggestions | Switches "prompt suggestions" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing generates this |
| SI174 | spiral-agent > Toggle: suggested code banners | Switches "suggested code banners" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing generates this |
| SI175 | spiral-agent > Toggle: shared block title generation | Switches "shared block title generation" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing generates this |
| SI176 | spiral-agent > Toggle: commit pull request generation | Switches "commit pull request generation" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: nothing generates this |
| SI177 | spiral-agent > Toggle: autodetect agent prompts in terminal input | Switches "autodetect agent prompts in terminal input" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: input is not auto-detected |
| SI178 | spiral-agent > Toggle: autodetect terminal commands in agent input | Switches "autodetect terminal commands in agent input" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: input is not auto-detected |
| SI179 | spiral-agent > Toggle: show input hint text | Switches "show input hint text" and the app obeys it after restart | settings.json show_input_hint_text | settings_window.rs, main.rs hints_tips_and_the_changelog_card | ---- | unverified | S3: click through |
| SI180 | spiral-agent > Toggle: enable trigger for ai command search | Switches "enable trigger for ai command search" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there is no # command search |
| SI181 | spiral-agent > Toggle: show agent tips | Switches "show agent tips" and the app obeys it after restart | settings.json show_agent_tips | settings_window.rs, main.rs hints_tips_and_the_changelog_card | ---- | unverified | S3: click through |
| SI182 | spiral-agent > Toggle: include agent executed commands in history | Switches "include agent executed commands in history" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: the agent's own commands are not seen by the history |
| SI183 | spiral-agent > Toggle: allow auto approve to bypass command denylist | Switches "allow auto approve to bypass command denylist" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: there is no auto-approve or denylist |
| SI184 | spiral-agent > Select: Interrupt response | Picks a value for "Interrupt response"; the app uses it after restart | settings.json interrupt_reply_on_send; Wait for the reply or Interrupt response | settings_window.rs, main.rs the_settings_say_what_a_prompt_does | ---- | unverified | S3: click through |
| SI185 | spiral-drive > Toggle: spiral drive | Switches "spiral drive" and the app obeys it after restart | none | none | ---- | removed | B3: no server, so not in the app |
| SI186 | teams > Link: Upgrade to Build Open admin panel | Opens "Upgrade to Build Open admin panel" | none | none | ---- | removed | B3: no server, so not in the app |
| SI187 | teams > Input: Enter email addresses | Takes text for "Enter email addresses", validates and keeps it | none | none | ---- | removed | B3: no server, so not in the app |
| SI188 | teams > Button: Send | Runs "Send" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI189 | teams > Link: Upgrade to Business | Opens "Upgrade to Business" | none | none | ---- | removed | B3: no server, so not in the app |
| SI190 | teams > Button: Delete team | Runs "Delete team" and shows the result or the error | none | none | ---- | removed | B3: no server, so not in the app |
| SI191 | third-party-cli-agents > Toggle: show coding agent toolbar | Switches "show coding agent toolbar" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no coding agent runs inside the Terminal, so there is no toolbar or rich input; the tab is gone |
| SI192 | third-party-cli-agents > Toggle: auto show hide rich input based on agent status | Switches "auto show hide rich input based on agent status" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no coding agent runs inside the Terminal, so there is no toolbar or rich input; the tab is gone |
| SI193 | third-party-cli-agents > Toggle: auto open rich input when a coding agent session starts | Switches "auto open rich input when a coding agent session starts" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no coding agent runs inside the Terminal, so there is no toolbar or rich input; the tab is gone |
| SI194 | third-party-cli-agents > Toggle: auto dismiss rich input after prompt submission | Switches "auto dismiss rich input after prompt submission" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no coding agent runs inside the Terminal, so there is no toolbar or rich input; the tab is gone |
| SI195 | third-party-cli-agents > Toggle: submit rich input with ctrl enter | Switches "submit rich input with ctrl enter" and the app obeys it after restart | not drawn | gen_settings --check | ---- | removed | S3: no coding agent runs inside the Terminal, so there is no toolbar or rich input; the tab is gone |
| SI196 | third-party-cli-agents > Input: command (supports regex) | Takes text for "command (supports regex)", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: no coding agent runs inside the Terminal, so there is no toolbar or rich input; the tab is gone |
| SI197 | Connectors > GitHub: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI198 | Connectors > GitHub: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI199 | Connectors > GitHub Actions: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI200 | Connectors > GitHub Actions: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI201 | Connectors > GitHub Issues: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI202 | Connectors > GitHub Issues: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI203 | Connectors > GitLab: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI204 | Connectors > GitLab: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI205 | Connectors > GitLab CI: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI206 | Connectors > GitLab CI: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI207 | Connectors > GitLab Issues: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI208 | Connectors > GitLab Issues: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI209 | Connectors > Linear: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI210 | Connectors > Linear: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI211 | Connectors > Slack: sign in | Browser sign-in, session kept in the keychain | keychain reference in connections.json | spiral-exec connect | ---- | blocked | S5, B1 |
| SI212 | Connectors > Slack: token or PAT | Paste in the app, check, keep in the keychain | keychain; connections.json | spiral-gpui settings_window.rs a_token_is_pasted_hidden_checked_kept_and_taken_away | -KEE | unverified | S5: by test, not clicked through |
| SI213 | Connectors > Jira (OAuth and API token, needs site and email) | Connect from the app | keychain; connections.json | spiral-gpui settings_window.rs a_host_and_an_email_stand_beside_the_token | -KEE | unverified | S5: API token by test, not clicked through; Jira OAuth waits on B5 |
| SI214 | Connectors > REST (token, needs host) | Connect from the app | keychain; connections.json | spiral-gpui settings_window.rs a_host_and_an_email_stand_beside_the_token | -KEE | unverified | S5: by test, not clicked through; kept unchecked, the service has no check |
| SI215 | Connectors > Webhook out (secret, needs host) | Connect from the app | keychain; connections.json | spiral-gpui settings_window.rs a_host_and_an_email_stand_beside_the_token | -KEE | unverified | S5: by test, not clicked through; kept unchecked, the service has no check |
| SI216 | Connectors > Local Git: allow | Allow and revoke on this computer | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI217 | Connectors > Local tests: allow | Allow and revoke on this computer | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI218 | Connectors > Shell: allow | Allow and revoke on this computer | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI219 | Connectors > Docker: allow | Allow and revoke on this computer | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI220 | Connectors > Folders: allow | Allow and revoke on this computer | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI221 | Connectors > MCP: allow | Allow and revoke on this computer | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI222 | Connectors > GitHub: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI223 | Connectors > GitHub: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI224 | Connectors > GitHub: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI225 | Connectors > GitHub: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI226 | Connectors > GitHub Actions: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI227 | Connectors > GitHub Actions: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI228 | Connectors > GitHub Actions: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI229 | Connectors > GitHub Actions: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI230 | Connectors > GitHub Issues: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI231 | Connectors > GitHub Issues: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI232 | Connectors > GitHub Issues: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI233 | Connectors > GitHub Issues: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI234 | Connectors > GitLab: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI235 | Connectors > GitLab: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI236 | Connectors > GitLab: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI237 | Connectors > GitLab: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI238 | Connectors > GitLab CI: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI239 | Connectors > GitLab CI: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI240 | Connectors > GitLab CI: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI241 | Connectors > GitLab CI: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI242 | Connectors > GitLab Issues: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI243 | Connectors > GitLab Issues: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI244 | Connectors > GitLab Issues: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI245 | Connectors > GitLab Issues: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI246 | Connectors > Linear: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI247 | Connectors > Linear: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI248 | Connectors > Linear: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI249 | Connectors > Linear: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI250 | Connectors > Slack: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI251 | Connectors > Slack: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI252 | Connectors > Slack: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI253 | Connectors > Slack: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI254 | Connectors > Jira: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI255 | Connectors > Jira: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI256 | Connectors > Jira: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI257 | Connectors > Jira: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI258 | Connectors > REST: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI259 | Connectors > REST: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI260 | Connectors > REST: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI261 | Connectors > REST: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI262 | Connectors > Webhook out: scopes | Lists its scopes; only those are asked and used | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI263 | Connectors > Webhook out: secret reference | Keychain reference on record, no secret on disk | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI264 | Connectors > Webhook out: disconnect | Removes the secret and the grant | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI265 | Connectors > Webhook out: reconnect and reach | Connects again, for the projects chosen | keychain | spiral-exec connect | ---- | unverified | S5 |
| SI266 | Connectors > Local Git: scopes | Lists its scopes; only those are asked and used | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI268 | Connectors > Local Git: disconnect | Removes the grant | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI269 | Connectors > Local Git: reconnect and reach | Connects again, for the projects chosen | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI270 | Connectors > Local tests: scopes | Lists its scopes; only those are asked and used | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI272 | Connectors > Local tests: disconnect | Removes the grant | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI273 | Connectors > Local tests: reconnect and reach | Connects again, for the projects chosen | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI274 | Connectors > Shell: scopes | Lists its scopes; only those are asked and used | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI276 | Connectors > Shell: disconnect | Removes the grant | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI277 | Connectors > Shell: reconnect and reach | Connects again, for the projects chosen | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI278 | Connectors > Docker: scopes | Lists its scopes; only those are asked and used | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI280 | Connectors > Docker: disconnect | Removes the grant | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI281 | Connectors > Docker: reconnect and reach | Connects again, for the projects chosen | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI282 | Connectors > Folders: scopes | Lists its scopes; only those are asked and used | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI284 | Connectors > Folders: disconnect | Removes the grant | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI285 | Connectors > Folders: reconnect and reach | Connects again, for the projects chosen | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI286 | Connectors > MCP: scopes | Lists its scopes; only those are asked and used | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI288 | Connectors > MCP: disconnect | Removes the grant | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI289 | Connectors > MCP: reconnect and reach | Connects again, for the projects chosen | connections.json | spiral-exec connect | ---- | unverified | S5 |
| SI290 | Connectors > catalog TICKETING & ISSUES: 15 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI291 | Connectors > catalog SOURCE CONTROL: 7 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI292 | Connectors > catalog CHAT & NOTIFICATIONS: 11 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI293 | Connectors > catalog CI/CD: 11 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI294 | Connectors > catalog CLOUD & DEPLOY: 15 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI295 | Connectors > catalog MODELS & AGENTS: 25 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI296 | Connectors > catalog DOCS & KNOWLEDGE: 10 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI297 | Connectors > catalog MORE GROUPS: 76 listed without a manifest | Removed from the page, or built; #3994 tracks each | none | spiral-core the_page_offers_only_what_can_be_connected | ---- | removed | S5: not offered until built (#3994) |
| SI298 | Connectors > MCP Servers page + Add, server card + | Adds a server | + Add opens ~/.spiral/mcp.toml; the sample server cards are removed | listed.rs what_is_listed_is_what_the_files_say | ---- | unverified | S3: click through the editor opening |
| SI299 | Settings > appearance-tabs: 4 removable chips | Removes the entry and keeps it | not drawn | gen_settings --check | ---- | removed | S3: there is no header toolbar layout to edit |
| SI300 | Settings > spiral-agent-attribution: 8 removable chips | Removes the entry and keeps it | not drawn | gen_settings --check | ---- | removed | S3: there is no prompt chip layout to edit; the frame's chips were samples |
| SI301 | Settings > third-party-cli-agents: 9 removable chips | Removes the entry and keeps it | not drawn | gen_settings --check | ---- | removed | S3: the Third party CLI agents tab is gone |
| SI302 | Settings > monthly limit pencil (Billing) | Edits the limit | none | none | ---- | removed | B3: no server, so not in the app |
| SI303 | Settings > copy glyph beside Env ID | Copies the id | not drawn | gen_settings --check | ---- | removed | S3: B3: the Environments page is gone, so there is no Env ID |
| SI304 | Shortcuts > rows marked Not built (7 rows) | Each either works or is not listed | not listed | shortcuts.rs | ---- | removed | S3: the seven unbuilt shortcuts are no longer listed |
| SI305 | Shortcuts > grouped, searchable list (#4692) | Groups and search | keybindings file | settings_window | ---- | unverified | S3 |
| SI306 | Shortcuts > Shift+Up and Shift+Down step the thinking level | Level visibly changes and the agent gets it | keybindings file | settings_window | ---- | unverified | S3 |
| SI307 | Shortcuts > conflict warning names the other action | Says which | keybindings file | settings_window | ---- | unverified | S3 |
| SI308 | shell-integration > Input: command (supports regex), field 2 | Takes text for "command (supports regex)", validates and keeps it | not drawn | gen_settings --check | ---- | removed | S3: no subshell or SSH integration; the Shell integration tab is gone |

## D. Main window controls

| ID | Item | Expected behaviour | State and persistence | Test | TKEE | Status | Plan |
|---|---|---|---|---|---|---|---|
| W1 | Title bar > search box | Searches sessions, agents, files | git file list, sessions, agents | shell_tests.rs | TKEE | unverified | S2: opens a search of sessions, agents, files and work items; ⌘F still filters the work items |
| W2 | Title bar > stream state | Says whether the agent stream is live | issue agent store | spiral-gpui | ---- | unverified | S4, B4 |
| W3 | Title bar > diff counter | Opens the changes sidebar | git, read only; panel open is memory | spiral-gpui | TKEE | unverified | S2: by test, not clicked through |
| W4 | Title bar > logo menu (every line) | Each line acts | menus | shell, the_logos_menu_closes_on_escape_a_click_outside_and_a_pick, the_projects_buttons_say_what_they_do | TK-- | unverified | S0; click-through 12-30: the menu has one line, Settings, which opened the Settings window; logo tooltip; Settings also on ⌘, |
| W5 | Logo menu > Log out | Ends a session or is absent | none | shell | ---- | removed | B3: no server, left out |
| W6 | Window > back and forward (mouse, keys, Backspace) | Returns to the previous screen | memory | spiral-gpui, back_and_forward_walk_the_screens, the_mouse_buttons_go_back_and_forward | -K-- | unverified | S0: Backspace clicked through; mouse buttons and tooltip not; click-through 12-30: Backspace went back from Factory templates and from Fleet; mouse buttons not tried; mouse side buttons now tested; no on-screen control, so no tooltip |
| W9 | First run | Empty product, no project inferred from disk | projects.json | folders, a_new_canvas_keeps_what_was_put_on_it | ---E | unverified | S0 #4964: empty state clicked through; click-through 12-30: fresh home: "No projects yet", nothing inferred from disk; a fresh home has no project |
| W10 | Sidebar > add project (+), palette entry | Picks a folder and adds it | projects.json | folders, the_projects_buttons_say_what_they_do | T--E | unverified | S0 #4964: clicked through; tooltip and palette not clicked; click-through 12-30: + opened the folder picker, project added, kept after restart; tooltip and palette entry not tried; tooltip; palette Add opens the system picker, not tested |
| W11 | Sidebar > search projects | Filters projects | memory | spiral-gpui | ---- | unverified | S2 |
| W12 | Sidebar > project row, fold | Opens the project | folder read | spiral-gpui | ---- | unverified | S2; click-through 12-30: clicking the project row folded and unfolded it |
| W13 | Sidebar > session row | Reopens that session | sessions.json | shell_tests.rs | TKEE | works | S2: kept in sessions.json in Spiral's home; click-through 12-30: reopened the Terminal session with its blocks after restart |
| W14 | Sidebar > New session | Starts a blank session, keeps the old | sessions.json | shell_tests.rs | TKEE | works | S2: kept in sessions.json in Spiral's home; click-through 12-30: opened a blank conversation, the old Terminal session kept, also after restart (the blank one is not listed until used) |
| W15 | Sidebar > Agents | Lists the project agents (opens all of Fleet today) | agents.toml, installed programs | shell_tests.rs | TKE- | unverified | S2: lists the agents here, and those on work items |
| W16 | Sidebar > Skills | Skills page, visual editor, import from .claude and .opencode | skill folders, read only | shell_tests.rs | TKEE | unverified | S3: list only; no editor and no import is drawn |
| W17 | Sidebar > Factory | Opens the factory, empty for a new project | spiral.factory.yaml | spiral-gpui, a_new_canvas_keeps_what_was_put_on_it | T--E | unverified | S1; click-through 12-30: the sidebar row opened the factory; tooltip and empty canvas |
| W18 | Sidebar > Shared agents | Page: agents by project, add and remove | agents.toml, installed programs | shell_tests.rs | TKE- | unverified | S3: list only; no add or remove is drawn |
| W19 | Sidebar > Shared skills | Page: skills by project, add and remove | skill folders, read only | shell_tests.rs | TKEE | unverified | S3: list only; no add or remove is drawn |
| W20 | Sidebar > Factory templates, Use in project | Opens templates; the line visibly lands on the canvas | template files | shell_tests.rs | TKEE | works | S1: lands on the canvas in the test; not saved until Save; click-through 12-30: Use in project put Docs on the canvas; Save blueprint, restart: still Docs |
| W21 | Conversation > prompt line, send | Sends to the agent, reply streams | memory only | spiral-gpui | ---- | unverified | S2: persist |
| W22 | Conversation > stop reply | Stops the agent | process | spiral-gpui | ---- | unverified | S2 |
| W23 | Conversation > ESC for terminal | Opens the terminal | none | spiral-gpui | TK-- | unverified | S2 |
| W24 | Conversation > close notice | Dismisses it | memory | none | ---- | unverified | S2 |
| W25 | Conversation > Latest updates, View changelog | Shows real release notes or is absent | browser | none | ---- | unverified | S2 |
| W26 | Conversation > Out of credits, Buy, Add credits | Real balance or absent | the app never shows it (top_up is always empty); only the Kite frame preview draws it | none | ---- | removed | Spiral sells no credits |
| W27 | Prompt bar > agent button | Opens a picker of agents (⇧⌘M, palette) | ~/.spiral/session_screen.json, per project | spiral-gpui | TKE- | unverified | S2: by test, not clicked through |
| W28 | Prompt bar > thinking chip | Picks the effort | memory | spiral-gpui | ---- | unverified | S2 |
| W29 | Prompt bar > folder chip | Picks a project's folder, or adds one | ~/.spiral/session_screen.json | spiral-gpui | TKEE | unverified | S2: by test, not clicked through |
| W30 | Prompt bar > branch chip | Lists and switches branches; refuses a dirty tree or a busy session | git | spiral-gpui | TKEE | unverified | S2: by test, not clicked through |
| W31 | Prompt bar > changes chip | Opens the changes sidebar with diffs | git, read only; panel open is memory | spiral-gpui | TKEE | unverified | S2: by test, not clicked through |
| W32 | Terminal > command line, run, stop | Runs in the project folder | process | spiral-gpui | ---- | unverified | S2 |
| W33 | Terminal > history after restart | Kept | sessions.json | shell_tests.rs | -KEE | unverified | S2, issue 3955: blocks and ↑ lines kept, keys struck out; click-through 12-30: blocks and the up-arrow line came back after restart |
| W34 | Terminal > blocks select and copy | Selects and copies | memory | spiral-gpui | ---- | unverified | S2 |
| W35 | Command palette (cmd-p), every entry | Each entry acts | memory | spiral-gpui, every_palette_entry_acts | -K-E | unverified | S0; click-through 12-30: Fleet overview and Terminal acted; other entries not tried; every listed entry acts, except Add project folder (system picker) |
| W36 | Fleet > counters and agent rows | Show real counts; row opens the item; page explains itself | issue agent store | spiral-gpui | ---- | unverified | S4; click-through 12-30: Fleet showed zero counters and "No work items yet"; no items to open |
| W37 | Fleet > work item list, back | Select, open, go back | memory | spiral-gpui | ---- | unverified | S4 |
| W38 | Inspector > close | Closes the panel | memory | spiral-gpui | ---- | unverified | S4 |
| W39 | Inspector > Open conversation | Shows the run log, or says why none | agent logs | spiral-gpui | ---- | unverified | S4 |
| W40 | Inspector > View diff | Shows the diff, or says why none | GitHub | spiral-gpui | ---- | unverified | S4 |
| W41 | Inspector > Open on GitHub | Opens the page | browser | spiral-gpui | ---- | unverified | S4 |
| W42 | Inspector > assign, Run next | Queues or runs, or says why not | issue agent | spiral-core desk | ---- | blocked | S4, B4 |
| W43 | Inspector > stop run | Stops the run | issue agent | spiral-core desk | ---- | blocked | S4, B4 |
| W44 | Factory > palette click and drag | Block lands where dropped | draft | spiral-gpui, the_factory_controls_say_what_they_do | T-E- | unverified | S1; click-through 12-30: dragged Review agent and Switch from the palette onto the canvas; click-to-add not tried; palette block tooltip |
| W45 | Factory > move a block freely | Position follows the pointer and is saved | none | a_card_goes_where_it_is_let_go, a_new_canvas_keeps_what_was_put_on_it | --E- | unverified | S1; click-through 12-30: dragged a block; position saved on Save blueprint and restored after restart; a moved card is where it was left after a restart |
| W46 | Factory > connections and port wiring | Draw, follow, delete wires | screens/factory.rs, factory_line/wiring.rs | spiral-core, spiral-gpui, a_wire_is_drawn_by_mouse_and_keys, the_factory_controls_say_what_they_do | TKE- | unverified | S1; click-through 12-30: drew a wire from a port and removed it; tooltips on Remove wire and Cancel |
| W47 | Factory > pan (middle button) | Moves the view | none | the_other_cards_stay_where_they_are | --E- | unverified | S1; middle button drag held by test; no tooltip on a gesture; no click-through |
| W48 | Factory > double click a block | Opens its settings (Slack: channel) | draft; spiral.factory.yaml on Save blueprint | spiral-gpui, a_slack_block_is_set_by_double_click_and_kept_over_a_restart | -K-E | unverified | S1; click-through 12-30: double click opened settings for the Slack and Switch cards; double click and I open the settings |
| W49 | Factory > select, delete, undo, redo | Edits the line | draft | spiral-gpui, a_block_dragged_onto_the_canvas_is_in_the_saved_file, a_new_canvas_keeps_what_was_put_on_it | -K-- | unverified | S1; click-through 12-30: ⌫ deleted the selected card; Edit > Undo restored it; Undo and Redo of a move worked; ⌫, ⌘Z and ⇧⌘Z |
| W50 | Factory > Shared template / Own line | Visibly switches the source | spiral.factory.yaml | spiral-gpui, the_factory_controls_say_what_they_do | T--- | unverified | S1; click-through 12-30: both directions visibly switched the line; with Own line lit the saved file still reads `template: shared/standard-ship`; tooltips on both choices |
| W51 | Factory > Event, Polling, Schedule chips | A lit chip says what the file says and opens it; an unlit one adds that trigger (E, P, S) | spiral.factory.yaml | spiral-core, spiral-gpui, the_trigger_chips_say_and_set_how_the_line_starts | -K-- | unverified | S1: no click-through; a lit chip does not remove its trigger; click-through 12-30: + Polling and + Schedule wrote the file and lit; a lit chip opened the YAML; kept after restart; E, P, S keys not tried; P and click; chips have tooltips in code |
| W52 | Factory > Save blueprint | Writes the file and says so clearly | spiral.factory.yaml | spiral-gpui, a_template_used_in_a_project_lands_on_the_canvas, the_factory_controls_say_what_they_do | TK-- | unverified | S1; click-through 12-30: wrote spiral.factory.yaml, said "Blueprint saved", reloaded after restart; tooltip and ⌘S |
| W54 | YAML > edit, caret, live sync with canvas | Both views stay one | draft | spiral-gpui, the_factory_controls_say_what_they_do | TK-- | unverified | S1; click-through 12-30: deleting the rounds value showed "1 problem" with the reason, Undo restored it; canvas edits appeared in the YAML; typing new text not tried; tooltips and ⌘⇧Y both ways |
| W55 | YAML > resize panel | Drag its left side (or [ and ]), kept; double-click for the drawn width | ~/.spiral/gpui-factory-panel | spiral-gpui, the_yaml_panel_keeps_the_width_it_was_given | -K-- | unverified | S1: the canvas YAML panel; no click-through; click-through 12-30: dragged wider, kept after restart, double click restored the drawn width; [ and ] not tried; drag, [ ], double click, kept over a restart |
| W56 | YAML > facts panel, Save blueprint | Real facts; saves | spiral.factory.yaml | spiral-gpui, the_factory_controls_say_what_they_do | T--- | unverified | S1; click-through 12-30: facts panel showed validation, template and steps; its Save blueprint saved; Save tooltip on the file screen |
| W58 | Templates > Save as template | Keeps your own template | ~/.spiral | spiral-gpui, a_template_is_used_and_a_line_is_kept, a_new_canvas_keeps_what_was_put_on_it | T-E- | unverified | S1; click-through 12-30: Save as template listed it as "Your own", still there after restart; tooltip; refuses a taken name |
| W59 | Project tabs: Sessions, Agents, Skills, Factory, Dashboard | Switches the view | none | screens/dashboard.rs, dashboard_acts.rs | TK-- | unverified | S4: tabs; ⌃1 to ⌃5; click-through 12-30: all five tabs switched the view; ⌃1 to ⌃5 not tried |
| W61 | Sidebar > remove project | Takes it off the list | projects.json | folders, the_projects_buttons_say_what_they_do | TK-E | unverified | S0 #4964: clicked through; tooltip and palette not clicked; click-through 12-30: Remove took the project off the list, folder untouched, still gone after restart; tooltip and palette not tried; tooltip and palette entry |
| W62 | Menu bar > File: New Agent Conversation, Open Terminal, Open Settings File, Close Window | Each acts | menus | the_menu_lines_that_open_something_open_it, the_keys_the_frames_print_answer, settings_sends_the_main_windows_commands_there_and_closes_with_it | ---- | unverified | S0; click-through 12-30: New Agent Conversation and Open Terminal acted; Open Settings File and Close Window not tried; New Agent Conversation and Open Terminal tested; Open Settings File not (opens another app) |
| W63 | Menu bar > Help: Documentation, Keyboard Shortcuts, Changelog, Report an Issue | Each acts | menus | the_system_bars_lines_reach_the_window, the_menu_lines_that_open_something_open_it | ---- | unverified | S0; click-through 12-30: Keyboard Shortcuts opened the Settings page; the other three (browser) not tried; each link and the Shortcuts tab open |
| W64 | Title bar > side panel buttons (narrow window) | Show and hide the panels | memory | the_projects_buttons_say_what_they_do | T--- | unverified | S0; Projects button tooltip in a narrow window; no click-through |
| W65 | Fleet > stage filter, sort, agent filter chip, row run drill-down | Each acts | memory | none | ---- | unverified | S4 |
| W66 | Factory > fold panel, open YAML or canvas | Switches the view | memory | the_factory_controls_say_what_they_do | TK-- | unverified | S1; click-through 12-30: a lit chip opened the YAML and "Canvas ⇄ YAML" went back; fold panel not tried; tooltips and ⌘⇧Y both ways |
| W67 | Factory > Scopes, Save proof | Show real scopes; save the proof | factory files | the_factory_controls_say_what_they_do | T--- | unverified | S1; Scopes tooltip; Save proof has one but needs a run, so untested; no click-through |
| W68 | Canvas > empty for a new project, template chosen not prefilled | Nothing until chosen (click or number key) | spiral.factory.yaml | spiral-core, spiral-gpui, a_new_project_is_empty_until_a_template_is_chosen, a_new_canvas_keeps_what_was_put_on_it | -K-E | unverified | S1: no click-through; click-through 12-30: new project showed the template chooser; no file until Save blueprint; number key not tried; number key and click |
| W69 | Canvas > exact drop point | Block lands under the pointer | layout in the file | a_card_goes_where_it_is_let_go, a_new_canvas_keeps_what_was_put_on_it | --E- | unverified | S1; click-through 12-30: the dropped block landed under the pointer; a moved card is where it was left after a restart |
| W70 | Canvas > positions, wires, config restored after restart | Same as saved | spiral.factory.yaml | a_card_goes_where_it_is_let_go, a_new_canvas_keeps_what_was_put_on_it | --E- | unverified | S1; click-through 12-30: positions, a wire and triggers matched the saved file after restart; a moved card is where it was left after a restart |
| W71 | Canvas > port to port: add, reroute, delete wire | Wire follows ports | screens/factory.rs, factory_line/wiring.rs | spiral-core, spiral-gpui, a_wire_is_drawn_by_mouse_and_keys, the_factory_controls_say_what_they_do | TKE- | unverified | S1; click-through 12-30: drew, rerouted and removed (pick up the port, ⌫) a wire; the file followed each step; tooltips on Remove wire and Cancel |
| W72 | Canvas > small low-contrast square ports, arrows on port centres | Drawn so | screens/factory.rs, factory_line/wiring.rs | spiral-core, spiral-gpui | ---- | unverified | S1; click-through 12-30: small square ports seen with arrowheads on their centres; not compared with the frame; drawn only; wiring held by spiral-core tests, look not compared |
| W73 | Canvas > port labels on select or hover only | Hidden otherwise | screens/factory.rs, factory_line/wiring.rs | spiral-core, spiral-gpui | ---- | unverified | S1; click-through 12-30: FAILED: "Yes"/"No" stay on the condition card with nothing selected or hovered, and a Switch's "Approved" and "Otherwise" labels draw on top of each other. Fixed 12-31, not yet clicked through: wires on a moved canvas are named at their ports only, while the card, port or wire is picked or pointed at; empty ground lets the picked card go; port names keep full size at every zoom and spread apart; empty ground does nothing while card settings are open. The straight line keeps the frame's "Yes" and "No" between cards; see the #6405 click-through evidence on master |
| W74 | Canvas > typed ports refuse an incompatible wire and say why | Reason shown | screens/factory.rs, factory_line/wiring.rs | spiral-core, spiral-gpui, a_wire_is_drawn_by_mouse_and_keys | --E- | unverified | S1; click-through 12-30: wiring back into the trigger was refused: "No wire leads back to the trigger."; a typed-port mismatch not tried; the refusal says why |
| W75 | Inspector (block) > add port, add conditional case, conditional outputs | A switch takes and drops cases, a parallel takes branches, a plain step takes a condition; new output appears | spiral.factory.yaml | spiral-core, spiral-gpui, a_case_and_a_condition_give_new_outputs | -KE- | unverified | S1: no click-through; click-through 12-30: added and removed a Switch case, output and file followed; parallel branch and step condition not tried; by keyboard; a taken case is refused |
| W76 | Inspector (block) > Slack channel and action | Kept and used | spiral.factory.yaml (channel, message; the action is posting) | spiral-core, spiral-gpui, a_slack_block_is_set_by_double_click_and_kept_over_a_restart | -KE- | unverified | S1: no live post; click-through 12-30: settings showed the file's channel and message; a typed edit was not saved (typing garbles here); no live post |
| W77 | Factory > Done block evidence | Real evidence per line | run evidence | none | ---- | unverified | S1; click-through 12-30: Done card lists each criterion as "waiting"; no run to give real evidence; no run evidence in a test: still unproven |
| W78 | Dashboard > quality by Spiral version | Real series or empty state | the trace store | spiral-core, spiral-gpui | TKEE | unverified | S4: verified and first-pass CI rates per factory version; no eval score exists |
| W79 | Dashboard > Spiral, version and date filters | Filter every panel | memory | spiral-core, spiral-gpui | TKEE | unverified | S4: a Spiral is a repository's one factory |
| W80 | Dashboard > date dropdown with version ship days | Ship days marked | the trace store | spiral-core, spiral-gpui | TKEE | unverified | S4: marks a version's first run and release_published days |
| W81 | Dashboard > cost against quality by version | Real or empty | the trace store (usage_cost) | spiral-core, spiral-gpui | TKEE | unverified | S4: empty until a run records a cost |
| W82 | Dashboard > human attention budget | Real or empty | none recorded | spiral-gpui | T-E- | unverified | S4: empty state only; nothing records human minutes |
| W83 | Dashboard > ranked bottlenecks | Ranked from runs or empty | the trace store | spiral-core, spiral-gpui | T-E- | unverified | S4: waits ranked by total time; rows do not open the canvas |
| W84 | Dashboard > proposals blocked by boundary | List or empty | proposal_blocked spans | spiral-core, spiral-gpui | T-E- | unverified | S4: spiral analyze records frozen-path blocks from now on |
| W85 | Dashboard > human interventions | Count with source or empty | the trace store | spiral-core, spiral-gpui | T-E- | unverified | S4: force starts, stops, answers, review decisions |
| W86 | Dashboard > learning velocity | Real or empty | experiment spans | spiral-core, spiral-gpui | T-E- | unverified | S4: median over kept experiments |
| W87 | Dashboard > per metric real data or empty state | No sample numbers | the trace store | spiral-core, spiral-gpui | TKEE | unverified | S4 |
| W88 | Hill climb > trace collector | Collects run traces | trace store | none | ---- | unverified | S4 |
| W89 | Hill climb > analysis agent | Proposes changes from traces | spiral analyze | none | ---- | unverified | S4 |
| W90 | Hill climb > eval gate | Blocks a worse change | trial verdicts in run.rs | none | ---- | unverified | S4 |
| W91 | Hill climb > human approval, proposal reasoning shown at approval | Approve or reject with the analysis visible | approvals | none | ---- | missing | S4 |
| W92 | Hill climb > boundary policy: may change, never change | Enforced, editable | governance.rs | none | ---- | unverified | S4 |
| W93 | Hill climb > engine applies an approved change as a new Spiral version | Version recorded | versions | none | ---- | missing | S4 |
| W94 | Hill climb > rollback | Returns to the earlier version | commits of spiral.factory.yaml | spiral-exec, spiral-gpui | TKEE | unverified | S4: Factory overview, Restore puts that version on the canvas; Save blueprint writes it |
| W95 | Work items > empty state on a fresh install | Says there are none, not that the store is broken | trace store | spiral-gpui, an_empty_list_is_not_a_list_being_read | --E- | unverified | S0: found by click-through; click-through 12-30: fresh home: "No work items yet", no store error; no store is not a broken one |
| W96 | Title bar and Terminal > stream status on a fresh install | Absent until there is a stream to report | trace store | spiral-gpui, an_empty_list_is_not_a_list_being_read | --E- | unverified | S0: found in review of #4966; click-through 12-30: fresh home: no stream status in the title bar or Terminal; no store is not a broken one |
| W97 | Factory > pan with space, and zoom | Moves the view | memory, per project | spiral-gpui, space_and_a_drag_move_the_view_and_no_card | -K-- | unverified | S1; click-through 12-30: the + and − buttons zoomed the canvas; space pan not tried; space drag, arrows, zoom keys |
| W98 | Inspector > rename work item (✎ Rename, ⏎) | The typed name shows on rows, sessions and Inspector; an empty one restores the issue's title | alias table (aliases/aliases.json) | spiral-gpui | -KEE | unverified | S4: #5316 |
| W99 | Factory > rename step id (✎ Rename on the picked card, ⏎) | Every step that names it follows and the card stays put; a taken or bad id is refused | spiral.factory.yaml, on Save blueprint | spiral-gpui, a_step_is_renamed_and_saved_in_the_blueprint | -KE- | unverified | S1: #5316; held by test; no click-through |
| W100 | Command palette > work item rows | A query lists up to 8 work items, each with the list's glyph and status words; a pick opens it | trace store | spiral-gpui, the_palette_opens_a_work_item_it_lists | -K-- | unverified | S0: #5279; held by test; no click-through |
| W101 | Diff pane > Follow latest | While a run works in its worktree, the diff is read every 2 s and opens at the file written last; a press stops it | git, read only | spiral-gpui | ---- | unverified | S4: #5306 |
| W102 | Diff pane > frozen file card | A file under the repository's frozen paths reads `frozen`, in the error color | factory/factory.toml on the base branch | spiral-gpui | ---- | unverified | S4: #5306 |
| W103 | Inspector > Archive, Restore | An archived item leaves the Work items list, the sidebar and the agents; Restore brings back the state it held; checkout and branch are untouched | `archived` and `restored` spans in the trace store | spiral-gpui | --E- | unverified | S4: #5180 |
| W104 | Work items > Show archived, Hide archived | Lists the archived items too, or not; offered only while there are any | trace store | spiral-gpui | ---- | unverified | S4: #5180 |
| W105 | New agent conversation > unsent prompt after a restart | Each project's unsent prompt is back; a sent or erased one is not | gpui-drafts.json in Spiral's home | spiral-gpui | --E- | unverified | S2: #5086 |

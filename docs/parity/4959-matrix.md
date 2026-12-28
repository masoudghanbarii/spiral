# Parity traceability matrix (#4959)

**State: every known item has a row. No row is "works" yet, because nothing has been clicked through.** `unverified` means a handler exists in code. Audit passes (click-through and BugPatrol) turn it into `works`, `fake` or `missing` and add rows for what they find. A row is `works` only with a handler, real state, error and empty states, tooltip, keyboard path, test and click-through.

## Counts

| Section | Rows | By status |
|---|---|---|
| A. Kite: Main window (20 of 20) | 20 | 10 missing, 10 unverified |
| A. Kite: Menus (10 of 10) | 10 | 10 unverified |
| A. Kite: Settings (30 of 30) | 30 | 30 unverified |
| B. Menu items | 107 | 66 fake, 41 unverified |
| C. Settings items | 196 | 6 blocked, 178 fake, 4 missing, 8 unverified |
| D. Main window controls | 60 | 2 blocked, 14 fake, 14 missing, 30 unverified |
| **Total** | **423** | 8 blocked, 258 fake, 28 missing, 129 unverified |

Kite counts read from the file: 20 main, 10 menu, 30 settings frames (60). All 60 have a row.

## Slices and acceptance scripts

- **S0 Shell:** fresh home opens empty; add a project; back and forward by mouse, key and menu; every menu line acts or is gone; restart keeps the project.
- **S1 Canvas:** empty canvas; drag a block to a point; drag it elsewhere and wires follow; wire two ports; pan and zoom; double click sets a Slack channel; resize YAML; edit YAML and see the canvas move; save, restart, positions and wires are back.
- **S2 Sessions:** start two sessions; switch while one replies; restart and both are there; change folder, branch and agent; open changes and read a diff; hover shows tooltips.
- **S3 Settings, skills, shared:** change each kept setting, restart, see it obeyed; create a skill; import from .claude; assign it to two projects.
- **S4 Dashboard and fleet:** real numbers or an empty state; open an item, its log and diff; run one.
- **S5 Connectors:** sign in and token for each service; restart stays connected; disconnect.

Each PR carries: the row IDs it moves, a screenshot against the frame, a restart check, green CI and an independent click-through.

## Blockers that need the owner (all of them)

- **B1** Register an OAuth app for GitHub (device flow), GitLab, Linear and Slack and put the client ids in `~/.spiral/apps.toml`. Token sign-in works without this.
- **B2** Choose an email sending service and give it a key, or refer and invite stay forms that send nothing.
- **B3** Pages with no server behind them (Account sync and log out, Billing, Teams, Referral rewards, Shared blocks, Drive, API keys, Environments, Codebase indexing, Editor): **default is remove** (condition 2). Say which to build instead.
- **B4** Run next and stop need the issue agent running; it is off on your instruction. Say when it may be turned on.

## A. Kite: Main window (20 of 20)

| ID | Item | Expected behaviour | State and persistence | Test | Status | Plan |
|---|---|---|---|---|---|---|
| K1 | Main: New agent conversation `033311f9` | Matches the frame at 1440x900 | screens/new_agent_conversation.rs | snapshot diff | unverified | S2 |
| K2 | Main: Terminal blocks `9678611e` | Matches the frame at 1440x900 | screens/terminal.rs | snapshot diff | unverified | S2 |
| K3 | Design System: Components `067750ab` | Matches the frame at 1440x900 | kit.rs, kit/ | snapshot diff | unverified | S0 |
| K4 | Fleet: Work items: Inspector `b113b511` | Matches the frame at 1440x900 | screens/fleet.rs, shell.rs | snapshot diff | unverified | S4 |
| K5 | Fleet `34ccb24c` | Matches the frame at 1440x900 | screens/fleet.rs | snapshot diff | unverified | S4 |
| K6 | Inspector: detail `85b1455b` | Matches the frame at 1440x900 | shell.rs | snapshot diff | unverified | S4 |
| K7 | Design Tokens `8188143a` | Matches the frame at 1440x900 | theme.rs (generated, checked in CI) | snapshot diff | unverified | S0 |
| K8 | Branding: logo and app icon `95ddfcb8` | Matches the frame at 1440x900 | app icon, kit/loader | snapshot diff | unverified | S0 |
| K9 | Factory blueprint `34203465` | Matches the frame at 1440x900 | screens/factory.rs | snapshot diff | unverified | S1 |
| K10 | Factory YAML `0b3cfd01` | Matches the frame at 1440x900 | screens/factory_yaml.rs | snapshot diff | unverified | S1 |
| K11 | Loop 1: Agent loop `022de5cb` | Matches the frame at 1440x900 | none | none | missing | S1 |
| K12 | Loop 2: Verification loop `40b5ff6a` | Matches the frame at 1440x900 | none | none | missing | S1 |
| K13 | Loop 3: Event loop `2e47228f` | Matches the frame at 1440x900 | none | none | missing | S1 |
| K14 | Loop 4: Hill climbing loop `43308797` | Matches the frame at 1440x900 | none | none | missing | S1 |
| K15 | Spiral hierarchy `2d7e39b4` | Matches the frame at 1440x900 | none | none | missing | S4 |
| K16 | Factory overview `f3132956` | Matches the frame at 1440x900 | none | none | missing | S4 |
| K17 | Dashboard analytics `173368d7` | Matches the frame at 1440x900 | none | none | missing | S4 |
| K18 | Dashboard: date filter open `0fe79851` | Matches the frame at 1440x900 | none | none | missing | S4 |
| K19 | Ship Spiral: merged hill climb sample `f11b3003` | Matches the frame at 1440x900 | none | none | missing | S1 |
| K20 | Port inspector specimen `2af6a1e4` | Matches the frame at 1440x900 | none | none | missing | S1 |

## A. Kite: Menus (10 of 10)

| ID | Item | Expected behaviour | State and persistence | Test | Status | Plan |
|---|---|---|---|---|---|---|
| M1 | Menu: Spiral `48e2fb33` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M2 | Menu: Edit `879464f3` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M3 | Menu: View `638acc8a` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M4 | Menu: Tab `91ce5382` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M5 | Menu: Blocks `0f89c05f` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M6 | Menu: AI `561e24d0` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M7 | Menu: Drive `cedb4c62` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M8 | Menu: Window `bc9cd90d` | Matches the frame at 1440x900 | menus/ | snapshot diff | unverified | S0 |
| M9 | Menu: Spiral logo `c2dc3b66` | Matches the frame at 1440x900 | shell.rs logo_menu | snapshot diff | unverified | S0 |
| M10 | Menu: macOS menu bar (reference) `a16ede5c` | Matches the frame at 1440x900 | menus/native.rs | snapshot diff | unverified | S0 |

## A. Kite: Settings (30 of 30)

| ID | Item | Expected behaviour | State and persistence | Test | Status | Plan |
|---|---|---|---|---|---|---|
| S1 | Settings: Account `37795d2b` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S2 | Settings: Spiral Agent `56a22d66` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S3 | Settings: Inference `9ed8df90` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S4 | Settings: Attribution `d3a71fbe` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S5 | Settings: Profiles `5a9f0af7` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S6 | Settings: MCP Servers `77d0611f` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S7 | Settings: Knowledge `2c4bc19b` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S8 | Settings: Third party CLI agents `8ed74108` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S9 | Settings: Billing and Usage `756da1d5` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S10 | Settings: Codebase Indexing `ad9541d9` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S11 | Settings: Editor and Code Review `6a66a4c2` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S12 | Settings: Environments `a88315a2` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S13 | Settings: API keys `c126bba3` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S14 | Settings: Teams `19e7f6f0` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S15 | Settings: Appearance `53f14e13` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S16 | Settings: Appearance: Input `420fc47e` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S17 | Settings: Appearance: Tabs `40abca86` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S18 | Settings: Features: General `49b5c02b` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S19 | Settings: Features: Terminal Input `1e477ab2` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S20 | Settings: Features: Notifications `4f3eb57d` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S21 | Settings: Shortcuts `ea12ee98` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S22 | Settings: Shell integration `e2cd01ff` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S23 | Settings: Referrals `410625e8` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S24 | Settings: Shared blocks `74d0524c` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S25 | Settings: Spiral Drive `664ba313` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S26 | Settings: Privacy `e3f0e4f8` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S27 | Settings: About `5e839170` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S28 | Settings: Pop-up window `08d75017` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S29 | Settings: Connectors `49122225` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |
| S30 | Settings: Connect GitHub sheet `7ecb9264` | Matches the frame at 1440x900 | screens/settings/ | snapshot diff | unverified | S3 |

## B. Menu items

| ID | Item | Expected behaviour | State and persistence | Test | Status | Plan |
|---|---|---|---|---|---|---|
| MI1 | AI > New Agent Pane (⌃Space) | Does "New Agent Pane" | menus::Command | menus tests | unverified | S0 |
| MI2 | AI > Attach Selection as Agent Context (⌃⇧Space) | Does "Attach Selection as Agent Context" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI3 | AI > Open AI Command Suggestions (⌃`) | Does "Open AI Command Suggestions" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI4 | AI > Open AI Rules | Does "Open AI Rules" | menus::Command | menus tests | unverified | S0 |
| MI5 | AI > Open MCP Servers | Does "Open MCP Servers" | menus::Command | menus tests | unverified | S0 |
| MI6 | Blocks > Clear Blocks (⌘K) | Does "Clear Blocks" | menus::Command | menus tests | unverified | S0 |
| MI7 | Blocks > Select Previous Block (⌘↑) | Does "Select Previous Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI8 | Blocks > Select Next Block (⌘↓) | Does "Select Next Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI9 | Blocks > Select All Blocks | Does "Select All Blocks" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI10 | Blocks > Scroll to Top of Selected Block (⇧⌘↑) | Does "Scroll to Top of Selected Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI11 | Blocks > Scroll to Bottom of Selected Block (⇧⌘↓) | Does "Scroll to Bottom of Selected Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI12 | Blocks > Share Selected Block (⇧⌘S) | Does "Share Selected Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI13 | Blocks > View Shared Blocks… | Does "View Shared Blocks…" | menus::Command | menus tests | unverified | S0 |
| MI14 | Blocks > Bookmark Selected Block (⌘B) | Does "Bookmark Selected Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI15 | Blocks > Find Within Selected Block (⌘F) | Does "Find Within Selected Block" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI16 | Blocks > Copy Command and Output (⌘C) | Does "Copy Command and Output" | menus::Command | menus tests | unverified | S0 |
| MI17 | Blocks > Copy Command (⇧⌘C) | Does "Copy Command" | menus::Command | menus tests | unverified | S0 |
| MI18 | Blocks > Copy Command Output (⌥⇧⌘C) | Does "Copy Command Output" | menus::Command | menus tests | unverified | S0 |
| MI19 | Blocks > Show In-band Command Blocks | Does "Show In-band Command Blocks" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI20 | Blocks > Show Warpified SSH Blocks | Does "Show Warpified SSH Blocks" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI21 | Drive > New Personal Workflow | Does "New Personal Workflow" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI22 | Drive > New Personal Notebook | Does "New Personal Notebook" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI23 | Drive > New Personal Prompt | Does "New Personal Prompt" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI24 | Drive > New Personal Environment Variables | Does "New Personal Environment Variables" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI25 | Drive > New Team Workflow | Does "New Team Workflow" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI26 | Drive > New Team Notebook | Does "New Team Notebook" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI27 | Drive > New Team Prompt | Does "New Team Prompt" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI28 | Drive > New Team Environment Variables | Does "New Team Environment Variables" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI29 | Drive > Open Left Panel (⌘\\) | Does "Open Left Panel" | menus::Command | menus tests | unverified | S0 |
| MI30 | Drive > Search Spiral Drive | Does "Search Spiral Drive" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI31 | Drive > Open Team Settings | Does "Open Team Settings" | menus::Command | menus tests | unverified | S0 |
| MI32 | Drive > Open AI Rules | Does "Open AI Rules" | menus::Command | menus tests | unverified | S0 |
| MI33 | Drive > Open MCP Servers | Does "Open MCP Servers" | menus::Command | menus tests | unverified | S0 |
| MI34 | Drive > Share Pane | Does "Share Pane" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI35 | Drive > Share Current Session | Does "Share Current Session" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI36 | Edit > Undo (⌘Z) | Does "Undo" | menus::Command | menus tests | unverified | S0 |
| MI37 | Edit > Redo (⇧⌘Z) | Does "Redo" | menus::Command | menus tests | unverified | S0 |
| MI38 | Edit > Cut (⌘X) | Does "Cut" | menus::Command | menus tests | unverified | S0 |
| MI39 | Edit > Copy (⌘C) | Does "Copy" | menus::Command | menus tests | unverified | S0 |
| MI40 | Edit > Paste (⌘V) | Does "Paste" | menus::Command | menus tests | unverified | S0 |
| MI41 | Edit > Select All (⌘A) | Does "Select All" | menus::Command | menus tests | unverified | S0 |
| MI42 | Edit > Clear Command Editor (⌃C) | Does "Clear Command Editor" | menus::Command | menus tests | unverified | S0 |
| MI43 | Edit > Add Selection for Next Occurrence (⌃G) | Does "Add Selection for Next Occurrence" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI44 | Edit > Add Cursor Above (⌃⇧↑) | Does "Add Cursor Above" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI45 | Edit > Add Cursor Below (⌃⇧↓) | Does "Add Cursor Below" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI46 | Edit > Find in Terminal (⌘F) | Does "Find in Terminal" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI47 | Edit > Go to Line (⌃G) | Does "Go to Line" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI48 | Edit > Focus Terminal Input (⌘L) | Does "Focus Terminal Input" | menus::Command | menus tests | unverified | S0 |
| MI49 | Edit > Synchronize Inputs (›) | Does "Synchronize Inputs" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI50 | Edit > ✓ Use Spiral's Prompt | Does "Use Spiral's Prompt" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI51 | Edit > ✓ Copy on Select within the Terminal | Does "Copy on Select within the Terminal" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI52 | Spiral > About Spiral | Does "About Spiral" | menus::Command | menus tests | unverified | S0 |
| MI53 | Spiral > Invite People… | Does "Invite People…" | menus::Command | menus tests | unverified | S0 |
| MI54 | Spiral > ⚙ Settings… (›) | Does "Settings…" | menus::Command | menus tests | unverified | S0 |
| MI55 | Spiral > View Latest Changelog (⌥⌘O) | Does "View Latest Changelog" | menus::Command | menus tests | unverified | S0 |
| MI56 | Spiral > Services (›) | Does "Services" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI57 | Spiral > Privacy Policy… | Does "Privacy Policy…" | menus::Command | menus tests | unverified | S0 |
| MI58 | Spiral > Hide Spiral (⌘H) | Does "Hide Spiral" | menus::Command | menus tests | unverified | S0 |
| MI59 | Spiral > Hide Others (⌥⌘H) | Does "Hide Others" | menus::Command | menus tests | unverified | S0 |
| MI60 | Spiral > Show All | Does "Show All" | menus::Command | menus tests | unverified | S0 |
| MI61 | Spiral > Set Spiral as Default Terminal | Does "Set Spiral as Default Terminal" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI62 | Spiral > Log out | Does "Log out" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI63 | Spiral > Quit Spiral (⌘Q) | Does "Quit Spiral" | menus::Command | menus tests | unverified | S0 |
| MI64 | Tab > Rename the Current Tab | Does "Rename the Current Tab" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI65 | Tab > Split Pane Right (⌘D) | Does "Split Pane Right" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI66 | Tab > Split Pane Left | Does "Split Pane Left" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI67 | Tab > Split Pane Down (⇧⌘D) | Does "Split Pane Down" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI68 | Tab > Split Pane Up | Does "Split Pane Up" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI69 | Tab > Move Tab Up (⌃⇧←) | Does "Move Tab Up" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI70 | Tab > Move Tab Down (⌃⇧→) | Does "Move Tab Down" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI71 | Tab > Switch to Next Tab (⌃→) | Does "Switch to Next Tab" | menus::Command | menus tests | unverified | S0 |
| MI72 | Tab > Switch to Previous Tab (⌃←) | Does "Switch to Previous Tab" | menus::Command | menus tests | unverified | S0 |
| MI73 | Tab > Activate Next Pane (⌘]) | Does "Activate Next Pane" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI74 | Tab > Activate Previous Pane (⌘[) | Does "Activate Previous Pane" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI75 | Tab > Toggle Maximize Active Pane (⇧⌘↵) | Does "Toggle Maximize Active Pane" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI76 | Tab > Close the Current Tab | Does "Close the Current Tab" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI77 | Tab > Close Other Tabs | Does "Close Other Tabs" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI78 | Tab > Close Tabs Below | Does "Close Tabs Below" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI79 | View > Open Left Panel (⌘\\) | Does "Open Left Panel" | menus::Command | menus tests | unverified | S0 |
| MI80 | View > Command Palette (⌘P) | Does "Command Palette" | menus::Command | menus tests | unverified | S0 |
| MI81 | View > Navigation Palette (⇧⌘P) | Does "Navigation Palette" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI82 | View > Launch Configuration Palette (⌃⌘L) | Does "Launch Configuration Palette" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI83 | View > Toggle Files Palette (⌘O) | Does "Toggle Files Palette" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI84 | View > Left Panel: Project Explorer (⌃1) | Does "Left Panel: Project Explorer" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI85 | View > Left Panel: Agent Conversations (⌃2) | Does "Left Panel: Agent Conversations" | menus::Command | menus tests | unverified | S0 |
| MI86 | View > Left Panel: Global Search (⌃3) | Does "Left Panel: Global Search" | menus::Command | menus tests | unverified | S0 |
| MI87 | View > Show History (▲) | Does "Show History" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI88 | View > Command Search (⌃R) | Does "Command Search" | menus::Command | menus tests | unverified | S0 |
| MI89 | View > Workflows (⌃⇧R) | Does "Workflows" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI90 | View > ✓ Toggle Mouse Reporting | Does "Toggle Mouse Reporting" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI91 | View > ✓ Toggle Scroll Reporting | Does "Toggle Scroll Reporting" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI92 | View > ✓ Toggle Focus Reporting | Does "Toggle Focus Reporting" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI93 | View > Compact Mode | Does "Compact Mode" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI94 | View > Zoom In (⌘=) | Does "Zoom In" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI95 | View > Zoom Out (⌘-) | Does "Zoom Out" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI96 | View > Reset Zoom (⌘0) | Does "Reset Zoom" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI97 | Window > Minimize (⌘M) | Does "Minimize" | menus::Command | menus tests | unverified | S0 |
| MI98 | Window > Zoom | Does "Zoom" | menus::Command | menus tests | unverified | S0 |
| MI99 | Window > Fill (⌃F) | Does "Fill" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI100 | Window > Center (⌃C) | Does "Center" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI101 | Window > Move & Resize (›) | Does "Move & Resize" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI102 | Window > Full Screen Tile (›) | Does "Full Screen Tile" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI103 | Window > Move to Built-in Retina Display | Does "Move to Built-in Retina Display" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI104 | Window > Enter Full Screen (F) | Does "Enter Full Screen" | menus::Command | menus tests | unverified | S0 |
| MI105 | Window > Bring All to Front | Does "Bring All to Front" | menus::Command | menus tests | unverified | S0 |
| MI106 | Window > Remove Window from Set | Does "Remove Window from Set" | none (drawn disabled) | none | fake | S0: wire or remove |
| MI107 | Window > ✓ New agent conversation | Does "New agent conversation" | menus::Command | menus tests | unverified | S0 |

## C. Settings items

| ID | Item | Expected behaviour | State and persistence | Test | Status | Plan |
|---|---|---|---|---|---|---|
| SI1 | side list > Search (cmd-f) | Filters the tabs | memory | settings_window | unverified | S3 |
| SI2 | side list > 22 tabs and arrows | Opens the tab | memory | settings_window | unverified | S3 |
| SI3 | side list > Open settings file | Opens settings.json, each line explained | ~/.spiral/settings.json | none | missing | S3: comments need JSONC in every reader |
| SI4 | About > Copy version | Copies the version | clipboard | settings_window | unverified | S3 |
| SI5 | Shortcuts > Search, record, reset, reset all | Changes a key binding | keybindings file | settings_window | unverified | S3 |
| SI6 | Connectors > Search, filter, fold | Narrows the list | memory | settings_window | unverified | S3 |
| SI7 | Connectors > Connect GitHub | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | blocked | S5, B1; token field in PR 4962 |
| SI8 | Connectors > Connect GitHub Actions | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | blocked | S5, B1; token field in PR 4962 |
| SI9 | Connectors > Connect GitHub Issues | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | blocked | S5, B1; token field in PR 4962 |
| SI10 | Connectors > Connect GitLab | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | blocked | S5, B1; token field in PR 4962 |
| SI11 | Connectors > Connect Linear | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | blocked | S5, B1; token field in PR 4962 |
| SI12 | Connectors > Connect Slack | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | blocked | S5, B1; token field in PR 4962 |
| SI13 | Connectors > Connect Jira | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | unverified | S5 |
| SI14 | Connectors > Connect other listed services | Offers sign in or token, keeps the session | ~/.spiral, key in the vault | spiral-exec connect | unverified | S5 |
| SI15 | Connectors > Planned rows | No dead rows | none | none | fake | S5: remove |
| SI16 | Connectors > Disconnect, Reconnect, reach link | Changes the connection | vault | spiral-exec connect | unverified | S5 |
| SI17 | account > Toggle: settings sync | Switches "settings sync" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI18 | account > Link: Refer a friend | Opens "Refer a friend" | form only, nothing sends (PR 4961) | PR 4961 | missing | B2 |
| SI19 | account > Link: Check for updates | Opens "Check for updates" | none | none | fake | S3: remove (no backend), see B3 |
| SI20 | account > Button: Log out | Runs "Log out" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI21 | api-keys > Button: + Create API Key | Runs "+ Create API Key" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI22 | api-keys > Link: Documentation | Opens "Documentation" | none | none | fake | S3: remove (no backend), see B3 |
| SI23 | appearance-input > Select: Pin to the bottom (Spiral mode) | Picks a value for "Pin to the bottom (Spiral mode)"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI24 | appearance-input > Toggle: dim inactive panes | Switches "dim inactive panes" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI25 | appearance-input > Toggle: focus follows mouse | Switches "focus follows mouse" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI26 | appearance-input > Toggle: compact mode | Switches "compact mode" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI27 | appearance-input > Toggle: show jump to bottom of block button | Switches "show jump to bottom of block button" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI28 | appearance-input > Toggle: show block dividers | Switches "show block dividers" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI29 | appearance-input > Input: Hack (default) ⌄ | Takes text for "Hack (default) ⌄", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI30 | appearance-input > Input: Normal ⌄ | Takes text for "Normal ⌄", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI31 | appearance-input > Input: 13 | Takes text for "13", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI32 | appearance-input > Input: 1.2 | Takes text for "1.2", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI33 | appearance-input > Select: Hack (default) | Picks a value for "Hack (default)"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI34 | appearance-input > Select: On high-DPI displays | Picks a value for "On high-DPI displays"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI35 | appearance-input > Select: Only for named colors | Picks a value for "Only for named colors"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI36 | appearance-input > Toggle: show ligatures in terminal | Switches "show ligatures in terminal" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI37 | appearance-tabs > Toggle: blinking cursor | Switches "blinking cursor" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI38 | appearance-tabs > Toggle: show tab indicators | Switches "show tab indicators" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI39 | appearance-tabs > Select: When windowed | Picks a value for "When windowed"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI40 | appearance-tabs > Select: Right | Picks a value for "Right"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI41 | appearance-tabs > Toggle: preserve active tab color for new tabs | Switches "preserve active tab color for new tabs" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI42 | appearance-tabs > Toggle: use vertical tab layout | Switches "use vertical tab layout" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI43 | appearance-tabs > Toggle: show vertical tabs panel in restored windows | Switches "show vertical tabs panel in restored windows" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI44 | appearance-tabs > Toggle: hide search bar in vertical tab layout | Switches "hide search bar in vertical tab layout" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI45 | appearance-tabs > Toggle: use latest user prompt as conversation title in tab names | Switches "use latest user prompt as conversation title in tab names" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI46 | appearance-tabs > Button: + Add directory color | Runs "+ Add directory color" and shows the result or the error | none | none | fake | S3: wire to settings.json, else remove |
| SI47 | appearance-tabs > Toggle: use custom padding in alt screen | Switches "use custom padding in alt screen" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI48 | appearance > Link: Create your own custom theme | Opens "Create your own custom theme" | none | none | fake | S3: wire to settings.json, else remove |
| SI49 | appearance > Toggle: sync with os | Switches "sync with os" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI50 | appearance > Select: Default | Picks a value for "Default"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI51 | appearance > Toggle: show spiral in dock | Switches "show spiral in dock" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI52 | appearance > Toggle: open new windows with custom size | Switches "open new windows with custom size" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI53 | appearance > Slider: Window Opacity: 100 | Sets "Window Opacity: 100" and applies it at once | none | none | fake | S3: wire to settings.json, else remove |
| SI54 | appearance > Slider: Window Blur Radius: 1 ⓘ | Sets "Window Blur Radius: 1 ⓘ" and applies it at once | none | none | fake | S3: wire to settings.json, else remove |
| SI55 | appearance > Select: 100% | Picks a value for "100%"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI56 | appearance > Toggle: tools panel visibility is consistent across tabs | Switches "tools panel visibility is consistent across tabs" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI57 | appearance > Toggle: project explorer | Switches "project explorer" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI58 | appearance > Toggle: agent conversations | Switches "agent conversations" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI59 | appearance > Toggle: global search | Switches "global search" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI60 | appearance > Toggle: spiral drive | Switches "spiral drive" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI61 | billing-and-usage > Select: Credits | Picks a value for "Credits"; the app uses it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI62 | billing-and-usage > Button: ◉ 555 | Runs "◉ 555" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI63 | billing-and-usage > Button: ◉ 1,111 | Runs "◉ 1,111" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI64 | billing-and-usage > Button: ◉ 2,777 | Runs "◉ 2,777" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI65 | billing-and-usage > Button: ◉ 5,555 | Runs "◉ 5,555" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI66 | billing-and-usage > Toggle: plan free | Switches "plan free" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI67 | billing-and-usage > Button: One-time purchase | Runs "One-time purchase" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI68 | codebase-indexing > Toggle: codebase indexing | Switches "codebase indexing" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI69 | codebase-indexing > Toggle: index new folders by default | Switches "index new folders by default" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI70 | codebase-indexing > Button: ▦ Index new folder | Runs "▦ Index new folder" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI71 | editor-and-code-review > Select: Default App | Picks a value for "Default App"; the app uses it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI72 | editor-and-code-review > Select: Spiral | Picks a value for "Spiral"; the app uses it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI73 | editor-and-code-review > Select: Split Pane | Picks a value for "Split Pane"; the app uses it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI74 | editor-and-code-review > Toggle: group files into single editor pane | Switches "group files into single editor pane" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI75 | editor-and-code-review > Toggle: open markdown files in spiral s markdown viewer by default | Switches "open markdown files in spiral s markdown viewer by default" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI76 | editor-and-code-review > Select: Absolute | Picks a value for "Absolute"; the app uses it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI77 | editor-and-code-review > Toggle: auto open code review panel | Switches "auto open code review panel" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI78 | editor-and-code-review > Toggle: show code review button | Switches "show code review button" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI79 | editor-and-code-review > Toggle: show diff stats on code review button | Switches "show diff stats on code review button" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI80 | editor-and-code-review > Toggle: project explorer | Switches "project explorer" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI81 | editor-and-code-review > Toggle: global file search | Switches "global file search" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI82 | editor-and-code-review > Toggle: show hidden files in project explorer | Switches "show hidden files in project explorer" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI83 | editor-and-code-review > Toggle: format on save requires an active language server | Switches "format on save requires an active language server" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI84 | editor-and-code-review > Toggle: auto save | Switches "auto save" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI85 | environments > Input: ⌕ Search environments… | Takes text for "⌕ Search environments…", validates and keeps it | none | none | fake | S3: remove (no backend), see B3 |
| SI86 | environments > Button: New environment | Runs "New environment" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI87 | environments > Link: View my runs | Opens "View my runs" | none | none | fake | S3: remove (no backend), see B3 |
| SI88 | features-general > Select: Agent | Picks a value for "Agent"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI89 | features-general > Toggle: restore windows tabs and panes on startup | Switches "restore windows tabs and panes on startup" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI90 | features-general > Toggle: show sticky command header | Switches "show sticky command header" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI91 | features-general > Toggle: show tooltip on click on links | Switches "show tooltip on click on links" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI92 | features-general > Toggle: show warning before quitting logging out | Switches "show warning before quitting logging out" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI93 | features-general > Toggle: quit when all windows are closed | Switches "quit when all windows are closed" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI94 | features-general > Toggle: start spiral at login requires macos 13 | Switches "start spiral at login requires macos 13" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI95 | features-general > Toggle: show changelog toast after updates | Switches "show changelog toast after updates" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI96 | features-general > Link: Make Spiral the default terminal | Opens "Make Spiral the default terminal" | none | none | fake | S3: wire to settings.json, else remove |
| SI97 | features-general > Select: Default | Picks a value for "Default"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI98 | features-general > Select: Previous session's directory | Picks a value for "Previous session's directory"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI99 | features-general > Toggle: enable reopening of closed sessions | Switches "enable reopening of closed sessions" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI100 | features-general > Toggle: confirm before closing shared session | Switches "confirm before closing shared session" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI101 | features-general > Toggle: left option key is meta | Switches "left option key is meta" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI102 | features-notifications > Toggle: show help block in new sessions | Switches "show help block in new sessions" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI103 | features-notifications > Toggle: double click smart selection | Switches "double click smart selection" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI104 | features-notifications > Toggle: copy on select | Switches "copy on select" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI105 | features-notifications > Select: Deny | Picks a value for "Deny"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI106 | features-notifications > Select: After current tab | Picks a value for "After current tab"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI107 | features-notifications > Toggle: receive desktop notifications from spiral | Switches "receive desktop notifications from spiral" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI108 | features-notifications > Toggle: show in app agent notifications | Switches "show in app agent notifications" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI109 | features-notifications > Toggle: show global workflows in command search ctrl r | Switches "show global workflows in command search ctrl r" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI110 | features-terminal-input > Toggle: error underlining for commands | Switches "error underlining for commands" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI111 | features-terminal-input > Toggle: syntax highlighting for commands | Switches "syntax highlighting for commands" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI112 | features-terminal-input > Toggle: spiral completions | Switches "spiral completions" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI113 | features-terminal-input > Toggle: open completions menu as you type | Switches "open completions menu as you type" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI114 | features-terminal-input > Toggle: native shell completions | Switches "native shell completions" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI115 | features-terminal-input > Toggle: suggest corrected commands | Switches "suggest corrected commands" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI116 | features-terminal-input > Toggle: expand aliases as you type | Switches "expand aliases as you type" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI117 | features-terminal-input > Toggle: middle click to paste | Switches "middle click to paste" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI118 | features-terminal-input > Select: Open the context menu | Picks a value for "Open the context menu"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI119 | features-terminal-input > Toggle: show autosuggestion keybinding hint | Switches "show autosuggestion keybinding hint" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI120 | features-terminal-input > Toggle: show autosuggestion ignore button | Switches "show autosuggestion ignore button" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI121 | features-terminal-input > Toggle: enable context menu in terminal mode | Switches "enable context menu in terminal mode" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI122 | features-terminal-input > Toggle: enable slash commands in terminal mode | Switches "enable slash commands in terminal mode" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI123 | features-terminal-input > Toggle: outline codebase symbols for context menu | Switches "outline codebase symbols for context menu" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI124 | features-terminal-input > Toggle: show terminal input message line | Switches "show terminal input message line" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI125 | features-terminal-input > Select: Open completions menu | Picks a value for "Open completions menu"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI126 | features-terminal-input > Toggle: preserve input focus on block selection | Switches "preserve input focus on block selection" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI127 | features-terminal-input > Toggle: enable mouse reporting | Switches "enable mouse reporting" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI128 | features-terminal-input > Toggle: enable scroll reporting | Switches "enable scroll reporting" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI129 | features-terminal-input > Toggle: enable focus reporting | Switches "enable focus reporting" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI130 | features-terminal-input > Toggle: use audible bell | Switches "use audible bell" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI131 | knowledge > Toggle: rules | Switches "rules" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI132 | knowledge > Toggle: suggested rules | Switches "suggested rules" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI133 | knowledge > Toggle: spiral drive as agent context | Switches "spiral drive as agent context" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI134 | mcp-servers > Input: ⌕ Search MCP Servers | Takes text for "⌕ Search MCP Servers", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI135 | mcp-servers > Toggle: auto spawn servers from third party agents | Switches "auto spawn servers from third party agents" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI136 | privacy > Toggle: secret redaction | Switches "secret redaction" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI137 | privacy > Toggle: help improve spiral | Switches "help improve spiral" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI138 | privacy > Toggle: send crash reports | Switches "send crash reports" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI139 | privacy > Toggle: store ai conversations in the cloud | Switches "store ai conversations in the cloud" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI140 | privacy > Link: View network logging | Opens "View network logging" | none | none | fake | S3: wire to settings.json, else remove |
| SI141 | privacy > Link: Visit the data management page | Opens "Visit the data management page" | none | none | fake | S3: wire to settings.json, else remove |
| SI142 | privacy > Link: Read Spiral's privacy policy | Opens "Read Spiral's privacy policy" | none | none | fake | S3: wire to settings.json, else remove |
| SI143 | profiles > Button: + Add Profile | Runs "+ Add Profile" and shows the result or the error | none | none | fake | S3: wire to settings.json, else remove |
| SI144 | profiles > Button: ✎ Edit | Runs "✎ Edit" and shows the result or the error | none | none | fake | S3: wire to settings.json, else remove |
| SI145 | referrals > Input: https://app.spiral.dev/referral/XXXXXX | Takes text for "https://app.spiral.dev/referral/XXXXXX", validates and keeps it | none | none | fake | S3: remove (no backend), see B3 |
| SI146 | referrals > Button: Copy link | Runs "Copy link" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI147 | referrals > Input: Email | Takes text for "Email", validates and keeps it | form only, nothing sends (PR 4961) | PR 4961 | missing | B2 |
| SI148 | referrals > Button: Send | Runs "Send" and shows the result or the error | form only, nothing sends (PR 4961) | PR 4961 | missing | B2 |
| SI149 | shell-integration > Input: command (supports regex) | Takes text for "command (supports regex)", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI150 | shell-integration > Input: command (supports regex) | Takes text for "command (supports regex)", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI151 | shell-integration > Toggle: spiralify ssh sessions | Switches "spiralify ssh sessions" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI152 | shell-integration > Select: Always ask | Picks a value for "Always ask"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI153 | shell-integration > Toggle: reuse existing ssh controlmaster | Switches "reuse existing ssh controlmaster" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI154 | spiral-agent-attribution > Toggle: enable agent attribution | Switches "enable agent attribution" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI155 | spiral-agent-attribution > Toggle: show spiral agent changelog in new conversation view | Switches "show spiral agent changelog in new conversation view" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI156 | spiral-agent-attribution > Toggle: show use agent footer | Switches "show use agent footer" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI157 | spiral-agent-attribution > Toggle: show conversation history in tools panel | Switches "show conversation history in tools panel" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI158 | spiral-agent-attribution > Select: Show & collapse | Picks a value for "Show & collapse"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI159 | spiral-agent-attribution > Select: Always collapse | Picks a value for "Always collapse"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI160 | spiral-agent-attribution > Select: New Tab | Picks a value for "New Tab"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI161 | spiral-agent-attribution > Toggle: computer use in cloud agents | Switches "computer use in cloud agents" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI162 | spiral-agent-inference > Toggle: cloud handoff | Switches "cloud handoff" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI163 | spiral-agent-inference > Toggle: auto handoff before sleep | Switches "auto handoff before sleep" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI164 | spiral-agent-inference > Toggle: use to trigger handoff | Switches "use to trigger handoff" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI165 | spiral-agent-inference > Input: sk- … | Takes text for "sk- …", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI166 | spiral-agent-inference > Input: sk-ant- … | Takes text for "sk-ant- …", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI167 | spiral-agent-inference > Input: AIzaSy … | Takes text for "AIzaSy …", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |
| SI168 | spiral-agent-inference > Button: Continue with Grok | Runs "Continue with Grok" and shows the result or the error | none | none | fake | S3: wire to settings.json, else remove |
| SI169 | spiral-agent-inference > Button: Continue with ChatGPT | Runs "Continue with ChatGPT" and shows the result or the error | none | none | fake | S3: wire to settings.json, else remove |
| SI170 | spiral-agent-inference > Toggle: spiral credit fallback | Switches "spiral credit fallback" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI171 | spiral-agent-inference > Button: + Add router | Runs "+ Add router" and shows the result or the error | none | none | fake | S3: wire to settings.json, else remove |
| SI172 | spiral-agent > Toggle: next command | Switches "next command" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI173 | spiral-agent > Toggle: prompt suggestions | Switches "prompt suggestions" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI174 | spiral-agent > Toggle: suggested code banners | Switches "suggested code banners" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI175 | spiral-agent > Toggle: shared block title generation | Switches "shared block title generation" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI176 | spiral-agent > Toggle: commit pull request generation | Switches "commit pull request generation" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI177 | spiral-agent > Toggle: autodetect agent prompts in terminal input | Switches "autodetect agent prompts in terminal input" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI178 | spiral-agent > Toggle: autodetect terminal commands in agent input | Switches "autodetect terminal commands in agent input" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI179 | spiral-agent > Toggle: show input hint text | Switches "show input hint text" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI180 | spiral-agent > Toggle: enable trigger for ai command search | Switches "enable trigger for ai command search" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI181 | spiral-agent > Toggle: show agent tips | Switches "show agent tips" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI182 | spiral-agent > Toggle: include agent executed commands in history | Switches "include agent executed commands in history" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI183 | spiral-agent > Toggle: allow auto approve to bypass command denylist | Switches "allow auto approve to bypass command denylist" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI184 | spiral-agent > Select: Interrupt response | Picks a value for "Interrupt response"; the app uses it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI185 | spiral-drive > Toggle: spiral drive | Switches "spiral drive" and the app obeys it after restart | none | none | fake | S3: remove (no backend), see B3 |
| SI186 | teams > Link: Upgrade to Build Open admin panel | Opens "Upgrade to Build Open admin panel" | none | none | fake | S3: remove (no backend), see B3 |
| SI187 | teams > Input: Enter email addresses | Takes text for "Enter email addresses", validates and keeps it | none | none | fake | S3: remove (no backend), see B3 |
| SI188 | teams > Button: Send | Runs "Send" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI189 | teams > Link: Upgrade to Business | Opens "Upgrade to Business" | none | none | fake | S3: remove (no backend), see B3 |
| SI190 | teams > Button: Delete team | Runs "Delete team" and shows the result or the error | none | none | fake | S3: remove (no backend), see B3 |
| SI191 | third-party-cli-agents > Toggle: show coding agent toolbar | Switches "show coding agent toolbar" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI192 | third-party-cli-agents > Toggle: auto show hide rich input based on agent status | Switches "auto show hide rich input based on agent status" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI193 | third-party-cli-agents > Toggle: auto open rich input when a coding agent session starts | Switches "auto open rich input when a coding agent session starts" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI194 | third-party-cli-agents > Toggle: auto dismiss rich input after prompt submission | Switches "auto dismiss rich input after prompt submission" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI195 | third-party-cli-agents > Toggle: submit rich input with ctrl enter | Switches "submit rich input with ctrl enter" and the app obeys it after restart | none | none | fake | S3: wire to settings.json, else remove |
| SI196 | third-party-cli-agents > Input: command (supports regex) | Takes text for "command (supports regex)", validates and keeps it | none | none | fake | S3: wire to settings.json, else remove |

## D. Main window controls

| ID | Item | Expected behaviour | State and persistence | Test | Status | Plan |
|---|---|---|---|---|---|---|
| W1 | Title bar > search box | Searches sessions, agents, files | work items only | spiral-gpui | unverified | S2 |
| W2 | Title bar > stream state | Says whether the agent stream is live | issue agent store | spiral-gpui | unverified | S4, B4 |
| W3 | Title bar > diff counter | Opens the changes sidebar | git, read only | none | fake | S2 |
| W4 | Title bar > logo menu (every line) | Each line acts | menus | shell | unverified | S0 |
| W5 | Logo menu > Log out | Ends a session or is absent | none | shell | fake | S0: remove |
| W6 | Window > back and forward (mouse, keys, Backspace) | Returns to the previous screen | none | none | missing | S0 |
| W7 | Every control > tooltip | Says what it does | none | none | missing | every slice |
| W8 | Every control > keyboard path and focus ring | Reachable without a mouse | none | partial | missing | every slice |
| W9 | First run | Empty product, no project inferred from disk | desk::daemon_dir() | none | fake | S0 |
| W10 | Sidebar > add project (+) | Picks a folder and adds it | project list on disk | none | fake | S0 |
| W11 | Sidebar > search projects | Filters projects | memory | spiral-gpui | unverified | S2 |
| W12 | Sidebar > project row, fold | Opens the project | folder read | spiral-gpui | unverified | S2 |
| W13 | Sidebar > session row | Reopens that session | memory only; lost on restart | PR 4960 | missing | S2: persist |
| W14 | Sidebar > New session | Starts a blank session, keeps the old | memory only; lost on restart | PR 4960 | missing | PR 4960, then persist |
| W15 | Sidebar > Agents | Lists the project agents | none | none | unverified | S2 |
| W16 | Sidebar > Skills | Skills page, visual editor, import from .claude and .opencode | none | none | fake | S3 |
| W17 | Sidebar > Factory | Opens the factory, empty for a new project | spiral.factory.yaml | spiral-gpui | unverified | S1 |
| W18 | Sidebar > Shared agents | Page: agents by project, add and remove | none | none | fake | S3 |
| W19 | Sidebar > Shared skills | Page: skills by project, add and remove | none | none | fake | S3 |
| W20 | Sidebar > Factory templates | Opens templates; using one is visible | template files | spiral-gpui | missing | S1: reproduce |
| W21 | Conversation > prompt line, send | Sends to the agent, reply streams | memory only | spiral-gpui | unverified | S2: persist |
| W22 | Conversation > stop reply | Stops the agent | process | spiral-gpui | unverified | S2 |
| W23 | Conversation > ESC for terminal | Opens the terminal | none | spiral-gpui | unverified | S2 |
| W24 | Conversation > close notice | Dismisses it | memory | none | unverified | S2 |
| W25 | Conversation > Latest updates, View changelog | Shows real release notes or is absent | browser | none | unverified | S2 |
| W26 | Conversation > Out of credits, Buy, Add credits | Real balance or absent | none | none | fake | S2: remove |
| W27 | Prompt bar > agent button | Opens a picker of agents | ~/.spiral agents | none | fake | S2 |
| W28 | Prompt bar > thinking chip | Picks the effort | memory | spiral-gpui | unverified | S2 |
| W29 | Prompt bar > folder chip | Picks the folder | none | none | fake | S2 |
| W30 | Prompt bar > branch chip | Lists and switches branches | git | none | fake | S2 |
| W31 | Prompt bar > changes chip | Opens the changes sidebar with diffs | git, read only | none | fake | S2 |
| W32 | Terminal > command line, run, stop | Runs in the project folder | process | spiral-gpui | unverified | S2 |
| W33 | Terminal > history after restart | Kept | none | none | missing | S2, issue 3955 |
| W34 | Terminal > blocks select and copy | Selects and copies | memory | spiral-gpui | unverified | S2 |
| W35 | Command palette (cmd-p), every entry | Each entry acts | memory | spiral-gpui | unverified | S0 |
| W36 | Fleet > counters and agent rows | Show real counts; row opens the item; page explains itself | issue agent store | spiral-gpui | unverified | S4 |
| W37 | Fleet > work item list, back | Select, open, go back | memory | spiral-gpui | unverified | S4 |
| W38 | Inspector > close | Closes the panel | memory | spiral-gpui | unverified | S4 |
| W39 | Inspector > Open conversation | Shows the run log, or says why none | agent logs | spiral-gpui | unverified | S4 |
| W40 | Inspector > View diff | Shows the diff, or says why none | GitHub | spiral-gpui | unverified | S4 |
| W41 | Inspector > Open on GitHub | Opens the page | browser | spiral-gpui | unverified | S4 |
| W42 | Inspector > assign, Run next | Queues or runs, or says why not | issue agent | spiral-core desk | blocked | S4, B4 |
| W43 | Inspector > stop run | Stops the run | issue agent | spiral-core desk | blocked | S4, B4 |
| W44 | Factory > palette click and drag | Block lands where dropped | draft | spiral-gpui | fake | S1 |
| W45 | Factory > move a block freely | Position follows the pointer and is saved | none | none | missing | S1 |
| W46 | Factory > connections and port wiring | Draw, follow, delete wires | order only | none | missing | S1 |
| W47 | Factory > pan (middle button, space) and zoom | Moves the view | none | none | missing | S1 |
| W48 | Factory > double click a block | Opens its settings (Slack: channel) | none | none | missing | S1 |
| W49 | Factory > select, delete, undo, redo | Edits the line | draft | spiral-gpui | unverified | S1 |
| W50 | Factory > Shared template / Own line | Visibly switches the source | spiral.factory.yaml | spiral-gpui | unverified | S1 |
| W51 | Factory > Event, Polling, Schedule chips | Set the trigger | none | none | fake | S1 |
| W52 | Factory > Save blueprint | Writes the file and says so clearly | spiral.factory.yaml | spiral-gpui | unverified | S1 |
| W53 | Factory > Done when list | Real evidence per line | run evidence | none | unverified | S1 |
| W54 | YAML > edit, caret, live sync with canvas | Both views stay one | draft | spiral-gpui | unverified | S1 |
| W55 | YAML > resize panel | Drag to any width, kept | none | none | missing | S1 |
| W56 | YAML > facts panel, Save blueprint | Real facts; saves | spiral.factory.yaml | spiral-gpui | unverified | S1 |
| W57 | Templates > Use in project | Line appears on the canvas | template files | spiral-gpui | unverified | S1 |
| W58 | Templates > Save as template | Keeps your own template | ~/.spiral | spiral-gpui | unverified | S1 |
| W59 | Project tabs: Sessions, Agents, Skills, Factory, Dashboard | Switches the view | none | none | missing | S4 |
| W60 | Dashboard > charts and date filter | Real numbers or empty state | none | none | missing | S4 |


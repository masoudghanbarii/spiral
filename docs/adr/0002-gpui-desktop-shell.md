# ADR-0002: The desktop shell moves from egui to GPUI

- **Status:** Accepted (owner approval, 2026-12-22).
- **Supersedes:** ADR-0001 D15 (Spiral is a desktop app, built with egui).
- **Amends:** ADR-0001 D2 (crate list) and D13 (dependency policy).
- **Drives:** SPR-2583, SPR-2584 (spike), SPR-2585 (rules), and the Phase 1–4 tickets.

## 1. Context

ADR-0001 D15 chose `eframe`/`egui` for three reasons: builders could test it through
`egui_kittest`, it is well known to models, and it keeps one language and one build.
D15 also named its own limit: "egui's text rendering and visual polish are below a custom
GPU UI such as Warp's. If that becomes the limiting factor, the framework can be replaced
inside `spiral-app` alone."

That limit is now the constraint. The product target is the Warp-parity spec in the Kite
file **“Spiral — Warp parity desktop UI”**, exported to `docs/design/kite/` (42 frames).
The spec depends on things egui does not give directly: 1px hairline borders at exact
densities, selected-row gold washes with a gold left edge, focus rings, custom mono
metrics, and a headless visual gate with a tight pixel diff.

What changed since D15:

- `gpui = "0.3.0"` is published on crates.io (Apache-2.0) and builds on stable Rust;
  the workspace toolchain is 1.100.1.
- `gpui/test-support` ships `HeadlessAppContext`, and Zed's `gpui_visual_tests` renders
  scenes to PNG headlessly (Metal on macOS), so the visual gate does not need a window
  server or a human watching a screen.
- The design spec is complete and versioned in git, so "implement exactly as drawn" is a
  mechanical instruction rather than a judgement call.

## 2. Decision

1. **The desktop shell is built with `gpui`, pinned exactly `=0.3.0`.** No floating
   version, no git dependency.
2. **A new crate, `spiral-gpui`, is the shell and the only crate that depends on the GPUI
   stack.** It is the successor to `spiral-app`, not an addition to it.
3. **`spiral-app` (egui) stays only as a transitional shell during the strangler
   migration.** It receives no new screens. It is deleted in Phase 4 once egui parity is
   proven and the owner flips the release bundle.
4. **`spiral-core` stays UI-agnostic.** The D15 platform rules survive unchanged and are
   restated here as binding:
   - `AppState`, `Msg`, `update(state, msg) -> effects`, and the view models live in
     `spiral-core::app`. `spiral-gpui` paints view models and turns input into messages.
     It contains no filtering, sorting, grouping or decision logic.
   - The UI thread never blocks; effects report back as messages.
   - The app is read-only on the trace store; only the engine writes spans.
   - Human actions go through GitHub and return as human-sourced events (D3).
   - The engine runs with the window closed.
5. **The screens are the Tier 1 frames in `docs/design/kite/README.md`**, in the order
   the Jira phases set. The D15 screen list is withdrawn.
6. **The shell's focus order is Fleet → Work items → Inspector.** Each zone is a real
   GPUI focus handle with a tab stop, click-to-focus, and Cmd+1/2/3 shortcuts. The
   focused zone shows the 3px gold ring at 25% alpha as an overlay, so focus never
   shifts layout. The Inspector zone exists only while an item is selected.

7. **Cmd+P opens a command palette; Esc closes it.** The palette is an overlay with
   one query row and a filtered command list. Only commands the shell can perform are
   listed (focus Fleet/Work items/Inspector and close); the shortcut skeleton lives in
   the same key handler as Cmd+1/2/3 and the tab stops, and grows with the screens.

8. **Window-chrome colour is the one non-semantic palette exception.** The title bar's
   three traffic lights use `chromeClose`, `chromeMinimize` and `chromeZoom`, tokenised
   from the frame literals. They are macOS window controls, appear only in that bar, and
   never encode work state. `success`/`warning`/`error`/`info` stay muted and are used
   with a glyph and label everywhere else.

## 3. Amendments to ADR-0001

### D2 — crate list

Add `spiral-gpui/` as the desktop shell. `spiral-app/` is marked *transitional
(egui, delete in Phase 4)*. The rule "the only crate that depends on the UI stack" now
means: `spiral-gpui` depends on the GPUI stack; `spiral-app` depends on the egui stack;
no other crate depends on either.

**Workspace split during coexistence.** `spiral-gpui` is its **own Cargo workspace**
until the Phase 4 flip, with a path dependency on `spiral-core`; it
joins `rust/Cargo.toml` when `spiral-app` is deleted. Reason: egui 0.38 (via epaint)
requires `unicode-properties ^0.1.5`, while `gpui_platform 0.3.0` pulls
`gpui_platform_web` (a wasm-target dependency) which pins `=0.1.3`. Cargo resolves all
targets into one lockfile, so the two exact pins cannot coexist in one workspace even on
macOS. CI runs the GPUI checks as a second cargo invocation.

### D13 — dependency policy

| Crates | Allowed direct third-party dependencies |
|---|---|
| `spiral-gpui` | `gpui = "=0.3.0"`, `gpui_platform = "=0.3.0"`, `gpui-component = "=1.1.0"` (wrapped behind our kit; screens never import it; gpui/gpui_platform features `test-support` and `font-kit` are enabled for the headless snapshot), `image = "=0.25.10"` (snapshot tooling only), `spiral-store` (read-only trace ingest, SPR-2595), `serde`, `serde_json`, `toml` |
| `spiral-app` (transitional) | `serde`, `serde_json`, `toml`, `eframe = "=0.38.0"`, `egui = "=0.38.0"`, dev-only `egui_kittest = "=0.38.0"` |
| `spiral-core`, `spiral-store`, `spiral-exec`, `spiral-cli` | unchanged: `serde`, `serde_json`, `toml` |

`gpui`'s transitive graph is larger than egui's. The controls are: one exact pin, one
containing crate, and the rule that no other crate may depend on `gpui` or on a crate
that only exists to support UI. Any further direct dependency in `spiral-gpui` needs an
amendment to this ADR.

The supply-chain consequence is accepted deliberately: build time and dependency surface
grow in the UI crate only, and the engine crates stay small and fast.

## 4. Build prerequisites

- **Full Xcode is required on macOS.** GPUI's Apple backend compiles its Metal shaders in
  a build script (`gpui_platform_apple`); Command Line Tools alone fail with
  `xcrun: error: unable to find utility "metal"`. Every builder machine and CI runner
  needs full Xcode (or its Metal Toolchain component) selected via `xcode-select`.
- The workspace split above is reverted at the Phase 4 flip.

## 5. Testing and the visual gate

- Unit and headless behaviour tests use `gpui/test-support` (`HeadlessAppContext`).
- CI renders the component gallery and each Tier 1 frame's implementation to PNG at
  1440×900 and diffs it against the baseline. **A snapshot may differ by at most 0.5%.**
  The gallery baseline is a human gate; the owner is the final visual approver.
- Every screen PR attaches the Kite `layer_render` of the named frame, the app screenshot
  at 1440×900, and the diff.

## 6. Consequences

- **Positive:** frame-exact implementation is possible; the visual gate is headless and
  enforceable; the spec, the kit and the gallery make deviations visible.
- **Negative:** a larger dependency graph and a slower first build in `spiral-gpui`; full Xcode with the Metal toolchain becomes a build prerequisite for the app crate and CI;
  macOS/Metal is the primary path; the egui shell must be maintained (no new screens)
  until the Phase 4 flip; builders need the snapshot harness before Phase 1 can merge.
- **Neutral:** GPUI is Apache-2.0 and compatible with the existing AGPL product / MIT
  crates split.

## 7. Alternatives considered

- **Stay on egui.** Rejected: D15's own fidelity limit is the product requirement, and
  the spec's hairline/selection/focus anatomy is drawn against GPU text metrics.
- **A webview or web UI.** Rejected: D15 rules out a web stack; it would also abandon the
  single-language build.
- **A custom renderer.** Rejected: cost and maintenance far exceed adopting GPUI.
- **A git pin to Zed's gpui.** Rejected: no versioned contract, and the dependency policy
  requires exact published versions.

## 8. Open questions

- The first `gpui` build must be measured on the owner's machine; if build time is
  unacceptable, a separate build target or cached artifact can be introduced without
  changing this decision.
- Linux support (wgpu) is not a gate for the macOS-first release and is untested here.

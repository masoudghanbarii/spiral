title: [ADR-0001 A1] Desktop app shell: spiral-app crate, pure app state in core, headless UI tests

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D2, D13 and D15 first. They are the contract.

Spiral is a desktop app. This issue creates the app crate, the window with its three regions, and the pattern every later screen follows: all state and logic live in `spiral-core`, and the UI crate only paints and forwards input.

## Preconditions

- `spiral-core` has the `state` module with `fold`, and `spiral-store` has `TraceStore` ([F4] is merged).

If this is not met, post one summary saying "blocked on [F4]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `app`), pure

- `AppState { items, filter, selected, health, now }` where `items` is a list of `ItemView`, and `health` is `ReactorHealth { last_ingest_ts, stream }`.
- `Msg` enum: `ItemsLoaded(Vec<ItemView>)`, `HealthLoaded(ReactorHealth)`, `Select(ItemRef)`, `ClearSelection`, `Tick(now)`.
- `Effect` enum: `LoadItems`, `LoadHealth`.
- `update(&mut AppState, Msg) -> Vec<Effect>`. `Tick` returns `LoadItems` and `LoadHealth` when at least 2 seconds passed since the last load.
- `glyph(state: ItemState) -> &'static str` using the house glyphs: `●` running (`Building`, `Verifying`), `○` waiting (`Seen`, `Queued`), `✓` done (`Merged`, `Released`, `Live`, `Closed`, `Answered`), `⚡` needs attention (`Failed`, `Parked`, `RolledBack`).

### New crate `rust/crates/spiral-app`

- Depends on `spiral-core`, `spiral-store`, `spiral-exec`, and on `eframe` and `egui`. `egui_kittest` is a dev-dependency. All three UI crates are pinned to one exact version with `=`.
- Binary `spiral-app`. Window title `Spiral`. Dark theme.
- Layout: a left sidebar (placeholder heading "Fleet"), a central panel (placeholder heading "Work items" with the item count), a right inspector (placeholder heading "Inspector", shown only when an item is selected), and a top bar that shows stream health and the time of the last ingest.
- The app holds one `AppState`. Each frame it sends `Tick`, applies messages, and runs effects on a background thread that reads the trace store through `spiral-store`. Results come back over a channel as messages. The UI thread never blocks on I/O.
- When the trace store does not exist, the central panel shows "No traces yet. Run `spiral ingest`." and nothing fails.
- The app never writes to the trace store (ADR D15).

### Tests

- Unit tests for `update` and `glyph` in `spiral-core`.
- UI tests in `spiral-app` with `egui_kittest`: build the UI from a given `AppState` and query it by label. They need no GPU and no window.

## Acceptance criteria

- [ ] `rust/crates/spiral-app` is a workspace member, and no other crate depends on `eframe`, `egui` or `egui_kittest`.
- [ ] `spiral-core` gains no dependency and `tests/purity.rs` passes.
- [ ] `update` handles every `Msg` variant with a unit test, and `Tick` emits load effects only after 2 seconds.
- [ ] `glyph` maps every `ItemState` variant, with a test that fails when a new variant is unmapped.
- [ ] A UI test renders an empty state and finds the "No traces yet" text.
- [ ] A UI test renders three items and finds the count in the central panel.
- [ ] A UI test shows the inspector only when an item is selected.
- [ ] The UI crate contains no call into `TraceStore` write methods.
- [ ] The README has a short "Desktop app" section with the build and run commands.

## Out of scope

- Real content in the sidebar, list and inspector (that is [A2] and [A3]).
- Packaging as a macOS application bundle (that is [A7]).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

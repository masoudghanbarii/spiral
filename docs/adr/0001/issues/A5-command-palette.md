title: [ADR-0001 A5] Desktop app: command palette and human actions through GitHub

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D3 and D15 first. They are the contract.

Human input is optional and never blocks the factory. When the owner does want to steer, the app makes it one keystroke away. Every action goes to GitHub and returns through the normal event stream. The app never writes to the trace store.

## Preconditions

- The app shows the item detail ([A3] is merged).
- `spiral-exec` `GitHub` has `comment`, `add_label` and `remove_label`. If one is missing, add it to the trait, to `GhCli` and to `FakeGitHub` in this issue.

If the first is not met, post one summary saying "blocked on [A3]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `app`), pure

- `Command { id, title, needs_item, needs_text }` and `commands() -> Vec<Command>` with:
  - `steer`: comment on the selected issue (needs text),
  - `hold`: add the label `hold` to the selected issue,
  - `release_hold`: remove the label `hold`,
  - `retrigger`: add and then remove the label `agent-run` on the selected issue,
  - `open_github`: open the selected issue in the browser,
  - `filter_attention`, `filter_running`, `clear_filters`,
  - `refresh`.
- `palette_matches(commands, query, has_selection) -> Vec<&Command>`: case-insensitive subsequence match on the title, commands that need an item hidden when nothing is selected, best match first (earlier and more contiguous matches rank higher).
- `PaletteState { open, query, cursor, pending_text }`, messages `OpenPalette`, `ClosePalette`, `PaletteQuery(String)`, `PaletteMove(i32)`, `PaletteRun`, `SubmitText(String)`, `ActionFinished(Result<String, String>)`, and effects `Comment { item, body }`, `AddLabel { item, label }`, `RemoveLabel { item, label }`, `OpenUrl(String)`.
- `steer` with empty text produces no effect.
- `AppState` gains `toast: Option<Toast>`, set from `ActionFinished` and cleared after 5 seconds by `Tick`.

### In `spiral-app`

- Cmd+K (Ctrl+K on other platforms) opens the palette as an overlay. Typing filters, the arrow keys move, Enter runs, Escape closes.
- `steer` opens a text field. Cmd+Enter submits it.
- Effects run on the background thread through `spiral-exec`. The result appears as a toast.
- A comment posted by `steer` is sent as written, with no marker, so the daemon treats it as human input.

## Acceptance criteria

- [ ] `palette_matches` is pure, with tests for subsequence matching, ranking, and hiding item commands when nothing is selected.
- [ ] `update` tests cover opening, querying, moving, running and closing the palette.
- [ ] `steer` with text emits exactly one `Comment` effect with that text, and with empty text emits none.
- [ ] `retrigger` emits `AddLabel` then `RemoveLabel` for `agent-run`, in that order.
- [ ] `hold` and `release_hold` emit the matching label effect for `hold`.
- [ ] A UI test opens the palette, types `hold`, and finds the hold command first.
- [ ] A UI test with `FakeGitHub` runs `steer` and asserts one recorded comment.
- [ ] A failed action shows a toast with the error text, and the app keeps working.
- [ ] `spiral-app` contains no call into `TraceStore` write methods.

## Out of scope

- Making the daemon honour the `hold` label. Until it does, `hold` only marks the issue.
- Editing `factory/factory.toml` from the app.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

# AGENTS.md — Spiral UI implementation rules

These rules bind every implementation agent and human working on the Spiral desktop UI
(`rust/crates/spiral-gpui`). They implement SPR-2585 and the decision in
`docs/adr/0002-gpui-desktop-shell.md`.

## Source of truth

- The design spec is `docs/design/kite/` — exported from the Kite file
  “Spiral — Warp parity desktop UI”. Read `docs/design/kite/README.md` for the frame index
  and tiers, and `docs/design/kite/tokens/tokens.md` for tokens.
- Kite is the editable master. **Never edit the exported files by hand.** A frame change is
  re-exported in its own PR.
- If the spec and a ticket directly contradict each other, record the evidence on the Kite
  frame and the Jira ticket and work the next ticket; do not improvise a screen.

## Implement exactly what is drawn

- Implement the **named Kite frame exactly**. The PR must quote the frame name and its
  Kite node id from `manifest.json`.
- **Tier 1 only.** Tier 1 frames are build spec. Tier 2 is implemented only when its
  ticket says so. Tier 3 (billing, referrals, teams, cloud, Drive) is reference anatomy
  and never backlog.
- **Tokens only.** Use generated token constants. A raw hex color outside the theme
  module fails CI. Do not introduce a new color, radius, space or control height.
- **Kit only.** Compose screens from the component kit (`Panel`, `TabCard`, `WorkItemRow`,
  `StateBadge`, `Button`, `Toggle`, `SettingsRow`, `ComposerChip`). If a component is
  missing, add it to the kit **and** the gallery in the same PR.
- **Gold means moving.** At most one primary action, selection, focus or live element per
  view. Nothing decorative.
- **Status is glyph + label**, never color alone.

## Deviations

Choose the option closest to the frame and tokens, document it in the PR body under
**Decisions**, and keep moving. A direct contradiction between a frame, its ticket and
the tokens stops that ticket: record the evidence on the Kite frame and the Jira ticket,
then work the next ticket. "The framework made it hard" is not a decision — state what
GPUI cannot match and why.

## PR discipline

- **One screen per PR.** Kit and gallery changes travel with the screen that needs them.
- Include: the Kite frame name and node id, the Kite `layer_render`, the app screenshot at
  1440×900, and the snapshot diff.
- CI must be green: `fmt`, `clippy -D warnings`, token validator, hex audit, snapshot diff
  ≤ 0.5%, tests.
- An independent reviewer pass is required before merge.
- Human gates: **gallery snapshot baseline approval (SPR-2590)** and **the final egui
  flip (SPR-2610)**. Everything else proceeds unattended and reports per phase.

## Build prerequisites

- **Full Xcode with the Metal toolchain.** GPUI's Apple backend compiles Metal shaders in
  a build script; Command Line Tools alone fail with `unable to find utility "metal"`.
- **The crate is its own workspace during coexistence.** Run cargo from
  `rust/crates/spiral-gpui`; it joins `rust/Cargo.toml` at the Phase 4 egui flip
  (see ADR-0002: egui and GPUI pin incompatible `unicode-properties` versions).

## Crate layout (`rust/crates/spiral-gpui`)

The kit, screens and gallery arrive with SPR-2589/SPR-2590. Until then the shell keeps
its single `main.rs`; do not create empty modules ahead of the tickets that fill them.

```
src/
  main.rs        app entry; window creation
  theme.rs       token constants generated from design/tokens.json; the only raw hex
  kit/           components (see above); each has a gallery entry
  screens/       one module per Tier 1 frame, named after the frame
  gallery.rs     the component gallery, rendered by the snapshot gate
```

State, messages and view models stay in `spiral-core::app`. The UI crate paints view
models and turns input into messages; it contains no filtering, sorting, grouping or
decision logic.

## Pull requests: ready means merge

- Open every pull request as a draft (`gh pr create --draft`), and keep it a draft while you
  work or wait for review.
- When the work is finished and any required review has passed, run `gh pr ready <n>`. That is
  the go-ahead to merge, so never do it earlier.
- Do not merge it, rebase it or wait for CI yourself. The owner's `merge-keeper` service
  squash-merges a ready pull request once its required checks are green and it is up to date
  with `master`. It updates branches that fall behind, one at a time.
- To push more work to a ready pull request, first run `gh pr ready <n> --undo`, then
  `git pull`: the keeper may have merged `master` into your branch.
- A red check or a merge conflict is still yours to fix.
- One pull request per issue: ready ones that close the same issue are held until only one is
  left ready. The label `do-not-merge` holds any pull request.
- Do not poll GitHub in a loop: all agents share one hourly API limit.

## Releasing

- After your pull request is merged, ship it: `scripts/release.sh preview`. Ship as often as
  you like. If it says the commit is already out, that preview is your release.
- `release.yml` builds the preview and installs it on the owner's machine. It is live when
  `git merge-base --is-ancestor <your merge commit> deployed` holds after
  `git fetch -f origin tag deployed`; a newer preview may have carried it,
  and then the release run of yours is cancelled. That is not a failure.
- **Never publish a stable release** (`vX.Y.Z`): no `scripts/release.sh stable`, no
  `gh release create`. Users get one a week, from `stable.yml`. An issue does not wait for
  it: a live preview is shipped.

## Definition of done

The named frame is implemented with kit components and tokens, its snapshot is within
tolerance of the gallery baseline, CI is green, the reviewer has passed it, and the PR
has been merged. A ticket moves to Done only after merge.

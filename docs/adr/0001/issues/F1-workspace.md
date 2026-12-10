title: [ADR-0001 F1] Restructure rust/ into the spiral cargo workspace

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D2, D13 and D14 first. They are the contract.

Issue #7 ported the dashboard to a single crate in `rust/`. Every later factory issue builds on a four-crate workspace with a pure core, so this issue creates that layout without changing behaviour.

## Preconditions

- `rust/Cargo.toml` exists on the default branch (issue #7 is merged).

If this is not met, post one summary saying "blocked on #7" and stop. Do no partial work.

## Scope

1. Turn `rust/` into a cargo workspace:
   - `rust/Cargo.toml`: workspace manifest with members `crates/spiral-core`, `crates/spiral-store`, `crates/spiral-exec`, `crates/spiral-cli`.
   - `rust/rust-toolchain.toml`: channel `stable`, components `rustfmt` and `clippy`.
2. Move the existing code:
   - lifecycle logic (pairing, queue snapshot, assignment map, stream health, daemon info) into `spiral-core` as module `lifecycle`,
   - the HTTP server and the page into `spiral-cli` as module `serve`.
3. The binary is named `spiral`. `spiral serve` starts the dashboard and accepts the same flags and environment variables as today. `spiral` with no subcommand prints usage and exits 2.
4. `spiral-store` and `spiral-exec` are created as library crates with a crate-level doc comment that states their role from ADR D2, and one trivial test each.
5. Dependency direction: `spiral-core` depends on no other workspace crate. `spiral-store` depends on `spiral-core`. `spiral-exec` depends on `spiral-core` and `spiral-store`. `spiral-cli` depends on all three.
6. Add `rust/crates/spiral-core/tests/purity.rs`: a test that reads every `.rs` file under `spiral-core/src` and fails when one contains `std::fs`, `std::net`, `std::process`, `SystemTime::now` or `Instant::now`. Any I/O the moved code needs stays in `spiral-cli`.
7. Update the README: layout section and the run command (`spiral serve`).

## Acceptance criteria

- [ ] `rust/Cargo.toml` is a workspace with exactly the four member crates named above.
- [ ] `spiral-core` has no dependency on another workspace crate, and `tests/purity.rs` exists and passes.
- [ ] Every test that existed in `rust/` before this change still exists and passes, with unchanged assertions.
- [ ] The binary is `spiral`, and `spiral serve` accepts the same flags and environment overrides as the previous binary, including the refusal of any bind address other than loopback.
- [ ] `/api/lifecycle` returns the same JSON shape as before.
- [ ] The only third-party crates in any `Cargo.toml` are `serde`, `serde_json` and `toml`.
- [ ] The README describes the workspace layout and the `spiral serve` command.

## Out of scope

- Any new feature or behaviour change.
- Removing or changing the Python implementation.
- Any change under `.github/workflows/`.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

title: [ADR-0001 R1] Release policy and release executor

## Context

Phase 3 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D7 and D10 first. They are the contract.

Releasing is a policy decision made by the factory. This issue adds the pure decision and the action that publishes a release.

## Preconditions

- `spiral-core` `decide` handles verdicts and `factory/prompts/verifier.md` exists ([V3] is merged).

If this is not met, post one summary saying "blocked on [V3]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `release`), pure

- `glob_match(pattern, path) -> bool` supporting `*` (within one path segment) and `**` (any number of segments).
- `next_tag(existing_tags) -> String`: the highest `vMAJOR.MINOR.PATCH` tag with its patch number increased by one. `v0.1.0` when there is none. Tags of any other form are ignored.
- `ReleaseInput { target, views, default_branch_ci, last_rollback_ts, changed_files, soaked_items, existing_tags, now }`, where `default_branch_ci` is `success`, `failure`, `pending` or `unknown`, and `changed_files` maps an item to the files its pull request changed.
- `release_decision(&ReleaseInput, &Factory) -> Ship { tag, items, notes } | Hold { reasons }`. `Ship` requires all of the following. Every unmet condition adds a reason, and all reasons are reported:
  1. the target's `release` is not `none`,
  2. at least one item is `Merged` and `unreleased`,
  3. `default_branch_ci` is `success`,
  4. every unreleased item's latest verdict is `pass` or `skipped`,
  5. there was no rollback within `release.quiet_minutes` before `now`,
  6. every unreleased item whose changed files match one of the target's `soak_paths` is in `soaked_items`.
- `notes` lists the shipped items, one per line, as `- owner/repo#n`.
- Extend `Action` with `PublishRelease { repo, tag, target_sha, notes, items }`, key `release:<repo>:<tag>`, capability `Release`.
- A span with kind `soak_passed` on an item marks it as soaked. No code in this issue produces that span.

### In `spiral-exec`

- Extend `trait GitHub` with `default_branch_ci(repo, branch) -> Result<(String, String), GhError>` (conclusion and SHA), `pr_files(repo, pr) -> Result<Vec<String>, GhError>`, and `create_release(repo, tag, target_sha, notes) -> Result<(), GhError>`.
- The executor handles `PublishRelease`. After success it appends one `release_published` span per item, with source `spiral`.
- Add the optional key `soak_paths` (list of strings, default empty) to `[[target]]` parsing.

### In `spiral-cli`

- `spiral release-check <owner/repo>` prints the decision as JSON and performs no effect.
- `spiral run` evaluates the release decision for every target on each pass and executes `PublishRelease` under the `release` capability mode.

## Acceptance criteria

- [ ] `release_decision` is pure, and each of the six conditions has a test that shows the matching reason in `Hold`.
- [ ] When several conditions are unmet, all of their reasons are returned.
- [ ] `next_tag` returns `v0.1.0` for no tags, `v1.2.4` for `v1.2.3`, picks the highest version by number (not by string order), and ignores other tag forms.
- [ ] `glob_match("nyx-agent/**", "nyx-agent/src/a.rs")` is true, `glob_match("*.md", "docs/a.md")` is false, and `glob_match("docs/*.md", "docs/a.md")` is true.
- [ ] An unreleased item that touches a soak path blocks the release until a `soak_passed` span exists for it.
- [ ] In `shadow` mode the decision is recorded as `action_shadow` and `create_release` is not called.
- [ ] In `on` mode `create_release` is called once per tag, and the items fold to `Released` afterwards.
- [ ] `spiral release-check` never creates a release.
- [ ] No test spawns a process or uses the network.

## Out of scope

- Watching the deployment and rolling back (that is [R2]).
- Producing `soak_passed` spans. That is specific to each target.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

title: [ADR-0001 R3] Escaped-defect linking and regression cases

## Context

Phase 3 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D8 first. It is the contract.

The only honest grade for the verifier is what happens after shipping. This issue links later evidence of a defect back to the item that shipped it.

## Preconditions

- `spiral-core` has the `scorecard` module ([F7] is merged).

If this is not met, post one summary saying "blocked on [F7]" and stop. Do no partial work.

## Scope

### In `spiral-exec`

- Extend `trait GitHub` with `recent_issues(repo, since_ts) -> Result<Vec<Issue>, GhError>` (number, title, body, created_at, author) and `recent_merged_prs(repo, since_ts) -> Result<Vec<PullRequest>, GhError>` (number, title, body, merged_at).
- GitHub ingest emits, for every target repo:
  - `issue_seen` on the new issue's own item, with `attrs.title` and `attrs.body` cut to 2000 characters,
  - `revert_merged` without an item, with `attrs.repo`, `attrs.pr`, `attrs.title` and `attrs.body`, for merged pull requests whose title starts with `Revert`.
- GitHub ingest emits `issue_reopened` when an item that has an `issue_closed` span is open again.

### In `spiral-core` (module `defects`), pure

- `issue_refs(text) -> Vec<u64>`: the numbers in `#<n>` references, without duplicates.
- `link_defects(views, spans_by_item, fleet_spans) -> Vec<DefectLink { cause, evidence, kind }>` with these rules:
  1. `reopened`: an item has `issue_reopened` after `pr_merged`. The cause is the item itself.
  2. `follow_up`: an `issue_seen` span on another item of the same repo references a shipped item's number, and its title or body contains one of `regression`, `regressed`, `broke`, `broken`, `bug`, `revert` (case-insensitive). The cause is the referenced item.
  3. `reverted`: a `revert_merged` span references a shipped item's issue number or its pull request number. The cause is that item.
- `escaped_defect_span(&DefectLink, ts, factory_version) -> Span`: kind `escaped_defect`, stage `improve`, source `spiral`, on the cause item, with `id` equal to `span_id("spiral", "escaped:<cause>:<kind>:<evidence>")`.
- `Scorecard` gains `escaped: bool`, true for the run that has the item's `pr_merged` span when the item has an `escaped_defect` span.

### In `spiral-store` and `spiral-cli`

- `spiral run` appends `escaped_defect` spans on every pass.
- For each new link, append one line to `$SPIRAL_HOME/regressions/<owner>__<repo>.jsonl` with `cause`, `kind`, `evidence`, the cause issue's acceptance criteria text and the merged SHA. The file has mode `0600`.

## Acceptance criteria

- [ ] `link_defects` is pure and has one test per rule, plus a test that an unrelated new issue creates no link.
- [ ] A reference to an item that never merged creates no link.
- [ ] `issue_refs("fixes #12 and #12, see #7")` returns `[12, 7]`.
- [ ] Running the pass twice appends one `escaped_defect` span and one regression line per link.
- [ ] The scorecard of the shipping run has `escaped` true after a link exists.
- [ ] `issue_seen` bodies are cut to 2000 characters.
- [ ] No test spawns a process or uses the network.

## Out of scope

- Replaying regression cases.
- Any change to `factory/invariants.toml`.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

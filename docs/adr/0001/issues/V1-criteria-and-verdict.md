title: [ADR-0001 V1] Acceptance-criteria parser and verdict types

## Context

Phase 2 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D6 first. It is the contract.

The verifier checks a change against the issue's acceptance criteria. This issue adds the pure pieces: reading the criteria from an issue body, representing a verdict, and rendering the comments. It runs no agent.

## Preconditions

- `spiral-core` has the `state` module ([F4] is merged).

If this is not met, post one summary saying "blocked on [F4]" and stop. Do no partial work.

## Scope

All in `spiral-core` (module `verify`), pure.

### Criteria

`parse_criteria(issue_body) -> Vec<Criterion { index, text, checked }>`:

- Find the first Markdown heading of level 2, 3 or 4 whose text, trimmed and lowercased, is `acceptance criteria`.
- Collect task-list items (`- [ ]`, `- [x]`, `* [ ]`, `* [x]`, with `x` in either case) until the next heading of the same or a higher level, or the end of the body.
- Lines indented under an item that are not themselves task-list items are appended to that item's text, joined with a single space.
- `index` starts at 1. A body without the heading, or with no items under it, gives an empty list.

### Verdict

- `CriterionResult { index, pass, evidence }`.
- `Overall` enum: `Pass`, `Fail`, `Skipped`, `Error`, serialised in lowercase.
- `Verdict { item, pr, sha, model, overall, results, note }`.
- `parse_verdict(agent_output, criteria, item, pr, sha, model) -> Verdict`:
  - Extract the first complete JSON object from the text, tolerating prose and code fences around it.
  - Expected shape: `{"results": [{"index": 1, "pass": true, "evidence": "…"}]}`.
  - `criteria` empty: `overall` is `Skipped`, with the note `no acceptance criteria`.
  - No JSON object, invalid JSON, a missing or duplicated index, or an index that is not in `criteria`: `overall` is `Error` and the note names the problem.
  - Otherwise `Pass` when every result passes, and `Fail` in every other case.
- `verdict_span(&Verdict, ts, factory_version) -> Span`: kind `verdict`, stage `verify`, source `spiral`, `attrs` with `overall`, `results`, `pr`, `sha`, `model`, `note`. The `id` is `span_id("spiral", "verdict:<item>:<sha>:<overall>")`.

### Comments

- `feedback_comment(&Verdict, &[Criterion]) -> String`: Markdown that lists each failed criterion with its text and evidence, then one line asking for a fix on the same branch. It contains no HTML comment.
- `park_comment(&Verdict, &[Criterion], retries, marker) -> String`: Markdown that states the item is parked after `retries` failed verdicts, lists the criteria still failing, and ends with `marker` on its own line.

## Acceptance criteria

- [ ] `parse_criteria` returns the items under an `## Acceptance criteria` heading with 1-based indexes and the `checked` flag.
- [ ] The heading match is case-insensitive and works at heading levels 2, 3 and 4.
- [ ] Collection stops at the next heading of the same or a higher level.
- [ ] An indented continuation line is appended to its item.
- [ ] A body without the heading returns an empty list.
- [ ] `parse_verdict` finds a JSON object surrounded by prose and by a fenced code block.
- [ ] A missing index, a duplicate index and an unknown index each give `Error`.
- [ ] Empty criteria give `Skipped`.
- [ ] One failing result gives `Fail`, and all passing gives `Pass`.
- [ ] `feedback_comment` contains the text and evidence of every failed criterion and no `<!--` sequence.
- [ ] `park_comment` ends with the marker that was passed in.
- [ ] Everything is in `spiral-core` and `tests/purity.rs` passes.

## Out of scope

- Running an agent, posting comments, or setting statuses (that is [V3]).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

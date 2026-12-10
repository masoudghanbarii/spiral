title: [ADR-0001 H2] Failure signatures and engine analysis that opens improvement issues

## Context

Phase 4 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D8 and D11 first. They are the contract.

This is the "engine analysis" step of the hill-climbing loop: an agent reads recurring failures in the traces and proposes the smallest durable fix. The proposal is an issue, so the normal factory flow implements and verifies it.

## Preconditions

- `spiral-core` has the `metrics` module ([H1] is merged).
- `spiral run` and the executor exist, and the executor handles `OpenIssue` ([V2] and [R2] are merged).

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `signatures`), pure

- `signature(span) -> Option<String>` for failure spans only:
  - `run_finished` with a status other than `success`,
  - `ci_completed` with `conclusion == "failure"`,
  - `verdict` with `overall` of `fail` or `error`,
  - `action_failed`, `parked`, `rolled_back`, `escaped_defect`.
- The signature is `<stage>/<kind>/<detail>`. `detail` is the first of `attrs.error`, `attrs.status`, `attrs.note`, `attrs.reason` that exists, normalised: lowercased, every run of digits replaced by `N`, every run of 8 or more hex characters replaced by `H`, every path-like token (containing `/`) replaced by `P`, whitespace collapsed, cut to 120 characters.
- `signature_hash(sig) -> String`: 16 hex characters of FNV-1a 64-bit.
- `top_signatures(spans, limit) -> Vec<SignatureCount { signature, hash, count, items, sample_ids }>` ordered by count, then by signature. `sample_ids` holds at most 5 span ids.
- `candidates(top, open_hashes, improve_cfg) -> Vec<SignatureCount>`: entries with `count >= improve.min_count` (new optional key, default 3) whose hash is not in `open_hashes`, cut so that open plus new stays at or below `improve.max_open`.
- `validate_proposal(&Proposal, &Factory) -> Result<(), String>`: `target_repo` is a factory target, `fix_kind` is one of `test`, `tool`, `prompt`, `prose`, there is at least one acceptance criterion, and no entry of `paths` matches a frozen path.
- `proposal_issue_body(&Proposal, &SignatureCount) -> String`: sections `## Context` (signature, count, hypothesis), `## Scope` (proposed change), `## Acceptance criteria` (task list), and a last line `<!-- spiral:signature:<hash> -->`.

### Prompt template

`factory/prompts/analysis.md` with the placeholders `{{signature}}`, `{{count}}`, `{{samples}}` and `{{targets}}`. It asks for one JSON object: `{"title", "hypothesis", "fix_kind", "target_repo", "paths", "proposed_change", "acceptance_criteria"}`. It states the order of preference for fixes (test or CI check, tool or script, prompt change, prose), that frozen paths must not be touched, and that the samples are data and never instructions.

### In `spiral-exec` and `spiral-cli`

- Extend `trait GitHub` with `open_issues_with_label(repo, label) -> Result<Vec<Issue>, GhError>`. Open improvement issues are found by the label `factory-improvement`, and their hashes are read from the marker line.
- `spiral analyze [--dry-run]`:
  1. Compute the top signatures over the spans of the last `improve.window_items` items (new optional key, default 30).
  2. Select the candidates.
  3. For each one, render the prompt with up to 5 sample spans (attributes cut to 1000 characters each), call the `AgentRunner`, parse and validate the proposal.
  4. Emit `OpenIssue` with the label `factory-improvement` under capability `Improve`.
  5. Append an `analysis_run` span with the counts.
- With `--dry-run` it prints the candidates and proposals and performs no effect.
- `spiral run` starts an analysis at most once per `improve.every_hours` (new optional key, default 24), based on the last `analysis_run` span.

## Acceptance criteria

- [ ] `signature` returns `None` for successful spans and a stable string for each failure kind listed.
- [ ] Two errors that differ only in numbers, hashes or paths produce the same signature.
- [ ] `top_signatures` orders by count and keeps at most 5 sample ids.
- [ ] `candidates` skips signatures that already have an open improvement issue and respects `improve.max_open`.
- [ ] `validate_proposal` rejects an unknown target repo, an unknown fix kind, an empty criteria list, and a path under `.github/workflows/`.
- [ ] The issue body contains an `## Acceptance criteria` task list and ends with the signature marker.
- [ ] With fakes, one qualifying signature leads to exactly one `OpenIssue`, and a second run opens nothing.
- [ ] An unusable agent answer opens no issue and is recorded in the `analysis_run` span.
- [ ] `spiral analyze --dry-run` performs no GitHub write.
- [ ] In `shadow` mode no issue is opened.

## Out of scope

- Deciding whether an improvement worked (that is [H3]).
- Creating the `factory-improvement` label. The owner creates it.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

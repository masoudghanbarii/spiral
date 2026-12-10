title: [ADR-0001 F6] GitHub ingest adapter behind a trait (pull requests, CI, merges, releases)

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D2, D5 and D12 first. They are the contract.

The daemon log shows that a run happened. It does not show the pull request, the CI result, the merge or the release. This issue adds those facts as spans, read through the `gh` CLI.

## Preconditions

- `spiral-core` has the `state` module with `fold` ([F4] is merged).

If this is not met, post one summary saying "blocked on [F4]" and stop. Do no partial work.

## Scope

### In `spiral-exec` (module `github`)

- `trait GitHub` with read methods:
  - `pr_for_branch(repo, branch) -> Result<Option<PullRequest>, GhError>` with `number`, `head_sha`, `state`, `created_at`, `merged_at`,
  - `checks(repo, pr) -> Result<Vec<Check>, GhError>` with `name`, `status`, `conclusion`, `completed_at`,
  - `issue(repo, number) -> Result<Issue, GhError>` with `state`, `title`, `body`, `closed_at`, `author`,
  - `releases(repo, limit) -> Result<Vec<Release>, GhError>` with `tag`, `published_at`, `target_sha`.
- `GhCli`: implements the trait by running `gh` with `--json` output and parsing it with `serde_json`. Each call is killed after 30 seconds. `gh` is found on `PATH`. No token is read or stored.
- `FakeGitHub`: an in-memory implementation for tests.

### In `spiral-exec` (module `ingest_github`)

`ingest_github(store, gh, views, factory_version, now) -> IngestReport`:

- Considers only items whose state is `Building` or `Verifying`, or `Merged` with `unreleased == true`.
- The builder's branch is `agent/issue-<n>`.
- Emits these spans, all with source `"github"`:

| Kind | Stage | When | `attrs` | `id` is `span_id("github", …)` of |
|---|---|---|---|---|
| `pr_opened` | `verify` | a pull request exists for the branch | `pr`, `sha` | `pr_opened:<repo>:<pr>` |
| `ci_completed` | `verify` | every check on the head SHA is completed | `pr`, `sha`, `conclusion` (`success` when all succeeded, otherwise `failure`) | `ci_completed:<repo>:<sha>:<conclusion>` |
| `pr_merged` | `merge` | the pull request is merged | `pr`, `sha` | `pr_merged:<repo>:<pr>` |
| `issue_closed` | `merge` | the issue is closed | none | `issue_closed:<repo>:<n>:<closed_at>` |
| `release_published` | `release` | a release was published after the item's merge | `tag` | `release_published:<repo>:<tag>:<n>` |

- `ts` is the GitHub timestamp of the fact, not the time of ingest.
- An error for one item is counted in the report and does not stop the pass.

### In `spiral-cli`

- `spiral ingest --github` runs the daemon ingest, folds the items, then runs the GitHub ingest. Without the flag the behaviour is unchanged.

## Acceptance criteria

- [ ] `GitHub` is a trait, and no test spawns a process or uses the network.
- [ ] With `FakeGitHub`, an item in `Building` whose branch has an open pull request gets a `pr_opened` span and then folds to `Verifying`.
- [ ] `ci_completed` is emitted only when all checks are completed, with `failure` when any check did not succeed.
- [ ] A merged pull request produces `pr_merged`, and a closed issue produces `issue_closed`.
- [ ] Running the ingest twice with the same GitHub state appends nothing the second time.
- [ ] Items in `Closed`, `Answered`, `Parked` or `Queued` cause no GitHub calls.
- [ ] A `GhError` for one item is reported and the other items are still processed.
- [ ] `GhCli` enforces the 30 second limit per call.
- [ ] `spiral ingest` without `--github` behaves as before.

## Out of scope

- Writing to GitHub (statuses, comments, releases). That starts in [V2].
- Webhook-based intake (Phase 5).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

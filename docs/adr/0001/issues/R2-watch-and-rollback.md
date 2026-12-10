title: [ADR-0001 R2] Post-release watch and automatic rollback

## Context

Phase 3 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D7 and D10 first. They are the contract.

After a release reaches a target that deploys, the factory watches health for a fixed window. When health degrades it rolls back and reports. This is what makes releasing without approval safe.

## Preconditions

- `spiral-core` has the `release` module and the executor handles `PublishRelease` ([R1] is merged).

If this is not met, post one summary saying "blocked on [R1]" and stop. Do no partial work.

## Scope

### Configuration

- `[[target]]` in `factory/factory.toml` gains the optional keys `deploy_workflow` (file name of the deploy workflow) and `rollback_input` (name of the workflow input that takes a tag). Add them to the parser only. Do not add values to the committed file.
- `$SPIRAL_HOME/local.toml`: a `[health]` table that maps `owner/repo` to a health URL. Parsed in `spiral-core` from text and read from disk in `spiral-store`. A missing file is an empty configuration.
- `[watch]` gains the optional keys `interval_seconds` (default 30), `fail_threshold` (default 3) and `min_success_rate` (default 0.8).

### In `spiral-core` (module `watch`), pure

- `ProbeResult { ts, ok, status, latency_ms }`.
- `watch_decision(probes, started_ts, now, watch_cfg) -> Watching | Healthy | Degraded { reason }`:
  - `Degraded` as soon as the last `fail_threshold` probes all failed,
  - `Degraded` at the end of the window when the success rate is below `min_success_rate`,
  - `Healthy` at the end of the window in every other case,
  - `Watching` before the window ends.
- `previous_tag(tags, current) -> Option<String>`: the highest version tag below `current`.
- Extend `Action` with:
  - `Probe { repo, tag }`, key `probe:<repo>:<tag>:<slot>`, where `slot` is the probe's index in the window,
  - `Rollback { repo, from_tag, to_tag }`, key `rollback:<repo>:<from_tag>`,
  - `OpenIssue { repo, title, body, dedupe }`, key `issue:<repo>:<dedupe>`.
  - `Probe` and `Rollback` belong to capability `Rollback`.
- Extend `decide` for a target with `cd = true` and a configured health URL:
  1. After a `release_published` for a tag, wait for a `deploy_completed` span for that tag.
  2. Then emit `Probe` actions at the configured interval until the window ends.
  3. `Healthy`: append `deploy_healthy` for every item in the release.
  4. `Degraded`: emit `Rollback` to the previous tag, then `OpenIssue` with the title `Rollback of <tag>: health degraded`, a body that lists the reason, the probe results and the items in the release, and `dedupe` set to the tag.
- When a release that the `release` capability shipped is rolled back, append a `contradiction` span with `attrs.capability = "release"`.

### In `spiral-exec`

- `trait Prober { fn probe(&self, url: &str) -> ProbeResult; }`. `CurlProber` runs `curl -sS -o /dev/null -w "%{http_code} %{time_total}" --max-time 5 <url>`. `ok` means the status is 200 to 399. `FakeProber` for tests.
- Extend `trait GitHub` with `workflow_runs(repo, workflow, limit)`, `run_workflow(repo, workflow, input_name, input_value)` and `create_issue(repo, title, body, labels)`.
- GitHub ingest emits `deploy_completed` (stage `deploy`, `attrs.tag`, `attrs.conclusion`) from runs of the target's `deploy_workflow`.
- The executor handles:
  - `Probe`: appends a `probe` span without an item, with `attrs.repo`, `attrs.tag` and the result. The health URL is never written to a span.
  - `Rollback`: calls `run_workflow` with `rollback_input` set to `to_tag`, then appends `rolled_back` for every item in the release. When the target has no `deploy_workflow` or no `rollback_input`, it performs no effect and appends `rollback_unsupported`.
  - `OpenIssue`.

## Acceptance criteria

- [ ] `watch_decision` is pure and has tests for `Watching`, `Healthy`, `Degraded` by consecutive failures, and `Degraded` by success rate.
- [ ] A target with `cd = false`, or without a health URL, never produces a `Probe` action.
- [ ] No probe is emitted before `deploy_completed` exists for the tag.
- [ ] A healthy window ends with `deploy_healthy` for each released item, and the items fold to `Live`.
- [ ] A degraded window produces exactly one `Rollback`, one `OpenIssue`, `rolled_back` spans, and a `contradiction` span for the `release` capability.
- [ ] A target without rollback configuration records `rollback_unsupported` and still opens the issue.
- [ ] In `shadow` mode no workflow is started and no issue is opened.
- [ ] The health URL does not appear in any span.
- [ ] `previous_tag(["v1.0.0", "v1.0.1", "v1.1.0"], "v1.1.0")` returns `v1.0.1`.
- [ ] No test spawns a process or uses the network.

## Out of scope

- Comparing error rates from application logs. Health here means the health URL only.
- Undoing side effects of a release. ADR D7 covers that with `soak_paths`.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

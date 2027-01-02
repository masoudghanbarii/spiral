# ADR-0001: Spiral is a Rust desktop app and an autonomous software factory

- **Status:** Accepted
- **Date:** 2026-12-10
- **Decider:** repo owner
- **Backlog:** [`docs/adr/0001/issues/`](0001/issues/) (one file per issue, opened on GitHub in waves)
- **Reference flow:** the target flow for one pipeline (the Mermaid asset was removed from the public tree - local topology)

## 1. Context

### What exists today

| Piece | Where | What it does |
|---|---|---|
| `issue-agent` daemon | <local checkout path> (Python, outside this repo) | Receives GitHub `issues` and `issue_comment` webhooks through a relay, verifies the HMAC signature, dedupes, applies a per-issue cooldown and an hourly cap, queues, then runs one headless OpenCode agent at a time with a model fallback chain. The agent branches, opens a PR, waits for CI, merges, and closes the issue. |
| Spiral dashboard | this repo, `scripts/` (Python), being ported to `rust/` by issue #7 | Read-only, loopback-only view of the daemon's `daemon.jsonl` and `ledger.json`: queue, in-flight runs, finished runs, stream health. |
| Target pipelines | each watched repo | CI on pull requests. Some repos also have a release step and a deploy step (a release workflow with a release gate and a health check). |

So the **event loop** (webhook to agent run) and the **agent loop** (model plus tools) already work. Three things are missing:

1. **A verification loop that is independent of the builder.** Today the agent that wrote the change is also the one that decides it is done. CI is the only independent check, and for this repo CI does not compile or test Rust yet.
2. **Traces as a first-class store.** Evidence is spread over `daemon.jsonl`, per-run logs, GitHub, and deploy logs. Nothing joins them per issue, so nothing can be analysed across runs.
3. **A hill-climbing loop.** Nothing reads outcomes and improves the factory itself (prompts, model routing, checks, policies).

A fourth gap is the product shape. Spiral today is a web page served on loopback. The owner wants a **desktop app** in the style of Warp: one native window to watch and steer the agent fleet and the factory.

### Constraints that shape the design

- **Autonomy is the goal.** No human approval is required to ship a change or to apply a factory improvement. Humans can comment, steer, or pause at any time, and that input is never a blocker.
- **Rust is the implementation language** for all new code, including the desktop UI.
- **CI runs locally.** CI is one script, `scripts/ci.sh`. A self-hosted runner on the owner's machine runs it for every pull request and every merge, as the parent project does. GitHub schedules the job and shows the result. Until the runner and a Rust toolchain are set up on that machine, the same script runs on a GitHub-hosted runner.
- **The implementing agents cannot edit CI.** The daemon's prompt forbids changes to `.github/workflows/**`, secrets, and CI configuration.
- **The daemon is what builds Spiral.** Replacing it early would remove the tool doing the work.
- **Local-first and private.** Traces contain repository content. Everything binds to loopback and stays on the machine.

## 2. Decision

Spiral grows from mission control (observe) into the factory's control plane (observe, decide, act, improve). It is built as a Rust cargo workspace under `rust/`, as an **event-sourced reactor with a pure decision core**. It ships as two programs that share that core:

- **`spiral`**, the headless engine and CLI. It runs the factory whether or not a window is open.
- **`Spiral.app`**, the desktop app. It shows the fleet, the work items, live runs and the factory itself, and it lets the owner steer.

### D1. Strangler migration: observe first, act second, absorb the daemon last

The Python daemon keeps doing intake and agent runs. Spiral is added around it in this order:

1. Ingest everything into a trace store (Phase 1).
2. Add the independent verification loop (Phase 2).
3. Add the release loop: release policy, post-release watch, rollback (Phase 3).
4. Add the hill-climbing loop: metrics, engine analysis, experiments (Phase 4).
5. Port intake and the runner to Rust and retire the Python daemon (Phase 5).

### D2. Cargo workspace with a pure core

```
rust/
  Cargo.toml                 workspace
  rust-toolchain.toml        pinned stable toolchain
  crates/
    spiral-core/             pure domain logic. No I/O, no clock, no process spawning.
    spiral-store/            trace store and file-based ingest adapters (file I/O only).
    spiral-exec/             everything that spawns a process: gh reads and writes,
                             agent runs, health probes. Depends on spiral-store.
    spiral-cli/              the `spiral` binary: run, serve, ingest, score, verify,
                             release-check, analyze, experiment, update.
    spiral-app/              the desktop app (D15). The only crate that depends on the UI stack.
```

- `spiral-core` takes data and returns data. Time is passed in as a parameter. This is the existing house rule ("pure core, I/O only at the edge"), now enforced by crate boundaries.
- All external effects sit behind traits in `spiral-exec` (`GitHub`, `AgentRunner`, `Prober`). Tests use in-memory fakes. No test touches the network.
- The dashboard from issue #7 moves into this layout: lifecycle logic into `spiral-core`, the HTTP server into `spiral-cli` as `spiral serve`.

### D3. One event stream; human input is an event

Everything that happens is a **span** in the trace store: a webhook delivery, a run start, a model retry, a CI result, a verifier verdict, a release, a health probe, a human comment. Each span has a `source` (`daemon`, `github`, `ci`, `deploy`, `runtime`, `spiral`, `human`).

A runner span's `attrs.model` is the model that answered, read from the attempt's transcript; `attrs.requested_model` is the chain entry that was asked for. When the transcript names no model, `model` is the requested name, so it is never empty on a span that had one. This covers `agent_exit`, `model_retry`, `model_turns` and `run_finished`; `run_started` is written before any answer and names the requested model only. The verifier's `verdict` carries the model it asked for, plus `model_source` (`verify` or `chain`) and `model_position` in that list.

Human input is the subset with `source = "human"` from a login in `trusted_authors`. It steers work in flight (the daemon already re-runs the agent on a new comment) and it is the strongest learning signal, since it marks where the factory got something wrong. It never gates anything.

### D4. Trace store: append-only JSONL, one file per work item

- Location: `$SPIRAL_HOME` (default `~/.spiral`), directories `0700`, files `0600`.
- `traces/<owner>__<repo>/<issue>.jsonl` holds every span for one work item. A work item is `owner/repo#issue`.
- `traces/_fleet/<yyyy-mm-dd>.jsonl` holds spans that belong to no item (stream health, daemon start).
- `cursors/<source>.json` holds per-source ingest positions.

Span record, schema version 1:

```json
{
  "v": 1,
  "id": "9f2c41d07ab3e65c",
  "ts": "2026-12-10T21:07:06Z",
  "item": "masoudghanbarii/spiral#7",
  "run": 11,
  "stage": "build",
  "kind": "run_started",
  "source": "daemon",
  "factory": "3fa9c1e2b7d0",
  "attrs": {}
}
```

- `id` is the FNV-1a 64-bit hash (hex) of `source` plus the raw source record. Ingesting the same record twice produces the same `id`, and the store drops duplicates. Ingest is therefore idempotent.
- `stage` is one of `intake`, `plan`, `build`, `verify`, `merge`, `release`, `deploy`, `run`, `improve`.
- `kind` is an open string. `spiral-core` defines the known kinds.
- `factory` is the factory version (D9), so a change in outcomes can be tied to a change in the factory.
- Readers skip and count malformed lines. They never fail on one.

JSONL is the source of truth because agents and people can read it with ordinary tools, and at this volume (tens of runs per day) a full scan is cheap.

### D5. State is a fold over spans; decisions are pure functions

```
state        = fold(spans)                       spiral-core
next_actions = decide(state, factory, now)       spiral-core
effects      = execute(next_actions)             spiral-exec
every effect appends an action span to the trace store
```

Work item states: `Seen`, `Queued`, `Building`, `Verifying`, `Merged`, `Released`, `Live`, `Closed`, and the side exits `Answered` (no implementation needed), `Failed` (a run ended without success and waits for a new event), `Parked` (budget spent), `RolledBack`. A `Merged` item with no release span is called unreleased.

`spiral run` is the reactor loop: ingest, fold, decide, execute, repeat.

- **Idempotency.** Each action has a key (`item`, action kind, target SHA or tag). The executor checks the trace store for that key before acting, so a restart never repeats an effect.
- **Bounded polling.** Until Phase 5, GitHub state for PRs and CI is read through `gh` at a bounded interval, and only for items in `Building`, `Verifying`, or `Merged` and unreleased. Phase 5 replaces this with webhooks.

### D6. Verification loop: CI first, then an independent verifier

1. **CI is authoritative and outside the builder's reach.** It must compile, lint, and test the Rust workspace. The builder cannot edit workflows (D11).
2. **Acceptance criteria are the contract.** Every implementation issue has an `## Acceptance criteria` checklist. `spiral-core` parses it.
3. **A verifier agent with fresh context** checks each criterion against the PR diff and CI evidence. It sees the issue, the criteria, the diff, and the CI results. It does not see the builder's transcript. Its output is a structured verdict (per-criterion pass or fail with evidence).
4. **The verdict is a commit status**, context `spiral/verify`, on the PR head SHA. Spiral sets it to `pending` when a PR opens. The builder agent already waits for all checks to be green before merging, so a pending or failed status holds the merge.
5. **Retry with feedback.** On `failure`, Spiral posts the failed criteria and evidence as an issue comment without the daemon's marker. The daemon treats that as a new event and re-runs the builder.
6. **Retry budget.** After `budgets.retries_per_item` failed verdicts, Spiral parks the item: one report comment (with the marker, so it does not re-trigger), state `Parked`, and the factory moves on.

### D7. Release loop: a policy instead of a person

- `release_decision(state, factory, now)` is a pure function that returns `Ship` or `Hold(reasons)`. `Ship` requires all of:
  - the default branch CI is green on its tip,
  - at least one merged, unreleased item,
  - every unreleased item has a passing verifier verdict,
  - no rollback inside `release.quiet_minutes`,
  - every unreleased change that touches a `soak_paths` entry has completed its soak.
- **Merge gating.** Before a merge lands the feature-flag gate ([flags], D17) can hold a user-facing pull request behind a defaulted-off flag: merge is not release, and the flip is the auditable policy edit.
- The executor ships with the target repo's own mechanism (a GitHub Release, or a tag for repos without CD). Existing gates in the target pipeline stay as they are.
- **Post-release watch.** For targets with a deploy step, Spiral probes health for `watch.minutes` and compares against the pre-release baseline. On degradation it rolls back by re-releasing the previous tag through the same pipeline, records the event, and opens an issue that links the release and the items in it.
- **Irreversible effects.** A rollback cannot undo side effects such as executed trades or destructive data changes. Paths that can cause them are listed per target in `soak_paths` and must pass an automated soak first. This is a rule the system enforces. It is not an approval.

### D8. Hill-climbing loop: improvements travel through the same factory

1. **Scorecard per run** (deterministic, Rust): model used, fallbacks, retries, CI red count, time to green, verifier verdicts, outcome, duration.
2. **Fleet metrics per window:** first-pass CI rate, verifier pass rate, park rate, rollback rate, escaped-defect rate, cycle time, runs per shipped item.
3. **Failure signatures.** Failed spans are normalised into signatures and counted across runs.
4. **Engine analysis.** On a schedule, an analysis agent reads the top signatures with sample traces and proposes the smallest durable fix, in this order of preference: a test or CI check, a tool or script, a prompt or skill change, prose guidance.
5. **The proposal is an issue** on the repo that owns the fix, labelled `factory-improvement`. The normal factory flow then implements, verifies, and ships it. The improvement loop reuses the delivery loop.
6. **Experiment ledger.** Each improvement is an experiment: hypothesis, change, baseline window, trial window, decision. At the end of the trial window the metrics decide: keep, or revert through a revert PR that passes the same gates.
7. **Escaped defects.** A reopened issue, a revert, or a new issue that references a shipped one is linked to the run that shipped it. It lowers that run's score and becomes a regression case.

Bounds: at most `improve.max_open` open improvement issues, one per signature, and no new experiment on a metric while another experiment on it is in its trial window.

### D9. The factory is defined as code

`factory/factory.toml` in this repo is the single definition of the factory:

```toml
schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]            # off | shadow | on
verify = "on"
release = "shadow"
rollback = "shadow"
improve = "shadow"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["ollama-cloud/glm-5.3-flash:cloud", "llamacpp/qwen4"]
# Optional: the verifier's own models, tried in order. Each is a chain entry
# or a model of a provider the chain or [[providers]] names. Absent, the
# verifier uses the chain's first two.
# verify = ["llamacpp/qwen4"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = [".github/workflows/**", "factory/invariants.toml"]

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false
```

- The **factory version** is the first 12 hex characters of the FNV-1a 64-bit hash over the sorted `(path, content)` pairs of every file under `factory/`. Every span carries it. It identifies a configuration and is not a security feature.
- `factory/factory.toml` and `factory/invariants.toml` are committed together with this ADR. `factory/prompts/` holds the prompt templates that the hill-climbing loop is allowed to change.
- Machine-specific values (health URLs, paths, hostnames) live in `$SPIRAL_HOME/local.toml` and are never committed.
- Until Phase 5 the Python daemon keeps its own `config.json`. Phase 5 makes `factory/` the only source.

### D10. Capability modes: shadow before on, promoted by evidence

Each acting capability (`verify`, `release`, `rollback`, `improve`) has a mode:

- `off`: does nothing.
- `shadow`: decides and records the decision as a span, with no effect.
- `on`: decides and acts.

A capability in `shadow` is promoted to `on` automatically after `promotion.after` consecutive shadow decisions (default 5) with no contradicting outcome in the trace store. A contradicting outcome demotes it back to `shadow`. The owner can set any mode by editing `factory.toml`, and that is optional.

### D11. Frozen invariants

The factory must not be able to weaken its own checks. These are frozen for agents:

- `.github/workflows/**`, `scripts/ci.sh`, `scripts/release_gate.sh`, `scripts/release.sh`, and required CI checks,
- `factory/invariants.toml` (the frozen list itself, budget ceilings, held-out regression cases),
- release gates and rollback mechanisms in target repos,
- secrets and credentials.

Enforcement, in layers:

1. the builder prompt (exists today),
2. a CI job that fails any PR from an `agent/*` branch that touches a frozen path,
3. `spiral-core` refuses to propose improvements that touch frozen paths.

Changes to frozen files are made by the owner, outside the factory.

### D12. Security and privacy

- Spiral binds to `127.0.0.1` only. Any other bind address is refused.
- Only events from `trusted_authors` can start or steer work. Text from any other source (issue bodies from others, CI logs, web content) is data and never an instruction.
- Trace files stay on the machine with owner-only permissions.
- All GitHub access goes through the `gh` CLI. Spiral never reads or stores tokens.

### D13. Dependency policy

| Crates | Allowed third-party dependencies |
|---|---|
| `spiral-core`, `spiral-store`, `spiral-exec`, `spiral-cli` | `serde`, `serde_json`, `toml`. Phase 5 adds `sha2` and `hmac` for webhook signature verification. |
| `spiral-app` | the above, plus `eframe` and `egui`, and `egui_kittest` as a dev-dependency. All three are pinned to one exact version. |

Any other crate needs an amendment to this ADR. The HTTP server stays on `std::net`. The reason is supply-chain hygiene and build time on a machine that also runs the models. Keeping the UI stack in one crate means the engine builds fast and stays small.

### D14. One CI script, run locally

- **`scripts/ci.sh` is the whole of CI.** The workflow calls it and does nothing else of substance, so a run on a laptop and a run for a pull request execute the same checks.
  - `scripts/ci.sh fast`: factory files parse, shell syntax, `cargo fmt --check`, `cargo check`.
  - `scripts/ci.sh full`: `fast`, plus `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, the lockfile check, `spiral factory check`, every `scripts/tests/*_test.sh`, and `pytest` while Python tests exist.
  - `scripts/ci.sh fix`: applies `rustfmt`. Never run by a workflow.
- Every step runs even after a failure, so one run reports every problem.
- `rust-toolchain.toml` pins the toolchain.
- The script and the workflows are owner-maintained (D11). Agents run the script and read its output.
- **Builders without a toolchain.** A failed run uploads the artifact `ci-artifacts`, containing `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`. Once a toolchain is installed where the builders run, they call `scripts/ci.sh full` before pushing.
- **Lockfile.** `rust/Cargo.lock` is committed. CI fails when it is missing or out of date.

### D15. Spiral is a desktop app, built with egui

**Stack**

| Concern | Choice |
|---|---|
| UI framework | `eframe` and `egui` (immediate mode, GPU-rendered, pure Rust) |
| UI tests | `egui_kittest`: builds the UI headless and queries it by label through the accessibility tree |
| Packaging | a plain macOS application bundle assembled by `scripts/bundle-macos.sh`, signed ad hoc |
| Web stack | none. No JavaScript, no webview. |

**Why egui for this project**

1. The builders are agents with no eyes on the window. Immediate mode has the fewest type-level puzzles, and `egui_kittest` lets CI assert on what is on screen by label.
2. It is widely used and well documented, so the models know it.
3. Immediate mode matches the engine: each frame paints the current state, and the state is a fold over spans.
4. One language and one build for the engine and the app.

**Rules**

- **All state and logic live in `spiral-core::app`:** `AppState`, `Msg`, `update(state, msg) -> effects`, and the view models. `spiral-app` paints view models and turns input into messages. It contains no filtering, sorting, grouping or decision logic. This keeps the UI testable without a window and keeps the framework replaceable.
- **The UI thread never blocks.** Effects run on a background thread and report back as messages.
- **The app is read-only on the trace store.** It reloads from the store every 2 seconds. Only the engine writes spans.
- **Human actions go through GitHub** (a comment, a label). They come back through the normal event stream as human-sourced events (D3). The app and the engine therefore need no private channel between them.
- **The engine does not need the app.** `spiral run` works with the window closed.

**Screens**, in build order: app shell, fleet sidebar and work-item list, work-item timeline with verdicts and scorecards, live run view with transcript blocks, command palette with human actions, factory view (modes, budgets, metrics, experiments).

**Limits.** egui's text rendering and visual polish are below a custom GPU UI such as Warp's. If that becomes the limiting factor, the framework can be replaced inside `spiral-app` alone, because the state and logic are in `spiral-core`. The existing loopback web page (`spiral serve`) stays as a JSON API with a simple page.

### D16. CI/CD

The design follows the parent project's pipeline: full checks once on the pull request, fast checks on `master`, a release gate that proves the released tree was tested, and delivery by the runner on the owner's machine. Three workflows and two scripts, all owner-maintained (D11).

**Where jobs run.** Every job uses `runs-on: ${{ fromJSON(vars.CI_RUNNER || '["ubuntu-latest"]') }}`. The owner sets the repository variable `CI_RUNNER` to `["self-hosted","hmac"]` once a runner is registered for this repository (`docs/runner-setup.md`). From then on CI, the release build and delivery all run on the owner's machine. Without the variable they run on GitHub-hosted runners, so the pipeline works before the runner exists and a missing runner never leaves pull requests queued.

**Action versions.** Workflows pin each action to a major version whose runtime is a supported Node.js release (Node 24 at the time of writing: `checkout@v7`, `setup-python@v7`, `cache@v6`, `upload-artifact@v7`). A deprecation warning on a run is treated as a defect and fixed by the owner.

**`ci.yml`**, on pull requests to `master`, pushes to `master`, and manual dispatch.

| Event | Mode | Notes |
|---|---|---|
| pull request | `scripts/ci.sh full` | a newer push cancels the older run of the same branch |
| push to `master` | `scripts/ci.sh fast` | never cancelled, one run per commit. The full checks already ran on the pull request. |
| manual dispatch | `scripts/ci.sh full` | the direct proof for a commit that did not come through a pull request |

| Job | What it does |
|---|---|
| `checks (full)` or `checks (fast)` | prepares the toolchain, runs `scripts/ci.sh`, uploads `ci-artifacts` |
| `ci ok` | fails unless `checks` passed. This is the single check that stands for CI. The release gate and the reactor look at it. |

On the self-hosted runner the build cache persists in `~/.cache/spiral-ci/target`, and Python comes from `uv`, because `setup-python` assumes a hosted runner layout.

**`guard.yml`**, on `pull_request_target`. It fails a pull request from an `agent/*` branch that changes a frozen path. The workflow definition and the frozen list come from the base branch, and the pull request's code is never checked out, so a pull request cannot change its own guard.

**`scripts/release_gate.sh <sha> <repo>`**, adapted from the parent project's deploy gate. A commit passes when one of these holds:

1. it is the merge commit of a pull request whose final head commit has a green `ci` run with a successful `ci ok` job, and that head already contained `master`'s tip when it was merged, so the tested tree is the tree that landed, or
2. a manually dispatched (full) `ci` run is green on the commit itself.

A fast run on `master` is never accepted as proof. Agent pull requests are often merged slightly behind `master`, so the usual route to a release is `scripts/release.sh preview`: it dispatches the full CI on `master`'s tip, waits for green, runs the gate, and creates the release.

**Two channels.** A preview (`vX.Y.Z-preview.N`, a pre-release) ships after any merge, any number of times a day, and goes live on the owner's machine. A stable release (`vX.Y.Z`) is for users: `stable.yml` promotes, every Wednesday, the newest preview that is at least two days old. Agents ship previews only.

**`release.yml`**, on a published GitHub Release. `stable.yml` starts it by hand for the release it makes. Previews build one at a time and only the newest one waits.

1. **Gate:** the tag has the form `vX.Y.Z` or `vX.Y.Z-preview.N`, a stable release is the commit of a preview, the commit is on `master`, and `release_gate.sh` passes. The gate script is read from `master`, not from the tag.
2. **Build and publish:** universal macOS binaries for the CLI and, once it exists, the desktop app bundle. The tag is injected at build time as `SPIRAL_VERSION`, so no version file has to be edited to release. The archives and `SHA256SUMS` are attached to the release.
3. **Deliver** (self-hosted runner only, once `scripts/install.sh` exists): `scripts/deliver.sh` installs a preview, checks that `spiral --version` matches the tag, and moves the `deployed` marker tag to the released commit; it never replaces a newer version with an older one. If the check fails, `scripts/rollback.sh` runs and the job fails. A stable release is only test-installed into a temporary folder. `git log deployed..origin/master` lists what is merged and not yet delivered.

| Asset | Content |
|---|---|
| `spiral-<tag>-macos-universal.tar.gz` | `bin/spiral` |
| `Spiral-<tag>-macos-universal.zip` | `Spiral.app` |
| `SHA256SUMS` | checksums of the above |

**Install layout.** `scripts/install.sh` downloads a release, verifies the checksums, unpacks it into `$SPIRAL_HOME/versions/<tag>/`, runs a health check, and switches the `current` symlink atomically. `scripts/rollback.sh` switches it back. The delivery job and the reactor (Phase 3) use the same two scripts.

**What this accepts.** A self-hosted runner executes pull-request code on the owner's machine as the owner's user. That is already true of the builder agents, which run there with the same access. The repository stays private, pull requests from forks are not accepted, and agents cannot change the workflows, `scripts/ci.sh` or the release gate.

End to end, for one change: issue, builder run, pull request, `ci.yml` (full) and `guard.yml`, verifier status, feature-flag gate (D17), merge, `ci.yml` (fast), release policy, GitHub Release, `release.yml` gate, build, publish, deliver, health check, `deployed` marker or rollback.

### D17. Feature-flag gate: a merge is not a release (issue #238)

A pull request that changes user-facing behavior is held behind a named, defaulted-off flag, so an agent merge can land green and still ship nothing users can see until the flag is deliberately flipped.

- **The policy is factory code.** The gate's settings are the `[flags]` table of `factory.toml` (D9): the `user_paths` globs that make a diff user-facing, `exempt_paths` subtracted from them, the `naming` glob a flag name must match, `require` (off = observe, the same promotion shape as D10), and `enabled` - the single auditable site of every flip, one deliberate edit per release.
- **The declaration is the pull request.** The builder declares its gates with one `Flags:` line in the pull-request body, comma-separated names. A user-facing diff that declares nothing, or names something off the convention, parks the run (issue #238): a `flag_gate_parked` span records the hold, no `pr_merged` fact follows, and the item never reaches the release - so the issue stays open, the same no-close path the daemon guarantees (#16).
- **Flags evaluate strictly: absent means off.** The registry reads the policy's `enabled` list, `SPIRAL_FLAG_<NAME>` environment variables, or a `name = <bool>` config file; an empty registry (the default) keeps every feature dark, and a feature whose flag is configured nowhere can never become visible from its own merge.
- **The darkness is audited.** A gated merge appends a `flag_evaluated` companion to its `pr_merged` fact recording the flag and whether it was dark at merge time. The release audit trail answers "when did this turn on?" with the trace's dark-merge record plus the `factory.toml` diff that flipped it. `auto_flip` only computes when a flip is due; no flip is ever automatic.
- **The gate is opt-in per definition.** A factory with no `[flags]` table folds exactly as before, so existing definitions need no edit and the gate cannot appear uninvited.

## 3. Architecture

```mermaid
flowchart TB
  GH["GitHub<br/>issues, comments, PRs, CI runs, releases"]
  DMN["issue-agent daemon, Python, existing<br/>intake, queue, OpenCode runner"]
  FD["factory/factory.toml<br/>targets, modes, budgets, frozen paths"]
  TGT["Target repos and pipelines<br/>CI, release, deploy, runtime"]

  subgraph SP["Spiral, Rust workspace in rust/"]
    ING["Ingest adapters<br/>daemon.jsonl, ledger, run logs in spiral-store<br/>gh reads in spiral-exec"]
    TR[("Trace store<br/>append-only JSONL")]
    CORE["spiral-core, pure<br/>fold, decide, policies,<br/>scorecards, metrics, signatures"]
    EXE["spiral-exec<br/>gh, agent runs, health probes"]
    CLI["spiral-cli<br/>run, serve, verify, release-check, analyze"]
    APP["spiral-app, desktop<br/>egui views over spiral-core app state"]
  end
  OWN(["Owner<br/>optional, never blocks"])

  GH --> DMN
  DMN -- "daemon.jsonl, ledger, run logs" --> ING
  GH -- "PRs, CI, releases via gh" --> ING
  TGT -- "deploy and health results" --> ING
  ING --> TR
  TR --> CORE
  FD --> CORE
  CORE -- "actions" --> EXE
  EXE -- "commit status, feedback comment,<br/>release, rollback, improvement issue" --> GH
  EXE -- "health probes" --> TGT
  EXE -- "action spans" --> TR
  CLI --> CORE
  TR -- "read-only, every 2 s" --> APP
  CORE -- "view models" --> APP
  OWN --> APP
  APP -- "comment, hold, retrigger via gh" --> GH
```

How the four loops map onto this:

| Loop | Who runs it |
|---|---|
| Agent loop (model, tools, result) | the daemon's OpenCode run, later the Rust runner |
| Verification loop (grader, retry with feedback) | CI plus `spiral verify`, with the feedback comment re-triggering the builder |
| Event loop (trigger, system update, new events) | daemon intake, then release, watch, and rollback events flowing back as issues |
| Hill-climbing loop (traces, engine analysis, harness improvements) | trace store, scorecards, engine analysis, experiment ledger |

## 4. Implementation plan

Issues are opened in waves, in dependency order. The daemon runs one issue at a time in the order received, and each run merges its own PR, so an issue normally starts with its dependencies already on the default branch. Every issue also states its preconditions and stops with a summary when they are not met.

| ID | Phase | Issue | Depends on |
|---|---|---|---|
| F1 | 1 Foundation | Restructure `rust/` into the cargo workspace | #7 |
| F2 | 1 | Span schema and the JSONL trace store | F1 |
| F3 | 1 | Ingest adapter for the daemon log and ledger, `spiral ingest` | F2 |
| F4 | 1 | Work-item state fold and `/api/workitems` | F3 |
| F5 | 1 | Factory definition `factory/factory.toml` and the factory version | F2 |
| F6 | 1 | GitHub ingest adapter behind a trait | F3 |
| F7 | 1 | Run scorecard and `spiral score` | F4, F6 |
| V1 | 2 Verification | Acceptance-criteria parser and verdict types | F4 |
| V2 | 2 | Reactor: `spiral run` with decide, execute, idempotency, modes | F5, F6 |
| V3 | 2 | Verifier agent, `spiral/verify` commit status, retry and park | V1, V2 |
| R1 | 3 Release | Release policy and executor | V3 |
| R2 | 3 | Post-release watch and rollback | R1 |
| R3 | 3 | Escaped-defect linking and regression cases | F7 |
| H1 | 4 Hill climbing | Fleet metrics windows and dashboard section | F7 |
| H2 | 4 | Failure signatures and engine analysis that opens improvement issues | H1, V2 |
| H3 | 4 | Experiment ledger with keep or revert | H2 |
| D1 | 5 Absorb daemon | Rust intake: SSE, HMAC, dedupe, cooldown, cap, queue | V2 |
| D2 | 5 | Rust runner: agent spawn, model chain, timeout, reporter, cutover guide | D1 |
| A1 | A Desktop app | App shell: `spiral-app` crate, pure app state in core, headless UI tests | F4 |
| A2 | A | Fleet sidebar and work-item list with filters and search | A1 |
| A3 | A | Work-item detail: trace timeline, verdicts, scorecards | A2, F7 |
| A4 | A | Live run view with transcript blocks | A3 |
| A5 | A | Command palette and human actions through GitHub | A3 |
| A6 | A | Factory view: modes, budgets, metrics, experiments | A2, H1, V2 |
| A7 | A | macOS application bundle script | A1 |
| C1 | Delivery | Versioned install, health check, rollback, `spiral update` | F1 |

Suggested waves: (1) F1 to F7. (2) C1, A1 to A3, V1 to V3. (3) A4, A5, A7, R1 to R3. (4) H1 to H3, A6. (5) D1, D2.

Owner tasks that agents cannot do (D11):

- maintain `.github/workflows/`, `scripts/ci.sh` and `scripts/release_gate.sh` (all committed with this ADR),
- install the Rust toolchain, register a self-hosted runner for this repository, and set the repository variable `CI_RUNNER` (`docs/runner-setup.md`),
- create the labels `factory-improvement` and `hold`,
- provide the daemon reference snapshot under `docs/adr/0001/assets/daemon-snapshot/` before Phase 5,
- the Phase 5 cutover from the Python daemon to `spiral intake`.

## 5. Consequences

**Gained**

- Shipping needs no human step. The risk is carried by independent verification, staged capability modes, and rollback.
- One trace store answers what happened to an issue, and it is the input for automated improvement.
- A pure core makes the decision logic fully testable without network or processes.
- CI is one script. The same checks run by hand, for a pull request and for a merge, and no hosted minutes are needed once the runner is registered.
- The factory changes itself through the same gated path as any other change, so every improvement has a diff, a verdict, and a revert.

**Costs and risks**

- **The owner's machine is the CI.** When it is off or busy, pull requests wait. CI, the builder agents and the local models share its CPU and memory.
- **Pull-request code runs on the owner's machine** as the owner's user, as the builder agents already do. The repository must stay private.
- **Until a toolchain is installed where the builders run, every compile error costs a CI round trip.** Issues must be small.
- **Verifier quality is a new dependency.** A weak verifier passes bad work or parks good work. Escaped-defect linking (R3) is the check on it.
- **Rollback does not undo side effects.** `soak_paths` must be kept accurate per target.
- **Metrics at low volume are noisy.** Experiment decisions use trial windows counted in shipped items, and a small effect will not be detectable.
- **Two runtimes until Phase 5** (Python daemon and Rust Spiral), joined only by files and GitHub.
- **macOS only.** Release assets are built for macOS. There is no Linux build.
- **Unsigned app.** The bundle is signed ad hoc. A downloaded copy is quarantined by macOS until the attribute is cleared. Developer ID signing and notarisation are not in the plan. *Amended 2026-12-25 (owner decision):* the release workflow signs and notarizes once the signing secrets are set (`docs/runner-setup.md`), and stays ad hoc until then.
- **The UI framework changes between versions.** It is pinned to an exact version, and upgrades are their own issue.
- **Bounded polling of GitHub until Phase 5.**

## 6. Alternatives considered

| Alternative | Why not |
|---|---|
| Rewrite the daemon in Rust first | It is the tool building everything else, and it works. A failed cutover would stop the factory. It goes last. |
| Keep building in Python | The owner chose Rust. Issue #7 is already porting the dashboard. |
| A single crate with modules | The pure-core rule would be a convention only. Crate boundaries make the compiler enforce it. |
| SQLite as the trace store | Adds a native dependency and a build risk. JSONL is enough at this volume and readable by agents. Revisit when a full scan becomes slow. |
| An async runtime and an HTTP framework | Large dependency surface for a loopback tool with one reactor loop. `std` threads and `std::net` are enough. |
| Verifier as a GitHub Actions job | Hosted runners have no access to the local models. A commit status posted by Spiral gives the same merge gate. |
| Tauri (Rust backend, web UI in a webview) | The most mature option for polish and for an embedded terminal, but it adds a JavaScript toolchain and a second language. The owner wants Rust for the UI as well. |
| Iced (Elm-style, pure Rust) | A good architectural match, but its API changes a lot between releases, which costs build round trips for the builders. |
| GPUI (Zed's framework) | Closest to Warp's feel, but pre-1.0, thinly documented, and the hardest for the current models to write blind. |
| Dioxus desktop, Slint | A webview underneath (Dioxus), or a separate UI language and licence terms to manage (Slint). |
| CI on GitHub-hosted runners only | The owner wants CI to run locally, as the parent project does: no hosted minutes, a warm build cache, and delivery to the same machine. Hosted runners stay as the fallback while `CI_RUNNER` is unset. |
| A container-based local CI script outside GitHub Actions (the parent project's older `local-ci.sh`) | Its result is not attached to the pull request, so the builder's wait for green checks and the release gate would have nothing to read. The self-hosted runner gives local execution with the result on the pull request. |
| Human approval gates for plan, release, or improvements | Rejected by the autonomy goal. Replaced by verification, shadow modes, budgets, and rollback. |
| Adopt a hosted factory product | Local models, private repos, and loopback-only operation are requirements. |

## 7. Open questions

- Whether branch protection can require the `spiral/verify` status on this repo's plan. Without it the gate relies on the builder waiting for green checks.
- Which health signals each target exposes for the post-release watch.
- Whether replaying past issues in a sandbox is worth its cost before live trials. It is not in the plan above.
- Whether the desktop app should embed a terminal, as Warp does. It is not in the plan above.
- Whether the macOS builds should move to a self-hosted runner to save hosted minutes. That needs a runner that never executes pull-request code.

# Spiral: The Local-First Software Factory


<p align="center">
  <img src="docs/assets/spiral-logo-animated.gif" alt="Spiral logo: a spiral breaking out of its square, which tilts into a climbing helix and returns to the logo" width="200">
</p>

<p align="center">
  <a href="https://github.com/masoudghanbarii/spiral/actions/workflows/ci.yml"><img src="https://github.com/masoudghanbarii/spiral/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI status"></a>
  <a href="https://github.com/masoudghanbarii/spiral/actions/workflows/guard.yml"><img src="https://github.com/masoudghanbarii/spiral/actions/workflows/guard.yml/badge.svg?branch=master" alt="Frozen-path guard"></a>
  <a href="https://github.com/masoudghanbarii/spiral/releases/latest"><img src="https://img.shields.io/badge/releases-latest-blue?style=flat-square" alt="Latest release"></a>
  <a href="LICENSE-AGPL"><img src="https://img.shields.io/badge/license-AGPL--3.0%20%2B%20MIT-blue?style=flat-square" alt="License: AGPL-3.0 + MIT"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/rust-stable-orange?style=flat-square&logo=rust" alt="Rust stable"></a>
  <a href="https://github.com/emilk/egui"><img src="https://img.shields.io/badge/UI-egui-blue?style=flat-square" alt="egui UI"></a>
  <a href="https://github.com/masoudghanbarii/spiral/releases/latest"><img src="https://img.shields.io/badge/platform-macOS%20universal-black?style=flat-square&logo=apple" alt="macOS universal"></a>
</p>

<p align="center"><b>Design it on a canvas. Own it as YAML in Git. Run it with any agent.</b></p>

<p align="center"><i>Beyond the frame. The herd is linear. Spiral out.</i></p>

## The thesis

**Spiral is the local-first software factory you design on a canvas,
own as YAML in Git, and run with any agent under scoped credentials,
with proof for every step.**

- **Desktop native, written in Rust.** Your machine is the factory
  floor. Local runs are free and bring-your-own-key; cloud comes
  later as a runner location plus a thin control plane, same
  identity, metered on tokens and compute.
- **Projects are the hierarchy.** Each project holds its sessions,
  agents, skills and factory. Sessions are project-bound and never
  shared across projects; one project can run many sessions, each a
  different coding agent. Agents and skills can be shared across
  projects.
- **The factory line is a canvas and a file.** Drag blocks to design
  how software ships (prompt, coding agent, draft PR, review, gate,
  merge, documentation, release, notify), or edit
  `spiral.factory.yaml` in Git. Canvas and YAML round-trip
  losslessly. Use a shared blueprint template or your own line.
- **Safe hands.** Agents get scoped credentials, never master keys.
  Connectors hook up source systems (GitHub, GitLab, Jira, Linear,
  Slack, and more) with explicit permission scopes.
- **Proof for every step.** An append-only trace ledger records what
  each agent actually did, tied to the step ids in your YAML.
  Lifecycle visibility for the whole fleet: queued, in flight,
  finished, plus stream health, all local and loopback-only by
  default.

Sponsor Spiral: [github.com/sponsors/masoudghanbarii](https://github.com/sponsors/masoudghanbarii)

## What it can do

[`docs/capabilities.md`](docs/capabilities.md) is the generated index of every
shipped capability, linked to its issue, pull request and status. Each entry
comes from a small record in [`docs/features/`](docs/features/README.md); a
pull request that changes product code must add one (or state
`no-feature-record: <reason>`). The latest change digest lives in
[`docs/digest/`](docs/digest/).

## Run (local, loopback only)

```bash
spiral serve --port 8321
# from a checkout of this repo: cargo run -p spiral-cli -- serve --port 8321
# open http://127.0.0.1:8321
```

One data folder takes one `spiral serve`, one `spiral run` and one
`spiral intake`. A second of the same kind stops with a message that names
the process holding the folder; when that process ends, however it ends, the
next start takes over. Other commands are not affected.

Flags: `--port 8321`, `--bind 127.0.0.1` (loopback only - any other value
refuses with exit 2), `--ledger <path>`, `--logs-dir <dir>`,
`--daemon-log <path>`, `--daemon-dir <dir>`. Every flag has an env
override: `AGENT_DASHBOARD_PORT|BIND|LEDGER|LOGS_DIR|DAEMON_LOG|DAEMON_DIR`
(the daemon home is also discovered at <local checkout path>, or
`ISSUE_AGENT_DIR`). With no flags it reads, read-only:

- `<daemon>/logs/daemon.jsonl` (+ its `.1` rotation, plus the byte-identical
  `launchd.out.log` stdout mirror under the same dir - exact-duplicate lines
  are deduped);
- `<daemon>/state/ledger.json` (the daemon's `Ledger(LEDGER_PATH)` path) -
  auto-discovery of `ledger*.json` candidates under the daemon dir, all
  candidates listed in the payload as `ledger_sources`.

Malformed lines degrade to a `parse_errors` counter; the server never
crashes on a bad line. Missing sources (fresh machine) render empty
sections with `stream.health: "no-data"`. Huge logs are tail-read (last
5000 lines per file, last 2 MiB per file).

## Desktop app

Spiral is also a desktop app (issue #24, ADR-0001 [A1]). `spiral-app` is the
`eframe` window over the pure app state in
`rust/crates/spiral-core/src/app.rs`: a left **Fleet** sidebar, a central
**Work items** panel with the item count, a right **Inspector** shown only
while an item is selected, and a top bar with the stream health and the time
of the last ingest. A background thread reads the trace store through
`spiral-store` (never writes it); with no store yet the app shows
"No traces yet. Run `spiral ingest`."

```bash
cargo run   -p spiral-app   # open the window ("Spiral", dark theme)
cargo build -p spiral-app   # build only
cargo test  -p spiral-app   # headless UI tests (egui_kittest: no GPU, no window)
```

### Install the desktop app

Every release publishes `Spiral-<tag>-macos-universal.zip` (issue #32,
ADR-0001 D15): an archive of the `Spiral.app` bundle, built by
`scripts/bundle-macos.sh` from the universal `spiral-app` binary and signed
ad hoc. To install it on macOS:

```bash
# 1. download the application archive from the release
curl -LO https://github.com/masoudghanbarii/spiral/releases/download/vX.Y.Z/Spiral-vX.Y.Z-macos-universal.zip
# 2. unpack it - this produces Spiral.app
unzip Spiral-vX.Y.Z-macos-universal.zip
# 3. move the bundle into your local applications folder
mv Spiral.app ~/Applications/
```

Then open `Spiral` from `~/Applications`. Because the bundle is signed
ad hoc (no Developer ID; notarisation is out of scope per ADR-0001), macOS
Gatekeeper records a quarantine attribute on anything downloaded from the
internet and refuses the first launch with "cannot be opened because the
developer cannot be verified". Clear the attribute once, then open normally:

```bash
xattr -dr com.apple.quarantine ~/Applications/Spiral.app
```

Installing the CLI alongside it is [scripts/install.sh](#install-and-update)
below; the app bundle rides on the same release.

#### macOS permission prompts

The app reads only its own app-support folder
(`~/Library/Application Support/spiral/` on macOS): the trace store
`spiral ingest` writes and the app's settings live there, so a fresh
install plus `spiral ingest` plus opening the app needs no permission
prompt at all - and the app never reads anything under <local checkout root>
(the `spiral ingest` CLI is the only thing that touches the daemon).

The one prompt macOS may still show is a single descriptive dialog, on
the first-run setup's Project screen, saying why Spiral looks in
Desktop/Documents/Downloads there: that screen scans for your project
folders - the only pass it needs. Grant it to let the screen list your
projects, or press Skip. The bundle stays signed ad hoc (per ADR-0001),
so macOS cannot pin the grant across releases and may ask again after an
update - and always with the reason spelled out; nothing else is ever
prompted for.

## `/api/lifecycle` contract

```json
{
  "in_flight": [],
  "queue": [],
  "recent_runs": [],
  "stream": {"health": "up", "last_open": null, "last_error": null, "gap_s": null},
  "daemon": {"pid": 0, "version": 1, "model_chain": [], "uptime_s": 0.0},
  "parse_errors": 0
}
```

## API authorization

Every API route is credential-scoped (issue #124): the request's
credential must carry the route's `action:resource` scope before any
dispatch - the same check for the JSON endpoints, the run-log retrieval,
the trace download and the WebSocket stream upgrade.

**Scopes** are `action:resource` strings (`read:workitems`,
`write:runs`). Wildcards: `action:*` covers every action on one
resource, bare `*` covers everything. One route = one required scope;
a refusal answers JSON (`403`, body `{"error": "insufficient_scope",
"required_scope": "read:…"}`) and the route's handler never runs.

**Presenting a credential** - request headers:

- `X-Spiral-Scopes` - the presented scopes, comma-separated. Repeatable:
  **all occurrences merge** (a later header's tokens join the set, they
  are not lost).
- `X-Spiral-Key` - an API key from the registry file (at most one per
  request); its stored scopes and resource allow-list apply, joined by
  any `X-Spiral-Scopes` the request adds. An unknown key refuses
  (`401 {"error": "invalid_credential"}`).
- `X-Spiral-Resources` - a resource allow-list for a keyless
  presentation (items as `owner/repo#n`); a keyed credential's own
  allow-list always wins. An empty list is unrestricted.

**The default credential** - a request with no credential headers is
the loopback console: the shipped dashboard's own credential, which
holds the read scopes of every board route, the stream scope and
`read:provenance`, so the dashboard behaves exactly as before.

**Resource-scoped keys** - a key with a non-empty `resources` list is
pinned to those work items: item-scoped routes (`/api/runs/{item}/retry`,
`/api/runs/{item}/logs`, `/api/items/{item}/trace`, and the stream
subscribed with `?item=`) refuse any other item
(`403 {"error": "forbidden_resource"}`). Board-wide routes check the
resource name instead.

**Field gating** - the optional provenance fields
(`source_identity`, `source_label`, `creator_identity`, `origin_ticket`,
`created_by_run`, `created_by_automation`, `issue_url`) are stripped
from every serialized `items[]` row (board JSON and stream frames)
unless the credential also holds `read:provenance`. The trace download
requires `read:provenance` outright: its raw spans cannot be stripped
the way a serialization can.

**The registry file** - `api_credentials.json` under the store home
(`$SPIRAL_HOME`, default `~/.spiral`):

```json
{
  "credentials": [
    {
      "id": "automation-a",
      "key": "spk-a",
      "scopes": ["read:runs", "write:runs", "read:stream"],
      "resources": ["masoudghanbarii/spiral#122"]
    }
  ]
}
```

**Routes and required scopes**

| Route | Scope |
|---|---|
| `GET /api/lifecycle` | `read:lifecycle` |
| `GET /api/workitems` | `read:workitems` (plus `read:provenance` for the gated fields) |
| `GET /api/scorecards` | `read:scorecards` |
| `GET /api/experiments` | `read:experiments` |
| `GET /api/metrics` | `read:metrics` |
| `GET /api/stage_history` | `read:stage_history` |
| `GET /api/hooks` | `read:hooks` |
| `GET /api/runs/{item}/logs` | `read:runs` (+ resource) |
| `GET /api/items/{item}/trace` | `read:workitems` + `read:provenance` (+ resource) |
| `POST /api/runs/{item}/retry` | `write:runs` (+ resource) |
| `GET /api/stream` (WebSocket) | `read:stream` (+ resource when subscribed with `?item=`) |

`GET /`, `/index.html` and the favicon stay public; unknown routes stay
`404` with no credential required.

## Trigger rules and automation events (issue #131)

Ingested facts fold through user-defined trigger rules: each rule fires
one of the vocabulary's events (`pr_merged`, `pr_closed`, `pr_opened`,
`ci_completed`, `issue_labeled`, `issue_closed`, `issue_reopened`,
`release_published`, `queued`, `run_started`, `run_finished`), scoped
by repository, work item or label, and either moves the item's stage
(`move_stage` + `target_stage`) or only records the decision
(`record_only`). A rule of a pull-request event ships with its PR scope
filter configured automatically, and pull-request closures are gated by
the item's current merge handoff - the freshest merge's PR; a stale
PR's closure is skipped on the record (`SkippedStaleHandoff`) and never
blocks a later PR. Every decision lands in the dispatch table once per
`(rule, event)` - re-runs dedupe by id.

The artifact is strictly opt-in: without it the ingest pass adds no
line to its output and touches nothing. With it, after every ingest's
own JSON report line one `{"triggers": …}` line joins it with the
event pass's report (items the pass scanned, the events it folded,
the dispatches it appended, the handoffs and movements it made). The
artifact carries the rules table, the handoff pointers, the stage and
dispatch tables with per-stage-key indexes, and the schema
declaration:

```bash
spiral triggers up      # create or refresh the artifact (non-retroactive: cursors bootstrap at the newest existing span)
spiral triggers list    # the rules table, the handoff pointers and the counts
spiral triggers down    # remove the artifact whole - ingest keeps working exactly as before
```

The loopback dashboard reads and manages the rules too:

- `GET /api/triggers` - the rules table, the handoff pointers, the counts;
- `POST /api/triggers` - create one rule (`{"id": "...", "event": "...", "repo": "...",
  "item": "...", "label": "...", "target_stage": "...", "action": "move_stage"}`);
  `409` on a duplicate id, `400` on a rejected rule;
- `POST /api/triggers/update` - patch one rule by id (every field present
  is a change, every field absent kept; re-validated);
- `POST /api/triggers/delete` - remove one rule by id (`404` when gone).

The desktop app's `Triggers` screen shows the same rules with the
create/delete form.

## Layout

- `rust/` - the spiral cargo workspace (issue #11, ADR-0001 D2): five crates
  `crates/spiral-core` (pure lifecycle logic), `crates/spiral-store` and
  `crates/spiral-exec` (phase-2 adapter shells, documented from their ADR
  roles), `crates/spiral-cli` (the `spiral` binary: `spiral serve` is the
  loopback dashboard), and `crates/spiral-app` (the desktop app, issue
  #24) - tested by `cargo test` in `rust/` (see the Rust
  implementation section below)
- `tests/test_design_tokens.py` - pytest wires the design-token validator
  into CI (CI-only; hardware rule keeps pytest off this Mac)
- `.github/workflows/ci.yml` - CI on GitHub-hosted runners
- `docs/handoffs/` - driving handoffs in the house handoff style

## Direction

Spiral is becoming a Rust desktop app and an autonomous software factory. The decision record is [ADR-0001](docs/adr/0001-software-factory-in-rust.md), and its backlog is in [`docs/adr/0001/issues/`](docs/adr/0001/issues/). The factory definition is in [`factory/`](factory/).

## Status

Implemented (pairing, queue, stream health, CLI + config paths) and
CI-gated (`scripts/ci.sh full` on GitHub-hosted runners - `master` pushes +
PRs). Driving handoff:
`docs/handoffs/2026-12-09_agent_lifecycle_ui_handoff.md`. Release =
this repo's tagged artifact (no CD target; run locally per the section
above).

## Rust implementation (issues #7 and #11)

The dashboard is also rewritten in Rust - since issue #11, `rust/` is a
cargo workspace (`rust/Cargo.toml`) implementing ADR-0001 D2's four-crate
layout: pure core, I/O only at the edge, third-party dependencies limited
to serde / serde_json / toml (ADR-0001 D13). The dashboard originally
operates on JSON values directly (serde_json only, no derive) to preserve
the Python-reference dict semantics exactly. Issue #56 removed the Python
reference (`scripts/agent_dashboard.py` with its pure core
`scripts/agent_dashboard_core.py`, plus the pytest suites and the
`conftest.py` import bridge) once the Rust crates and the two suite files
named below were the single, complete copy of all of it:

- `rust/crates/spiral-core/` - `lifecycle` (issue #7's `core.rs`, moved
  here): the pure lifecycle builders (log parsing, run
  pairing/queue/stream/daemon builders, the `/api/lifecycle` assembly;
  identical contract keys, limits and flags, including
  `exited_not_recorded` / `stale_restart` / `runner_crashed` /
  `finished_without_started` handling, first-max tie-breaking and
  per-source log dedupe). No I/O, no clocks - time is a parameter, and the
  clock fallback lives in `spiral-cli`
- `rust/crates/spiral-cli/` - `serve`: the server layer (CLI/env options with the
  same flags and `AGENT_DASHBOARD_*` env names, loopback-only bind that
  refuses foreign binds with exit 2, the same source-discovery rules,
  2 MiB tail reads, one-thread-per-connection HTTP server with the same
  routes: `/`, `/index.html`, `/favicon.png`, `/favicon.ico`,
  `/api/lifecycle`, 404 JSON elsewhere, 501 for non-GET) - plus `page`,
  the dashboard page. The binary is `spiral` (`spiral serve` runs the
  dashboard)
- `rust/crates/spiral-store/` and `rust/crates/spiral-exec/` - library
  shells for the phase-2 adapters (ADR-0001 D2 roles in their crate doc
  comments), one smoke test each
- tests: `spiral-core/tests/core_tests.rs` and
  `spiral-cli/tests/server_contract.rs` - the lifecycle suites
  (20 + 8 tests, including live HTTP round-trips on an ephemeral port;
  originally 1:1 mirrors of the Python suites removed in #56), plus
  `spiral-core/tests/purity.rs` which fails when `spiral-core/src` stops
  being free of `std::fs` / `std::net` / `std::process` / clock use; CI
  runs both suites via `cargo test` in `scripts/ci.sh`

Run it:

```bash
cargo run -p spiral-cli -- serve --port 8321   # = `spiral serve`; binds 127.0.0.1 only
cargo test --workspace                          # the lifecycle suites
```

`spiral` with no subcommand prints usage and exits 2.

## Install and update

Delivery is pull-based (ADR-0001 D16): the machine fetches a published
release, checks it, and switches a symlink - rolling back is switching the
symlink back.

```bash
scripts/install.sh                 # latest release into ~/.spiral, switches it on
scripts/install.sh --tag v0.2.0 --no-switch   # a pinned tag, without switching
scripts/install.sh --preview       # the newest preview release
scripts/rollback.sh                # back to the version before the last switch
```

Both scripts default to `masoudghanbarii/spiral` and `$SPIRAL_HOME` (or
`~/.spiral`), verify every downloaded asset against the release's
`SHA256SUMS` (a mismatch is exit 3), health-check the binary (exit 4 when
`bin/spiral --version` does not print the tag, or when the desktop app cannot
paint its first frame), keep the five newest versions, and print one JSON line. The layout:

```
~/.spiral/
  versions/v0.1.0/   bin/spiral, Spiral.app when the release has it
  versions/v0.2.0/
  current            symlink -> versions/v0.2.0 (atomic rename switch)
  previous           the target current had at the last switch
```

Put the current version on your PATH and check the running one:

```bash
export PATH="$HOME/.spiral/current/bin:$PATH"
spiral --version          # the release build stamps SPIRAL_VERSION (no leading v)
spiral update --check     # {"current": ..., "latest": ..., "update_available": ...}
spiral update             # installs the latest release; needs `gh`, no checkout
```

When the desktop app crashes it writes a report to `crashes/` in the Spiral
home (`~/Library/Application Support/spiral` on macOS). The report stays on
your machine; attach it to an issue if you want it looked at.

A checksum mismatch or a failed health check installs nothing and leaves
`current` and the other versions untouched; a failed install's version
directory is removed. `scripts/tests/install_test.sh` covers all of this
with a fake `gh` and fixture archives - no network.

Documented deviations (strictly safer, unobservable with real daemon logs):
`to_epoch` accepts 1–9 fractional-second digits (a Python ≥3.11 shape) and
treats naive timestamps as UTC; non-finite epochs resolve to null instead of
poisoning sorts. The Rust implementation is the CI-facing one: issue #56
removed the Python reference once these Rust crates and suites carried every
behaviour and test of the original dashboard.

## Licensing

Spiral's reusable crates - `spiral-core`, `spiral-store`, and `spiral-exec` -
are licensed under the [MIT license](LICENSE-MIT).

The rest of the code in this repository - the `spiral-app` desktop app and the
`spiral-cli` binary - is licensed under the [AGPL v3](LICENSE-AGPL).

Bundled fonts under `rust/crates/spiral-app/assets/fonts/` ship under the SIL
Open Font License; their `*-OFL.txt` files are kept alongside them.

<!-- guard-verification marker 2026-12-14 (PR proves the static-runs-on fix; safe to close without merge) -->

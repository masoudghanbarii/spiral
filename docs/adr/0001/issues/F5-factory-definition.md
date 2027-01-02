title: [ADR-0001 F5] Load and validate factory/factory.toml, and stamp the factory version on spans

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D9, D10 and D11 first. They are the contract.

`factory/factory.toml` and `factory/invariants.toml` already exist in this repo. This issue adds the code that reads them. It does not change them.

## Preconditions

- `rust/crates/spiral-store/src` contains the `trace` module ([F2] is merged).
- `factory/factory.toml` and `factory/invariants.toml` exist on the default branch.

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `factory`), pure

- `Factory` and `Invariants` structs that deserialise the two files with `serde` and `toml`. Unknown keys are an error.
- `Mode` enum: `Off`, `Shadow`, `On`, parsed from `"off"`, `"shadow"`, `"on"`.
- `Factory::parse(toml_text)` and `Invariants::parse(toml_text)`.
- `validate(&Factory, &Invariants) -> Result<(), Vec<String>>` collects every problem:
  - `schema` is 1 in both files,
  - `trusted_authors` is not empty,
  - every budget is greater than zero and not above its ceiling in `invariants.toml` (`retries_per_item`, `run_minutes`, `runs_per_hour`, and `improve.max_open` against `improve_max_open`),
  - `models.chain` is not empty,
  - every `target.repo` has the form `owner/name` and no repo appears twice,
  - every path in `invariants.frozen.paths` also appears in `factory.frozen.paths`.
- `factory_version(files: &[(String, String)]) -> String`: sort the `(path, content)` pairs by path, feed `path`, a `0x00` byte, `content`, a `0x00` byte for each pair into FNV-1a 64-bit, and return the first 12 lowercase hex characters.
- `Factory::target(repo) -> Option<&Target>`.

### In `spiral-store` (module `factory_files`)

- `load_factory(repo_root) -> Result<(Factory, Invariants, String), LoadError>`: reads every regular file under `factory/` (recursively, paths relative to `factory/` with `/` separators), parses the two TOML files, validates, and returns the version.

### In `spiral-cli`

- `spiral factory check [--root <dir>]`: prints `{"ok": true, "version": "..."}` and exits 0, or prints `{"ok": false, "errors": [...]}` and exits 2.
- `spiral ingest` stamps the real factory version on the spans it creates. When the factory files cannot be loaded it uses `"unversioned"` and prints a warning to stderr.

## Acceptance criteria

- [ ] The committed `factory/factory.toml` and `factory/invariants.toml` parse and validate. A test loads them from the repo root.
- [ ] An unknown key in either file is rejected.
- [ ] A budget above its ceiling, an empty `trusted_authors`, a duplicate target, and an invalid mode string each produce a validation error, and all errors are reported together.
- [ ] `factory_version` returns 12 lowercase hex characters, is independent of the input order, and changes when any file content or path changes.
- [ ] `spiral factory check` exits 0 on the committed files and 2 on an invalid file.
- [ ] Spans written by `spiral ingest` carry the factory version in `factory`.
- [ ] Neither `factory/factory.toml` nor `factory/invariants.toml` is modified by this change.

## Out of scope

- `$SPIRAL_HOME/local.toml` (it arrives with the features that need it).
- Mode promotion (that is [V2]).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).

## HTTP request-body allowlist (#2909)

The factory definition above (`factory/factory.toml` targets, capability modes,
budgets, frozen paths) is the authority for what an agent run may do. A client
request body reaching `spiral serve` is untrusted input: it may select one of
the fields the route's handler legitimately reads from a client today, and
nothing else.

The shared sanitizer module is `spiral_core::request_sanitize` (pure, reusable
by the Rust intake/runner HTTP edge). `spiral_cli::serve::handle_conn` applies it
to every dispatched `POST` body **before** handler dispatch:

- Allowlist, never a denylist. Fields such as `tools`, `scopes`,
  `instructions`, `processors`, `memory` and `memory_options` are not on any
  route's allowlist and are stripped over HTTP. `actor` survives only on the
  routes whose v1 contract already requires it (`rename`, `pause`, `resume`,
  `stop`, `continue`, `cancel`).
- `schema_version` (the #292 envelope field) is always preserved so version
  negotiation and its refusals are unchanged. Opaque `extensions` are an
  in-process / future-version contract feature; at the HTTP boundary unknown
  fields are stripped instead of being folded into `span.attrs.extensions` or
  `rule.extensions` by `contract::classify_body`.
- Bodies with only allowlisted fields (plus empty, non-object or malformed
  bodies left for the handlers' own validation) pass through byte-identical, so
  existing allowlisted clients see identical behavior.
- The boundary is HTTP-only. Direct in-process callers of `api_*` handlers,
  `contract::classify_body` and the daemon ingestion path do not pass through
  `handle_conn` and keep their exact signatures and semantics.
- Whenever fields are stripped, the HTTP edge appends a span of kind
  `http_body_sanitized` (`stage: intake`, `source: spiral`) to the trace store
  (item trace when the route/body names a valid item, fleet trace otherwise)
  with `attrs` `route`, `method`, `stripped_fields` (sorted names) and
  `stripped_count`. Body values and stripped values are never logged. Span
  persistence is fail-soft: sanitization already happened in memory.

Allowlist source of truth: `BODY_ROUTES` in
`rust/crates/spiral-core/src/request_sanitize.rs`. Routes whose handlers read
no body fields accept an empty allowlist.

| Route (method `POST` for all) | Client-settable fields |
| --- | --- |
| `/api/runs/{item}/retry` | `follow_up`, `note` |
| `/api/runs/{item}/force-start` | `note`, `operator` |
| `/api/runs/{item}/rename` | `actor`, `expected_revision`, `note`, `operator`, `title` |
| `/api/runs/{item}/archive` | `confirm`, `operator` |
| `/api/runs/{item}/restore` | `operator` |
| `/api/runs/{item}/agent_archive` | `caller_run`, `confirm`, `reason`, `result`, `run` |
| `/api/runs/{item}/pause` | `actor`, `command`, `lease_id`, `reason` |
| `/api/runs/{item}/stop` | `actor`, `idempotency_key`, `reason` |
| `/api/runs/{item}/continue` | `actor`, `follow_up`, `idempotency_key`, `reason` |
| `/api/runs/{item}/resume` | `actor`, `command`, `follow_up`, `idempotency_key`, `lease_id`, `reason` |
| `/api/runs/{item}/cancel` | `actor`, `command`, `lease_id`, `reason` |
| `/api/items/{item}/chat` | `action`, `answer`, `approve`, `ask`, `author`, `confirm_request_id`, `identity`, `question_id`, `request_id`, `run`, `text` |
| `/api/reviews` | `decision`, `item`, `reviewer`, `token` |
| `/api/triggers` | `action`, `enabled`, `event`, `id`, `item`, `label`, `repo`, `target_stage` |
| `/api/corrupted_items/delete` | `id`, `reason` |
| `/api/error_slots/clear` | `agent_role` |
| `/api/error_slots/reset` | *(none — body ignored)* |
| `/api/triggers/update` | `action`, `enabled`, `event`, `id`, `item`, `label`, `repo`, `target_stage` |
| `/api/triggers/delete` | `id`, `reason` |
| `/api/factory/specs` | `confirm`, `confirm_token`, `id`, `member_protected`, `name`, `op`, `owned_resources`, `spec` |
| `/api/factory/outcomes` | `detail`, `op`, `spec_id`, `spec_version`, `stream` |
| `/api/stage_action` | `from`, `item`, `reason`, `run`, `to`, `urgent` |
| `/api/mcp` | `id`, `jsonrpc`, `method`, `params` |
| `/api/sessions/open` | `item`, `parent_run` |
| `/api/sessions/turn` | `role`, `session_id`, `text` |
| `/api/sessions/close` | `reason`, `session_id` |
| `/api/sessions/confirm` | `class`, `session_id`, `token`, `tool`, `ttl_seconds` |
| `/api/sessions/action` | `claimed`, `class`, `payload`, `request_id`, `session_id`, `tool` |
| `/api/batch` | `batch_id`, `concurrency`, `items`, `max_prs_per_repo`, `retry_limit`, `timeout_secs`, `window_secs`, `worktree_root` |
| `/api/auth/sessions` | `ttl_seconds` |
| `/api/auth/sessions/revoke` | `token_id` |
| `/api/pr_import` | `dry_run`, `limit`, `line`, `repo` |
| `/api/pipelines` | `name`, `schema`, `script_version`, `steps` |
| `/api/pipelines/delete` | `name`, `reason` |
| `/api/manifest` | `capabilities`, `component`, `optional_fields`, `schema_version` |
| `/api/questions/answer` | `answer`, `token` |
| `/api/inbox/read` | `ids` |
| `/api/user_state` | `cas`, `key`, `namespace`, `ts`, `value` |
| `/api/desktop/register` | `id`, `name` |
| `/api/desktop/result` | `command_id`, `host`, `status` |
| `/api/desktop/open-folder` | `item`, `path` |
| `/api/switch/confirm` | `source` |
| `/api/switch/rollback` | *(none — body ignored)* |
| `/api/switch/preview` | `source` |
| `/api/aliases` | `alias`, `item` |
| `/api/aliases/clear` | `item` |
| `/api/pending_replies` | `content`, `target` |
| `/api/pending_replies/settle` | `correlation_key` |
| `/api/pending_replies/{id}/retry` | *(none — body ignored)* |
| `/api/operations` | `class` |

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

# Contributing to Spiral

Thanks for helping build Spiral. This is a small, test-first repository: every
pull request runs the full suites once, on the pull request, and merges only
on green.

## Workflow

1. Branch from `master` (`ship/<topic>` or `feature/<topic>`).
2. Make the change, with tests for new behavior.
3. Run the fast checks locally: `scripts/ci.sh fast`.
4. Open the pull request and fill in the template.
5. Wait for the full CI run; a red check is a work item, not a review comment.

## Feature records

A pull request that changes product code (`rust/`, `scripts/`, `factory/`,
`design/`, `labels.yml` — exact paths in `docs/features/config.yml`) must add
`docs/features/<issue>-<slug>.md` and regenerate the capability index:

```bash
scripts/gen_capabilities.py   # rewrites docs/capabilities.md
```

If the change has no user-visible effect, state it in the pull request
description instead:

```
no-feature-record: <reason>
```

`scripts/ci.sh fast` checks this before you push, against `origin/master`. It cannot
see the description yet, so put the opt-out line in a commit message as well.

`scripts/check_feature_record.py` enforces both routes; `docs/features/README.md`
has the field table and examples.

## Architecture and design

- [ADR-0001](docs/adr/0001-software-factory-in-rust.md) — the accepted design.
- [DESIGN.md](DESIGN.md) — design tokens and the component rules.
- [docs/capabilities.md](docs/capabilities.md) — what the product can do today.
- [docs/INDEX.md](docs/INDEX.md) — handoffs and decision records.

The Rust workspace lives in `rust/`; `scripts/ci.sh` is the single CI entry
point. Do not weaken a check in `scripts/ci.sh` to make a pull request green.

## Commit and release

Commits are conventional (`feat(area):`, `fix(area):`, `docs:`). Merging to
`master` does not deploy. `scripts/release.sh preview` ships a green `master` to
the owner's machine, any number of times a day. Users get a stable release once a
week, on Wednesday, promoted from a preview that is at least two days old. The
release pipeline (ADR-0001 D14-D16) proves the commit either way.

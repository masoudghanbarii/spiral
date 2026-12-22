---
issue: 172
pr: 830
area: verify
status: shipped
date: 2026-12-17
---
# The ingest pass enforces the PR-to-issue linkage (#172)

Every pull request the daemon folds now carries the right closing reference
to its source issue. A body without one gets `Closes #N` appended, a
reference naming the wrong issue is corrected in place, and a correct one is
left untouched — never duplicated. The action lands as a `pr_linkage` audit
span that names the action and the before/after body digests, never the
bodies, so the trace answers "why did this pull request's body change"
without storing its text.

A body write that fails through three bounded attempts parks the item: a
diagnostic `parked` span, a counted error, and nothing past the gate read or
published for it that pass — the failure is never silent. A retry that gets
through leaves no mark. A source issue already closed still receives its
reference, with the closed state riding the span as the warning, and a pull
request that already carries the correct reference records `found` and never
writes to GitHub at all.

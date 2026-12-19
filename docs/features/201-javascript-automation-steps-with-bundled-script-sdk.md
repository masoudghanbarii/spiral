---
issue: 201
pr: 758
area: runs
status: shipped
date: 2026-12-16
---
# JavaScript automation steps with a bundled runner SDK and interpreter (#201)

Pipelines gain a `script` step: a short JavaScript program the runner executes in-process under a
deliberately small dialect — declarations, loops, conditionals, JavaScript's operators and
coercions, object/array literals, `Math`/`JSON` helpers — where everything outside it is a loud
parse error, never a silent reinterpretation. The SDK is the new `spiral-script` crate.
Scripts reach the world only through seven `spiral.*` calls — queue inspection, item reads, note
and metrics spans, verdicts, park and retry requests — each permission-checked at the seam
against the shared action catalog and each costing one operation from the script's own budget
(`script_seconds`, `script_operations`), so a script can neither touch what the run's permissions
deny nor hang. Steps carry declared, typed `inputs` the literal resolver substitutes into the
source — escaped and inert, never re-scanned as code.
Every script-bearing definition stamps `script_version` at save, so a reader reverted past a
script dialect meets a loud refusal; the `modes.script` ladder (`off` | `shadow` | `on`) gates
what a run performs: refusals, recorded rehearsals, or the invoking task's exact permissions.

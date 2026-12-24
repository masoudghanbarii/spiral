#!/usr/bin/env python3
"""Pin lint for the CI/CD workflow `uses:` references (issue #362).

The workflows are owner-maintained (ADR-0001 D11), so this check does
not rewrite them — it *verifies* them: every `uses:` reference in the
workflow files must be pinned to an immutable target.

Rules:

- Branch-like refs (`@main`, `@master`, `@latest`, or any ref that is
  not a full 40-hex commit SHA and not in the baseline) are a hard
  failure: a branch can move under a release run.
- Mutable tag refs (`@v7`, `@v4`, ...) are allowed only when listed in
  the baseline file (`scripts/workflow_pin_baseline.txt`) AND mapped to
  a concrete commit SHA in the audit report
  (`docs/audit/workflow-pins.md`). The audit report is the migration
  record: each baselined ref names the SHA it was resolved to, so a
  reviewer can see exactly what the tag meant when it was baselined.
- A baseline entry that no longer appears in the workflows is a stale
  entry: it is reported and fails the check, so the baseline never
  rots.

Usage:

    python3 scripts/check_workflow_pins.py [--workflows DIR] [--baseline FILE]

Exit codes: 0 = all refs pinned or baselined; 1 = violations found.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

# One `uses:` line, with or without a leading `- ` (list item) or extra
# indentation. The reference is the last whitespace-delimited token.
USES_RE = re.compile(r"^\s*(?:-\s*)?uses:\s*(\S+)")

# A full commit SHA: 40 hex characters. Immutable by definition.
SHA_RE = re.compile(r"^[0-9a-f]{40}$")

# Refs that are never acceptable, whatever the baseline says.
BRANCH_LIKE_REFS = {"main", "master", "latest", "head", "default"}

AUDIT_REPORT = "docs/audit/workflow-pins.md"


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--workflows",
        default=".github/workflows",
        help="directory of workflow YAML files (default: .github/workflows)",
    )
    parser.add_argument(
        "--baseline",
        default="scripts/workflow_pin_baseline.txt",
        help="baseline file of allowed mutable refs",
    )
    return parser.parse_args(argv)


def load_baseline(path: Path) -> set[str]:
    """The baseline's allowed mutable refs, one per line.

    Blank lines and `#` comments are ignored. A malformed line (no
    `repo/action@ref` shape) is a hard failure: the baseline is a
    security control, not a suggestion.
    """
    if not path.exists():
        return set()
    refs: set[str] = set()
    for number, line in enumerate(path.read_text().splitlines(), start=1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if "@" not in line or line.count("@") != 1:
            raise SystemExit(
                f"{path}:{number}: baseline entry {line!r} is not a "
                f"`repo/action@ref` reference"
            )
        refs.add(line)
    return refs


def scan_workflow(path: Path) -> list[tuple[int, str]]:
    """Every `(line_number, ref)` `uses:` reference in one workflow."""
    found: list[tuple[int, str]] = []
    for number, line in enumerate(path.read_text().splitlines(), start=1):
        match = USES_RE.match(line)
        if match:
            found.append((number, match.group(1)))
    return found


def check(workflows_dir: Path, baseline_path: Path, repo_root: Path) -> int:
    if not workflows_dir.is_dir():
        print(f"error: workflow directory not found: {workflows_dir}", file=sys.stderr)
        return 1
    baseline = load_baseline(baseline_path)

    audit_path = repo_root / AUDIT_REPORT
    audit_text = audit_path.read_text() if audit_path.exists() else ""

    violations: list[str] = []
    seen_refs: set[str] = set()
    workflow_files = sorted(workflows_dir.glob("*.yml")) + sorted(
        workflows_dir.glob("*.yaml")
    )
    if not workflow_files:
        print(f"error: no workflow files in {workflows_dir}", file=sys.stderr)
        return 1

    for workflow in workflow_files:
        for number, ref in scan_workflow(workflow):
            seen_refs.add(ref)
            if "@" not in ref:
                violations.append(
                    f"{workflow}:{number}: `{ref}` has no ref at all — "
                    f"pin it to a commit SHA"
                )
                continue
            repo, _, target = ref.rpartition("@")
            if SHA_RE.match(target):
                continue  # immutable: a full commit SHA
            if target in BRANCH_LIKE_REFS:
                violations.append(
                    f"{workflow}:{number}: `{ref}` points at a moving "
                    f"branch ({target}) — pin it to a commit SHA"
                )
                continue
            if ref not in baseline:
                violations.append(
                    f"{workflow}:{number}: `{ref}` is a mutable ref and "
                    f"is not in the baseline ({baseline_path}) — pin it "
                    f"to a commit SHA, or baseline it deliberately"
                )
                continue
            # Baselined: the audit report must map it to a SHA.
            if ref not in audit_text:
                violations.append(
                    f"{workflow}:{number}: `{ref}` is baselined but "
                    f"{AUDIT_REPORT} does not mention it — the baseline "
                    f"entry has no SHA resolution record"
                )

    # Stale baseline entries: baselined refs that no workflow uses.
    for ref in sorted(baseline - seen_refs):
        violations.append(
            f"{baseline_path}: `{ref}` is baselined but no workflow "
            f"uses it — remove the stale entry"
        )

    if violations:
        print("workflow pin violations:", file=sys.stderr)
        for violation in violations:
            print(f"  - {violation}", file=sys.stderr)
        return 1
    print(
        f"workflow pins OK: {len(seen_refs)} distinct refs across "
        f"{len(workflow_files)} workflows, {len(baseline)} baselined"
    )
    return 0


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    repo_root = Path(__file__).resolve().parent.parent
    return check(
        repo_root / args.workflows,
        repo_root / args.baseline,
        repo_root,
    )


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

"""The declared test matrix (issue #362, deliverable 8): the
declaration in `factory/test-matrix.toml` must match the CI it
describes — the step names `scripts/ci.sh` emits per mode, and the
suites on disk each test-running step covers. Drift in either
direction fails here: a step or suite added without a declaration, or
a declaration ci.sh no longer runs (or whose files no longer exist).
The frozen CI driver is the source of truth; the matrix records the
contract it is held to, and this test keeps the record honest.

Standard library only (tomllib, Python >= 3.11 — the same floor
`scripts/ci.sh`'s factory-files parse step already requires); runs
under `scripts/ci.sh` (pytest on tests/).
"""

import fnmatch
import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MATRIX = ROOT / "factory" / "test-matrix.toml"
CI = ROOT / "scripts" / "ci.sh"
WORKSPACE = ROOT / "rust" / "Cargo.toml"


def load_matrix():
    with MATRIX.open("rb") as fh:
        return tomllib.load(fh)


def ci_source():
    return CI.read_text(encoding="utf-8")


def function_body(source, name):
    """The body of a bash function in ci.sh: from `name() {` to the
    first line that is exactly `}` (ci.sh functions close at column 0;
    their inner blocks are if/fi and do/done, never nested braces).
    One-liner functions (`name() { ...; }` on a single line, like
    check_tests) return that line."""
    lines = source.splitlines()
    header = f"{name}() "
    for index, line in enumerate(lines):
        if not line.startswith(header):
            continue
        if line.endswith("}"):
            return line
        body = []
        for follow in lines[index + 1:]:
            if follow == "}":
                return "\n".join(body)
            body.append(follow)
        raise AssertionError(f"ci.sh function {name} never closes")
    raise AssertionError(f"ci.sh lost function {name}")


def step_names(body):
    """The `step "<name>"` identifiers a ci.sh function emits."""
    return re.findall(r'step "([^"]+)"', body)


def relative_globs(pattern):
    return sorted(
        path.relative_to(ROOT).as_posix() for path in ROOT.glob(pattern)
    )


def test_fast_steps_match_ci():
    """Every step ci.sh's run_fast emits is declared, and nothing
    declared is not emitted (set equality, both directions)."""
    matrix = load_matrix()
    declared = set(matrix["fast"]["steps"])
    actual = set(step_names(function_body(ci_source(), "run_fast")))
    missing = sorted(actual - declared)
    extra = sorted(declared - actual)
    assert not missing and not extra, (
        "fast-mode steps drifted from ci.sh: "
        f"undeclared in matrix: {missing}; not in ci.sh: {extra}"
    )


def test_full_steps_match_ci():
    """Same alignment for run_full's own steps (it calls run_fast
    first, so the fast steps are not repeated in its body)."""
    matrix = load_matrix()
    declared = set(matrix["full"]["steps"])
    actual = set(step_names(function_body(ci_source(), "run_full")))
    missing = sorted(actual - declared)
    extra = sorted(declared - actual)
    assert not missing and not extra, (
        "full-mode steps drifted from ci.sh: "
        f"undeclared in matrix: {missing}; not in ci.sh: {extra}"
    )


def test_full_extends_fast():
    """The matrix's `full` section documents run_full as fast-plus;
    ci.sh must actually call run_fast from run_full."""
    body = function_body(ci_source(), "run_full")
    assert re.search(r"^\s*run_fast\s*$", body, re.MULTILINE), (
        "ci.sh's run_full no longer calls run_fast; the matrix's "
        "'full = fast plus these steps' contract is stale"
    )


def test_script_tests_suite_matches_disk_and_ci():
    """The declared script-test suites are exactly the files on disk,
    and every declared file matches the glob ci.sh's check_script_tests
    iterates (a declared suite ci.sh's glob would skip is a phantom)."""
    matrix = load_matrix()
    declared = set(matrix["suites"]["script_tests"])
    body = function_body(ci_source(), "check_script_tests")
    glob_match = re.search(r"for t in (\S+); do", body)
    assert glob_match, "ci.sh's check_script_tests lost its file loop"
    pattern = glob_match.group(1)
    on_disk = set(relative_globs(pattern))
    missing = sorted(on_disk - declared)
    extra = sorted(declared - on_disk)
    assert not missing and not extra, (
        f"script-test suites drifted from {pattern}: "
        f"undeclared in matrix: {missing}; declared but not on disk: {extra}"
    )
    skipped = sorted(
        name for name in declared if not fnmatch.fnmatchcase(name, pattern)
    )
    assert not skipped, f"declared suites ci.sh's glob skips: {skipped}"


def test_pytest_suite_matches_disk_and_ci():
    """The declared pytest files are exactly the tests/test_*.py on
    disk, and ci.sh's check_pytest still points pytest at tests/."""
    matrix = load_matrix()
    declared = set(matrix["suites"]["pytest"])
    body = function_body(ci_source(), "check_pytest")
    assert "pytest tests" in body, (
        "ci.sh's check_pytest no longer runs pytest on tests/; the "
        "matrix's pytest suite declaration is stale"
    )
    on_disk = set(relative_globs("tests/test_*.py"))
    missing = sorted(on_disk - declared)
    extra = sorted(declared - on_disk)
    assert not missing and not extra, (
        "pytest suites drifted from tests/test_*.py: "
        f"undeclared in matrix: {missing}; declared but not on disk: {extra}"
    )
    misnamed = sorted(
        name
        for name in declared
        if not fnmatch.fnmatchcase(name, "tests/test_*.py")
    )
    assert not misnamed, f"declared files pytest would not collect: {misnamed}"


def test_rust_crates_suite_matches_disk_and_ci():
    """The declared crates are exactly the workspace crates with a
    tests/ directory, every declared crate is a workspace member (so
    `cargo test --workspace` really covers it), and ci.sh's check_tests
    still runs the workspace."""
    matrix = load_matrix()
    declared = set(matrix["suites"]["rust_crates"])
    body = function_body(ci_source(), "check_tests")
    assert "cargo test --workspace" in body, (
        "ci.sh's check_tests no longer runs cargo test --workspace; the "
        "matrix's rust-crate suite declaration is stale"
    )
    members = set()
    with WORKSPACE.open("rb") as fh:
        workspace = tomllib.load(fh)
    for member in workspace["workspace"]["members"]:
        prefix, _, name = member.rpartition("/")
        assert prefix == "crates", f"unexpected workspace member path: {member}"
        members.add(name)
    on_disk = {
        path.name
        for path in (ROOT / "rust" / "crates").iterdir()
        if path.is_dir() and (path / "tests").is_dir()
    }
    missing = sorted(on_disk - declared)
    extra = sorted(declared - on_disk)
    assert not missing and not extra, (
        "rust crate suites drifted from rust/crates/*/tests/: "
        f"undeclared in matrix: {missing}; declared but without tests: {extra}"
    )
    outside = sorted(declared - members)
    assert not outside, (
        f"declared crates are not workspace members (cargo test --workspace "
        f"would skip their tests): {outside}"
    )
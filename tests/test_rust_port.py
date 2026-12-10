"""Bridge tests for the Rust port of the dashboard (issue #7: rewrite in
Rust, `rust/` crate). Runs the crate's own suites when a Rust toolchain is
available; on CI runners without cargo the tests skip (skipped tests count
as passed, so pytest exits green either way)."""

import shutil
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
RUST_DIR = ROOT / "rust"
MANIFEST = RUST_DIR / "Cargo.toml"

cargo = shutil.which("cargo")

pytestmark = pytest.mark.skipif(
    cargo is None or not MANIFEST.is_file(),
    reason="Rust toolchain (cargo) or rust/ crate not available",
)


def run_cargo(test_target):
    proc = subprocess.run(
        [cargo, "test", "--manifest-path", str(MANIFEST),
         "--test", test_target, "--", "--quiet"],
        capture_output=True, text=True,
    )
    detail = (proc.stdout + "\n" + proc.stderr).strip()
    assert proc.returncode == 0, f"cargo test --test {test_target} failed:\n{detail}"


def test_rust_core_suite():
    """Mirror of tests/test_agent_dashboard_core.py, compiled and run in Rust."""
    run_cargo("core_tests")


def test_rust_server_contract():
    """Mirror of tests/test_server_contract.py, compiled and run in Rust."""
    run_cargo("server_contract")

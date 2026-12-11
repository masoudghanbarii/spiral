"""Wires the design-token validator into CI (issue #45).

`scripts/ci.sh` runs pytest on `tests/test_*.py`, so this test runs
`scripts/validate_design_tokens.py` there. Standard library only.
"""

import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "validate_design_tokens.py"


def test_design_tokens_valid():
    proc = subprocess.run(
        [sys.executable, str(SCRIPT)],
        capture_output=True, text=True,
    )
    detail = (proc.stdout + proc.stderr).strip()
    assert proc.returncode == 0, detail

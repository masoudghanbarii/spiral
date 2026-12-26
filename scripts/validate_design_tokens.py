#!/usr/bin/env python3
"""Validate Spiral's design tokens (issue #45).

Checks that `design/tokens.json` parses as JSON, holds every token with the
exact value DESIGN.md records, uses only well-formed hex colors (uppercase,
#RRGGBB), and that `DESIGN.md` links the token file and its work-item state
mapping covers every `ItemState` variant (`spiral-core::state`).

Standard library only. Wired into CI through the pytest step
(`tests/test_design_tokens.py`); safe to run by hand:

    python3 scripts/validate_design_tokens.py
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TOKENS = ROOT / "design" / "tokens.json"
DESIGN = ROOT / "DESIGN.md"

# The recorded source of truth: tokens.json must match this exactly.
EXPECTED = {
    "color": {
        "ground": "#09090B", "surface1": "#0F0F12", "surface2": "#16161A",
        "surface3": "#1E1E24", "border": "#2A2A31", "borderStrong": "#34343C",
        "text": "#F4F1EA", "textSoft": "#A8A59C", "textMuted": "#8A877E",
        "gold100": "#FFE08A", "gold300": "#FFD34D", "gold400": "#FFC21A",
        "gold500": "#F5A800", "gold600": "#CC8A00", "gold700": "#8F5F00",
        "gold900": "#3A2800", "onGold": "#1A1200",
        "success": "#86A98F", "warning": "#C9904F", "error": "#C96F63",
        "info": "#8B95A7",
        # Window-chrome dots, read from the Kite title-bar frame. These are
        # macOS traffic lights, not semantic status: the palette keeps its
        # muted success/warning/error values for glyphs and chips.
        "chromeClose": "#F87171", "chromeMinimize": "#FFC21A",
        "chromeZoom": "#4ADE80",
        # The Settings toggle's knob, drawn plain white in every frame.
        "knob": "#FFFFFF",
        # The Spiral mark, as the Kite branding frame draws it.
        "logoGround": "#050506", "logoSquare": "#6B7280",
        "logoMark": "#FFFFFF",
    },
    "alpha": {"goldSelection": 0.14, "goldFocusRing": 0.25, "goldWash": 0.08,
              "disabled": 0.5},
    "font": {"display": "Space Grotesk", "ui": "Inter", "mono": "JetBrains Mono"},
    "type": {
        "display": {"size": 32, "line": 36, "weight": 700, "family": "display"},
        "title": {"size": 22, "line": 28, "weight": 700, "family": "display"},
        "heading": {"size": 16, "line": 22, "weight": 600, "family": "ui"},
        "body": {"size": 14, "line": 20, "weight": 400, "family": "ui"},
        "label": {"size": 12, "line": 16, "weight": 500, "family": "ui"},
        "code": {"size": 13, "line": 20, "weight": 400, "family": "mono"},
        "caption": {"size": 11, "line": 14, "weight": 500, "family": "ui"},
        "micro": {"size": 10, "line": 14, "weight": 400, "family": "mono"},
        "badge": {"size": 10, "line": 14, "weight": 700, "family": "ui"},
        "sidebarTitle": {"size": 15, "line": 20, "weight": 700, "family": "display"},
        # Read from the Settings and Menus frames, which have no variable for
        # them: control text, and a page's and a section's title.
        "control": {"size": 13, "line": 16, "weight": 400, "family": "ui"},
        "pageTitle": {"size": 26, "line": 34, "weight": 700, "family": "display"},
        "sectionTitle": {"size": 17, "line": 22, "weight": 700, "family": "display"},
    },
    "space": {"s1": 4, "s2": 8, "s3": 12, "s4": 16, "s5": 24, "s6": 32, "s7": 48},
    "radius": {"sm": 4, "control": 6, "md": 8, "lg": 12, "xl": 16},
    "elevation": {
        "raised": "one surface step up plus a 1px border",
        "floating": {"offsetY": 12, "blur": 32, "color": "#000000", "alpha": 0.6},
        "focus": {"border": "gold400", "ringWidth": 3, "ringAlpha": 0.25},
    },
    "motion": {
        "fastMs": 90, "baseMs": 160, "slowMs": 280, "easeOut": [0.2, 0.8, 0.2, 1],
        "spinnerMs": 1600, "revealMs": 1800, "glowMs": 2400, "helixLoopMs": 9000,
    },
    "control": {"heightSm": 28, "heightMd": 36, "heightLg": 44, "minTouch": 44},
}

# Every ItemState variant with the color token DESIGN.md's mapping table gives
# it (the mapping from the issue; keep in step with spiral-core::state).
STATE_COLORS = {
    "Seen": "textSoft", "Queued": "textSoft",
    "Building": "gold400", "Verifying": "info",
    "Merged": "success", "Released": "success", "Live": "success",
    "Closed": "textMuted", "Answered": "textMuted",
    "Failed": "error", "RolledBack": "error",
    "Parked": "warning",
}

HEX_OK = re.compile(r"^#[0-9A-F]{6}$")
HEXISH = re.compile(r"^#[0-9a-fA-F]{1,8}$")


def walk(node, path=()):
    """Yield (path, value) leaves of a nested dict/list structure."""
    if isinstance(node, dict):
        for key, value in node.items():
            yield from walk(value, path + (key,))
    elif isinstance(node, list):
        for index, value in enumerate(node):
            yield from walk(value, path + (index,))
    else:
        yield path, node


def compare(expected, actual, path, problems):
    """Report missing keys, extra keys and value mismatches, recursively."""
    if isinstance(expected, dict):
        if not isinstance(actual, dict):
            problems.append(f"{'.'.join(map(str, path))}: expected object")
            return
        for key in expected:
            if key not in actual:
                problems.append(f"{'.'.join((*path, key))}: missing token")
            else:
                compare(expected[key], actual[key],
                        path + (key,), problems)
        extra = set(actual) - set(expected)
        for key in sorted(extra):
            problems.append(f"{'.'.join((*path, key))}: unexpected extra token")
        return
    if isinstance(expected, list):
        if not isinstance(actual, list) or len(actual) != len(expected):
            problems.append(f"{'.'.join(map(str, path))}: expected {expected!r}")
        elif actual != expected:
            problems.append(f"{'.'.join(map(str, path))}: {actual!r} != {expected!r}")
        return
    if actual != expected:
        problems.append(f"{'.'.join(map(str, path))}: {actual!r} != {expected!r}")


def check_hex_values(tokens, problems):
    """Every hex-looking string must be uppercase #RRGGBB."""
    for path, value in walk(tokens):
        text = value if isinstance(value, str) else ""
        if value == "#" or HEXISH.match(text) or text.startswith("#"):
            if not HEX_OK.match(text):
                problems.append(
                    f"{'.'.join(map(str, path))}: malformed hex color {value!r}"
                    " (want uppercase #RRGGBB)")


def check_design_md(problems):
    text = DESIGN.read_text(encoding="utf-8") if DESIGN.is_file() else ""
    if not text:
        problems.append("DESIGN.md: missing")
        return
    if "design/tokens.json" not in text:
        problems.append("DESIGN.md: does not link design/tokens.json")
    for state, color in STATE_COLORS.items():
        row = re.search(rf"^\|\s*{re.escape(state)}\s*\|([^|]*)\|([^|]*)\|",
                        text, re.MULTILINE)
        if row is None:
            problems.append(f"DESIGN.md: state mapping table lacks '{state}'")
        elif not re.search(re.escape(color), row.group(2)):
            problems.append(
                f"DESIGN.md: '{state}' is not mapped to '{color}' in the table")


def main() -> int:
    problems: list[str] = []
    tokens = None
    try:
        tokens = json.loads(TOKENS.read_text(encoding="utf-8"))
    except FileNotFoundError:
        problems.append("design/tokens.json: missing")
    except json.JSONDecodeError as exc:
        problems.append(f"design/tokens.json: not valid JSON ({exc})")
    if tokens is not None:
        compare(EXPECTED, tokens, (), problems)
        check_hex_values(tokens, problems)
    check_design_md(problems)
    if problems:
        print("design tokens: NOT ok")
        for problem in problems:
            print("  -", problem)
        return 1
    print("design tokens: ok (design/tokens.json, DESIGN.md)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

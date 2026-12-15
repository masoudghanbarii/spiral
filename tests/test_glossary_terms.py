"""The terminology drift edge (issue #229): every canonical term the
product surfaces — the trace state enum, the dashboard state-chip labels,
the reporter comment phases, the factory mode keys — must appear in
`docs/glossary.md`, the shared terminology glossary. A new state, phase
or mode introduced without a glossary entry fails here, so the vocabulary
the codebase has and the vocabulary the docs teach cannot drift apart.

Standard library only; runs under `scripts/ci.sh` (pytest on tests/).
"""

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GLOSSARY = ROOT / "docs" / "glossary.md"
STATE_RS = ROOT / "rust" / "crates" / "spiral-core" / "src" / "state.rs"
STATUS_CHIP_RS = (
    ROOT / "rust" / "crates" / "spiral-app" / "src" / "components" / "status_chip.rs"
)
PHASE_RS = ROOT / "rust" / "crates" / "spiral-core" / "src" / "runner.rs"
FACTORY_RS = ROOT / "rust" / "crates" / "spiral-core" / "src" / "factory.rs"

# The source of each canonical term, keyed by the glossary section that
# answers for it: (path, regex, section). The regex must return the term
# as group 1 on each match.
SOURCES = [
    (
        STATE_RS,
        r"^    (\w+),$",
        "Work-item states",
    ),
    (
        STATUS_CHIP_RS,
        r'ItemState::\w+ => "(\w+)",',
        "Work-item states",
    ),
    (
        PHASE_RS,
        r"    Phase::(\w+),\n",
        "Product surfaces",
    ),
    (
        FACTORY_RS,
        r"    pub (\w+): Mode,",
        "Factory vocabulary",
    ),
]


def glossary_text() -> str:
    assert GLOSSARY.exists(), "docs/glossary.md is part of the repo"
    return GLOSSARY.read_text(encoding="utf-8")


def terms_of(source: Path, pattern: str) -> list[str]:
    text = source.read_text(encoding="utf-8")
    return re.findall(pattern, text, flags=re.MULTILINE)


def snake_case(name: str) -> str:
    """The `ItemState` API serialisation (`ReviewPending` → review_pending)."""
    return re.sub(
        r"([A-Z]+)", lambda m: ("_" + m.group(1).lower()), name
    ).lstrip("_")


def test_glossary_exists():
    text = glossary_text()
    assert "MIGRATION CHECKLIST" in text, "the alias audit stays in the file"


def test_every_state_variant_has_a_glossary_entry():
    text = glossary_text()
    states = terms_of(STATE_RS, SOURCES[0][1])
    assert len(states) >= 13, f"the ItemState fold has all its states: {states}"
    missing = [
        state
        for state in states
        if not any(
            re.search(rf"\b{re.escape(word)}\b", text, flags=re.IGNORECASE)
            for word in (state, snake_case(state))
        )
    ]
    assert not missing, f"states missing from the glossary: {missing}"


def test_dashboard_state_chip_words_match_the_glossary():
    text = glossary_text()
    chip_words = terms_of(STATUS_CHIP_RS, SOURCES[1][1])
    states = terms_of(STATE_RS, SOURCES[0][1])
    assert len(chip_words) == len(states), (
        "the status chip names every state exactly once "
        f"({len(chip_words)} words vs {len(states)} states)"
    )
    missing = [word for word in chip_words if not re.search(
        rf"\b{re.escape(word)}\b|\b{re.escape(snake_case(word))}\b", text
    )]
    assert not missing, f"state-chip words missing from the glossary: {missing}"


def test_reporter_phases_match_the_glossary():
    text = glossary_text()
    phases = terms_of(PHASE_RS, SOURCES[2][1])
    assert len(phases) >= 7, f"the reporter has its phases: {phases}"
    missing = [phase for phase in phases if not re.search(
        rf"\b{re.escape(phase.lower())}\b", text, flags=re.IGNORECASE
    )]
    assert not missing, f"reporter phases missing from the glossary: {missing}"


def test_factory_mode_keys_match_the_glossary():
    text = glossary_text()
    modes = terms_of(FACTORY_RS, SOURCES[3][1])
    assert len(modes) >= 7, f"the modes table carries its keys: {modes}"
    missing = [mode for mode in modes if not re.search(
        rf"\b{re.escape(mode)}\b", text
    )]
    assert not missing, f"factory mode keys missing from the glossary: {missing}"


def test_merge_policy_terms_are_taught():
    """The standing merge authorization's own vocabulary teaches: the
    `[merge_policy]` section, its pinned-commit requirement and the
    auto-merge path all read by name in the glossary."""
    text = glossary_text()
    for term in ("Merge policy", "Pinned commit", "merge_policy"):
        assert re.search(re.escape(term), text, flags=re.IGNORECASE), (
            f"glossary entry missing: {term}"
        )

#!/usr/bin/env bash
# factory_comments_test.sh - the comment-drift lint of factory.toml's
# merge-semantics comments (issue #230, trap 3).
#
# The pipeline's merge semantics are canonical facts written next to the
# code that enforces them (the FACTORY-DOC block on spiral-core::review's
# merge_verdict). This lint fails the build when the comments in
# factory/factory.toml's [target] block drift from those facts, and when
# a fact's backticked token stops existing in the crate's sources (a
# rename without the matching documentation update). The trap-3
# regression also runs the lint against rewritten copies: a stripped or
# lying comment must fail, and the facts vanishing from the code must
# fail too.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
FACTS_SRC="$ROOT/rust/crates/spiral-core/src"

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

check_comments() { # check_comments <toml> <review-rs>
  grep -o 'FACTORY-DOC:fact:.*' "$2" | sed 's/^FACTORY-DOC:fact://' > "$work/.facts"
  if [ ! -s "$work/.facts" ]; then
    echo "no FACTORY-DOC facts in $2" >&2
    return 1
  fi
  grep '^[[:space:]]*#' "$1" > "$work/.comments" || true
  local rc=0 fact token anchor file
  while IFS= read -r fact; do
    [ -n "$fact" ] || continue
    # Every backticked token of the fact must (a) be mentioned in
    # factory.toml's comments and (b) exist in its anchor file, the
    # pipeline file that defines it.
    while IFS= read -r token; do
      [ -n "$token" ] || continue
      if ! grep -qF "$token" "$work/.comments"; then
        printf '%s\n' "factory.toml's merge-semantics comments do not mention '$token': \"$fact\"" >&2
        rc=1
      fi
      anchor="$(grep -o 'FACTORY-DOC:anchors:.*' "$2" | head -n1 \
        | tr ' ' '\n' | grep -F "$token=" | cut -d= -f2)"
      file="$3/$anchor"
      if [ -z "$anchor" ] || [ ! -f "$file" ]; then
        printf '%s\n' "no anchor file for '$token' (looked for '$file'); fix the FACTORY-DOC anchors" >&2
        rc=1
      else
        # a stage without the FACTORY-DOC lines: the facts' own mention of
        # a token is not the code's
        grep -v 'FACTORY-DOC' "$file" > "$work/.anchor.code" || true
        if ! grep -qF "$token" "$work/.anchor.code"; then
          printf '%s\n' "'$token' no longer exists in $anchor; update the FACTORY-DOC facts, anchors and factory.toml's comments: \"$fact\"" >&2
          rc=1
        fi
      fi
    done < <(printf '%s' "$fact" | grep -o '`[^`]*`' | tr -d '`')
  done < "$work/.facts"
  return $rc
}

# -- the real check: the repository's own definitions ------------------------

if ! check_comments "$ROOT/factory/factory.toml" "$FACTS_SRC/review.rs" "$ROOT"; then
  echo "FAIL: factory.toml's merge-semantics comments drift from the pipeline's facts" >&2
  exit 1
fi

# -- trap 3 regression: an introduced mismatch fails the lint ---------------

# drift 1: the comment renames the state the code is in
sed 's/ReviewPending/ApprovingState/g' "$ROOT/factory/factory.toml" > "$work/renamed-state.toml"
if check_comments "$work/renamed-state.toml" "$FACTS_SRC/review.rs" "$ROOT" 2>/dev/null; then
  fail "the lint missed a deliberately drifted merge-semantics comment (ApprovingState)"
fi

# drift 2: the comment loses the merge semantics entirely
awk '
  /^# issue #129: the human review gate/ { skip = 1 }
  skip && /^[#]/ { next }
  { skip = 0; print }
' "$ROOT/factory/factory.toml" > "$work/stripped-gate.toml"
if check_comments "$work/stripped-gate.toml" "$FACTS_SRC/review.rs" "$ROOT" 2>/dev/null; then
  fail "the lint missed a comment block that lost the merge semantics entirely"
fi

# drift 3: the canonical facts vanish from the pipeline code (the
# documentation hook is gone, so nothing anchors the comment to the code)
mkdir -p "$work/code3"
sed 's/FACTORY-DOC:fact:/REMOVED-FACT:/g' "$FACTS_SRC/review.rs" > "$work/code3/review.rs"
if check_comments "$ROOT/factory/factory.toml" "$work/code3/review.rs" "$ROOT" 2>/dev/null; then
  fail "the lint missed the canonical facts disappearing from the pipeline code"
fi

# drift 4: a code-side rename the facts did not follow (the fact still
# names ReviewPending; the anchored state.rs no longer does)
tree4="$work/tree4/rust/crates/spiral-core/src"
mkdir -p "$tree4"
for name in review.rs state.rs factory.rs app.rs; do
  cp "$FACTS_SRC/$name" "$tree4/$name"
done
sed 's/ReviewPending/RenamedState/g' "$tree4/state.rs" > "$tree4/state.rs.new"
mv "$tree4/state.rs.new" "$tree4/state.rs"
if check_comments "$ROOT/factory/factory.toml" "$FACTS_SRC/review.rs" "$work/tree4" 2>/dev/null; then
  fail "the lint missed a code-side rename of ReviewPending"
fi

echo "factory_comments_test.sh: all checks passed"

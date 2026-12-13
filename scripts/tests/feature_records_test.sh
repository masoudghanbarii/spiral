#!/usr/bin/env bash
# Feature records: parser/validator self-test plus the gate's three decisions.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CHECK="$ROOT/scripts/check_feature_record.py"
GEN="$ROOT/scripts/gen_capabilities.py"
rc=0

fail() { echo "FAIL: $*" >&2; rc=1; }
ok() { echo "ok: $*"; }

python3 "$CHECK" --self-test || fail "parser/validator self-test"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/src" "$tmp/docs/features"
cat > "$tmp/docs/features/config.yml" <<'YAML'
areas: [ui, core]
product_paths:
  - src/
exempt_paths:
  - docs/
YAML

# 1. Product change with a valid record -> pass.
cat > "$tmp/docs/features/1-thing.md" <<'MD'
---
issue: 1
pr: 2
area: ui
status: shipped
date: 2026-01-02
---
# Thing

What a user can now do.
MD
printf 'src/app.py\ndocs/features/1-thing.md\n' > "$tmp/changed"
printf 'Closes #1\n' > "$tmp/body"
if python3 "$CHECK" --root "$tmp" --changed-files "$tmp/changed" \
    --body-file "$tmp/body" --skip-index >/dev/null; then
  ok "a valid record passes the gate"
else
  fail "a valid record should pass the gate"
fi

# 2. Product change with no record and no opt-out -> fail.
printf 'src/app.py\n' > "$tmp/changed"
if python3 "$CHECK" --root "$tmp" --changed-files "$tmp/changed" \
    --body-file "$tmp/body" --skip-index >/dev/null 2>&1; then
  fail "a product change without a record must fail"
else
  ok "a product change without a record fails"
fi

# 3. The opt-out line with a reason -> pass.
printf 'Refactor only.\nno-feature-record: internal refactor, no behavior change\n' > "$tmp/body"
if python3 "$CHECK" --root "$tmp" --changed-files "$tmp/changed" \
    --body-file "$tmp/body" --skip-index >/dev/null; then
  ok "the opt-out line passes"
else
  fail "the opt-out line should pass"
fi

# 4. An empty opt-out reason -> still fail.
printf 'no-feature-record:\n' > "$tmp/body"
if python3 "$CHECK" --root "$tmp" --changed-files "$tmp/changed" \
    --body-file "$tmp/body" --skip-index >/dev/null 2>&1; then
  fail "an empty opt-out reason must fail"
else
  ok "an empty opt-out reason fails"
fi

# 5. Docs-only change -> pass without a record.
printf 'docs/guide.md\n' > "$tmp/changed"
if python3 "$CHECK" --root "$tmp" --changed-files "$tmp/changed" \
    --body-file "$tmp/body" --skip-index >/dev/null; then
  ok "a docs-only change needs no record"
else
  fail "a docs-only change should pass"
fi

# 6. The real index is current.
python3 "$GEN" --check >/dev/null || fail "docs/capabilities.md is stale"

# 7. Every committed record validates.
python3 "$ROOT/scripts/feature_records.py" stats >/dev/null \
  || fail "a committed feature record is invalid"

if [ "$rc" -eq 0 ]; then echo "feature records: all good"; fi
exit "$rc"

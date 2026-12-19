#!/usr/bin/env bash
# Publish the Spiral docs site to the gh-pages branch (Pages source: gh-pages /).
# The site is generated from the repo's feature-record index; run this after a
# ship that changed docs/features/ (or any docs-site content).
set -euo pipefail
cd "$(dirname "$0")"
ROOT=$(cd .. && pwd)
ORIGIN=$(git -C "$ROOT" remote get-url origin)

run_npm() {
  if command -v npm >/dev/null 2>&1; then
    npm "$@"
  elif command -v fnm >/dev/null 2>&1; then
    fnm exec --using="${SPIRAL_NODE_VERSION:-22.23.5}" -- npm "$@"
  else
    echo "publish.sh: npm not found (install Node or fnm)" >&2
    exit 1
  fi
}

run_npm ci
run_npm run build

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp -R dist/. "$tmp"/
touch "$tmp/.nojekyll"
cat > "$tmp/index.html" <<'HTML'
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Spiral docs</title>
  <meta http-equiv="refresh" content="0; url=/spiral/features/">
  <link rel="canonical" href="/spiral/features/">
</head>
<body><p>Redirecting to <a href="/spiral/features/">the shipped-features documentation</a>…</p></body>
</html>
HTML

cd "$tmp"
git init -q -b gh-pages
git add -A
git -c user.email=masoudghanbarii@users.noreply.github.com \
    -c user.name=masoudghanbarii \
    commit -q -m "docs(site): publish $(date -u +%Y-%m-%dT%H:%MZ)"
git remote add origin "$ORIGIN"
git push --force origin gh-pages
echo "published gh-pages → https://masoudghanbarii.github.io/spiral/features/"

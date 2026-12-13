---
title: Build and serve the docs site
description: The docs-as-code site — validate, guard-test, build, preview.
---

```bash
cd docs-site
npm install
npm run validate   # schema-validated data + TODO warnings
npm test           # guard tests: navigation completeness, style purity
npm run build      # static output in dist/
npm run preview    # serve the built site locally
```

Rules: see [`AGENTS.md`](https://github.com/masoudghanbarii/spiral/blob/master/docs-site/AGENTS.md) and the methodology (`docs-as-code-methodology.md` at the repo root). CI runs the same checks; a pull request publishes a preview under its own path.

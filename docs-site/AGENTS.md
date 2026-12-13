# Spiral docs site — agent + contributor rules

1. Docs live next to the code: one repo, one PR flow, same review rules.
2. Data, not typed facts: reusable lists/counts live in `src/data/**/*.yaml`
   (validated by `scripts/validate.mjs`); prose explains only.
3. Diagrams are Mermaid with an accessible title; never ASCII art.
4. No inline styles, no style imports outside `src/styles/`, no CDNs, no
   external fonts or scripts.
5. Every page appears in the sidebar; the guard test fails otherwise.
6. Moves/renames/deletes require a redirect entry (astro.config redirects).
7. Generated pages regenerate; never hand-edit. Unknowns are `TODO`.
8. Never invent facts; unknowns get a `TODO` warning.
9. Validate + tests + build before opening a PR; link the preview.
10. Every page names an owner in its frontmatter.

Methodology: `../docs-as-code-methodology.md`. House standards:
`../docs/README-standards.md`.
